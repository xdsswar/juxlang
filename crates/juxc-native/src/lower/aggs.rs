//! Structs and records: value types laid out in memory.
//!
//! **Semantics** (the default build's, checked by parity tests): both are
//! values. Assignment, passing and returning copy; a method changes the
//! value it is called on (`c.bump()`, `h.c.bump()`); `==` compares field by
//! field; `print` writes `Name(field: value, ...)`. A struct without a
//! constructor is built from every field in order; a record from its header
//! components, through its compact and additional constructors.
//!
//! **Representation.** A value lives in memory (a stack slot, a field, the
//! caller's result slot) and a register carries its address. Whatever keeps
//! a value copies it. A call passes the address of a fresh copy and returns
//! through the address of caller-provided storage, as the Microsoft x64 ABI
//! does for aggregates. Fields are in declaration order at natural
//! alignment, which is also C layout, so `@layout(c)` needs nothing more.

use std::collections::HashMap;

use juxc_ast::{ClassDecl, Expr, FnDecl, FnModifier, RecordDecl, TypeRef};
use juxc_lir::{BinOp, Callee, CmpOp, FunctionBuilder, Reg, Term, Ty};
use juxc_source::Span;

use super::{Body, FnCx, JTy, Local, Lowerer, Owner, Sig, Skip, R};

pub(super) enum AggDecl<'s> {
    Struct(&'s ClassDecl),
    Record(&'s RecordDecl),
}

pub(super) struct Field<'s> {
    pub name: String,
    pub ty: JTy,
    pub offset: u32,
    pub init: Option<&'s Expr>,
}

#[derive(PartialEq)]
enum Layout {
    Todo,
    Busy,
    Done,
    Failed,
}

pub(super) struct Agg<'s> {
    pub name: String,
    pub decl: AggDecl<'s>,
    pub fields: Vec<Field<'s>>,
    pub size: u32,
    pub align: u32,
    layout: Layout,
    /// Methods by name (instance and static).
    pub methods: HashMap<String, Vec<Sig>>,
    /// Constructors. Empty for a struct without any: built field by field.
    pub ctors: Vec<Sig>,
    show: Option<String>,
    eq: Option<String>,
}

impl Agg<'_> {
    pub fn is_record(&self) -> bool {
        matches!(self.decl, AggDecl::Record(_))
    }

    pub fn field(&self, name: &str) -> Option<&Field<'_>> {
        self.fields.iter().find(|f| f.name == name)
    }
}

/// One body to lower: its signature, named parameters, owner and kind.
type Member<'s> = (Sig, Vec<(String, JTy)>, u16, MemberBody<'s>);

/// A constructor as declared: named parameter types and its body.
type CtorShape<'s> = (Vec<(String, &'s TypeRef)>, MemberBody<'s>);

/// Work left after signatures: bodies to lower.
pub(super) struct Members<'s> {
    items: Vec<Member<'s>>,
}

enum MemberBody<'s> {
    Method(&'s FnDecl),
    StructCtor(&'s juxc_ast::Block),
    RecordCanonical(Option<&'s juxc_ast::Block>),
    RecordExtra(&'s juxc_ast::Block),
}

fn align_up(v: u32, a: u32) -> u32 {
    v.div_ceil(a) * a
}

fn is_static(f: &FnDecl) -> bool {
    f.modifiers.iter().any(|m| matches!(m, FnModifier::Static))
}

impl<'s> Lowerer<'s> {
    fn declare(&mut self, name: &str, span: Span, decl: AggDecl<'s>) {
        if self.agg_ids.contains_key(name) {
            self.unsupported(span, "two structs or records with the same name");
            return;
        }
        let id = self.aggs.len() as u16;
        self.agg_ids.insert(name.to_string(), id);
        self.aggs.push(Agg {
            name: name.to_string(),
            decl,
            fields: Vec::new(),
            size: 0,
            align: 1,
            layout: Layout::Todo,
            methods: HashMap::new(),
            ctors: Vec::new(),
            show: None,
            eq: None,
        });
    }

    pub(super) fn declare_struct(&mut self, d: &'s ClassDecl) {
        let unsupported = [
            (!d.generic_params.is_empty(), "generic structs"),
            (!d.implements.is_empty() || d.extends.is_some(), "structs that implement interfaces"),
            (!d.operators.is_empty(), "operator overloads"),
            (!d.properties.is_empty(), "properties"),
            (!d.init_blocks.is_empty() || !d.static_init_blocks.is_empty(), "`init` and `static` blocks"),
            (!d.drop_blocks.is_empty(), "`drop` blocks"),
            (!d.nested_types.is_empty(), "nested types"),
            (d.fields.iter().any(|f| f.is_static), "static fields"),
            (d.fields.iter().any(|f| f.is_weak || f.is_ref), "`weak` and `ref` fields"),
        ];
        if let Some((_, what)) = unsupported.iter().find(|(bad, _)| *bad) {
            self.unsupported(d.span, what);
            return;
        }
        self.declare(&d.name.text, d.name.span, AggDecl::Struct(d));
    }

    pub(super) fn declare_record(&mut self, d: &'s RecordDecl) {
        let unsupported = [
            (!d.generic_params.is_empty(), "generic records"),
            (!d.implements.is_empty(), "records that implement interfaces"),
            (!d.operators.is_empty(), "operator overloads"),
            (!d.static_fields.is_empty(), "static fields"),
        ];
        if let Some((_, what)) = unsupported.iter().find(|(bad, _)| *bad) {
            self.unsupported(d.span, what);
            return;
        }
        self.declare(&d.name.text, d.name.span, AggDecl::Record(d));
    }

    pub(super) fn layout_all(&mut self) {
        for id in 0..self.aggs.len() as u16 {
            let _ = self.layout(id);
        }
    }

    /// Size and alignment of aggregate `id`, laying it out on first use.
    pub(super) fn layout(&mut self, id: u16) -> R<(u32, u32)> {
        let a = &mut self.aggs[id as usize];
        match a.layout {
            Layout::Done => return Ok((a.size, a.align)),
            Layout::Failed => return Err(Skip),
            Layout::Busy => {
                a.layout = Layout::Failed;
                let (name, span) = (a.name.clone(), self.agg_span(id));
                self.unsupported(span, &format!("`{name}` containing itself by value"));
                return Err(Skip);
            }
            Layout::Todo => a.layout = Layout::Busy,
        }
        let shape: Vec<(String, Option<&'s TypeRef>, Option<&'s Expr>, Span)> = match self.aggs[id as usize].decl {
            AggDecl::Struct(d) => {
                d.fields.iter().map(|f| (f.name.text.clone(), f.ty.as_ref(), f.default.as_ref(), f.span)).collect()
            }
            AggDecl::Record(d) => d.components.iter().map(|c| (c.name.text.clone(), Some(&c.ty), None, c.span)).collect(),
        };
        let res = (|| {
            let (mut off, mut align) = (0u32, 1u32);
            let mut fields = Vec::new();
            for (name, tref, init, span) in shape {
                let Some(tref) = tref else {
                    self.unsupported(span, "a field without a declared type");
                    return Err(Skip);
                };
                let ty = self.ty(tref)?;
                let (sz, al) = match ty {
                    JTy::Agg(j) => self.layout(j)?,
                    t => (t.lir().size(), t.lir().size()),
                };
                off = align_up(off, al);
                fields.push(Field { name, ty, offset: off, init });
                off += sz;
                align = align.max(al);
            }
            Ok((fields, align_up(off, align), align))
        })();
        let a = &mut self.aggs[id as usize];
        match res {
            Ok((fields, size, align)) => {
                a.fields = fields;
                a.size = size;
                a.align = align;
                a.layout = Layout::Done;
                Ok((size, align))
            }
            Err(e) => {
                a.layout = Layout::Failed;
                Err(e)
            }
        }
    }

    fn agg_span(&self, id: u16) -> Span {
        match self.aggs[id as usize].decl {
            AggDecl::Struct(d) => d.name.span,
            AggDecl::Record(d) => d.name.span,
        }
    }

    /// Signatures of every method and constructor; the bodies to lower.
    pub(super) fn member_signatures(&mut self) -> Members<'s> {
        let mut items = Vec::new();
        for id in 0..self.aggs.len() as u16 {
            if self.aggs[id as usize].layout != Layout::Done {
                continue;
            }
            let name = self.aggs[id as usize].name.clone();
            let prefix = format!("jux${name}");
            let (methods, ctors): (Vec<&'s FnDecl>, Vec<CtorShape<'s>>) =
                match self.aggs[id as usize].decl {
                    AggDecl::Struct(d) => (
                        d.methods.iter().collect(),
                        d.constructors
                            .iter()
                            .map(|c| {
                                (c.params.iter().map(|p| (p.name.text.clone(), &p.ty)).collect(), MemberBody::StructCtor(&c.body))
                            })
                            .collect(),
                    ),
                    AggDecl::Record(d) => {
                        let mut ctors: Vec<CtorShape<'s>> = vec![(
                            d.components.iter().map(|c| (c.name.text.clone(), &c.ty)).collect(),
                            MemberBody::RecordCanonical(d.compact_ctor.as_ref().map(|c| &c.body)),
                        )];
                        for c in &d.constructors {
                            ctors.push((
                                c.params.iter().map(|p| (p.name.text.clone(), &p.ty)).collect(),
                                MemberBody::RecordExtra(&c.body),
                            ));
                        }
                        (d.methods.iter().collect(), ctors)
                    }
                };
            // Methods.
            let mut sigs: Vec<(&'s FnDecl, Sig)> = Vec::new();
            for f in methods {
                if let Ok(sig) = self.signature(f, &prefix, !is_static(f)) {
                    sigs.push((f, sig));
                }
            }
            let mut counts: HashMap<&str, usize> = HashMap::new();
            for (f, _) in &sigs {
                *counts.entry(f.name.text.as_str()).or_default() += 1;
            }
            for (f, mut sig) in sigs {
                if counts[f.name.text.as_str()] > 1 {
                    let codes: String = sig.params.iter().map(|p| p.code()).collect();
                    sig.symbol = format!("{}${codes}", sig.symbol);
                }
                let params = f.params.iter().map(|p| p.name.text.clone()).zip(sig.params.iter().copied()).collect();
                self.aggs[id as usize].methods.entry(f.name.text.clone()).or_default().push(sig.clone());
                items.push((sig, params, id, MemberBody::Method(f)));
            }
            // Constructors.
            let many = ctors.len() > 1;
            for (params, body) in ctors {
                let mut tys = Vec::new();
                let mut ok = true;
                for (_, t) in &params {
                    match self.ty(t) {
                        Ok(t) => tys.push(t),
                        Err(_) => ok = false,
                    }
                }
                if !ok {
                    continue;
                }
                let mut symbol = format!("{prefix}$new");
                if many {
                    let codes: String = tys.iter().map(|p| p.code()).collect();
                    symbol = format!("{symbol}${codes}");
                }
                let sig = Sig { symbol, params: tys.clone(), ret: None, this: true };
                let params = params.into_iter().map(|(n, _)| n).zip(tys).collect();
                self.aggs[id as usize].ctors.push(sig.clone());
                items.push((sig, params, id, body));
            }
        }
        Members { items }
    }

    pub(super) fn lower_members(&mut self, m: Members<'s>) {
        for (sig, params, id, body) in m.items {
            let body = match body {
                MemberBody::Method(f) => match &f.body {
                    Some(b) => Body::Plain(b),
                    None => continue,
                },
                MemberBody::StructCtor(b) => Body::StructCtor(b),
                MemberBody::RecordCanonical(b) => Body::RecordCanonical(b),
                MemberBody::RecordExtra(b) => Body::RecordExtra(b),
            };
            self.lower_body(&sig, &params, Owner::Agg(id), body);
        }
    }

    // ---- generated helpers ------------------------------------------------

    /// The function that writes a value of `id` as `Name(f: v, ...)`.
    pub(super) fn show_fn(&mut self, id: u16) -> String {
        if let Some(s) = &self.aggs[id as usize].show {
            return s.clone();
        }
        let a = &self.aggs[id as usize];
        let symbol = format!("jux$show${}", a.name);
        let fields: Vec<(String, JTy, u32)> = a.fields.iter().map(|f| (f.name.clone(), f.ty, f.offset)).collect();
        let name = a.name.clone();
        self.aggs[id as usize].show = Some(symbol.clone());
        let mut b = FunctionBuilder::new(&symbol, vec![Ty::Ptr], None);
        let v = b.param(0);
        // An anonymous struct prints its shape: `{ x: 1, y: 2 }`.
        let anon = juxc_ast::anon::is_anon(&name);
        let mut lit = if anon { "{ ".to_string() } else { format!("{name}(") };
        for (i, (fname, ty, off)) in fields.iter().enumerate() {
            if i > 0 {
                lit.push_str(", ");
            }
            lit.push_str(fname);
            lit.push_str(": ");
            let d = self.module.intern_str(&lit);
            let s = b.data_addr(d);
            b.call(Callee::Func(juxc_sys::WRITE_STR.into()), vec![s], None);
            lit.clear();
            let addr = field_addr(&mut b, v, *off);
            match ty {
                JTy::Agg(j) => {
                    let f = self.show_fn(*j);
                    b.call(Callee::Func(f), vec![addr], None);
                }
                JTy::Obj(_) | JTy::Iface(_) | JTy::Null => {
                    let x = b.load(Ty::Ptr, addr);
                    let f = self.show_obj_fn();
                    b.call(Callee::Func(f), vec![x], None);
                }
                t => {
                    let x = b.load(t.lir(), addr);
                    b.call(Callee::Func(writer(*t).into()), vec![x], None);
                }
            }
        }
        lit.push_str(if anon { " }" } else { ")" });
        let d = self.module.intern_str(&lit);
        let s = b.data_addr(d);
        b.call(Callee::Func(juxc_sys::WRITE_STR.into()), vec![s], None);
        b.terminate(Term::Ret(None));
        self.module.functions.push(b.finish());
        symbol
    }

    /// The function that compares two values of `id` field by field.
    pub(super) fn eq_fn(&mut self, id: u16) -> String {
        if let Some(s) = &self.aggs[id as usize].eq {
            return s.clone();
        }
        let a = &self.aggs[id as usize];
        let symbol = format!("jux$eq${}", a.name);
        let fields: Vec<(JTy, u32)> = a.fields.iter().map(|f| (f.ty, f.offset)).collect();
        self.aggs[id as usize].eq = Some(symbol.clone());
        let mut b = FunctionBuilder::new(&symbol, vec![Ty::Ptr, Ty::Ptr], Some(Ty::U8));
        let (l, r) = (b.param(0), b.param(1));
        let mut acc = b.konst(1);
        for (ty, off) in fields {
            let (la, ra) = (field_addr(&mut b, l, off), field_addr(&mut b, r, off));
            let same = match ty {
                JTy::Agg(j) => {
                    let f = self.eq_fn(j);
                    b.call(Callee::Func(f), vec![la, ra], Some(Ty::U8)).expect("returns")
                }
                JTy::Str => {
                    let (x, y) = (b.load(Ty::Ptr, la), b.load(Ty::Ptr, ra));
                    b.call(Callee::Func(juxc_sys::STR_EQ.into()), vec![x, y], Some(Ty::U8)).expect("returns")
                }
                t => {
                    let (x, y) = (b.load(t.lir(), la), b.load(t.lir(), ra));
                    b.cmp(CmpOp::Eq, x, y)
                }
            };
            acc = b.bin(BinOp::And, Ty::U8, acc, same, None);
        }
        b.terminate(Term::Ret(Some(acc)));
        self.module.functions.push(b.finish());
        symbol
    }
}

/// The writer shim for a scalar.
pub(super) fn writer(t: JTy) -> &'static str {
    match t {
        JTy::Str => juxc_sys::WRITE_STR,
        JTy::Bool => juxc_sys::WRITE_BOOL,
        JTy::Char => juxc_sys::WRITE_CHAR,
        t if t.is_signed() => juxc_sys::WRITE_I64,
        _ => juxc_sys::WRITE_U64,
    }
}

pub(super) fn field_addr(b: &mut FunctionBuilder, base: Reg, off: u32) -> Reg {
    if off == 0 {
        base
    } else {
        let k = b.konst(off as i64);
        b.bin(BinOp::Add, Ty::Ptr, base, k, None)
    }
}

/// A place a value can be read from and written to.
#[derive(Clone, Copy)]
pub(super) struct Place {
    pub addr: Reg,
    pub ty: JTy,
    /// The memory access a scalar uses: a whole 8-byte slot for a local, the
    /// field's own width for a field.
    pub mem: Ty,
}

impl FnCx<'_, '_> {
    /// Storage for one value of `id`.
    pub(super) fn agg_slot(&mut self, id: u16) -> Reg {
        let size = self.lw.aggs[id as usize].size.max(8);
        self.b.alloca(align_up(size, 8))
    }

    /// `*dst = *src` for a value of `id`, field by field.
    pub(super) fn copy_agg(&mut self, dst: Reg, src: Reg, id: u16) {
        let fields: Vec<(JTy, u32)> = self.lw.aggs[id as usize].fields.iter().map(|f| (f.ty, f.offset)).collect();
        for (ty, off) in fields {
            let (d, s) = (field_addr(&mut self.b, dst, off), field_addr(&mut self.b, src, off));
            match ty {
                JTy::Agg(j) => self.copy_agg(d, s, j),
                t => {
                    let v = self.b.load(t.lir(), s);
                    self.b.store(t.lir(), d, v);
                }
            }
        }
    }

    /// The zero value of `ty` at `dst` (an empty string for `String`).
    pub(super) fn zero(&mut self, dst: Reg, ty: JTy) {
        match ty {
            JTy::Agg(id) => {
                let fields: Vec<(JTy, u32)> = self.lw.aggs[id as usize].fields.iter().map(|f| (f.ty, f.offset)).collect();
                for (t, off) in fields {
                    let d = field_addr(&mut self.b, dst, off);
                    self.zero(d, t);
                }
            }
            JTy::Str => {
                let e = self.msg("");
                let v = self.b.data_addr(e);
                self.b.store(Ty::Ptr, dst, v);
            }
            t => {
                let z = self.b.konst(0);
                self.b.store(t.lir(), dst, z);
            }
        }
    }

    pub(super) fn read(&mut self, p: Place) -> Reg {
        match p.ty {
            JTy::Agg(_) => p.addr,
            _ => self.b.load(p.mem, p.addr),
        }
    }

    pub(super) fn write(&mut self, p: Place, v: Reg) {
        match p.ty {
            JTy::Agg(id) => self.copy_agg(p.addr, v, id),
            _ => self.b.store(p.mem, p.addr, v),
        }
    }

    pub(super) fn local_place(l: Local) -> Place {
        Place { addr: l.addr, ty: l.ty, mem: Ty::I64 }
    }

    /// Field `name` of the value of `id` at `base`.
    pub(super) fn field_place(&mut self, base: Reg, id: u16, name: &str, span: Span) -> R<Place> {
        let a = &self.lw.aggs[id as usize];
        let Some(f) = a.field(name) else {
            let what = format!("`{name}` on `{}`", a.name);
            return self.skip(span, &what);
        };
        let (ty, off) = (f.ty, f.offset);
        let addr = field_addr(&mut self.b, base, off);
        Ok(Place { addr, ty, mem: ty.lir() })
    }

    /// A field of the receiver named `name`, inside a method or constructor.
    pub(super) fn this_field(&mut self, name: &str) -> Option<Place> {
        if let Some(cls) = self.cls {
            let this = self.this?;
            let f = self.lw.classes[cls as usize].field(name)?;
            let (ty, off) = (f.ty, f.offset);
            let addr = field_addr(&mut self.b, this, off);
            return Some(Place { addr, ty, mem: ty.lir() });
        }
        let (this, id) = (self.this?, self.agg?);
        let a = &self.lw.aggs[id as usize];
        let f = a.field(name)?;
        let (ty, off) = (f.ty, f.offset);
        let addr = field_addr(&mut self.b, this, off);
        Some(Place { addr, ty, mem: ty.lir() })
    }

    /// The static type of field `name` of the receiver, without code.
    pub(super) fn this_field_ty(&self, name: &str) -> Option<JTy> {
        self.this?;
        if let Some(cls) = self.cls {
            return self.lw.classes[cls as usize].field(name).map(|f| f.ty);
        }
        let id = self.agg?;
        self.lw.aggs[id as usize].field(name).map(|f| f.ty)
    }

    /// Initial field values at the start of a struct constructor: the
    /// field's initializer, or zero.
    pub(super) fn init_fields(&mut self) -> R<()> {
        let (this, id) = (self.this.expect("a constructor has a receiver"), self.agg.expect("in a struct"));
        let fields: Vec<(String, JTy, Option<&Expr>)> =
            self.lw.aggs[id as usize].fields.iter().map(|f| (f.name.clone(), f.ty, f.init)).collect();
        for (name, ty, init) in fields {
            let p = self.field_place(this, id, &name, Span::DUMMY)?;
            match init {
                Some(e) => {
                    let (v, _) = self.expr(e, Some(ty))?;
                    self.write(p, v);
                }
                None => self.zero(p.addr, ty),
            }
        }
        Ok(())
    }

    /// The end of a record's canonical constructor: each parameter, as the
    /// compact body left it, becomes its field.
    pub(super) fn store_params_into_fields(&mut self, params: &[(String, JTy)]) -> R<()> {
        let (this, id) = (self.this.expect("a constructor has a receiver"), self.agg.expect("in a record"));
        for (name, _) in params {
            let l = self.lookup(name).expect("parameter in scope");
            let v = self.read(Self::local_place(l));
            let p = self.field_place(this, id, name, Span::DUMMY)?;
            self.write(p, v);
        }
        Ok(())
    }

    /// `new T(args)`: storage for the value, then its constructor, or for a
    /// struct without one, every field from its argument in order.
    pub(super) fn construct(&mut self, id: u16, args: &[Expr], span: Span) -> R<Reg> {
        let slot = self.agg_slot(id);
        let ctors = self.lw.aggs[id as usize].ctors.clone();
        if ctors.is_empty() {
            let fields: Vec<(String, JTy)> = self.lw.aggs[id as usize].fields.iter().map(|f| (f.name.clone(), f.ty)).collect();
            if fields.len() != args.len() {
                let name = self.lw.aggs[id as usize].name.clone();
                return self.skip(span, &format!("building `{name}` from {} values", args.len()));
            }
            for ((name, ty), a) in fields.iter().zip(args) {
                let (v, _) = self.expr(a, Some(*ty))?;
                let p = self.field_place(slot, id, name, span)?;
                self.write(p, v);
            }
        } else {
            let sig = self.pick(ctors, args, span, "this constructor")?;
            self.emit_call(&sig, Some(slot), args)?;
        }
        Ok(slot)
    }

    /// A call of `sig`: the result's storage (for a struct or record
    /// result), the receiver, then each argument (a struct or record as the
    /// address of a fresh copy, so the callee owns what it changes).
    pub(super) fn emit_call(&mut self, sig: &Sig, this: Option<Reg>, args: &[Expr]) -> R<Option<(Reg, JTy)>> {
        let mut regs = Vec::new();
        let sret = match sig.ret.and_then(JTy::agg) {
            Some(id) => {
                let s = self.agg_slot(id);
                regs.push(s);
                Some(s)
            }
            None => None,
        };
        if sig.this {
            regs.push(this.expect("a method call has a receiver"));
        }
        for (a, p) in args.iter().zip(&sig.params) {
            let (v, _) = self.expr(a, Some(*p))?;
            let v = match p.agg() {
                Some(id) => {
                    let copy = self.agg_slot(id);
                    self.copy_agg(copy, v, id);
                    copy
                }
                None => v,
            };
            regs.push(v);
        }
        let r = self.b.call(Callee::Func(sig.symbol.clone()), regs, sig.lir_ret());
        Ok(match (sret, sig.ret) {
            (Some(s), Some(t)) => Some((s, t)),
            (_, ret) => r.zip(ret),
        })
    }

    /// One of several overloads: by argument count, then exact types.
    pub(super) fn pick(&mut self, cands: Vec<Sig>, args: &[Expr], span: Span, what: &str) -> R<Sig> {
        let cands: Vec<Sig> = cands.into_iter().filter(|s| s.params.len() == args.len()).collect();
        match cands.len() {
            0 => self.skip(span, what),
            1 => Ok(cands.into_iter().next().unwrap()),
            _ => {
                let mut types = Vec::new();
                for a in args {
                    types.push(self.type_of(a)?);
                }
                let exact = cands.iter().find(|s| {
                    s.params.iter().zip(&types).all(|(p, t)| match t {
                        Some(t) => t == p,
                        None => p.is_int(),
                    })
                });
                Ok(exact.unwrap_or(&cands[0]).clone())
            }
        }
    }
}
