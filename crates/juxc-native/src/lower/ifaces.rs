//! Interfaces, and the dispatch of every replaceable method.
//!
//! **Semantics** (the default build's, checked by parity tests): a class
//! implements interfaces (`implements A, B`), and an interface may extend
//! others. An interface declares abstract methods, which implementers
//! provide; `default` methods, which they inherit and may replace; and
//! `static` methods. A value of an interface type refers to an object of a
//! class implementing it. A call through it reaches the object's own method,
//! and `x => I` tests whether the object's class implements `I`.
//!
//! **Representation.** An interface value is the object's address, the
//! same as a class reference: converting a class reference to an interface
//! costs nothing, and `==` is identity. A `default` method is compiled once,
//! taking the object as `this`.
//!
//! **Dispatch without tables.** The program's classes are all known, so
//! for a call of method `m` through a static type (a class or an interface),
//! [`Lowerer::dispatch`] works out, for each class an object of that type
//! can have, which method `m` reaches there: the class's own, an
//! inherited one, or an interface's `default`. One target is a direct call.
//! Otherwise a dispatcher reads the class id and tests ranges of ids that
//! share a target. Class ids are numbered depth-first, and classes that are
//! not of the type never occur, so the ranges are few.

use std::collections::{HashMap, HashSet};

use juxc_ast::{FnDecl, FnModifier, InterfaceDecl, Visibility};
use juxc_lir::{Callee, CmpOp, FunctionBuilder, Reg, Term, Ty};

use super::classes::{Meth, CID_OFFSET};
use super::{Body, JTy, Lowerer, Owner, Sig};

pub(super) struct Iface<'s> {
    pub name: String,
    pub decl: &'s InterfaceDecl,
    pub parents: Vec<u16>,
    pub methods: HashMap<String, Vec<Meth>>,
    pub ok: bool,
}

/// The static type a method is called through.
#[derive(Clone, Copy)]
pub(super) enum Recv {
    Class(u16),
    Iface(u16),
}

/// An interface method still to lower: a `default` or `static` body.
pub(super) type IfaceMember<'s> = (Sig, Vec<(String, JTy)>, u16, &'s FnDecl);

impl<'s> Lowerer<'s> {
    pub(super) fn declare_iface(&mut self, d: &'s InterfaceDecl) {
        let unsupported = [
            (!d.generic_params.is_empty(), "generic interfaces"),
            (!d.fields.is_empty(), "interface constants"),
            (!d.properties.is_empty(), "interface properties"),
            (!d.operators.is_empty(), "interface operators"),
        ];
        if let Some((_, what)) = unsupported.iter().find(|(bad, _)| *bad) {
            self.unsupported(d.span, what);
            return;
        }
        let name = d.name.text.clone();
        if self.class_ids.contains_key(&name) || self.agg_ids.contains_key(&name) || self.iface_ids.contains_key(&name) {
            self.unsupported(d.name.span, "two types with the same name");
            return;
        }
        self.iface_ids.insert(name.clone(), self.ifaces.len() as u16);
        self.ifaces.push(Iface { name, decl: d, parents: Vec::new(), methods: HashMap::new(), ok: true });
    }

    /// Parent interfaces, once every type is declared.
    pub(super) fn link_ifaces(&mut self) {
        for id in 0..self.ifaces.len() {
            let d = self.ifaces[id].decl;
            for ext in &d.extends {
                let pname = ext.name.segments.last().map(|s| s.text.as_str()).unwrap_or("");
                match self.iface_ids.get(pname) {
                    Some(&p) if ext.generic_args.is_empty() => self.ifaces[id].parents.push(p),
                    _ => {
                        let what = format!("interfaces extending `{}`", super::type_text(ext));
                        self.unsupported(ext.span, &what);
                        self.ifaces[id].ok = false;
                    }
                }
            }
        }
    }

    /// The interfaces `id` is, itself included, each once.
    pub(super) fn iface_closure(&self, id: u16, out: &mut Vec<u16>) {
        if out.contains(&id) {
            return;
        }
        out.push(id);
        for &p in &self.ifaces[id as usize].parents {
            self.iface_closure(p, out);
        }
    }

    /// Every interface class `id` implements, through its ancestors and
    /// parent interfaces too.
    pub(super) fn class_ifaces(&self, id: u16) -> Vec<u16> {
        let mut out = Vec::new();
        let mut at = Some(id);
        while let Some(c) = at {
            for &i in &self.classes[c as usize].implements {
                self.iface_closure(i, &mut out);
            }
            at = self.classes[c as usize].parent;
        }
        out
    }

    pub(super) fn implements(&self, class: u16, iface: u16) -> bool {
        self.class_ifaces(class).contains(&iface)
    }

    /// Signatures of interface methods; the `default` and `static` bodies.
    pub(super) fn iface_signatures(&mut self) -> Vec<IfaceMember<'s>> {
        let mut items = Vec::new();
        for id in 0..self.ifaces.len() as u16 {
            if !self.ifaces[id as usize].ok {
                continue;
            }
            let d = self.ifaces[id as usize].decl;
            let prefix = format!("jux${}", d.name.text);
            for f in &d.methods {
                let is_static = f.modifiers.iter().any(|m| matches!(m, FnModifier::Static));
                // A method without a body is abstract here, whether or not
                // `abstract` is written.
                let mut decl = f.clone();
                if decl.body.is_none() && !decl.modifiers.contains(&FnModifier::Abstract) {
                    decl.modifiers.push(FnModifier::Abstract);
                }
                let Ok(mut sig) = self.signature(&decl, &prefix, !is_static) else { continue };
                let codes: String = sig.params.iter().map(|p| p.code()).collect();
                sig.symbol = format!("{}${codes}", sig.symbol);
                let meth = Meth {
                    sig: sig.clone(),
                    key: format!("{}${codes}", f.name.text),
                    virt: !is_static && f.visibility != Visibility::Private,
                    is_abstract: f.body.is_none(),
                };
                self.ifaces[id as usize].methods.entry(f.name.text.clone()).or_default().push(meth);
                if f.body.is_some() {
                    let params = f.params.iter().map(|p| p.name.text.clone()).zip(sig.params.iter().copied()).collect();
                    items.push((sig, params, id, f));
                }
            }
        }
        items
    }

    pub(super) fn lower_iface_members(&mut self, items: Vec<IfaceMember<'s>>) {
        for (sig, params, id, f) in items {
            let body = f.body.as_ref().expect("has a body");
            self.lower_body(&sig, &params, Owner::Iface(id), Body::Plain(body));
        }
    }

    /// Methods named `name` visible on interface `id`: its own and its
    /// parents', the nearest declaration of each signature.
    pub(super) fn iface_methods(&self, id: u16, name: &str) -> Vec<Meth> {
        let mut all = Vec::new();
        self.iface_closure(id, &mut all);
        let mut out: Vec<Meth> = Vec::new();
        for i in all {
            for m in self.ifaces[i as usize].methods.get(name).into_iter().flatten() {
                if !out.iter().any(|o| o.key == m.key) {
                    out.push(m.clone());
                }
            }
        }
        out
    }

    /// The method a call of `key` reaches on an object of class `id`: the
    /// nearest class declaring it, else a `default` of an interface the
    /// class implements. `None` when it is abstract there.
    pub(super) fn resolve(&self, id: u16, key: &str) -> Option<String> {
        let mut at = Some(id);
        while let Some(c) = at {
            let found = self.classes[c as usize].methods.values().flatten().find(|m| m.key == key && m.sig.this);
            if let Some(m) = found {
                return (!m.is_abstract).then(|| m.sig.symbol.clone());
            }
            at = self.classes[c as usize].parent;
        }
        self.class_ifaces(id).into_iter().find_map(|i| {
            let m = self.ifaces[i as usize].methods.values().flatten().find(|m| m.key == key && m.sig.this)?;
            (!m.is_abstract).then(|| m.sig.symbol.clone())
        })
    }

    /// The symbol a call of `meth` through `recv` reaches: a method itself
    /// when every possible object reaches the same one, else a dispatcher.
    pub(super) fn dispatch(&mut self, recv: Recv, meth: &Meth) -> String {
        if !meth.virt {
            return meth.sig.symbol.clone();
        }
        // Each class in id order, with what the call reaches there. `None`
        // for a class whose objects cannot be of the static type (or
        // cannot exist, being abstract): any target serves it.
        let mut order: Vec<(u32, u16)> = self.classes.iter().enumerate().filter(|(_, c)| c.ok()).map(|(i, c)| (c.cid, i as u16)).collect();
        order.sort();
        let mut slots: Vec<(u32, Option<String>)> = Vec::new();
        for (cid, c) in order {
            let fits = match recv {
                Recv::Class(s) => cid >= self.classes[s as usize].cid && cid <= self.classes[s as usize].last,
                Recv::Iface(i) => self.implements(c, i),
            };
            let target = if fits && !self.classes[c as usize].decl.is_abstract { self.resolve(c, &meth.key) } else { None };
            slots.push((cid, target));
        }
        let distinct: HashSet<&String> = slots.iter().filter_map(|(_, t)| t.as_ref()).collect();
        if distinct.len() == 1 {
            return (*distinct.iter().next().expect("one")).clone();
        }
        if distinct.is_empty() && !meth.is_abstract {
            return meth.sig.symbol.clone();
        }
        // Runs of consecutive ids sharing a target; a `None` joins any run.
        let mut runs: Vec<(u32, u32, String)> = Vec::new();
        let mut pending_lo: Option<u32> = None;
        for (cid, t) in &slots {
            match (t, runs.last_mut()) {
                (Some(t), Some(run)) if run.2 == *t => run.1 = *cid,
                (Some(t), _) => runs.push((pending_lo.take().unwrap_or(*cid), *cid, t.clone())),
                (None, Some(run)) => run.1 = *cid,
                (None, None) => {
                    pending_lo.get_or_insert(*cid);
                }
            }
        }
        let owner = match recv {
            Recv::Class(s) => self.classes[s as usize].name.clone(),
            Recv::Iface(i) => self.ifaces[i as usize].name.clone(),
        };
        let symbol = format!("jux$virt${owner}${}", meth.key);
        if !self.generated.insert(symbol.clone()) {
            return symbol;
        }
        let sig = &meth.sig;
        let mut b = FunctionBuilder::new(&symbol, sig.lir_params(), sig.lir_ret());
        let args: Vec<Reg> = (0..sig.lir_params().len()).map(|i| b.param(i)).collect();
        let this = args[usize::from(sig.ret.and_then(JTy::agg).is_some())];
        let ret = sig.lir_ret();
        let call = |b: &mut FunctionBuilder, target: &str| {
            let r = b.call(Callee::Func(target.to_string()), args.clone(), ret);
            b.terminate(Term::Ret(r));
        };
        if runs.is_empty() {
            b.terminate(Term::Unreachable);
        } else {
            let at = b.konst(CID_OFFSET);
            let addr = b.bin(juxc_lir::BinOp::Add, Ty::Ptr, this, at, None);
            let cid = b.load(Ty::U64, addr);
            let last = runs.len() - 1;
            for (k, (first, end, target)) in runs.iter().enumerate() {
                if k == last {
                    // Every object reaching here is of the last run.
                    call(&mut b, target);
                    break;
                }
                let (hit, miss) = (b.new_block(), b.new_block());
                let cond = range_test(&mut b, cid, *first, *end);
                b.terminate(Term::Branch { cond, then: hit, other: miss });
                b.switch_to(hit);
                call(&mut b, target);
                b.switch_to(miss);
            }
        }
        self.module.functions.push(b.finish());
        symbol
    }

    /// The class id ranges whose objects are of interface `id`.
    pub(super) fn iface_ranges(&self, id: u16) -> Vec<(u32, u32)> {
        let mut order: Vec<(u32, u16)> = self.classes.iter().enumerate().filter(|(_, c)| c.ok()).map(|(i, c)| (c.cid, i as u16)).collect();
        order.sort();
        let mut out: Vec<(u32, u32)> = Vec::new();
        let mut open = false;
        for (cid, c) in order {
            if self.implements(c, id) {
                match out.last_mut() {
                    Some(r) if open => r.1 = cid,
                    _ => out.push((cid, cid)),
                }
                open = true;
            } else {
                open = false;
            }
        }
        out
    }
}

/// `lo <= cid <= hi`, unsigned; one comparison when the range is one id.
pub(super) fn range_test(b: &mut FunctionBuilder, cid: Reg, lo: u32, hi: u32) -> Reg {
    if lo == hi {
        let k = b.konst(lo as i64);
        return b.cmp(CmpOp::Eq, cid, k);
    }
    let (k1, k2) = (b.konst(lo as i64), b.konst(hi as i64));
    let ge = b.cmp(CmpOp::UGe, cid, k1);
    let le = b.cmp(CmpOp::ULe, cid, k2);
    b.bin(juxc_lir::BinOp::And, Ty::U8, ge, le, None)
}
