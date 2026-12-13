//! Classes: reference types with single inheritance and virtual methods.
//!
//! **Semantics** (the default build's, checked by parity tests): a class
//! value is a reference. Assignment and passing share one object; `==`
//! compares identity; a nullable class type (`Node?`) holds `null`. A
//! method declared in a class can be replaced in a subclass, and a call
//! reaches the replacement whatever the static type of the receiver.
//! `super(...)` runs the parent's constructor, `super.m()` the parent's
//! method, `x => C` tests the class of an object.
//!
//! **Representation.** An object lives on the heap (`__jux_alloc`, zeroed).
//! A register holds its address, and `null` is address 0:
//!
//! ```text
//! offset 0   reference count (u64, reserved: objects are not freed yet)
//! offset 8   class id (u64)
//! offset 16  the root class's fields, then each subclass's, in order
//! ```
//!
//! A subclass starts with its parent's layout, so a `Rect` is a `Shape` at
//! the same address. Fields are at natural alignment, as in a struct.
//!
//! **Class ids** are numbered in a depth-first walk of the hierarchy, so a
//! class and all its subclasses hold one contiguous range `cid..=last`.
//! `x => C` is one range check.
//!
//! **Virtual calls without tables.** The whole program is known, so each
//! call site knows every method it can reach. A method no subclass of the
//! receiver's static type replaces is called directly. Otherwise the call
//! goes to a generated dispatcher, one per (static type, method), that reads
//! the class id and calls the right method directly, most derived first:
//!
//! ```text
//! jux$virt$Shape$area$(this): id = this.cid
//!     if 3 <= id <= 3: return jux$Ring$area$(this)
//!     if 2 <= id <= 3: return jux$Circle$area$(this)
//!     if 1 <= id <= 1: return jux$Rect$area$(this)
//!     unreachable                     (Shape.area is abstract)
//! ```
//!
//! Nothing needs a function address, an indirect call or a relocated table,
//! and a hierarchy with no replaced methods costs nothing at all.

use std::collections::HashMap;

use juxc_ast::{ClassDecl, Expr, FnDecl, FnModifier, Stmt, Visibility};
use juxc_lir::{Callee, CmpOp, FunctionBuilder, Reg, Term, Ty};
use juxc_source::Span;

use super::aggs::{field_addr, Field, Place};
use super::{Body, FnCx, JTy, Lowerer, Owner, Sig, Skip, R};

/// Bytes before the first field: reference count and class id.
pub(super) const HEADER: u32 = 16;
const CID_OFFSET: i64 = 8;

/// A method a class declares.
#[derive(Clone)]
pub(super) struct Meth {
    pub sig: Sig,
    /// Name and parameter types: what a replacement must match.
    pub key: String,
    /// A subclass can replace it (an instance method, not `private` or
    /// `final`).
    pub virt: bool,
    pub is_abstract: bool,
}

pub(super) struct Class<'s> {
    pub name: String,
    pub decl: &'s ClassDecl,
    pub parent: Option<u16>,
    pub children: Vec<u16>,
    /// Every field, the inherited ones first.
    pub fields: Vec<Field<'s>>,
    /// How many of `fields` the parent has.
    pub inherited: usize,
    pub size: u32,
    pub cid: u32,
    pub last: u32,
    pub depth: u32,
    laid: Laid,
    /// Methods the class declares, by name.
    pub methods: HashMap<String, Vec<Meth>>,
    pub ctors: Vec<Sig>,
    /// Static fields, in declaration order.
    pub statics: Vec<super::statics::Static<'s>>,
    /// The initializer function, when the statics need code at run time.
    pub clinit: Option<super::statics::Clinit>,
}

#[derive(PartialEq, Clone, Copy)]
enum Laid {
    Todo,
    Busy,
    Done,
    Failed,
}

impl Class<'_> {
    pub fn field(&self, name: &str) -> Option<&Field<'_>> {
        self.fields.iter().find(|f| f.name == name)
    }

    pub fn ok(&self) -> bool {
        self.laid == Laid::Done
    }
}

/// A class body still to lower.
pub(super) enum ClassBody<'s> {
    Method(&'s FnDecl),
    Ctor(&'s juxc_ast::Block),
    /// The constructor of a class that declares none: `super()`, then the
    /// field initializers.
    Implicit,
}

pub(super) type ClassMember<'s> = (Sig, Vec<(String, JTy)>, u16, ClassBody<'s>);

fn is_static(f: &FnDecl) -> bool {
    f.modifiers.iter().any(|m| matches!(m, FnModifier::Static))
}

fn is_abstract(f: &FnDecl) -> bool {
    f.modifiers.iter().any(|m| matches!(m, FnModifier::Abstract))
}

impl<'s> Lowerer<'s> {
    pub(super) fn declare_class(&mut self, d: &'s ClassDecl) {
        let unsupported = [
            (!d.generic_params.is_empty(), "generic classes"),
            (!d.implements.is_empty(), "interfaces"),
            (!d.operators.is_empty(), "operator overloads"),
            (!d.properties.is_empty(), "properties"),
            (!d.init_blocks.is_empty(), "`init` blocks"),
            (!d.drop_blocks.is_empty(), "`drop` blocks"),
            (!d.nested_types.is_empty(), "nested types"),
            (d.fields.iter().any(|f| f.is_weak || f.is_ref), "`weak` and `ref` fields"),
        ];
        if let Some((_, what)) = unsupported.iter().find(|(bad, _)| *bad) {
            self.unsupported(d.span, what);
            return;
        }
        let name = d.name.text.clone();
        if self.class_ids.contains_key(&name) || self.agg_ids.contains_key(&name) {
            self.unsupported(d.name.span, "two types with the same name");
            return;
        }
        self.class_ids.insert(name.clone(), self.classes.len() as u16);
        self.classes.push(Class {
            name,
            decl: d,
            parent: None,
            children: Vec::new(),
            fields: Vec::new(),
            inherited: 0,
            size: HEADER,
            cid: 0,
            last: 0,
            depth: 0,
            laid: Laid::Todo,
            methods: HashMap::new(),
            ctors: Vec::new(),
            statics: Vec::new(),
            clinit: None,
        });
    }

    /// Parents, layouts and class ids, once every class is declared.
    pub(super) fn link_classes(&mut self) {
        for id in 0..self.classes.len() as u16 {
            let d = self.classes[id as usize].decl;
            if let Some(ext) = &d.extends {
                let pname = ext.name.segments.last().map(|s| s.text.as_str()).unwrap_or("");
                match self.class_ids.get(pname) {
                    Some(&p) if ext.generic_args.is_empty() => {
                        self.classes[id as usize].parent = Some(p);
                        self.classes[p as usize].children.push(id);
                    }
                    _ => {
                        let what = format!("classes extending `{}`", super::type_text(ext));
                        self.unsupported(ext.span, &what);
                        self.classes[id as usize].laid = Laid::Failed;
                    }
                }
            }
        }
        for id in 0..self.classes.len() as u16 {
            let _ = self.layout_class(id);
        }
        let mut next = 0u32;
        for id in 0..self.classes.len() as u16 {
            if self.classes[id as usize].parent.is_none() {
                self.number(id, 0, &mut next);
            }
        }
    }

    fn number(&mut self, id: u16, depth: u32, next: &mut u32) {
        *next += 1;
        let c = &mut self.classes[id as usize];
        c.cid = *next;
        c.depth = depth;
        for child in c.children.clone() {
            self.number(child, depth + 1, next);
        }
        self.classes[id as usize].last = *next;
    }

    fn layout_class(&mut self, id: u16) -> R<()> {
        match self.classes[id as usize].laid {
            Laid::Done => return Ok(()),
            Laid::Failed | Laid::Busy => return Err(Skip),
            Laid::Todo => self.classes[id as usize].laid = Laid::Busy,
        }
        let res = (|| {
            let (mut fields, mut off) = (Vec::new(), HEADER);
            if let Some(p) = self.classes[id as usize].parent {
                self.layout_class(p)?;
                let pc = &self.classes[p as usize];
                fields = pc.fields.iter().map(|f| Field { name: f.name.clone(), ty: f.ty, offset: f.offset, init: None }).collect();
                off = pc.size;
            }
            let inherited = fields.len();
            let d = self.classes[id as usize].decl;
            for f in d.fields.iter().filter(|f| !f.is_static) {
                let Some(t) = &f.ty else {
                    self.unsupported(f.span, "a field without a declared type");
                    return Err(Skip);
                };
                let ty = self.ty(t)?;
                let (sz, al) = match ty {
                    JTy::Agg(j) => self.layout(j)?,
                    t => (t.lir().size(), t.lir().size()),
                };
                off = off.div_ceil(al) * al;
                fields.push(Field { name: f.name.text.clone(), ty, offset: off, init: f.default.as_ref() });
                off += sz;
            }
            Ok((fields, inherited, off.div_ceil(8) * 8))
        })();
        let c = &mut self.classes[id as usize];
        match res {
            Ok((fields, inherited, size)) => {
                c.fields = fields;
                c.inherited = inherited;
                c.size = size;
                c.laid = Laid::Done;
                Ok(())
            }
            Err(e) => {
                c.laid = Laid::Failed;
                Err(e)
            }
        }
    }

    /// Signatures of every class method and constructor; the bodies to lower.
    pub(super) fn class_signatures(&mut self) -> Vec<ClassMember<'s>> {
        let mut items = Vec::new();
        for id in 0..self.classes.len() as u16 {
            if !self.classes[id as usize].ok() {
                continue;
            }
            let d = self.classes[id as usize].decl;
            let prefix = format!("jux${}", d.name.text);
            for f in &d.methods {
                let abs = is_abstract(f);
                let Ok(mut sig) = self.signature(f, &prefix, !is_static(f)) else { continue };
                let codes: String = sig.params.iter().map(|p| p.code()).collect();
                sig.symbol = format!("{}${codes}", sig.symbol);
                let virt = sig.this
                    && f.visibility != Visibility::Private
                    && !f.modifiers.iter().any(|m| matches!(m, FnModifier::Final));
                let meth = Meth { sig: sig.clone(), key: format!("{}${codes}", f.name.text), virt, is_abstract: abs };
                self.classes[id as usize].methods.entry(f.name.text.clone()).or_default().push(meth);
                if !abs {
                    let params = f.params.iter().map(|p| p.name.text.clone()).zip(sig.params.iter().copied()).collect();
                    items.push((sig, params, id, ClassBody::Method(f)));
                }
            }
            if d.constructors.is_empty() {
                let sig = Sig { symbol: format!("{prefix}$new$"), params: Vec::new(), ret: None, this: true };
                self.classes[id as usize].ctors.push(sig.clone());
                items.push((sig, Vec::new(), id, ClassBody::Implicit));
            }
            for c in &d.constructors {
                let mut tys = Vec::new();
                let mut ok = true;
                for p in &c.params {
                    if p.is_out || p.is_ref || p.is_varargs || p.default.is_some() {
                        self.unsupported(p.span, "`out`, `ref`, variadic and defaulted parameters");
                        ok = false;
                        continue;
                    }
                    match self.ty(&p.ty) {
                        Ok(t) => tys.push(t),
                        Err(_) => ok = false,
                    }
                }
                if !ok {
                    continue;
                }
                let codes: String = tys.iter().map(|p| p.code()).collect();
                let sig = Sig { symbol: format!("{prefix}$new${codes}"), params: tys.clone(), ret: None, this: true };
                let params = c.params.iter().map(|p| p.name.text.clone()).zip(tys).collect();
                self.classes[id as usize].ctors.push(sig.clone());
                items.push((sig, params, id, ClassBody::Ctor(&c.body)));
            }
        }
        items
    }

    pub(super) fn lower_class_members(&mut self, items: Vec<ClassMember<'s>>) {
        for (sig, params, id, body) in items {
            let body = match body {
                ClassBody::Method(f) => match &f.body {
                    Some(b) => Body::Plain(b),
                    None => continue,
                },
                ClassBody::Ctor(b) => Body::ClassCtor(Some(b)),
                ClassBody::Implicit => Body::ClassCtor(None),
            };
            self.lower_body(&sig, &params, Owner::Class(id), body);
        }
    }

    /// Methods named `name` visible on class `id`: its own and inherited
    /// ones, the nearest declaration of each signature.
    pub(super) fn class_methods(&self, id: u16, name: &str) -> Vec<(u16, Meth)> {
        let mut out: Vec<(u16, Meth)> = Vec::new();
        let mut at = Some(id);
        while let Some(c) = at {
            for m in self.classes[c as usize].methods.get(name).into_iter().flatten() {
                if !out.iter().any(|(_, o)| o.key == m.key) {
                    out.push((c, m.clone()));
                }
            }
            at = self.classes[c as usize].parent;
        }
        out
    }

    /// The symbol a call of `meth` on a receiver of
    /// static class `stat` reaches: the method itself, or a dispatcher when
    /// a subclass of `stat` replaces it.
    pub(super) fn dispatch(&mut self, stat: u16, meth: &Meth) -> String {
        if !meth.virt {
            return meth.sig.symbol.clone();
        }
        let (lo, hi) = (self.classes[stat as usize].cid, self.classes[stat as usize].last);
        let mut overrides: Vec<(u32, u32, u32, String)> = self
            .classes
            .iter()
            .filter(|c| c.ok() && c.cid > lo && c.cid <= hi)
            .filter_map(|c| {
                let m = c.methods.values().flatten().find(|m| m.key == meth.key)?;
                (!m.is_abstract).then(|| (c.depth, c.cid, c.last, m.sig.symbol.clone()))
            })
            .collect();
        if overrides.is_empty() {
            return meth.sig.symbol.clone();
        }
        let symbol = format!("jux$virt${}${}", self.classes[stat as usize].name, meth.key);
        if !self.generated.insert(symbol.clone()) {
            return symbol;
        }
        // Most derived first: a deeper class's range sits inside its
        // ancestors' ranges.
        overrides.sort_by_key(|o| std::cmp::Reverse(o.0));
        let sig = &meth.sig;
        let mut b = FunctionBuilder::new(&symbol, sig.lir_params(), sig.lir_ret());
        let args: Vec<Reg> = (0..sig.lir_params().len()).map(|i| b.param(i)).collect();
        let this = args[usize::from(sig.ret.and_then(JTy::agg).is_some())];
        let at = b.konst(CID_OFFSET);
        let addr = b.bin(juxc_lir::BinOp::Add, Ty::Ptr, this, at, None);
        let cid = b.load(Ty::U64, addr);
        let ret = sig.lir_ret();
        let call = |b: &mut FunctionBuilder, target: &str| {
            let r = b.call(Callee::Func(target.to_string()), args.clone(), ret);
            b.terminate(Term::Ret(r));
        };
        for (_, first, last, target) in &overrides {
            let (hit, miss) = (b.new_block(), b.new_block());
            let cond = if first == last {
                let k = b.konst(*first as i64);
                b.cmp(CmpOp::Eq, cid, k)
            } else {
                let (k1, k2) = (b.konst(*first as i64), b.konst(*last as i64));
                let ge = b.cmp(CmpOp::UGe, cid, k1);
                let le = b.cmp(CmpOp::ULe, cid, k2);
                b.bin(juxc_lir::BinOp::And, Ty::U8, ge, le, None)
            };
            b.terminate(Term::Branch { cond, then: hit, other: miss });
            b.switch_to(hit);
            call(&mut b, target);
            b.switch_to(miss);
        }
        if meth.is_abstract {
            b.terminate(Term::Unreachable);
        } else {
            call(&mut b, &meth.sig.symbol);
        }
        self.module.functions.push(b.finish());
        symbol
    }

    /// The function that writes an object as `Name@0x<address>`, by its
    /// class at run time, or `null`.
    pub(super) fn show_obj_fn(&mut self) -> String {
        let symbol = "jux$show$object".to_string();
        if !self.generated.insert(symbol.clone()) {
            return symbol;
        }
        let mut b = FunctionBuilder::new(&symbol, vec![Ty::Ptr], None);
        let p = b.param(0);
        let zero = b.konst(0);
        let is_null = b.cmp(CmpOp::Eq, p, zero);
        let (null, obj, done) = (b.new_block(), b.new_block(), b.new_block());
        b.terminate(Term::Branch { cond: is_null, then: null, other: obj });
        b.switch_to(null);
        let d = self.module.intern_str("null");
        let s = b.data_addr(d);
        b.call(Callee::Func(juxc_sys::WRITE_STR.into()), vec![s], None);
        b.terminate(Term::Ret(None));
        b.switch_to(obj);
        let at = b.konst(CID_OFFSET);
        let addr = b.bin(juxc_lir::BinOp::Add, Ty::Ptr, p, at, None);
        let cid = b.load(Ty::U64, addr);
        let names: Vec<(u32, String)> = self.classes.iter().filter(|c| c.ok()).map(|c| (c.cid, c.name.clone())).collect();
        for (k, name) in names {
            let (hit, miss) = (b.new_block(), b.new_block());
            let kr = b.konst(k as i64);
            let eq = b.cmp(CmpOp::Eq, cid, kr);
            b.terminate(Term::Branch { cond: eq, then: hit, other: miss });
            b.switch_to(hit);
            let d = self.module.intern_str(&format!("{name}@"));
            let s = b.data_addr(d);
            b.call(Callee::Func(juxc_sys::WRITE_STR.into()), vec![s], None);
            b.terminate(Term::Jump(done));
            b.switch_to(miss);
        }
        b.terminate(Term::Jump(done));
        b.switch_to(done);
        b.call(Callee::Func(juxc_sys::WRITE_HEX.into()), vec![p], None);
        b.terminate(Term::Ret(None));
        self.module.functions.push(b.finish());
        symbol
    }
}

impl FnCx<'_, '_> {
    /// One of the methods `cands` visible on class `stat`, by the
    /// arguments; with `virt`, the symbol that also reaches replacements in
    /// subclasses of `stat`.
    pub(super) fn pick_meth(&mut self, stat: u16, cands: Vec<(u16, Meth)>, args: &[Expr], span: Span, virt: bool) -> R<Sig> {
        let sigs: Vec<Sig> = cands.iter().map(|(_, m)| m.sig.clone()).collect();
        let what = "calling this method with these arguments";
        let sig = self.pick(sigs, args, span, what)?;
        let (_, meth) = cands.into_iter().find(|(_, m)| m.sig.symbol == sig.symbol).expect("picked from these");
        if meth.is_abstract && !virt {
            return self.skip(span, "calling an abstract method through `super`");
        }
        let mut sig = sig;
        if virt {
            sig.symbol = self.lw.dispatch(stat, &meth);
        }
        Ok(sig)
    }

    /// Field `name` of the object at `obj`, of class `id`.
    pub(super) fn obj_field_place(&mut self, obj: Reg, id: u16, name: &str, span: Span) -> R<Place> {
        let c = &self.lw.classes[id as usize];
        let Some(f) = c.field(name) else {
            let what = format!("`{name}` on `{}`", c.name);
            return self.skip(span, &what);
        };
        let (ty, off) = (f.ty, f.offset);
        let addr = field_addr(&mut self.b, obj, off);
        Ok(Place { addr, ty, mem: ty.lir() })
    }

    /// `new C(args)`: zeroed heap memory, the header, then the constructor.
    pub(super) fn construct_obj(&mut self, id: u16, args: &[Expr], span: Span) -> R<Reg> {
        self.ensure_init(id);
        let (size, cid) = (self.lw.classes[id as usize].size, self.lw.classes[id as usize].cid);
        if self.lw.classes[id as usize].decl.is_abstract {
            let what = format!("`new` of the abstract class `{}`", self.lw.classes[id as usize].name);
            return self.skip(span, &what);
        }
        let n = self.b.konst(size as i64);
        let obj = self.b.call(Callee::Func(juxc_sys::ALLOC.into()), vec![n], Some(Ty::Ptr)).expect("returns");
        let one = self.b.konst(1);
        self.b.store(Ty::U64, obj, one);
        let k = self.b.konst(cid as i64);
        let at = field_addr(&mut self.b, obj, CID_OFFSET as u32);
        self.b.store(Ty::U64, at, k);
        let ctors = self.lw.classes[id as usize].ctors.clone();
        let sig = self.pick(ctors, args, span, "this constructor")?;
        self.emit_call(&sig, Some(obj), args)?;
        Ok(obj)
    }

    /// A class constructor: `super(...)` (written or implied) and the
    /// field initializers, unless it begins with `this(...)`; then the body.
    pub(super) fn class_ctor(&mut self, body: Option<&juxc_ast::Block>) -> R<()> {
        let (this, id) = (self.this.expect("a constructor has a receiver"), self.cls.expect("in a class"));
        let stmts: &[Stmt] = body.map(|b| &b.statements[..]).unwrap_or(&[]);
        let delegates = matches!(stmts.first(), Some(Stmt::Expr(Expr::Call(c))) if matches!(&*c.callee, Expr::This(_)));
        let mut rest = stmts;
        if !delegates {
            let parent = self.lw.classes[id as usize].parent;
            match (stmts.first(), parent) {
                (Some(Stmt::SuperCall(args, span)), Some(p)) => {
                    self.hint = *span;
                    let ctors = self.lw.classes[p as usize].ctors.clone();
                    let sig = self.pick(ctors, args, *span, "this `super(...)`")?;
                    self.emit_call(&sig, Some(this), args)?;
                    rest = &stmts[1..];
                }
                (Some(Stmt::SuperCall(_, span)), None) => return self.skip(*span, "`super(...)` here"),
                (_, Some(p)) => {
                    let ctors = self.lw.classes[p as usize].ctors.clone();
                    let span = self.lw.classes[id as usize].decl.name.span;
                    let sig = self.pick(ctors, &[], span, "calling the parent's constructor without arguments")?;
                    self.emit_call(&sig, Some(this), &[])?;
                }
                (_, None) => {}
            }
            let own: Vec<(String, JTy, Option<&Expr>)> = {
                let c = &self.lw.classes[id as usize];
                c.fields[c.inherited..].iter().map(|f| (f.name.clone(), f.ty, f.init)).collect()
            };
            for (name, ty, init) in own {
                let p = self.obj_field_place(this, id, &name, Span::DUMMY)?;
                match init {
                    Some(e) => {
                        self.hint = e.span();
                        let (v, _) = self.expr(e, Some(ty))?;
                        self.write(p, v);
                    }
                    None => self.zero(p.addr, ty),
                }
            }
        }
        self.scopes.push(HashMap::new());
        let mut r = Ok(());
        for s in rest {
            if let Err(e) = self.stmt(s) {
                r = Err(e);
                break;
            }
        }
        self.scopes.pop();
        r
    }

    /// `value => C`: whether the object's class is `C` or a subclass; `null`
    /// is no class.
    pub(super) fn type_test(&mut self, obj: Reg, id: u16) -> Reg {
        self.ensure_init(id);
        let (lo, hi) = (self.lw.classes[id as usize].cid, self.lw.classes[id as usize].last);
        let slot = self.b.alloca(8);
        let zero = self.b.konst(0);
        self.b.store(Ty::I64, slot, zero);
        let nonnull = self.b.cmp(CmpOp::Ne, obj, zero);
        let (check, done) = (self.b.new_block(), self.b.new_block());
        self.b.terminate(Term::Branch { cond: nonnull, then: check, other: done });
        self.b.switch_to(check);
        let at = field_addr(&mut self.b, obj, CID_OFFSET as u32);
        let cid = self.b.load(Ty::U64, at);
        let (k1, k2) = (self.b.konst(lo as i64), self.b.konst(hi as i64));
        let ge = self.b.cmp(CmpOp::UGe, cid, k1);
        let le = self.b.cmp(CmpOp::ULe, cid, k2);
        let both = self.b.bin(juxc_lir::BinOp::And, Ty::U8, ge, le, None);
        self.b.store(Ty::I64, slot, both);
        self.b.terminate(Term::Jump(done));
        self.b.switch_to(done);
        self.b.load(Ty::I64, slot)
    }
}
