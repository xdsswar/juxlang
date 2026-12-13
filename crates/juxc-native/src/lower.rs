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

mod consts;

use std::collections::HashMap;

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
            JTy::Str => Ty::Ptr,
        }
    }

    fn is_int(self) -> bool {
        !matches!(self, JTy::Bool | JTy::Char | JTy::Str)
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
    fn code(self) -> &'static str {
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
        }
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
    let mut lw =
        Lowerer { module: juxc_sys::new_module(), fns: HashMap::new(), consts: HashMap::new(), diags: Vec::new(), sources };
    let user: Vec<&CompilationUnit> = units[user_start.min(units.len())..].iter().filter(|u| !u.is_external).collect();

    // Signatures first, so calls resolve in any order.
    let mut bodies: Vec<(&FnDecl, Sig)> = Vec::new();
    for unit in &user {
        for item in &unit.items {
            match item {
                TopLevelDecl::Function(f) => {
                    if let Ok(sig) = lw.signature(f) {
                        bodies.push((f, sig));
                    }
                }
                TopLevelDecl::Class(d) => lw.unsupported(d.span, "classes"),
                TopLevelDecl::Enum(d) => lw.unsupported(d.span, "enums"),
                TopLevelDecl::Record(d) => lw.unsupported(d.span, "records"),
                TopLevelDecl::Interface(d) => lw.unsupported(d.span, "interfaces"),
                TopLevelDecl::Annotation(d) => lw.unsupported(d.span, "annotation types"),
                TopLevelDecl::TypeAlias(d) => lw.unsupported(d.span, "type aliases"),
                TopLevelDecl::Const(d) => {
                    lw.consts.insert(d.name.text.clone(), ConstState::Pending(d));
                }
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

    // Fold every constant, so a bad one is reported even when unused.
    let names: Vec<String> = lw.consts.keys().cloned().collect();
    for name in names {
        let _ = lw.constant(&name);
    }

    let main = lw.fns.get("main").and_then(|v| v.iter().find(|s| s.params.is_empty())).cloned();
    for (f, sig) in &bodies {
        lw.function(f, sig);
    }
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

struct Lowerer<'s> {
    module: Module,
    fns: HashMap<String, Vec<Sig>>,
    consts: HashMap<String, ConstState<'s>>,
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
        let plain = t.generic_args.is_empty()
            && !t.nullable
            && t.array_shape.is_none()
            && t.fn_shape.is_none()
            && t.ptr_depth == 0
            && t.name.segments.len() == 1;
        let name = t.name.segments.last().map(|s| s.text.as_str()).unwrap_or("");
        match JTy::from_name(name).filter(|_| plain) {
            Some(jt) => Ok(jt),
            None => {
                self.unsupported(t.span, &format!("the type `{}`", type_text(t)));
                Err(Skip)
            }
        }
    }

    fn signature(&mut self, f: &FnDecl) -> R<Sig> {
        if f.body.is_none() {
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
        Ok(Sig { symbol: format!("jux${}", f.name.text), params, ret })
    }

    fn function(&mut self, f: &FnDecl, sig: &Sig) {
        let b = FunctionBuilder::new(&sig.symbol, sig.params.iter().map(|p| p.lir()).collect(), sig.ret.map(JTy::lir));
        let mut cx = FnCx { lw: self, b, scopes: vec![HashMap::new()], loops: Vec::new(), ret: sig.ret, hint: f.span };
        for (i, p) in f.params.iter().enumerate() {
            let slot = cx.b.alloca(8);
            let v = cx.b.param(i);
            cx.b.store(Ty::I64, slot, v);
            cx.scopes[0].insert(p.name.text.clone(), Local { addr: slot, ty: sig.params[i] });
        }
        let body = f.body.as_ref().expect("checked in signature");
        if cx.block(body).is_ok() {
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
                let local = self.place(&a.target)?;
                let val = match a.op {
                    None => self.expr(&a.value, Some(local.ty))?.0,
                    Some(op) => {
                        let cur = self.b.load(Ty::I64, local.addr);
                        let (rhs, _) = self.expr(&a.value, Some(local.ty))?;
                        self.binary_values(op, cur, rhs, local.ty, a.span)?
                    }
                };
                self.b.store(Ty::I64, local.addr, val);
                Ok(())
            }
            Stmt::Return(v, span) => {
                self.hint = *span;
                match (v, self.ret) {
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
            Stmt::SuperCall(_, sp) => self.skip(*sp, "constructors"),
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
        for p in merged {
            match p {
                Piece::Lit(s) => {
                    let d = self.msg(&s);
                    let r = self.b.data_addr(d);
                    self.b.call(Callee::Func(juxc_sys::WRITE_STR.into()), vec![r], None);
                }
                Piece::Val(e) => {
                    let (r, t) = self.expr(&e, None)?;
                    let f = match t {
                        JTy::Str => juxc_sys::WRITE_STR,
                        JTy::Bool => juxc_sys::WRITE_BOOL,
                        JTy::Char => juxc_sys::WRITE_CHAR,
                        t if t.is_signed() => juxc_sys::WRITE_I64,
                        _ => juxc_sys::WRITE_U64,
                    };
                    self.b.call(Callee::Func(f.into()), vec![r], None);
                }
            }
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
            Expr::Path(p) if p.segments.len() == 1 && self.lookup(&p.segments[0].text).is_none() => {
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
            Expr::Literal(Literal::Char(_)) => Some(JTy::Char),
            Expr::Literal(Literal::String(_)) | Expr::InterpString(_) => Some(JTy::Str),
            Expr::Path(p) if p.segments.len() == 1 => match self.lookup(&p.segments[0].text) {
                Some(l) => Some(l.ty),
                None => match self.lw.constant(&p.segments[0].text) {
                    Some(c) => Some(c?.1),
                    None => return self.skip(p.span, &format!("the name `{}` here", p.segments[0].text)),
                },
            },
            Expr::Call(c) => {
                let sig = self.resolve_call(c)?;
                match sig.ret {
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
            Expr::Literal(Literal::Char(c)) => (self.b.konst(*c as i64), JTy::Char),
            Expr::Literal(Literal::String(s)) => {
                let d = self.msg(s);
                (self.b.data_addr(d), JTy::Str)
            }
            Expr::Path(p) if p.segments.len() == 1 => {
                match self.lookup(&p.segments[0].text) {
                    Some(l) => (self.b.load(Ty::I64, l.addr), l.ty),
                    None => match self.lw.constant(&p.segments[0].text) {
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
                    },
                }
            }
            Expr::Call(c) => {
                if self.print_call(e).is_some() {
                    return self.skip(c.span, "`print` used as a value");
                }
                let sig = self.resolve_call(c)?;
                let mut args = Vec::new();
                for (a, p) in c.args.iter().zip(&sig.params) {
                    args.push(self.expr(a, Some(*p))?.0);
                }
                let r = self.b.call(Callee::Func(sig.symbol.clone()), args, sig.ret.map(JTy::lir));
                return Ok(r.zip(sig.ret));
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
                    if t == JTy::Str {
                        return self.skip(b.span, "comparing strings");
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
                let local = self.place(&i.target)?;
                if !local.ty.is_int() {
                    return self.skip(i.span, "`++`/`--` on this type");
                }
                let old = self.b.load(Ty::I64, local.addr);
                let one = self.b.konst(1);
                let op = if i.is_inc { BinaryOp::Add } else { BinaryOp::Sub };
                let new = self.binary_values(op, old, one, local.ty, i.span)?;
                self.b.store(Ty::I64, local.addr, new);
                (if i.is_prefix { new } else { old }, local.ty)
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

    /// The local an assignment, `++` or `--` writes.
    fn place(&mut self, target: &Expr) -> R<Local> {
        match target {
            Expr::Path(p) if p.segments.len() == 1 => match self.lookup(&p.segments[0].text) {
                Some(l) => Ok(l),
                None => self.skip(p.span, &format!("assigning to `{}`", p.segments[0].text)),
            },
            _ => self.skip(target.span(), "assigning to fields, elements or through pointers"),
        }
    }

    /// The program function a call reaches: by name and argument count, then
    /// by exact argument types among overloads.
    fn resolve_call(&mut self, c: &juxc_ast::CallExpr) -> R<Sig> {
        let name = match &*c.callee {
            Expr::Path(p) if p.segments.len() == 1 => p.segments[0].text.clone(),
            other => return self.skip(other.span(), "method calls and calls of qualified names"),
        };
        let cands: Vec<Sig> = self
            .lw
            .fns
            .get(&name)
            .map(|v| v.iter().filter(|s| s.params.len() == c.args.len()).cloned().collect())
            .unwrap_or_default();
        match cands.len() {
            0 => self.skip(c.span, &format!("calling `{name}` (only functions of this program are callable in phase 1)")),
            1 => Ok(cands.into_iter().next().unwrap()),
            _ => {
                let mut types = Vec::new();
                for a in &c.args {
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
