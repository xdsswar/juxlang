//! Static fields of classes and `static { }` blocks.
//!
//! **Semantics** (JUX-SEMANTICS-ADDENDUM §S.4.1, checked by parity tests):
//! a class's static field initializers and `static { }` blocks run once, in
//! textual order, on the first observable use of the class: reading or
//! writing a static field, calling a static method, constructing an
//! instance, or a type test. A class's parent is initialized first (Java's
//! order). A use that re-enters a class being initialized sees the state so
//! far, as in the default build.
//!
//! **Representation.** Each static field is one writable global (`.data`).
//! An initializer that folds to an integer, `bool` or `char` constant is the
//! global's initial bytes, so it costs no code and no time. A class whose
//! statics need code at run time (a `static { }` block, or an initializer
//! that does not fold) gets an initializer function and a guard byte:
//!
//! ```text
//! jux$Config$clinit():
//!     if guard != 0: return
//!     guard = 1                       (set first: re-entry returns at once)
//!     jux$Base$clinit()               (the nearest ancestor with one)
//!     field initializers and static blocks, in textual order
//! ```
//!
//! A use calls it unless the code is inside the class or a subclass, where
//! the class is already initialized: reaching that code went through a use.

use juxc_ast::{Block, Expr};
use juxc_lir::{Callee, CmpOp, GlobalId, Term, Ty};
use juxc_source::Span;

use super::aggs::Place;
use super::consts::CVal;
use super::{Body, FnCx, JTy, Lowerer, Owner, Sig, R};

/// A static field of a class.
pub(super) struct Static<'s> {
    pub name: String,
    pub ty: JTy,
    pub global: GlobalId,
    pub init: Option<&'s Expr>,
    /// The initializer folded into the global's initial bytes.
    pub folded: bool,
    /// Where the declaration starts, for textual order with `static` blocks.
    pub at: u32,
    /// A non-nullable class or interface reference with no initializer: it
    /// is null until the program assigns it, and reading it before then
    /// throws `NullPointerException` (SEMANTICS §S.4.4), as in the default
    /// build.
    pub late: bool,
}

/// The initializer function of a class, and its guard byte.
#[derive(Clone)]
pub(super) struct Clinit {
    pub symbol: String,
    pub guard: GlobalId,
}

impl<'s> Lowerer<'s> {
    /// A global for every static field, once classes are laid out.
    pub(super) fn declare_statics(&mut self) {
        for id in 0..self.classes.len() as u16 {
            if !self.classes[id as usize].ok() {
                continue;
            }
            let d = self.classes[id as usize].decl;
            for f in d.fields.iter().filter(|f| f.is_static) {
                let Some(t) = &f.ty else {
                    self.unsupported(f.span, "a field without a declared type");
                    continue;
                };
                let Ok(ty) = self.ty(t) else { continue };
                let size = match ty {
                    JTy::Agg(j) => match self.layout(j) {
                        Ok((sz, _)) => sz,
                        Err(_) => continue,
                    },
                    t => t.lir().size(),
                };
                let global = self.module.add_global(vec![0; size.div_ceil(8).max(1) as usize * 8]);
                let late = f.default.is_none() && !t.nullable && matches!(ty, JTy::Obj(_) | JTy::Iface(_));
                let s = Static { name: f.name.text.clone(), ty, global, init: f.default.as_ref(), folded: false, at: f.span.start, late };
                self.classes[id as usize].statics.push(s);
            }
        }
    }

    /// Fold the initializers that are constants into their globals, and give
    /// an initializer function to each class that still needs code. Runs
    /// after the program's constants are folded, so a failed attempt here
    /// hides no report of theirs.
    pub(super) fn fold_statics(&mut self) {
        for id in 0..self.classes.len() as u16 {
            if !self.classes[id as usize].ok() {
                continue;
            }
            for i in 0..self.classes[id as usize].statics.len() {
                let s = &self.classes[id as usize].statics[i];
                let (Some(e), ty, global) = (s.init, s.ty, s.global) else { continue };
                if !(ty.is_int() || matches!(ty, JTy::Bool | JTy::Char)) {
                    continue;
                }
                let before = self.diags.len();
                let folded = match self.fold(e, Some(ty)) {
                    Ok((v, t)) if t == ty => Some(v),
                    Ok((CVal::Int(v), t)) if t.is_int() && ty.is_int() && super::consts::fits(v, ty) => Some(CVal::Int(v)),
                    _ => None,
                };
                self.diags.truncate(before);
                if let Some(v) = folded {
                    let size = ty.lir().size() as usize;
                    self.module.globals[global.0 as usize][..size].copy_from_slice(&v.bits().to_le_bytes()[..size]);
                    self.classes[id as usize].statics[i].folded = true;
                }
            }
            let c = &self.classes[id as usize];
            let needs = !c.decl.static_init_blocks.is_empty() || c.statics.iter().any(|s| s.init.is_some() && !s.folded);
            if needs {
                let symbol = format!("jux${}$clinit", c.name);
                let guard = self.module.add_global(vec![0; 8]);
                self.classes[id as usize].clinit = Some(Clinit { symbol, guard });
            }
        }
    }

    pub(super) fn lower_clinits(&mut self) {
        for id in 0..self.classes.len() as u16 {
            let Some(ci) = self.classes[id as usize].clinit.clone() else { continue };
            let sig = Sig { symbol: ci.symbol, params: Vec::new(), ret: None, this: false };
            self.lower_body(&sig, &[], Owner::Class(id), Body::ClassInit);
        }
    }

    /// The initializer a use of class `id` calls: its own, or its nearest
    /// ancestor's.
    pub(super) fn init_symbol(&self, id: u16) -> Option<String> {
        let mut at = Some(id);
        while let Some(c) = at {
            if let Some(ci) = &self.classes[c as usize].clinit {
                return Some(ci.symbol.clone());
            }
            at = self.classes[c as usize].parent;
        }
        None
    }

    /// The static field `name` visible on class `id`: its own or an
    /// ancestor's, as (declaring class, index).
    pub(super) fn find_static(&self, id: u16, name: &str) -> Option<(u16, usize)> {
        let mut at = Some(id);
        while let Some(c) = at {
            if let Some(i) = self.classes[c as usize].statics.iter().position(|s| s.name == name) {
                return Some((c, i));
            }
            at = self.classes[c as usize].parent;
        }
        None
    }
}

impl FnCx<'_, '_> {
    /// Initialize class `id` here unless the code being lowered is inside
    /// it or a subclass, where it already is.
    pub(super) fn ensure_init(&mut self, id: u16) {
        let mut at = self.cls;
        while let Some(c) = at {
            if c == id {
                return;
            }
            at = self.lw.classes[c as usize].parent;
        }
        if let Some(sym) = self.lw.init_symbol(id) {
            self.b.call(Callee::Func(sym), Vec::new(), None);
        }
    }

    /// A static field named by itself, inside a class that sees it.
    pub(super) fn static_by_name(&self, name: &str) -> Option<(u16, usize)> {
        if self.lookup(name).is_some() || self.this_field_ty(name).is_some() {
            return None;
        }
        self.lw.find_static(self.cls?, name)
    }

    /// `Class.field`, when it names a static field.
    pub(super) fn static_of(&self, object: &Expr, field: &str) -> Option<(u16, usize)> {
        let Expr::Path(p) = object else { return None };
        let [seg] = &p.segments[..] else { return None };
        if self.lookup(&seg.text).is_some() || self.this_field_ty(&seg.text).is_some() {
            return None;
        }
        let &id = self.lw.class_ids.get(seg.text.as_str())?;
        self.lw.find_static(id, field)
    }

    /// The static a read of `e` reads, when `e` names one that may still be
    /// unassigned ([`Static::late`]).
    pub(super) fn late_static_read(&self, e: &Expr) -> Option<(u16, usize)> {
        let s = match e {
            Expr::Path(p) if p.segments.len() == 1 => self.static_by_name(&p.segments[0].text)?,
            Expr::Field(f) => self.static_of(&f.object, &f.field.text)?,
            _ => return None,
        };
        self.lw.classes[s.0 as usize].statics[s.1].late.then_some(s)
    }

    /// Stop with the default build's report when the value `v` read from
    /// the static `s` is still null.
    pub(super) fn check_late_static(&mut self, (c, i): (u16, usize), v: juxc_lir::Reg) {
        let class = self.lw.classes[c as usize].name.clone();
        let field = self.lw.classes[c as usize].statics[i].name.clone();
        let zero = self.b.konst(0);
        let null = self.b.cmp(CmpOp::Eq, v, zero);
        let (fail, ok) = (self.b.new_block(), self.b.new_block());
        self.b.terminate(Term::Branch { cond: null, then: fail, other: ok });
        self.b.switch_to(fail);
        let what = format!(
            "Exception in thread \"main\" jux.std.exceptions.NullPointerException: static field {class}.{field} read before it was assigned"
        );
        let m = self.panic_msg(&what);
        let s = self.b.data_addr(m);
        self.b.call(Callee::Func(juxc_sys::DIE.into()), vec![s], None);
        self.b.terminate(Term::Unreachable);
        self.b.switch_to(ok);
    }

    pub(super) fn static_ty(&self, (c, i): (u16, usize)) -> JTy {
        self.lw.classes[c as usize].statics[i].ty
    }

    /// The storage of a static field, its class initialized first.
    pub(super) fn static_place(&mut self, (c, i): (u16, usize)) -> Place {
        self.ensure_init(c);
        let s = &self.lw.classes[c as usize].statics[i];
        let (ty, global) = (s.ty, s.global);
        let addr = self.b.global_addr(global);
        Place { addr, ty, mem: ty.lir() }
    }

    /// The body of a class's initializer function.
    pub(super) fn class_init(&mut self) -> R<()> {
        let id = self.cls.expect("in a class");
        let c = &self.lw.classes[id as usize];
        let guard = c.clinit.as_ref().expect("has an initializer").guard;
        let parent = c.parent.and_then(|p| self.lw.init_symbol(p));
        // Field initializers and blocks, in textual order.
        enum Step<'a> {
            Field(usize, &'a Expr),
            Block(&'a Block),
        }
        let mut steps: Vec<(u32, Step)> = c
            .statics
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.folded)
            .filter_map(|(i, s)| s.init.map(|e| (s.at, Step::Field(i, e))))
            .collect();
        steps.extend(c.decl.static_init_blocks.iter().map(|b| (b.span.start, Step::Block(b))));
        steps.sort_by_key(|(at, _)| *at);

        let g = self.b.global_addr(guard);
        let v = self.b.load(Ty::U8, g);
        let zero = self.b.konst(0);
        let done = self.b.cmp(CmpOp::Ne, v, zero);
        let (ret, run) = (self.b.new_block(), self.b.new_block());
        self.b.terminate(Term::Branch { cond: done, then: ret, other: run });
        self.b.switch_to(ret);
        self.b.terminate(Term::Ret(None));
        self.b.switch_to(run);
        let one = self.b.konst(1);
        self.b.store(Ty::U8, g, one);
        if let Some(sym) = parent {
            self.b.call(Callee::Func(sym), Vec::new(), None);
        }
        for (_, step) in steps {
            match step {
                Step::Field(i, e) => {
                    self.hint = e.span();
                    let p = self.static_place((id, i));
                    let (v, _) = self.expr(e, Some(p.ty))?;
                    self.write(p, v);
                }
                Step::Block(b) => {
                    self.hint = Span::DUMMY;
                    self.block(b)?;
                    if !self.b.is_open() {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }
}
