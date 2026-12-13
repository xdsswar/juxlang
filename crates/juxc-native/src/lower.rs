//! Lowering of checked Jux (the AST after `juxc-tycheck` accepted it) to LIR.
//!
//! Phase 1 compiles the subset in `JUX-NATIVE-PHASE1.md` §2: top-level
//! functions over `byte`, `short`, `int`, `long`, `bool` and `String`
//! literals; locals, assignment, arithmetic, comparisons, control flow, calls,
//! and `print`. Anything else is reported as `E0909` at the construct, and the
//! function is skipped, so one run lists every unsupported spot.
//!
//! Integer semantics follow Jux (and the Rust it used to lower to): `+ - *`
//! and unary `-` stop the program on overflow, `/` and `%` on a zero divisor
//! or `MIN / -1`, shifts on an amount outside the type's width; the `+% -% *%
//! <<% >>%` family wraps. A narrower operand is widened to the wider type of
//! the two, which is free because every register holds a sign-extended value.

mod aggs;
mod classes;
mod consts;
mod ifaces;
mod statics;

use std::collections::{HashMap, HashSet};

use consts::ConstState;

use juxc_ast::{
    BinaryOp, Block, CompilationUnit, ElseBranch, Expr, FnDecl, FnModifier, Ident, IfStmt, InterpSegment,
    IntKind, Literal, QualifiedName, ReturnType, Stmt, TopLevelDecl, TypeRef, UnaryOp,
};
use juxc_diagnostics::{code::Code, Diagnostic};
use juxc_lir::{BinOp, BlockId, Callee, CmpOp, DataId, FunctionBuilder, Module, Reg, Term, Ty, UnOp};
use juxc_source::{SourceFile, Span};

/// A Jux type the native backend knows so far.
///
/// `int` and `uint` are pointer-sized, as Jux defines them (Rust's `isize` /
/// `usize`): 64 bits on the x86-64 target, 32 on a 32-bit chip. They stay
/// distinct from `long`/`i64` for overloading even where the width matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JTy {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    I64,
    U64,
    Int,
    UInt,
    Bool,
    Char,
    Str,
    /// A struct or record value, by index into the program's aggregate
    /// table. Held in memory; a register carries its address.
    Agg(u16),
    /// A reference to an object of a class (or a subclass), by index into
    /// the program's class table; `null` is address 0.
    Obj(u16),
    /// A reference to an object of a class implementing an interface, by
    /// index into the program's interface table; `null` is address 0.
    Iface(u16),
    /// The type of the `null` literal, before its place gives it a class.
    Null,
}

impl JTy {
    fn lir(self) -> Ty {
        match self {
            JTy::I8 => Ty::I8,
            JTy::U8 | JTy::Bool => Ty::U8,
            JTy::I16 => Ty::I16,
            JTy::U16 => Ty::U16,
            JTy::I32 => Ty::I32,
            JTy::U32 | JTy::Char => Ty::U32,
            // Pointer width of the target (x86-64).
            JTy::I64 | JTy::Int => Ty::I64,
            JTy::U64 | JTy::UInt => Ty::U64,
            JTy::Str | JTy::Agg(_) | JTy::Obj(_) | JTy::Iface(_) | JTy::Null => Ty::Ptr,
        }
    }

    fn is_int(self) -> bool {
        !matches!(self, JTy::Bool | JTy::Char | JTy::Str | JTy::Agg(_) | JTy::Obj(_) | JTy::Iface(_) | JTy::Null)
    }

    fn agg(self) -> Option<u16> {
        match self {
            JTy::Agg(id) => Some(id),
            _ => None,
        }
    }

    fn is_signed(self) -> bool {
        self.lir().is_signed()
    }

    fn bits(self) -> i64 {
        8 * self.lir().size() as i64
    }

    fn min(self) -> i64 {
        match self.bits() {
            8 => i8::MIN as i64,
            16 => i16::MIN as i64,
            32 => i32::MIN as i64,
            _ => i64::MIN,
        }
    }

    /// Symbol code for overloads; unique per type.
    fn code(self) -> String {
        match self {
            JTy::Agg(id) => return format!("A{id}_"),
            JTy::Obj(id) => return format!("O{id}_"),
            JTy::Iface(id) => return format!("Q{id}_"),
            _ => {}
        }
        match self {
            JTy::I8 => "b",
            JTy::U8 => "B",
            JTy::I16 => "s",
            JTy::U16 => "S",
            JTy::I32 => "w",
            JTy::U32 => "W",
            JTy::I64 => "l",
            JTy::U64 => "L",
            JTy::Int => "i",
            JTy::UInt => "I",
            JTy::Bool => "z",
            JTy::Char => "c",
            JTy::Str => "T",
            JTy::Null => "N",
            JTy::Agg(_) | JTy::Obj(_) | JTy::Iface(_) => unreachable!(),
        }
        .to_string()
    }

    fn name(self) -> &'static str {
        match self {
            JTy::I8 => "byte",
            JTy::U8 => "ubyte",
            JTy::I16 => "short",
            JTy::U16 => "ushort",
            JTy::I32 => "i32",
            JTy::U32 => "u32",
            JTy::I64 => "long",
            JTy::U64 => "ulong",
            JTy::Int => "int",
            JTy::UInt => "uint",
            JTy::Bool => "bool",
            JTy::Char => "char",
            JTy::Str => "String",
            JTy::Agg(_) => "struct",
            JTy::Obj(_) => "class",
            JTy::Iface(_) => "interface",
            JTy::Null => "null",
        }
    }

    fn from_name(name: &str) -> Option<JTy> {
        Some(match name {
            "byte" | "i8" => JTy::I8,
            "ubyte" | "u8" => JTy::U8,
            "short" | "i16" => JTy::I16,
            "ushort" | "u16" => JTy::U16,
            "i32" => JTy::I32,
            "u32" => JTy::U32,
            "long" | "i64" => JTy::I64,
            "ulong" | "u64" => JTy::U64,
            "int" => JTy::Int,
            "uint" => JTy::UInt,
            "bool" | "boolean" => JTy::Bool,
            "char" => JTy::Char,
            "String" => JTy::Str,
            _ => return None,
        })
    }
}

/// The wider of two integer types (the first on a tie).
fn wider(a: JTy, b: JTy) -> JTy {
    if a.bits() >= b.bits() {
        a
    } else {
        b
    }
}

#[derive(Debug, Clone)]
struct Sig {
    symbol: String,
    params: Vec<JTy>,
    ret: Option<JTy>,
    /// A method or constructor: takes the receiver's address first.
    this: bool,
}

impl Sig {
    /// Machine parameters: the result's address when it returns a struct or
    /// record (the caller provides the storage), the receiver, then the
    /// declared parameters (a struct or record by the address of a copy).
    fn lir_params(&self) -> Vec<Ty> {
        let mut v = Vec::new();
        if self.ret.and_then(JTy::agg).is_some() {
            v.push(Ty::Ptr);
        }
        if self.this {
            v.push(Ty::Ptr);
        }
        v.extend(self.params.iter().map(|p| p.lir()));
        v
    }

    fn lir_ret(&self) -> Option<Ty> {
        self.ret.filter(|r| r.agg().is_none()).map(JTy::lir)
    }
}

/// Unsupported construct: already reported, unwind to the function.
struct Skip;
type R<T> = Result<T, Skip>;

pub struct Lowered {
    pub module: Module,
    pub diagnostics: Vec<Diagnostic>,
}

/// Lower every user unit (`units[user_start..]`) into one module with the
/// `juxc-sys` shims. `sources` (same order as `units`) name the place a
/// panic reports. Diagnostics, if any, are `E0909` errors.
pub fn lower_program<'s>(units: &'s [CompilationUnit], user_start: usize, sources: &'s [SourceFile]) -> Lowered {
    let mut lw = Lowerer {
        module: juxc_sys::new_module(),
        fns: HashMap::new(),
        consts: HashMap::new(),
        aggs: Vec::new(),
        agg_ids: HashMap::new(),
        classes: Vec::new(),
        class_ids: HashMap::new(),
        ifaces: Vec::new(),
        iface_ids: HashMap::new(),
        generated: HashSet::new(),
        diags: Vec::new(),
        sources,
    };
    // The user's units, and the generated one holding their anonymous
    // structs (`juxc_ast::anon::PACKAGE`).
    let is_anon_unit = |u: &CompilationUnit| {
        u.package.as_ref().is_some_and(|p| {
            p.name.segments.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(".") == juxc_ast::anon::PACKAGE
        })
    };
    let start = user_start.min(units.len());
    let user: Vec<&CompilationUnit> = units[..start]
        .iter()
        .filter(|u| is_anon_unit(u))
        .chain(units[start..].iter())
        .filter(|u| !u.is_external)
        .collect();

    // Structs and records first: their names are types everywhere else.
    for unit in &user {
        for item in &unit.items {
            match item {
                TopLevelDecl::Class(d) if d.is_struct => lw.declare_struct(d),
                TopLevelDecl::Class(d) => lw.declare_class(d),
                TopLevelDecl::Record(d) => lw.declare_record(d),
                TopLevelDecl::Interface(d) => lw.declare_iface(d),
                TopLevelDecl::Const(d) => {
                    lw.consts.insert(d.name.text.clone(), ConstState::Pending(d));
                }
                _ => {}
            }
        }
    }
    lw.layout_all();
    lw.link_ifaces();
    lw.link_classes();
    lw.declare_statics();

    // Signatures next, so calls resolve in any order.
    let mut bodies: Vec<(&FnDecl, Sig)> = Vec::new();
    for unit in &user {
        for item in &unit.items {
            match item {
                TopLevelDecl::Function(f) => {
                    if let Ok(sig) = lw.signature(f, "jux", false) {
                        bodies.push((f, sig));
                    }
                }
                TopLevelDecl::Class(_) | TopLevelDecl::Record(_) | TopLevelDecl::Const(_) | TopLevelDecl::Interface(_) => {}
                TopLevelDecl::Enum(d) => lw.unsupported(d.span, "enums"),
                TopLevelDecl::Annotation(d) => lw.unsupported(d.span, "annotation types"),
                TopLevelDecl::TypeAlias(d) => lw.unsupported(d.span, "type aliases"),
                TopLevelDecl::ExternBlock(d) => lw.unsupported(d.span, "`@extern` blocks"),
            }
        }
    }
    // Overloads get the parameter types in their symbol.
    let mut counts: HashMap<String, usize> = HashMap::new();
    for (f, _) in &bodies {
        *counts.entry(f.name.text.clone()).or_default() += 1;
    }
    for (f, sig) in &mut bodies {
        if counts[&f.name.text] > 1 {
            let codes: String = sig.params.iter().map(|p| p.code()).collect();
            sig.symbol = format!("{}${codes}", sig.symbol);
        }
        lw.fns.entry(f.name.text.clone()).or_default().push(sig.clone());
    }
    let members = lw.member_signatures();
    let iface_members = lw.iface_signatures();
    let class_members = lw.class_signatures();

    // Fold every constant, so a bad one is reported even when unused.
    let names: Vec<String> = lw.consts.keys().cloned().collect();
    for name in names {
        let _ = lw.constant(&name);
    }
    lw.fold_statics();

    let main = lw.fns.get("main").and_then(|v| v.iter().find(|s| s.params.is_empty())).cloned();
    for (f, sig) in &bodies {
        let params: Vec<(String, JTy)> = f.params.iter().map(|p| p.name.text.clone()).zip(sig.params.iter().copied()).collect();
        lw.lower_body(sig, &params, Owner::None, Body::Plain(f.body.as_ref().expect("checked in signature")));
    }
    lw.lower_members(members);
    lw.lower_class_members(class_members);
    lw.lower_iface_members(iface_members);
    lw.lower_clinits();
    match main {
        Some(m) => juxc_sys::add_shims(&mut lw.module, &m.symbol, m.ret.is_some()),
        None => {
            if lw.diags.is_empty() {
                lw.diags.push(
                    Diagnostic::error(Code::E0909_NativeUnsupported, "the native backend found no `main()` to start the program at")
                        .with_help("declare `void main()` at the top level of a source file"),
                );
            }
        }
    }
    Lowered { module: lw.module, diagnostics: lw.diags }
}

/// What a function body is, beyond its statements.
enum Body<'a> {
    /// A function or method.
    Plain(&'a Block),
    /// A struct constructor: fields take their initial values first.
    StructCtor(&'a Block),
    /// A record's canonical constructor, with its compact body if any: the
    /// parameters (possibly reassigned) are stored into the fields last.
    RecordCanonical(Option<&'a Block>),
    /// A record's additional constructor (begins with `this(...)`).
    RecordExtra(&'a Block),
    /// A class constructor, or the implied one of a class without any.
    ClassCtor(Option<&'a Block>),
    /// A class's static initializer (`statics.rs`).
    ClassInit,
}

/// What a body belongs to.
#[derive(Clone, Copy)]
enum Owner {
    None,
    Agg(u16),
    Class(u16),
    Iface(u16),
}

struct Lowerer<'s> {
    module: Module,
    fns: HashMap<String, Vec<Sig>>,
    consts: HashMap<String, ConstState<'s>>,
    aggs: Vec<aggs::Agg<'s>>,
    agg_ids: HashMap<String, u16>,
    classes: Vec<classes::Class<'s>>,
    class_ids: HashMap<String, u16>,
    ifaces: Vec<ifaces::Iface<'s>>,
    iface_ids: HashMap<String, u16>,
    /// Generated helpers already added (dispatchers, printers).
    generated: HashSet<String>,
    diags: Vec<Diagnostic>,
    sources: &'s [SourceFile],
}

impl Lowerer<'_> {
    fn unsupported(&mut self, span: Span, what: &str) {
        self.diags.push(
            Diagnostic::error(Code::E0909_NativeUnsupported, format!("the native backend does not support {what} yet"))
                .with_span(span)
                .with_file(span.file as usize)
                .with_help("build without `--backend native`; JUX-NATIVE-PHASE1.md §2 lists what the native backend compiles today"),
        );
    }

    fn ty(&mut self, t: &TypeRef) -> R<JTy> {
        let name = t.name.segments.last().map(|s| s.text.as_str()).unwrap_or("");
        // A class type may be nullable: `null` is address 0.
        let class = self.class_ids.get(name).copied().map(JTy::Obj).or_else(|| self.iface_ids.get(name).map(|&i| JTy::Iface(i)));
        let plain = t.generic_args.is_empty()
            && (!t.nullable || class.is_some())
            && t.array_shape.is_none()
            && t.fn_shape.is_none()
            && t.ptr_depth == 0
            && t.name.segments.len() == 1;
        let found = JTy::from_name(name)
            .or_else(|| self.agg_ids.get(name).map(|&id| JTy::Agg(id)))
            .or(class);
        match found.filter(|_| plain) {
            Some(jt) => Ok(jt),
            None => {
                self.unsupported(t.span, &format!("the type `{}`", type_text(t)));
                Err(Skip)
            }
        }
    }

    /// The signature of `f`, named `<prefix>$<name>`; `this` for a method.
    fn signature(&mut self, f: &FnDecl, prefix: &str, this: bool) -> R<Sig> {
        if f.body.is_none() && !f.modifiers.contains(&FnModifier::Abstract) {
            self.unsupported(f.span, "functions without a body");
            return Err(Skip);
        }
        if !f.generic_params.is_empty() {
            self.unsupported(f.span, "generic functions");
            return Err(Skip);
        }
        if f.modifiers.iter().any(|m| matches!(m, FnModifier::Async | FnModifier::Native)) {
            self.unsupported(f.span, "`async` and `native` functions");
            return Err(Skip);
        }
        let mut params = Vec::new();
        for p in &f.params {
            if p.is_out || p.is_shared_ref || p.is_weak || p.is_varargs || p.default.is_some() || p.is_ref {
                self.unsupported(p.span, "`out`, `ref`, `weak`, variadic and defaulted parameters");
                return Err(Skip);
            }
            params.push(self.ty(&p.ty)?);
        }
        let ret = match &f.return_type {
            ReturnType::Void => None,
            ReturnType::Type(t) => Some(self.ty(t)?),
            ReturnType::AsyncType(t) => {
                self.unsupported(t.span, "`async` functions");
                return Err(Skip);
            }
        };
        Ok(Sig { symbol: format!("{prefix}${}", f.name.text), params, ret, this })
    }

    /// Lower one body into a function named by `sig`. `owner` is the struct,
    /// record or class a method or constructor belongs to.
    fn lower_body(&mut self, sig: &Sig, params: &[(String, JTy)], owner: Owner, body: Body) {
        let (agg, cls, iface) = match owner {
            Owner::None => (None, None, None),
            Owner::Agg(id) => (Some(id), None, None),
            Owner::Class(id) => (None, Some(id), None),
            Owner::Iface(id) => (None, None, Some(id)),
        };
        let b = FunctionBuilder::new(&sig.symbol, sig.lir_params(), sig.lir_ret());
        let hint = Span::DUMMY;
        let mut cx = FnCx {
            lw: self,
            b,
            scopes: vec![HashMap::new()],
            loops: Vec::new(),
            ret: sig.ret,
            hint,
            sret: None,
            this: None,
            agg,
            cls,
            iface,
        };
        let mut at = 0;
        if sig.ret.and_then(JTy::agg).is_some() {
            cx.sret = Some(cx.b.param(0));
            at = 1;
        }
        if sig.this {
            cx.this = Some(cx.b.param(at));
            at += 1;
        }
        for (i, (name, ty)) in params.iter().enumerate() {
            let v = cx.b.param(at + i);
            let local = if ty.agg().is_some() {
                // The caller passed the address of its own copy.
                Local { addr: v, ty: *ty }
            } else {
                let slot = cx.b.alloca(8);
                cx.b.store(Ty::I64, slot, v);
                Local { addr: slot, ty: *ty }
            };
            cx.scopes[0].insert(name.clone(), local);
        }
        let ok = (|| -> R<()> {
            match body {
                Body::Plain(b) => cx.block(b),
                Body::StructCtor(b) => {
                    cx.init_fields()?;
                    cx.block(b)
                }
                Body::RecordExtra(b) => cx.block(b),
                Body::ClassCtor(b) => cx.class_ctor(b),
                Body::ClassInit => cx.class_init(),
                Body::RecordCanonical(compact) => {
                    if let Some(b) = compact {
                        cx.block(b)?;
                    }
                    if cx.b.is_open() {
                        cx.store_params_into_fields(params)?;
                    }
                    Ok(())
                }
            }
        })()
        .is_ok();
        if ok {
            if cx.b.is_open() {
                cx.b.terminate(if sig.ret.is_some() { Term::Unreachable } else { Term::Ret(None) });
            }
            let func = cx.b.finish();
            self.module.functions.push(func);
        }
    }
}

fn type_text(t: &TypeRef) -> String {
    let mut s: Vec<String> = t.name.segments.iter().map(|i| i.text.clone()).collect::<Vec<_>>();
    if !t.generic_args.is_empty() {
        s.push("<...>".into());
    }
    let mut out = s.join(".");
    if t.array_shape.is_some() {
        out.push_str("[]");
    }
    for _ in 0..t.ptr_depth {
        out.push('*');
    }
    if t.nullable {
        out.push('?');
    }
    out
}

#[derive(Debug, Clone, Copy)]
struct Local {
    addr: Reg,
    ty: JTy,
}

struct LoopCx {
    label: Option<String>,
    brk: BlockId,
    cont: BlockId,
}

/// One piece of a `print` argument.
enum Piece<'e> {
    Lit(String),
    Val(std::borrow::Cow<'e, Expr>),
}

struct FnCx<'l, 's> {
    lw: &'l mut Lowerer<'s>,
    b: FunctionBuilder,
    scopes: Vec<HashMap<String, Local>>,
    loops: Vec<LoopCx>,
    ret: Option<JTy>,
    /// Span of the statement being lowered, for nodes that carry none.
    hint: Span,
    /// Where a struct or record result goes (the caller's storage).
    sret: Option<Reg>,
    /// The receiver's address, in a method or constructor.
    this: Option<Reg>,
    /// The struct or record whose member is being lowered.
    agg: Option<u16>,
    /// The class whose member is being lowered.
    cls: Option<u16>,
    /// The interface whose `default` or `static` method is being lowered.
    iface: Option<u16>,
}

/// What a call reaches.
enum Target<'e> {
    /// A function, a static method, or a method of the receiver called by
    /// its bare name (`sig.this`).
    Func(Sig),
    /// `object.method(...)` on a struct or record, which it may change.
    Method(Sig, &'e Expr),
    /// `object.method(...)` on an object: the reference is the receiver.
    ObjMethod(Sig, &'e Expr),
    /// `record.with(field: value, ...)`: a copy with fields replaced.
    With(u16, &'e Expr),
}

impl FnCx<'_, '_> {
    fn skip<T>(&mut self, span: Span, what: &str) -> R<T> {
        let span = if span == Span::DUMMY { self.hint } else { span };
        self.lw.unsupported(span, what);
        Err(Skip)
    }

    fn lookup(&self, name: &str) -> Option<Local> {
        self.scopes.iter().rev().find_map(|s| s.get(name).copied())
    }

    fn msg(&mut self, text: &str) -> DataId {
        self.lw.module.intern_str(text)
    }

    /// The text a failed check reports: Jux's wording, then the statement it
    /// happened in, as every Jux program reports an uncaught panic:
    /// `panic: integer overflow in addition` / `    at main.jux:6:5`.
    fn panic_msg(&mut self, what: &str) -> DataId {
        let text = match self.lw.sources.get(self.hint.file as usize) {
            Some(src) if self.hint != Span::DUMMY => {
                let (line, col) = src.line_col(self.hint.start as usize);
                let file = src.path().display().to_string().replace('\\', "/");
                format!("{what}\n    at {file}:{line}:{col}")
            }
            _ => what.to_string(),
        };
        self.msg(&text)
    }

    /// Stop the program with `what` when `cond` is true.
    fn panic_if(&mut self, cond: Reg, what: &str) {
        let (fail, ok) = (self.b.new_block(), self.b.new_block());
        self.b.terminate(Term::Branch { cond, then: fail, other: ok });
        self.b.switch_to(fail);
        let m = self.panic_msg(what);
        let s = self.b.data_addr(m);
        self.b.call(Callee::Func(juxc_sys::PANIC.into()), vec![s], None);
        self.b.terminate(Term::Unreachable);
        self.b.switch_to(ok);
    }

    // ---- statements ------------------------------------------------------

    fn block(&mut self, block: &Block) -> R<()> {
        self.scopes.push(HashMap::new());
        let mut result = Ok(());
        for s in &block.statements {
            if let Err(e) = self.stmt(s) {
                result = Err(e);
                break;
            }
        }
        self.scopes.pop();
        result
    }

    fn stmt(&mut self, s: &Stmt) -> R<()> {
        match s {
            Stmt::Expr(e) => {
                self.hint = e.span();
                if let Some(args) = self.print_call(e) {
                    return self.print(args, e.span());
                }
                if let Expr::Call(c) = e {
                    if let (Expr::This(_), Some(this), true) = (&*c.callee, self.this, self.agg.is_some() || self.cls.is_some()) {
                        // `this(args)`: another constructor of the same value.
                        let ctors = match (self.agg, self.cls) {
                            (Some(id), _) => self.lw.aggs[id as usize].ctors.clone(),
                            (_, Some(id)) => self.lw.classes[id as usize].ctors.clone(),
                            _ => unreachable!(),
                        };
                        let sig = self.pick(ctors, &c.args, c.span, "this constructor")?;
                        self.emit_call(&sig, Some(this), &c.args)?;
                        return Ok(());
                    }
                }
                self.expr_any(e)?;
                Ok(())
            }
            Stmt::VarDecl(v) => {
                self.hint = v.span;
                if v.is_ref {
                    return self.skip(v.span, "`ref` locals");
                }
                let declared = match &v.ty {
                    Some(t) => Some(self.lw.ty(t)?),
                    None => None,
                };
                let want = match (declared, &v.init) {
                    (Some(t), _) => Some(t),
                    (None, Some(init)) => self.type_of(init)?,
                    (None, None) => None,
                };
                if let Some(JTy::Agg(id)) = want {
                    let slot = self.agg_slot(id);
                    match &v.init {
                        Some(init) => {
                            let (val, _) = self.expr(init, want)?;
                            self.copy_agg(slot, val, id);
                        }
                        None => self.zero(slot, JTy::Agg(id)),
                    }
                    self.scopes.last_mut().unwrap().insert(v.name.text.clone(), Local { addr: slot, ty: JTy::Agg(id) });
                    return Ok(());
                }
                let slot = self.b.alloca(8);
                let ty = match (&v.init, declared) {
                    (Some(init), d) => {
                        let want = match d {
                            Some(t) => Some(t),
                            None => self.type_of(init)?,
                        };
                        let (val, t) = self.expr(init, want)?;
                        self.b.store(Ty::I64, slot, val);
                        d.unwrap_or(t)
                    }
                    (None, Some(t)) => {
                        let z = self.b.konst(0);
                        self.b.store(Ty::I64, slot, z);
                        t
                    }
                    (None, None) => return self.skip(v.span, "`var` without an initializer"),
                };
                self.scopes.last_mut().unwrap().insert(v.name.text.clone(), Local { addr: slot, ty });
                Ok(())
            }
            Stmt::Assign(a) => {
                self.hint = a.span;
                let place = self.place(&a.target)?;
                let val = match a.op {
                    None => self.expr(&a.value, Some(place.ty))?.0,
                    Some(op) => {
                        let cur = self.read(place);
                        let (rhs, _) = self.expr(&a.value, Some(place.ty))?;
                        self.binary_values(op, cur, rhs, place.ty, a.span)?
                    }
                };
                self.write(place, val);
                Ok(())
            }
            Stmt::Return(v, span) => {
                self.hint = *span;
                match (v, self.ret) {
                    (Some(e), Some(JTy::Agg(id))) => {
                        let (r, _) = self.expr(e, Some(JTy::Agg(id)))?;
                        let out = self.sret.expect("a struct result has storage");
                        self.copy_agg(out, r, id);
                        self.b.terminate(Term::Ret(None));
                    }
                    (Some(e), Some(t)) => {
                        let (r, _) = self.expr(e, Some(t))?;
                        self.b.terminate(Term::Ret(Some(r)));
                    }
                    (None, None) => self.b.terminate(Term::Ret(None)),
                    _ => return self.skip(*span, "this `return`"),
                }
                Ok(())
            }
            Stmt::If(i) => self.if_stmt(i),
            Stmt::While(w) => {
                self.hint = w.span;
                self.loop_stmt(None, None, Some(&w.condition), &w.body, None, false)
            }
            Stmt::DoWhile(d) => {
                self.hint = d.span;
                self.loop_stmt(None, None, Some(&d.condition), &d.body, None, true)
            }
            Stmt::ForC(f) => {
                self.hint = f.span;
                self.loop_stmt(None, f.init.as_deref(), f.cond.as_ref(), &f.body, f.update.as_deref(), false)
            }
            Stmt::Labeled { label, stmt } => {
                let l = Some(label.text.clone());
                match &**stmt {
                    Stmt::While(w) => self.loop_stmt(l, None, Some(&w.condition), &w.body, None, false),
                    Stmt::DoWhile(d) => self.loop_stmt(l, None, Some(&d.condition), &d.body, None, true),
                    Stmt::ForC(f) => self.loop_stmt(l, f.init.as_deref(), f.cond.as_ref(), &f.body, f.update.as_deref(), false),
                    _ => self.skip(label.span, "this labeled statement"),
                }
            }
            Stmt::Break(label, span) | Stmt::Continue(label, span) => {
                let target = self.loops.iter().rev().find(|l| match label {
                    None => true,
                    Some(id) => l.label.as_deref() == Some(id.text.as_str()),
                });
                let Some(l) = target else { return self.skip(*span, "this `break`/`continue`") };
                let to = if matches!(s, Stmt::Break(..)) { l.brk } else { l.cont };
                self.b.terminate(Term::Jump(to));
                Ok(())
            }
            Stmt::Block(b) | Stmt::Unsafe(b) => self.block(b),
            Stmt::Yield(_, sp) => self.skip(*sp, "generators"),
            Stmt::ForEach(f) => self.skip(f.span, "`for (x : items)` loops"),
            Stmt::SuperCall(_, sp) => self.skip(*sp, "`super(...)`: classes"),
            Stmt::Throw(_, sp) => self.skip(*sp, "exceptions"),
            Stmt::Try(t) => self.skip(t.span, "exceptions"),
            Stmt::IfCfg(_) => self.skip(self.hint, "`if cfg`"),
        }
    }

    fn if_stmt(&mut self, i: &IfStmt) -> R<()> {
        self.hint = i.span;
        let (c, _) = self.expr(&i.condition, Some(JTy::Bool))?;
        let (then, other, join) = (self.b.new_block(), self.b.new_block(), self.b.new_block());
        self.b.terminate(Term::Branch { cond: c, then, other });
        self.b.switch_to(then);
        self.block(&i.then_block)?;
        if self.b.is_open() {
            self.b.terminate(Term::Jump(join));
        }
        self.b.switch_to(other);
        match i.else_branch.as_deref() {
            Some(ElseBranch::If(inner)) => self.if_stmt(inner)?,
            Some(ElseBranch::Block(b)) => self.block(b)?,
            None => {}
        }
        if self.b.is_open() {
            self.b.terminate(Term::Jump(join));
        }
        self.b.switch_to(join);
        Ok(())
    }

    /// Every loop form: `init; while (cond) { body; update }`, or with
    /// `post` the condition tested after the body (`do ... while`).
    fn loop_stmt(
        &mut self,
        label: Option<String>,
        init: Option<&Stmt>,
        cond: Option<&Expr>,
        body: &Block,
        update: Option<&Stmt>,
        post: bool,
    ) -> R<()> {
        self.scopes.push(HashMap::new());
        let r = (|| {
            if let Some(s) = init {
                self.stmt(s)?;
            }
            let (head, body_b, step, exit) = (self.b.new_block(), self.b.new_block(), self.b.new_block(), self.b.new_block());
            self.b.terminate(Term::Jump(if post { body_b } else { head }));
            self.b.switch_to(head);
            match cond {
                Some(c) => {
                    let (v, _) = self.expr(c, Some(JTy::Bool))?;
                    self.b.terminate(Term::Branch { cond: v, then: body_b, other: exit });
                }
                None => self.b.terminate(Term::Jump(body_b)),
            }
            self.b.switch_to(body_b);
            self.loops.push(LoopCx { label: label.clone(), brk: exit, cont: step });
            let r = self.block(body);
            self.loops.pop();
            r?;
            if self.b.is_open() {
                self.b.terminate(Term::Jump(step));
            }
            self.b.switch_to(step);
            if let Some(s) = update {
                self.stmt(s)?;
            }
            self.b.terminate(Term::Jump(head));
            self.b.switch_to(exit);
            Ok(())
        })();
        self.scopes.pop();
        r
    }

    // ---- print -----------------------------------------------------------

    /// The argument list when `e` is a call of the built-in `print` (a user
    /// function named `print` wins).
    fn print_call<'e>(&self, e: &'e Expr) -> Option<&'e [Expr]> {
        let Expr::Call(c) = e else { return None };
        let Expr::Path(p) = &*c.callee else { return None };
        (p.segments.len() == 1 && p.segments[0].text == "print" && !self.lw.fns.contains_key("print")).then_some(&c.args[..])
    }

    /// `print(x)` writes `x` and a newline. A string built with `+` or
    /// interpolation is written piece by piece, so printing allocates nothing.
    fn print(&mut self, args: &[Expr], span: Span) -> R<()> {
        let mut pieces = Vec::new();
        match args {
            [] => {}
            [arg] => self.flatten(arg, &mut pieces)?,
            _ => return self.skip(span, "`print` with more than one argument"),
        }
        pieces.push(Piece::Lit("\n".into()));
        // Merge neighbouring literals into one write.
        let mut merged: Vec<Piece> = Vec::new();
        for p in pieces {
            match (merged.last_mut(), p) {
                (Some(Piece::Lit(a)), Piece::Lit(b)) => a.push_str(&b),
                (_, p) => merged.push(p),
            }
        }
        // Every value is computed before anything is written, as the default
        // build forms the whole line first: a call inside the line that
        // prints (or initializes a class) writes before the line does.
        let mut writes: Vec<(String, Reg)> = Vec::new();
        for p in merged {
            match p {
                Piece::Lit(s) => {
                    let d = self.msg(&s);
                    let r = self.b.data_addr(d);
                    writes.push((juxc_sys::WRITE_STR.into(), r));
                }
                Piece::Val(e) => {
                    let (mut r, t) = self.expr(&e, None)?;
                    let f = match t {
                        JTy::Agg(id) => {
                            // A copy, so a later value changing it is not seen.
                            let slot = self.agg_slot(id);
                            self.copy_agg(slot, r, id);
                            r = slot;
                            self.lw.show_fn(id)
                        }
                        JTy::Obj(_) | JTy::Iface(_) | JTy::Null => self.lw.show_obj_fn(),
                        t => aggs::writer(t).to_string(),
                    };
                    writes.push((f, r));
                }
            }
        }
        for (f, r) in writes {
            self.b.call(Callee::Func(f), vec![r], None);
        }
        Ok(())
    }

    fn flatten<'e>(&mut self, e: &'e Expr, out: &mut Vec<Piece<'e>>) -> R<()> {
        match e {
            Expr::Literal(Literal::String(s)) => out.push(Piece::Lit(s.clone())),
            Expr::InterpString(i) => {
                for seg in &i.segments {
                    match seg {
                        InterpSegment::Literal(s) => out.push(Piece::Lit(s.clone())),
                        InterpSegment::Bare(id) => out.push(Piece::Val(std::borrow::Cow::Owned(path_expr(id)))),
                        InterpSegment::Expr(x) => self.flatten(x, out)?,
                    }
                }
            }
            Expr::Path(p)
                if p.segments.len() == 1
                    && self.lookup(&p.segments[0].text).is_none()
                    && self.this_field_ty(&p.segments[0].text).is_none()
                    && self.static_by_name(&p.segments[0].text).is_none() =>
            {
                match self.lw.constant(&p.segments[0].text) {
                    Some(c) => out.push(Piece::Lit(c?.0.render())),
                    None => out.push(Piece::Val(std::borrow::Cow::Borrowed(e))),
                }
            }
            Expr::Binary(b) if b.op == BinaryOp::Add && self.type_of(e)? == Some(JTy::Str) => {
                self.flatten(&b.left, out)?;
                self.flatten(&b.right, out)?;
            }
            _ => out.push(Piece::Val(std::borrow::Cow::Borrowed(e))),
        }
        Ok(())
    }

    // ---- expressions -----------------------------------------------------

    /// The static type of `e`, without emitting code. `None` is an integer
    /// literal with no suffix, which takes the type its context wants.
    fn type_of(&mut self, e: &Expr) -> R<Option<JTy>> {
        Ok(match e {
            Expr::Literal(Literal::Int(i)) => i.kind.map(|k| match k {
                IntKind::Byte => JTy::I8,
                IntKind::UByte => JTy::U8,
                IntKind::Short => JTy::I16,
                IntKind::UShort => JTy::U16,
                IntKind::UInt => JTy::UInt,
                IntKind::Long => JTy::I64,
                IntKind::ULong => JTy::U64,
            }),
            Expr::Literal(Literal::Bool(_)) => Some(JTy::Bool),
            Expr::Literal(Literal::Null) => Some(JTy::Null),
            Expr::TypeTest(_) => Some(JTy::Bool),
            Expr::Literal(Literal::Char(_)) => Some(JTy::Char),
            Expr::Literal(Literal::String(_)) | Expr::InterpString(_) => Some(JTy::Str),
            Expr::Path(p) if p.segments.len() == 1 => {
                let name = &p.segments[0].text;
                let found = self.lookup(name).map(|l| l.ty).or_else(|| self.this_field_ty(name));
                match found.or_else(|| self.static_by_name(name).map(|s| self.static_ty(s))) {
                    Some(t) => Some(t),
                    None => match self.lw.constant(name) {
                        Some(c) => Some(c?.1),
                        None => return self.skip(p.span, &format!("the name `{name}` here")),
                    },
                }
            }
            Expr::Field(f) if self.static_of(&f.object, &f.field.text).is_some() => {
                let s = self.static_of(&f.object, &f.field.text).expect("checked");
                Some(self.static_ty(s))
            }
            Expr::Field(f) => match self.type_of(&f.object)? {
                Some(JTy::Agg(id)) => match self.lw.aggs[id as usize].field(&f.field.text) {
                    Some(fd) => Some(fd.ty),
                    None => return self.skip(f.span, &format!("`{}` here", f.field.text)),
                },
                Some(JTy::Obj(id)) => match self.lw.classes[id as usize].field(&f.field.text) {
                    Some(fd) => Some(fd.ty),
                    None => return self.skip(f.span, &format!("`{}` here", f.field.text)),
                },
                _ => return self.unsupported_expr(e),
            },
            Expr::This(sp) => match (self.this, self.agg, self.cls) {
                (Some(_), Some(id), _) => Some(JTy::Agg(id)),
                (Some(_), _, Some(id)) => Some(JTy::Obj(id)),
                (Some(_), None, None) if self.iface.is_some() => Some(JTy::Iface(self.iface.expect("checked"))),
                _ => return self.skip(*sp, "`this` outside a struct, record or class"),
            },
            Expr::NewObject(n) => Some(self.new_target(n)?),
            Expr::Call(c) => {
                let ret = match self.target(c)? {
                    Target::Func(sig) | Target::Method(sig, _) | Target::ObjMethod(sig, _) => sig.ret,
                    Target::With(id, _) => Some(JTy::Agg(id)),
                };
                match ret {
                    Some(t) => Some(t),
                    None => return self.skip(c.span, "a `void` call used as a value"),
                }
            }
            Expr::Binary(b) => match b.op {
                BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge
                | BinaryOp::And
                | BinaryOp::Or => Some(JTy::Bool),
                _ => {
                    let (l, r) = (self.type_of(&b.left)?, self.type_of(&b.right)?);
                    match (l, r) {
                        (Some(JTy::Str), _) | (_, Some(JTy::Str)) if b.op == BinaryOp::Add => Some(JTy::Str),
                        (Some(a), Some(c)) if a.is_int() && c.is_int() => Some(wider(a, c)),
                        (Some(a), None) | (None, Some(a)) => Some(a),
                        (Some(JTy::Bool), Some(JTy::Bool)) => Some(JTy::Bool),
                        (None, None) => None,
                        _ => return self.skip(b.span, "this operator on these types"),
                    }
                }
            },
            Expr::Unary(u) => match u.op {
                UnaryOp::Not => Some(JTy::Bool),
                UnaryOp::Neg | UnaryOp::BitNot => self.type_of(&u.operand)?,
                _ => return self.skip(u.span, "pointers"),
            },
            Expr::Ternary(t) => match self.type_of(&t.then_branch)? {
                Some(x) => Some(x),
                None => self.type_of(&t.else_branch)?,
            },
            Expr::Cast(c) => Some(self.lw.ty(&c.ty)?),
            Expr::IncDec(i) => self.type_of(&i.target)?,
            _ => return self.unsupported_expr(e),
        })
    }

    fn unsupported_expr<T>(&mut self, e: &Expr) -> R<T> {
        let what = match e {
            Expr::Literal(Literal::Float(_)) => "floating-point numbers",
            Expr::Literal(Literal::Null) => "`null`",
            Expr::Path(_) | Expr::Field(_) => "fields, statics and qualified names",
            Expr::NewObject(_) | Expr::This(_) | Expr::Super(_) => "objects",
            Expr::NewArray(_) | Expr::NewArrayLit(_) | Expr::Index(_) => "arrays",
            Expr::Lambda(_) | Expr::MethodRef(_) => "lambdas",
            Expr::Switch(_) => "`switch`",
            Expr::Unary(_) | Expr::SizeOf(_) => "pointers",
            Expr::InterpString(_) => "strings built at run time outside `print`",
            _ => "this expression",
        };
        self.skip(e.span(), what)
    }

    /// Lower `e`, which must produce a value.
    fn expr(&mut self, e: &Expr, want: Option<JTy>) -> R<(Reg, JTy)> {
        match self.expr_inner(e, want)? {
            Some(v) => Ok(v),
            None => self.skip(e.span(), "a `void` call used as a value"),
        }
    }

    /// Lower `e` for its effect; a `void` call yields nothing.
    fn expr_any(&mut self, e: &Expr) -> R<Option<(Reg, JTy)>> {
        self.expr_inner(e, None)
    }

    fn expr_inner(&mut self, e: &Expr, want: Option<JTy>) -> R<Option<(Reg, JTy)>> {
        let v = match e {
            Expr::Literal(Literal::Int(i)) => {
                let t = match self.type_of(e)? {
                    Some(t) => t,
                    None => want.filter(|w| w.is_int()).unwrap_or(JTy::Int),
                };
                (self.b.konst(i.value), t)
            }
            Expr::Literal(Literal::Bool(v)) => (self.b.konst(*v as i64), JTy::Bool),
            Expr::Literal(Literal::Null) => (self.b.konst(0), want.filter(|w| matches!(w, JTy::Obj(_) | JTy::Iface(_))).unwrap_or(JTy::Null)),
            Expr::This(_) if self.cls.is_some() && self.this.is_some() => {
                (self.this.expect("checked"), JTy::Obj(self.cls.expect("checked")))
            }
            Expr::This(_) if self.iface.is_some() && self.this.is_some() => {
                (self.this.expect("checked"), JTy::Iface(self.iface.expect("checked")))
            }
            Expr::TypeTest(t) => {
                let Some(JTy::Obj(_) | JTy::Iface(_)) = self.type_of(&t.value)? else {
                    return self.skip(t.span, "type tests on values other than objects");
                };
                let to = self.lw.ty(&t.ty)?;
                let (v, _) = self.expr(&t.value, None)?;
                let r = match to {
                    JTy::Obj(id) => self.type_test(v, id),
                    JTy::Iface(id) => {
                        let ranges = self.lw.iface_ranges(id);
                        self.class_id_in(v, &ranges)
                    }
                    _ => return self.skip(t.ty.span, "type tests against types other than classes and interfaces"),
                };
                if let Some(name) = &t.binder {
                    // The binder holds the same reference; the checker keeps
                    // its uses where the test holds.
                    let slot = self.b.alloca(8);
                    self.b.store(Ty::I64, slot, v);
                    self.scopes.last_mut().unwrap().insert(name.text.clone(), Local { addr: slot, ty: to });
                }
                (r, JTy::Bool)
            }
            Expr::Literal(Literal::Char(c)) => (self.b.konst(*c as i64), JTy::Char),
            Expr::Literal(Literal::String(s)) => {
                let d = self.msg(s);
                (self.b.data_addr(d), JTy::Str)
            }
            Expr::Path(p) if p.segments.len() == 1 => {
                if let Some(place) = self.try_place(e)? {
                    let v = self.read(place);
                    if let Some(s) = self.late_static_read(e) {
                        self.check_late_static(s, v);
                    }
                    (v, place.ty)
                } else {
                    match self.lw.constant(&p.segments[0].text) {
                        Some(c) => {
                            let (v, t) = c?;
                            match v {
                                consts::CVal::Str(s) => {
                                    let d = self.msg(&s);
                                    (self.b.data_addr(d), t)
                                }
                                v => (self.b.konst(v.bits()), t),
                            }
                        }
                        None => return self.skip(p.span, &format!("the name `{}` here", p.segments[0].text)),
                    }
                }
            }
            Expr::Field(_) | Expr::This(_) => match self.try_place(e)? {
                Some(place) => {
                    let v = self.read(place);
                    if let Some(s) = self.late_static_read(e) {
                        self.check_late_static(s, v);
                    }
                    (v, place.ty)
                }
                None => return self.unsupported_expr(e),
            },
            Expr::NewObject(n) => match self.new_target(n)? {
                JTy::Agg(id) => (self.construct(id, &n.args, n.span)?, JTy::Agg(id)),
                JTy::Obj(id) => (self.construct_obj(id, &n.args, n.span)?, JTy::Obj(id)),
                _ => unreachable!(),
            },
            Expr::Call(c) => {
                if self.print_call(e).is_some() {
                    return self.skip(c.span, "`print` used as a value");
                }
                let target = self.target(c)?;
                // `Type.method(...)` from outside the class initializes it.
                if let (Target::Func(sig), Expr::Field(f)) = (&target, &*c.callee) {
                    if let Expr::Path(p) = &*f.object {
                        let name = &p.segments[0].text;
                        if !sig.this && p.segments.len() == 1 && self.lookup(name).is_none() && self.this_field_ty(name).is_none() {
                            if let Some(&id) = self.lw.class_ids.get(name.as_str()) {
                                self.ensure_init(id);
                            }
                        }
                    }
                }
                return match target {
                    Target::Func(sig) => {
                        let this = if sig.this { self.this } else { None };
                        self.emit_call(&sig, this, &c.args)
                    }
                    Target::Method(sig, object) => {
                        let recv = self.addr_of(object)?;
                        self.emit_call(&sig, Some(recv), &c.args)
                    }
                    Target::ObjMethod(sig, object) => {
                        let recv = match object {
                            Expr::Super(_) => self.this.expect("checked in target"),
                            _ => self.expr(object, None)?.0,
                        };
                        self.emit_call(&sig, Some(recv), &c.args)
                    }
                    Target::With(id, object) => {
                        let (src, _) = self.expr(object, None)?;
                        let slot = self.agg_slot(id);
                        self.copy_agg(slot, src, id);
                        for (a, name) in c.args.iter().zip(&c.arg_names) {
                            let Some(name) = name else { return self.skip(a.span(), "`with` arguments without names") };
                            let place = self.field_place(slot, id, &name.text, name.span)?;
                            let (v, _) = self.expr(a, Some(place.ty))?;
                            self.write(place, v);
                        }
                        Ok(Some((slot, JTy::Agg(id))))
                    }
                };
            }
            Expr::Binary(b) => match b.op {
                BinaryOp::And | BinaryOp::Or => {
                    let slot = self.b.alloca(8);
                    let (l, _) = self.expr(&b.left, Some(JTy::Bool))?;
                    self.b.store(Ty::I64, slot, l);
                    let (rhs, done) = (self.b.new_block(), self.b.new_block());
                    let (then, other) = if b.op == BinaryOp::And { (rhs, done) } else { (done, rhs) };
                    self.b.terminate(Term::Branch { cond: l, then, other });
                    self.b.switch_to(rhs);
                    let (r, _) = self.expr(&b.right, Some(JTy::Bool))?;
                    self.b.store(Ty::I64, slot, r);
                    self.b.switch_to(done);
                    (self.b.load(Ty::I64, slot), JTy::Bool)
                }
                BinaryOp::Eq | BinaryOp::NotEq | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
                    let t = self.operand_type(&b.left, &b.right, None)?;
                    if matches!(t, JTy::Obj(_) | JTy::Iface(_) | JTy::Null) {
                        if !matches!(b.op, BinaryOp::Eq | BinaryOp::NotEq) {
                            return self.skip(b.span, "ordering references");
                        }
                        // Identity: the same object, or both `null`.
                        let (l, _) = self.expr(&b.left, Some(t))?;
                        let (r, _) = self.expr(&b.right, Some(t))?;
                        let op = if b.op == BinaryOp::Eq { CmpOp::Eq } else { CmpOp::Ne };
                        return Ok(Some((self.b.cmp(op, l, r), JTy::Bool)));
                    }
                    if matches!(t, JTy::Str | JTy::Agg(_)) {
                        if !matches!(b.op, BinaryOp::Eq | BinaryOp::NotEq) {
                            return self.skip(b.span, &format!("ordering values of `{}`", t.name()));
                        }
                        let (l, _) = self.expr(&b.left, Some(t))?;
                        let (r, _) = self.expr(&b.right, Some(t))?;
                        let f = match t {
                            JTy::Agg(id) => self.lw.eq_fn(id),
                            _ => juxc_sys::STR_EQ.to_string(),
                        };
                        let same = self.b.call(Callee::Func(f), vec![l, r], Some(Ty::U8)).expect("returns");
                        let v = if b.op == BinaryOp::Eq { same } else { self.b.un(UnOp::Not, Ty::U8, same, None) };
                        return Ok(Some((v, JTy::Bool)));
                    }
                    let (l, _) = self.expr(&b.left, Some(t))?;
                    let (r, _) = self.expr(&b.right, Some(t))?;
                    let signed = t.is_signed();
                    let op = match b.op {
                        BinaryOp::Eq => CmpOp::Eq,
                        BinaryOp::NotEq => CmpOp::Ne,
                        BinaryOp::Lt if signed => CmpOp::Lt,
                        BinaryOp::Le if signed => CmpOp::Le,
                        BinaryOp::Gt if signed => CmpOp::Gt,
                        BinaryOp::Ge if signed => CmpOp::Ge,
                        BinaryOp::Lt => CmpOp::ULt,
                        BinaryOp::Le => CmpOp::ULe,
                        BinaryOp::Gt => CmpOp::UGt,
                        _ => CmpOp::UGe,
                    };
                    (self.b.cmp(op, l, r), JTy::Bool)
                }
                _ => {
                    let t = self.operand_type(&b.left, &b.right, want)?;
                    if t == JTy::Str {
                        return self.skip(b.span, "strings built at run time outside `print`");
                    }
                    let (l, _) = self.expr(&b.left, Some(t))?;
                    let (r, _) = self.expr(&b.right, Some(t))?;
                    (self.binary_values(b.op, l, r, t, b.span)?, t)
                }
            },
            Expr::Unary(u) => {
                let (a, t) = self.expr(&u.operand, want)?;
                let r = match u.op {
                    UnaryOp::Neg if t.is_int() && t.is_signed() => {
                        let m = self.panic_msg("integer overflow in negation");
                        self.b.un(UnOp::Neg, t.lir(), a, Some(m))
                    }
                    UnaryOp::BitNot if t.is_int() => self.b.un(UnOp::BitNot, t.lir(), a, None),
                    UnaryOp::Not if t == JTy::Bool => self.b.un(UnOp::Not, Ty::U8, a, None),
                    _ => return self.skip(u.span, "this unary operator"),
                };
                (r, t)
            }
            Expr::Ternary(t) => {
                let ty = match want {
                    Some(w) => w,
                    None => self.operand_type(&t.then_branch, &t.else_branch, None)?,
                };
                let (c, _) = self.expr(&t.condition, Some(JTy::Bool))?;
                let slot = self.b.alloca(8);
                let (yes, no, done) = (self.b.new_block(), self.b.new_block(), self.b.new_block());
                self.b.terminate(Term::Branch { cond: c, then: yes, other: no });
                self.b.switch_to(yes);
                let (v, _) = self.expr(&t.then_branch, Some(ty))?;
                self.b.store(Ty::I64, slot, v);
                self.b.terminate(Term::Jump(done));
                self.b.switch_to(no);
                let (v, _) = self.expr(&t.else_branch, Some(ty))?;
                self.b.store(Ty::I64, slot, v);
                self.b.switch_to(done);
                (self.b.load(Ty::I64, slot), ty)
            }
            Expr::Cast(c) => {
                let to = self.lw.ty(&c.ty)?;
                // An unsuffixed literal being cast is an `int` (a `long` when
                // it does not fit one), so `(byte) 300` truncates.
                let from = match (self.type_of(&c.value)?, &*c.value) {
                    (Some(t), _) => t,
                    (None, _) => JTy::Int,
                };
                let (v, from) = self.expr(&c.value, Some(from))?;
                // Integer casts truncate or extend bit patterns, as Rust's
                // `as`; a `char` converts to any integer, and from `ubyte`.
                let allowed = from == to
                    || (from.is_int() && to.is_int())
                    || (from == JTy::Char && to.is_int())
                    || (from == JTy::Bool && to.is_int())
                    || (from == JTy::U8 && to == JTy::Char);
                if !allowed {
                    return self.skip(c.span, &format!("casting `{}` to `{}`", from.name(), to.name()));
                }
                if from == to || to.bits() == 64 {
                    (v, to)
                } else {
                    (self.b.trunc(to.lir(), v), to)
                }
            }
            Expr::IncDec(i) => {
                let place = self.place(&i.target)?;
                if !place.ty.is_int() {
                    return self.skip(i.span, "`++`/`--` on this type");
                }
                let old = self.read(place);
                let one = self.b.konst(1);
                let op = if i.is_inc { BinaryOp::Add } else { BinaryOp::Sub };
                let new = self.binary_values(op, old, one, place.ty, i.span)?;
                self.write(place, new);
                (if i.is_prefix { new } else { old }, place.ty)
            }
            _ => return self.unsupported_expr(e),
        };
        Ok(Some(v))
    }

    /// The common type of two operands: the wider of their types, or the
    /// wanted type, or `int`, for unsuffixed literals.
    fn operand_type(&mut self, l: &Expr, r: &Expr, want: Option<JTy>) -> R<JTy> {
        Ok(match (self.type_of(l)?, self.type_of(r)?) {
            (Some(a), Some(b)) if a.is_int() && b.is_int() => wider(a, b),
            (Some(JTy::Null), Some(b)) => b,
            (Some(a), _) => a,
            (None, Some(b)) => b,
            (None, None) => want.filter(|w| w.is_int()).unwrap_or(JTy::Int),
        })
    }

    /// `l op r` at type `t`, with Jux's checks.
    fn binary_values(&mut self, op: BinaryOp, l: Reg, r: Reg, t: JTy, span: Span) -> R<Reg> {
        let lt = t.lir();
        if t == JTy::Bool {
            let o = match op {
                BinaryOp::BitAnd => BinOp::And,
                BinaryOp::BitOr => BinOp::Or,
                BinaryOp::BitXor => BinOp::Xor,
                _ => return self.skip(span, "this operator on `bool`"),
            };
            return Ok(self.b.bin(o, lt, l, r, None));
        }
        if !t.is_int() {
            return self.skip(span, &format!("this operator on `{}`", t.name()));
        }
        let checked = |cx: &mut Self, o: BinOp, what: &str| {
            let m = cx.panic_msg(what);
            cx.b.bin(o, lt, l, r, Some(m))
        };
        Ok(match op {
            BinaryOp::Add => checked(self, BinOp::Add, "integer overflow in addition"),
            BinaryOp::Sub => checked(self, BinOp::Sub, "integer overflow in subtraction"),
            BinaryOp::Mul => checked(self, BinOp::Mul, "integer overflow in multiplication"),
            BinaryOp::WrapAdd => self.b.bin(BinOp::Add, lt, l, r, None),
            BinaryOp::WrapSub => self.b.bin(BinOp::Sub, lt, l, r, None),
            BinaryOp::WrapMul => self.b.bin(BinOp::Mul, lt, l, r, None),
            BinaryOp::Div | BinaryOp::Rem => {
                let div = op == BinaryOp::Div;
                let zero = self.b.konst(0);
                let is_zero = self.b.cmp(CmpOp::Eq, r, zero);
                self.panic_if(is_zero, "/ by zero");
                if !t.is_signed() {
                    return Ok(self.b.bin(if div { BinOp::UDiv } else { BinOp::URem }, lt, l, r, None));
                }
                let min = self.b.konst(t.min());
                let neg1 = self.b.konst(-1);
                let a_min = self.b.cmp(CmpOp::Eq, l, min);
                let b_neg = self.b.cmp(CmpOp::Eq, r, neg1);
                let both = self.b.bin(BinOp::And, Ty::U8, a_min, b_neg, None);
                self.panic_if(
                    both,
                    if div { "integer overflow in division" } else { "integer overflow in remainder" },
                );
                self.b.bin(if div { BinOp::SDiv } else { BinOp::SRem }, lt, l, r, None)
            }
            BinaryOp::BitAnd => self.b.bin(BinOp::And, lt, l, r, None),
            BinaryOp::BitOr => self.b.bin(BinOp::Or, lt, l, r, None),
            BinaryOp::BitXor => self.b.bin(BinOp::Xor, lt, l, r, None),
            BinaryOp::Shl | BinaryOp::Shr => {
                let bits = self.b.konst(t.bits());
                let bad = self.b.cmp(CmpOp::UGe, r, bits);
                self.panic_if(
                    bad,
                    if op == BinaryOp::Shl { "integer overflow in left shift" } else { "integer overflow in right shift" },
                );
                self.b.bin(shift_op(op, t), lt, l, r, None)
            }
            BinaryOp::WrapShl | BinaryOp::WrapShr => {
                let mask = self.b.konst(t.bits() - 1);
                let amt = self.b.bin(BinOp::And, Ty::I64, r, mask, None);
                self.b.bin(shift_op(op, t), lt, l, amt, None)
            }
            _ => return self.skip(span, "this operator"),
        })
    }

    /// The place an assignment, `++` or `--` writes.
    fn place(&mut self, target: &Expr) -> R<aggs::Place> {
        match self.try_place(target)? {
            Some(p) => Ok(p),
            None => self.skip(target.span(), "assigning to this (only locals and fields are assignable)"),
        }
    }

    /// `e` as a place, when it names storage: a local, a field of the
    /// receiver, a field of a place or value, or `this`.
    fn try_place(&mut self, e: &Expr) -> R<Option<aggs::Place>> {
        Ok(match e {
            Expr::Path(p) if p.segments.len() == 1 => {
                let name = &p.segments[0].text;
                match self.lookup(name) {
                    Some(l) => Some(Self::local_place(l)),
                    None => match self.this_field(name) {
                        Some(p) => Some(p),
                        None => self.static_by_name(name).map(|s| self.static_place(s)),
                    },
                }
            }
            Expr::Field(f) if self.static_of(&f.object, &f.field.text).is_some() => {
                let s = self.static_of(&f.object, &f.field.text).expect("checked");
                Some(self.static_place(s))
            }
            Expr::Field(f) => match self.type_of(&f.object)? {
                Some(JTy::Agg(id)) => {
                    let base = self.addr_of(&f.object)?;
                    Some(self.field_place(base, id, &f.field.text, f.field.span)?)
                }
                Some(JTy::Obj(id)) => {
                    let (obj, _) = self.expr(&f.object, None)?;
                    Some(self.obj_field_place(obj, id, &f.field.text, f.field.span)?)
                }
                _ => None,
            },
            Expr::This(_) => match (self.this, self.agg) {
                (Some(this), Some(id)) => Some(aggs::Place { addr: this, ty: JTy::Agg(id), mem: Ty::Ptr }),
                _ => None,
            },
            _ => None,
        })
    }

    /// The address of a struct or record value: its own storage when `e`
    /// names one (so a method changes it), else a temporary.
    fn addr_of(&mut self, e: &Expr) -> R<Reg> {
        match self.try_place(e)? {
            Some(p) => Ok(p.addr),
            None => Ok(self.expr(e, None)?.0),
        }
    }

    /// The type `new T(...)` builds.
    fn new_target(&mut self, n: &juxc_ast::NewObjectExpr) -> R<JTy> {
        let name = n.class_name.segments.last().map(|s| s.text.as_str()).unwrap_or("");
        let plain = n.generic_args.is_empty() && n.anonymous_body.is_none();
        match (self.lw.agg_ids.get(name), self.lw.class_ids.get(name)) {
            (Some(&id), _) if plain => Ok(JTy::Agg(id)),
            (_, Some(&id)) if plain && self.lw.classes[id as usize].ok() => Ok(JTy::Obj(id)),
            _ => self.skip(n.span, "this `new`"),
        }
    }

    /// What call `c` reaches.
    fn target<'e>(&mut self, c: &'e juxc_ast::CallExpr) -> R<Target<'e>> {
        match &*c.callee {
            Expr::Path(p) if p.segments.len() == 1 => {
                let name = p.segments[0].text.clone();
                // A method of the enclosing struct or record wins.
                if let Some(id) = self.agg {
                    let own = self.lw.aggs[id as usize].methods.get(&name).cloned().unwrap_or_default();
                    if own.iter().any(|s| s.params.len() == c.args.len()) {
                        let sig = self.pick(own, &c.args, c.span, "this method")?;
                        if sig.this && self.this.is_none() {
                            return self.skip(c.span, "calling an instance method from a static one");
                        }
                        return Ok(Target::Func(sig));
                    }
                }
                // A method of the enclosing class or an ancestor, called on
                // `this` (or a static one).
                if let Some(id) = self.cls {
                    let own: Vec<_> = self.lw.class_methods(id, &name).into_iter().map(|(_, m)| m).collect();
                    if own.iter().any(|m| m.sig.params.len() == c.args.len()) {
                        let sig = self.pick_meth(ifaces::Recv::Class(id), own, &c.args, c.span, true)?;
                        if sig.this && self.this.is_none() {
                            return self.skip(c.span, "calling an instance method from a static one");
                        }
                        return Ok(Target::Func(sig));
                    }
                }
                // A method of the enclosing interface, from a `default` or
                // `static` method.
                if let Some(id) = self.iface {
                    let own = self.lw.iface_methods(id, &name);
                    if own.iter().any(|m| m.sig.params.len() == c.args.len()) {
                        let sig = self.pick_meth(ifaces::Recv::Iface(id), own, &c.args, c.span, true)?;
                        if sig.this && self.this.is_none() {
                            return self.skip(c.span, "calling an instance method from a static one");
                        }
                        return Ok(Target::Func(sig));
                    }
                }
                let cands = self.lw.fns.get(&name).cloned().unwrap_or_default();
                let what = format!("calling `{name}` (only functions of this program are callable so far)");
                Ok(Target::Func(self.pick(cands, &c.args, c.span, &what)?))
            }
            Expr::Field(f) => {
                let method = f.field.text.clone();
                // `super.method(...)`: the parent's method, called directly.
                if let Expr::Super(sp) = &*f.object {
                    let parent = self.cls.and_then(|id| self.lw.classes[id as usize].parent);
                    let (Some(p), Some(_)) = (parent, self.this) else {
                        return self.skip(*sp, "`super` here");
                    };
                    let cands = self.lw.class_methods(p, &method).into_iter().map(|(_, m)| m).collect();
                    let sig = self.pick_meth(ifaces::Recv::Class(p), cands, &c.args, c.span, false)?;
                    return Ok(Target::ObjMethod(sig, &f.object));
                }
                // `Type.method(...)`: a static method.
                if let Expr::Path(p) = &*f.object {
                    let tname = &p.segments[0].text;
                    if p.segments.len() == 1 && self.lookup(tname).is_none() && self.this_field_ty(tname).is_none() {
                        if let Some(&id) = self.lw.agg_ids.get(tname.as_str()) {
                            let cands: Vec<Sig> = self.lw.aggs[id as usize]
                                .methods
                                .get(&method)
                                .map(|v| v.iter().filter(|s| !s.this).cloned().collect())
                                .unwrap_or_default();
                            let what = format!("`{tname}.{method}` here");
                            return Ok(Target::Func(self.pick(cands, &c.args, c.span, &what)?));
                        }
                        if let Some(&id) = self.lw.class_ids.get(tname.as_str()) {
                            let cands: Vec<_> =
                                self.lw.class_methods(id, &method).into_iter().map(|(_, m)| m).filter(|m| !m.sig.this).collect();
                            return Ok(Target::Func(self.pick_meth(ifaces::Recv::Class(id), cands, &c.args, c.span, false)?));
                        }
                        if let Some(&id) = self.lw.iface_ids.get(tname.as_str()) {
                            let cands: Vec<_> = self.lw.iface_methods(id, &method).into_iter().filter(|m| !m.sig.this).collect();
                            return Ok(Target::Func(self.pick_meth(ifaces::Recv::Iface(id), cands, &c.args, c.span, false)?));
                        }
                    }
                }
                let id = match self.type_of(&f.object)? {
                    Some(JTy::Agg(id)) => id,
                    Some(JTy::Obj(cid)) => {
                        let cands: Vec<_> =
                            self.lw.class_methods(cid, &method).into_iter().map(|(_, m)| m).filter(|m| m.sig.this).collect();
                        let sig = self.pick_meth(ifaces::Recv::Class(cid), cands, &c.args, c.span, true)?;
                        return Ok(Target::ObjMethod(sig, &f.object));
                    }
                    Some(JTy::Iface(iid)) => {
                        let cands: Vec<_> = self.lw.iface_methods(iid, &method).into_iter().filter(|m| m.sig.this).collect();
                        let sig = self.pick_meth(ifaces::Recv::Iface(iid), cands, &c.args, c.span, true)?;
                        return Ok(Target::ObjMethod(sig, &f.object));
                    }
                    _ => return self.skip(c.span, "method calls on this type"),
                };
                let a = &self.lw.aggs[id as usize];
                let cands: Vec<Sig> = a.methods.get(&method).map(|v| v.iter().filter(|s| s.this).cloned().collect()).unwrap_or_default();
                if !cands.is_empty() {
                    let what = format!("`{method}` with these arguments");
                    return Ok(Target::Method(self.pick(cands, &c.args, c.span, &what)?, &f.object));
                }
                if a.is_record() && method == "with" {
                    return Ok(Target::With(id, &f.object));
                }
                let what = format!("`{method}` on `{}`", a.name);
                self.skip(c.span, &what)
            }
            other => self.skip(other.span(), "calling this"),
        }
    }
}

/// `<<` shifts left; `>>` is arithmetic on signed types, logical on unsigned.
fn shift_op(op: BinaryOp, t: JTy) -> BinOp {
    match op {
        BinaryOp::Shl | BinaryOp::WrapShl => BinOp::Shl,
        _ if t.is_signed() => BinOp::Sar,
        _ => BinOp::Shr,
    }
}

fn path_expr(id: &Ident) -> Expr {
    Expr::Path(QualifiedName { segments: vec![id.clone()], span: id.span })
}
