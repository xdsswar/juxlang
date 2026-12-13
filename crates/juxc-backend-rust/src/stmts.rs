//! Statement-level lowering — blocks, var decls, control flow, assignment.
//!
//! Split out from `lib.rs` during the action-focused module
//! reorganization. Behavior is identical to the original methods.

use juxc_ast::{
    AssignStmt, Block, ElseBranch, Expr, ForEachStmt, IfStmt, Literal, Stmt, VarDecl, WhileStmt,
};
use juxc_source::Span;
use juxc_tycheck::Ty;

use crate::exprs::expr_span_of;
use crate::RustEmitter;
use juxc_lex::to_rust_ident;

/// True when `e` is the AST `null` literal — used to decide
/// whether a value flowing into a nullable slot needs the
/// `Some(...)` wrap or is already `None`.
pub(crate) fn is_null_literal(e: &Expr) -> bool {
    matches!(e, Expr::Literal(Literal::Null))
}

/// True when the loop body somewhere consumes `name` — uses it in
/// a position that needs an OWNED `T` rather than just a `&T`.
/// Drives the for-each lowering: when this returns `false`, we
/// can iterate by reference and skip the per-iteration clone.
///
/// Considered "moves":
/// - `var y = x;` (the init is exactly `Path(x)`)
/// - `f(x)`, `obj.method(x)`, `new T(x)` — fn / method / ctor arg
/// - `return x;`
/// - `obj.field = x;` — assign rhs
/// - `super(x);` — super-constructor arg
/// - `x as T` — cast operand (cast consumes the value)
/// - Inside an array literal: `[x, ...]`
///
/// NOT considered moves:
/// - `x.method()`, `x.field` — read through borrow
/// - `x == y`, `x != y` — comparisons borrow
/// - `format!`/`println!` args — borrow via `Display`
/// - `if (x)` / `while (x)` — bool conditions borrow
///
/// The walker is conservative: any uncertainty returns `true` so
/// the loop falls back to the clone form, which always compiles.
fn body_moves_path(block: &Block, name: &str) -> bool {
    for stmt in &block.statements {
        if stmt_moves_path(stmt, name) {
            return true;
        }
    }
    false
}

fn stmt_moves_path(stmt: &Stmt, name: &str) -> bool {
    match stmt {
        // `if cfg` never reaches the backend: the driver's cfg pass replaced it.
        Stmt::IfCfg(_) => false,
        Stmt::Labeled { stmt, .. } => stmt_moves_path(stmt, name),
        Stmt::Expr(e) => expr_moves_path_at_top(e, name),
        Stmt::VarDecl(v) => v
            .init
            .as_ref()
            .is_some_and(|e| is_path_named(e, name) || expr_moves_path_at_top(e, name)),
        Stmt::Return(opt, _) => opt
            .as_ref()
            .is_some_and(|e| is_path_named(e, name) || expr_moves_path_at_top(e, name)),
        // A yielded value leaves for the consumer, as a returned one does.
        Stmt::Yield(e, _) => is_path_named(e, name) || expr_moves_path_at_top(e, name),
        Stmt::Assign(a) => {
            is_path_named(&a.value, name)
                || expr_moves_path_at_top(&a.value, name)
                || expr_moves_path_at_top(&a.target, name)
        }
        Stmt::If(s) => {
            expr_moves_path_at_top(&s.condition, name)
                || body_moves_path(&s.then_block, name)
                || else_branch_moves_path(s.else_branch.as_deref(), name)
        }
        Stmt::While(s) => {
            expr_moves_path_at_top(&s.condition, name) || body_moves_path(&s.body, name)
        }
        Stmt::DoWhile(s) => {
            body_moves_path(&s.body, name) || expr_moves_path_at_top(&s.condition, name)
        }
        Stmt::ForEach(s) => {
            // A nested for-each that consumes the outer var
            // (`for y in xs` where xs shadows our name) is a move.
            // The shadowing case — same-named inner loop var —
            // can't appear in well-formed Jux source because the
            // resolver would see two scopes; if it does we
            // conservatively report a move.
            is_path_named(&s.iter, name)
                || expr_moves_path_at_top(&s.iter, name)
                || body_moves_path(&s.body, name)
        }
        Stmt::ForC(f) => body_moves_path(&f.body, name),
        Stmt::SuperCall(args, _) => args
            .iter()
            .any(|a| is_path_named(a, name) || expr_moves_path_at_top(a, name)),
        Stmt::Throw(e, _) => is_path_named(e, name) || expr_moves_path_at_top(e, name),
        Stmt::Try(t) => {
            if body_moves_path(&t.body, name) {
                return true;
            }
            for c in &t.catches {
                if body_moves_path(&c.body, name) {
                    return true;
                }
            }
            if let Some(fin) = &t.finally {
                if body_moves_path(fin, name) {
                    return true;
                }
            }
            false
        }
        Stmt::Block(b) | Stmt::Unsafe(b) => body_moves_path(b, name),
        Stmt::Break(..) | Stmt::Continue(..) => false,
    }
}

fn else_branch_moves_path(branch: Option<&ElseBranch>, name: &str) -> bool {
    let mut cursor = branch;
    while let Some(b) = cursor {
        match b {
            ElseBranch::If(inner) => {
                if expr_moves_path_at_top(&inner.condition, name)
                    || body_moves_path(&inner.then_block, name)
                {
                    return true;
                }
                cursor = inner.else_branch.as_deref();
            }
            ElseBranch::Block(block) => {
                return body_moves_path(block, name);
            }
        }
    }
    false
}

/// True iff `e` is exactly `Path(name)` — a bare reference to the
/// loop variable. Used at consume sites (var-decl init, return
/// value, assign rhs, call args) to detect "the whole expression
/// IS the loop var".
fn is_path_named(e: &Expr, name: &str) -> bool {
    match e {
        Expr::Path(qn) => qn.segments.len() == 1 && qn.segments[0].text == name,
        _ => false,
    }
}

/// Recursive walker for "does this expression contain a consume
/// site for `name`?" Distinct from `is_path_named` — this walks
/// into sub-expressions looking for fn-call args, ctor args, etc.
/// that consume the loop var. Returns false for borrow-shaped
/// uses (`.method()`, `==`, format args) so the caller can
/// safely emit `for x in &xs`.
fn expr_moves_path_at_top(e: &Expr, name: &str) -> bool {
    match e {
        // `out <place>` borrows the place (`&mut`), it does not move it.
        Expr::Out(_, _) => false,
        // `typeof` never evaluates its operand — nothing moves.
        Expr::TypeOf(..) => false,
        // Tuple literal: each element is a by-value consume site,
        // same as a call argument.
        Expr::TupleLit(elems, _) => elems
            .iter()
            .any(|el| is_path_named(el, name) || expr_moves_path_at_top(el, name)),
        // Try-expression: the closure captures by reference (the
        // catch_unwind body), so treat reads conservatively as moves
        // only when the body's own statements move them.
        Expr::ErrorProp(inner, _) => expr_moves_path_at_top(inner, name),
        Expr::TryExpr(t) => {
            body_moves_path(&t.body, name)
                || t.catches.iter().any(|c| body_moves_path(&c.body, name))
        }
        // Function / method call: each arg is a consume site
        // (passes by value). Method receivers (`x.method()`)
        // borrow via auto-deref, so we walk the callee for nested
        // consume shapes but don't treat the receiver itself as
        // moved.
        //
        // **Exception** — the builtin `print(...)` lowers to
        // `println!(...)` which borrows its args via `Display`,
        // so a bare path arg here doesn't move. The recognition
        // mirrors `emit_call`'s `print` dispatch: single-segment
        // path named `print`.
        Expr::Call(c) => {
            let is_print_builtin = matches!(
                &*c.callee,
                Expr::Path(qn) if qn.segments.len() == 1 && qn.segments[0].text == "print",
            );
            if is_print_builtin {
                // Args of `print` borrow; only walk for nested
                // consume shapes inside complex sub-expressions.
                return c.args.iter().any(|a| expr_moves_path_at_top(a, name));
            }
            for arg in &c.args {
                if is_path_named(arg, name) || expr_moves_path_at_top(arg, name) {
                    return true;
                }
            }
            // Walk callee for nested calls (`f(g(x))`).
            expr_moves_path_at_top(&c.callee, name)
        }
        Expr::NewObject(n) => n
            .args
            .iter()
            .any(|a| is_path_named(a, name) || expr_moves_path_at_top(a, name)),
        Expr::NewArray(n) => {
            expr_moves_path_at_top(&n.size, name)
                || n.inner_sizes
                    .iter()
                    .any(|s| expr_moves_path_at_top(s, name))
        }
        Expr::NewArrayLit(n) => n
            .elements
            .iter()
            .any(|el| is_path_named(el, name) || expr_moves_path_at_top(el, name)),
        Expr::Cast(c) => is_path_named(&c.value, name) || expr_moves_path_at_top(&c.value, name),
        Expr::NotNullAssert(inner, _) | Expr::Throw(inner, _) => {
            is_path_named(inner, name) || expr_moves_path_at_top(inner, name)
        }
        Expr::TypeTest(t) => expr_moves_path_at_top(&t.value, name),
        Expr::Binary(b) => {
            // String concat (`+` with a string operand) emits as
            // `format!` which borrows — no move. Other binaries
            // are arithmetic/comparison which also borrow for
            // `String`/user types via the trait method. So walk
            // for nested calls but don't treat top-level
            // operands as moves.
            expr_moves_path_at_top(&b.left, name) || expr_moves_path_at_top(&b.right, name)
        }
        Expr::Unary(u) => expr_moves_path_at_top(&u.operand, name),
        Expr::Range(r) => {
            expr_moves_path_at_top(&r.start, name) || expr_moves_path_at_top(&r.end, name)
        }
        Expr::Index(i) => {
            expr_moves_path_at_top(&i.array, name) || expr_moves_path_at_top(&i.index, name)
        }
        Expr::Field(f) => expr_moves_path_at_top(&f.object, name),
        // `++place` / `place++` steps a numeric place in situ — the
        // place itself isn't moved, but the loop var may appear in a
        // hoisted index/receiver, so flow the analysis into the target.
        Expr::IncDec(i) => expr_moves_path_at_top(&i.target, name),
        Expr::InterpString(s) => s.segments.iter().any(|seg| match seg {
            // Bare-ident interp is a borrow (Display); no move.
            juxc_ast::InterpSegment::Literal(_) | juxc_ast::InterpSegment::Bare(_) => false,
            juxc_ast::InterpSegment::Expr(inner) => expr_moves_path_at_top(inner, name),
        }),
        Expr::Switch(s) => {
            if expr_moves_path_at_top(&s.scrutinee, name) {
                return true;
            }
            for arm in &s.arms {
                if let Some(g) = &arm.guard {
                    if expr_moves_path_at_top(g, name) {
                        return true;
                    }
                }
                let arm_moves = match &arm.body {
                    juxc_ast::SwitchBody::Expr(e) => {
                        is_path_named(e, name) || expr_moves_path_at_top(e, name)
                    }
                    juxc_ast::SwitchBody::Block(b) => body_moves_path(b, name),
                };
                if arm_moves {
                    return true;
                }
            }
            false
        }
        Expr::Elvis(e) => {
            // Both sides of elvis are value-consuming via
            // `.unwrap_or(...)`, so a bare `Path(name)` on
            // either side is a move.
            is_path_named(&e.value, name)
                || expr_moves_path_at_top(&e.value, name)
                || is_path_named(&e.fallback, name)
                || expr_moves_path_at_top(&e.fallback, name)
        }
        Expr::Lambda(l) => match &l.body {
            // A lambda captures by value (the emitter wraps in
            // `move`), so any read of the loop var inside the
            // body is a move-capture.
            juxc_ast::LambdaBody::Expr(e) => {
                is_path_named(e, name) || expr_moves_path_at_top(e, name)
            }
            juxc_ast::LambdaBody::Block(b) => body_moves_path(b, name),
        },
        Expr::SizeOf(s) => expr_moves_path_at_top(&s.operand, name),
        Expr::Literal(_) | Expr::Path(_) | Expr::This(_) | Expr::Super(_) => false,
        // Method reference is a static expression — no sub-paths
        // referring to the loop variable.
        Expr::MethodRef(_) => false,
        // Ternary: both branches are value-consuming positions
        // (the surrounding context picks one). A bare `Path(name)`
        // on either side is a move.
        Expr::Ternary(t) => {
            expr_moves_path_at_top(&t.condition, name)
                || is_path_named(&t.then_branch, name)
                || expr_moves_path_at_top(&t.then_branch, name)
                || is_path_named(&t.else_branch, name)
                || expr_moves_path_at_top(&t.else_branch, name)
        }
        // `await expr` — the operand is the position that gets
        // evaluated, so any move semantics flow through it.
        Expr::Await(inner, _) => is_path_named(inner, name) || expr_moves_path_at_top(inner, name),
    }
}

impl RustEmitter {
    /// True iff the enclosing function's declared return type is
    /// `T?` (nullable) AND `expr` isn't itself a `null` literal —
    /// meaning the value flowing through `return …` is a `T`
    /// that needs the `Some(...)` lift to match the `Option<T>`
    /// declared return type.
    /// True when the function being emitted returns `T?` — the `Option<T>`
    /// shape every `return` in it has to produce.
    pub(crate) fn return_type_is_nullable(&self) -> bool {
        match &self.current_return_type {
            Some(juxc_ast::ReturnType::Type(t)) => t.nullable,
            Some(juxc_ast::ReturnType::AsyncType(t)) => t.nullable,
            _ => false,
        }
    }

    pub(crate) fn return_wants_some_wrap(&self, expr: &Expr) -> bool {
        let returns_nullable = self.return_type_is_nullable();
        // An expression that is *already* `Option`-shaped (`return
        // this.nullableField;`, `return maybeX();`, `return nullableLocal;`)
        // flows back unchanged — wrapping it would yield `Some(Some(...))`.
        returns_nullable && !is_null_literal(expr) && !self.expression_is_already_nullable(expr)
    }
}

/// Match the Kotlin-style null-smart-cast head: `name != null`
/// where `name` is a bare single-segment path. Returns
/// `Some(name)` when the shape matches, else `None`. Used by
/// `emit_if` to lower the canonical null-guard
/// (`if (x != null) { … }`) to Rust's `if let Some(x) = x`
/// pattern — inside the block, `x` is the unwrapped inner type.
///
/// Composite lvalues (`obj.field != null`, `arr[i] != null`) are
/// intentionally NOT matched here. Lowering them to `if let
/// Some(name) = obj.field` introduces a fresh binding `name`
/// without giving the user a way to write it — they'd have to
/// stash the result into a local anyway. A future smart-cast
/// pass can extend this.
fn match_simple_not_null_check(cond: &Expr) -> Option<&str> {
    match_null_comparison(cond, juxc_ast::BinaryOp::NotEq)
}

/// The names `cond` proves non-null when it evaluates to `outcome` (§7.10):
/// `x != null` when true, `x == null` when false, and through `&&` (true) or
/// `||` (false) the names on both sides, in source order.
pub(crate) fn null_tested_names<'e>(cond: &'e Expr, outcome: bool, out: &mut Vec<&'e str>) {
    match cond {
        Expr::Binary(b)
            if (b.op == juxc_ast::BinaryOp::And && outcome)
                || (b.op == juxc_ast::BinaryOp::Or && !outcome) =>
        {
            null_tested_names(&b.left, outcome, out);
            null_tested_names(&b.right, outcome, out);
        }
        _ => {
            let found = if outcome { match_simple_not_null_check(cond) } else { match_simple_null_check(cond) };
            out.extend(found);
        }
    }
}

/// `x == null` / `null == x`, with `x` a bare identifier. The mirror of
/// [`match_simple_not_null_check`]; it proves the binding non-null on the
/// other side of the branch (§7.10).
fn match_simple_null_check(cond: &Expr) -> Option<&str> {
    match_null_comparison(cond, juxc_ast::BinaryOp::Eq)
}

/// The shape behind both: `x <op> null` or `null <op> x`, where the non-null
/// side is a bare identifier (single-segment path) and the other side is the
/// `null` literal.
fn match_null_comparison(cond: &Expr, want: juxc_ast::BinaryOp) -> Option<&str> {
    let Expr::Binary(b) = cond else { return None };
    if b.op != want {
        return None;
    }
    let target = match (&*b.left, &*b.right) {
        (Expr::Literal(Literal::Null), other) => other,
        (other, Expr::Literal(Literal::Null)) => other,
        _ => return None,
    };
    match target {
        Expr::Path(qn) if qn.segments.len() == 1 => Some(qn.segments[0].text.as_str()),
        _ => None,
    }
}

/// One active loop-control threading channel (O2). A `try` statement
/// whose body (or catch arms) contains a `break`/`continue` targeting a
/// loop OUTSIDE the try can't emit it directly — the body lowers inside
/// a `catch_unwind` closure (E0267) and the catch arms inside the
/// `'__jux_catch` labeled dispatch block (E0695). Instead the escape
/// records a code in a `u8` flag local, exits its enclosing construct,
/// and the try machinery re-issues the real `break`/`continue` AFTER
/// `finally` ran (matching Java's "finally before loop control" order).
pub(crate) struct TryLoopCtl {
    /// The flag local's name — `__jux_loopctl_<stack-depth>`, unique
    /// among the channels active at any given emission point.
    pub(crate) flag: String,
    /// Channel storage shape. Sync tries use a plain `u8` local (the
    /// `catch_unwind` closure captures it by reference). ASYNC tries
    /// capture by `move`, so the flag is an `Arc<AtomicU8>` instead —
    /// a `_body`-suffixed clone moves into the `async move` block
    /// while the original stays out for the catch arms and the
    /// post-`finally` dispatch. `Arc`, not `Rc<Cell>`: spawned futures
    /// must stay `Send` (O9).
    pub(crate) is_async: bool,
    /// `loop_emit_depth` recorded when the try began. A
    /// `break`/`continue` intercepts only when emitted at this SAME
    /// depth — one emitted inside a loop nested within the try binds
    /// that inner loop and passes through untouched.
    pub(crate) base_depth: usize,
    /// Whether the try's closure threads a return value (`Option<T>`
    /// carrier) — picks `return None;` vs `return;` for the
    /// body-region escape.
    pub(crate) closure_has_ret: bool,
    /// Where emission currently sits relative to this try's machinery —
    /// decides the escape's replacement text (or none).
    pub(crate) region: LoopCtlRegion,
    /// Distinct escapes seen so far, in first-encounter order. The
    /// flag code for an escape is its index + 1 (0 = "no escape").
    /// Each entry is `(is_break, optional label)`.
    pub(crate) escapes: Vec<(bool, Option<String>)>,
}

/// Emission region for a [`TryLoopCtl`] channel.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum LoopCtlRegion {
    /// Inside the try body's `catch_unwind` closure — escape via
    /// `{ flag = N; return …; }`.
    Body,
    /// Inside a catch arm (the `'__jux_catch` dispatch block) —
    /// escape via `{ flag = N; break '__jux_catch; }`.
    Catch,
    /// Inside a PROTECTED catch body: the arm's own `catch_unwind`
    /// closure, used when the try has a `finally` so a throw from the
    /// body still runs it first. Escape via `{ flag = N; return …; }`
    /// like the try body, but through the channel's original flag
    /// (the closure runs outside any `async move` block).
    CatchClosure,
    /// Machinery / `finally` — no interception by this channel
    /// (an enclosing channel may still apply).
    Off,
}

/// True when a `try` statement needs an O2 loop-control channel: its
/// body or a catch arm contains a `break`/`continue` that targets a
/// loop OUTSIDE the try. The walker descends statement forms that emit
/// inline (if/else, labeled, unsafe, switch arms, and nested `try`
/// including its finally — all of those land inside the outer closure)
/// but STOPS at loops: an escape inside a nested loop binds that loop,
/// which lives inside the closure too. The try's OWN finally is
/// excluded — it emits outside the closure, where plain loop control
/// is already legal.
pub(crate) fn try_needs_loopctl(t: &juxc_ast::TryStmt) -> bool {
    block_has_loop_escape(&t.body) || t.catches.iter().any(|c| block_has_loop_escape(&c.body))
}

fn block_has_loop_escape(b: &juxc_ast::Block) -> bool {
    b.statements.iter().any(stmt_has_loop_escape)
}

fn stmt_has_loop_escape(s: &Stmt) -> bool {
    match s {
        Stmt::Break(..) | Stmt::Continue(..) => true,
        Stmt::If(i) => {
            if block_has_loop_escape(&i.then_block) {
                return true;
            }
            let mut cursor = i.else_branch.as_deref();
            while let Some(branch) = cursor {
                match branch {
                    juxc_ast::ElseBranch::If(inner) => {
                        if block_has_loop_escape(&inner.then_block) {
                            return true;
                        }
                        cursor = inner.else_branch.as_deref();
                    }
                    juxc_ast::ElseBranch::Block(b) => return block_has_loop_escape(b),
                }
            }
            false
        }
        // Loops swallow their own escapes — don't descend.
        Stmt::While(_) | Stmt::DoWhile(_) | Stmt::ForEach(_) | Stmt::ForC(_) => false,
        Stmt::Labeled { stmt, .. } => stmt_has_loop_escape(stmt),
        // A nested try emits ENTIRELY inside the outer closure — its
        // body, catch arms, and finally all need the outer channel
        // when they escape (the nested machinery threads through its
        // own channel first, then its dispatch re-escapes outward).
        Stmt::Try(t) => {
            block_has_loop_escape(&t.body)
                || t.catches.iter().any(|c| block_has_loop_escape(&c.body))
                || t.finally
                    .as_ref()
                    .map(block_has_loop_escape)
                    .unwrap_or(false)
        }
        Stmt::Block(b) | Stmt::Unsafe(b) => block_has_loop_escape(b),
        Stmt::Expr(juxc_ast::Expr::Switch(sw)) => sw.arms.iter().any(|arm| match &arm.body {
            juxc_ast::SwitchBody::Block(b) => block_has_loop_escape(b),
            juxc_ast::SwitchBody::Expr(_) => false,
        }),
        _ => false,
    }
}

impl RustEmitter {
    /// Emit the body of a block — statements one per line, each indented.
    /// The enclosing `{ … }` is emitted by the caller so we can match
    /// either a function body or a nested block.
    ///
    /// **Indent contract.** Callers must `indent_inc()` *before* invoking
    /// this method (and `indent_dec()` after) so the writer's current
    /// depth matches the body depth — this method then emits a leading
    /// `emit_indent()` per statement and delegates to [`Self::emit_stmt`]
    /// for the statement text itself.
    pub(crate) fn emit_block_contents(&mut self, block: &Block) {
        // A block is a scope, and so is the narrowing inside it: a guard
        // clause makes a `T?` binding read as `T` for the REST OF THIS BLOCK
        // (§7.10) and no further. Snapshotting here is also right for the
        // locals the block declares -- they leave `nullable_locals` with the
        // block they were declared in.
        let outer_nullable = self.nullable_locals.clone();
        self.note_fixed_array_escapes(&block.statements);
        self.note_reassigned_vars(&block.statements);
        for stmt in &block.statements {
            // Per-statement source-map marker (only when `source` is
            // attached on the emitter — see `lower_with_source`).
            // Goes ahead of the leading indent so rustc errors on the
            // emitted Rust can scan up to find the nearest `.jux`
            // line/col.
            self.emit_source_marker(stmt_span(stmt));
            self.w.emit_indent();
            self.emit_stmt(stmt);
        }
        self.nullable_locals = outer_nullable;
    }

    /// Record every untyped `var x = init;` declared directly in `statements`
    /// that a later statement of the same block (its whole scope) assigns as
    /// a whole name (`x = ..`, `x *= ..`, `x++`), keyed by the declaration's
    /// span. Writing through the object (`x.field = ..`) does not count: the
    /// binding still holds the same object. Read by [`Self::emit_var_decl`].
    pub(crate) fn note_reassigned_vars(&mut self, statements: &[Stmt]) {
        for (i, stmt) in statements.iter().enumerate() {
            if let Stmt::VarDecl(v) = stmt {
                if v.ty.is_some() || v.init.is_none() {
                    continue;
                }
                let rest = Block { statements: statements[i + 1..].to_vec(), span: juxc_source::Span::DUMMY };
                let mut assigned = std::collections::HashSet::new();
                crate::analysis::collect_whole_name_reassigned(&rest, &mut assigned);
                if assigned.contains(&v.name.text) {
                    self.reassigned_var_decls.insert(v.span);
                }
            }
        }
    }

    /// Record, for every `T[N]` local declared directly in `statements`,
    /// whether a later statement in the same block (its whole scope) hands it
    /// to a `T[]` slot; such a local is stored runtime-sized (see
    /// `fixed_array_dynamic_decls`). Called for every block, a function body
    /// included.
    pub(crate) fn note_fixed_array_escapes(&mut self, statements: &[Stmt]) {
        for (i, stmt) in statements.iter().enumerate() {
            if let Stmt::VarDecl(v) = stmt {
                let fixed = v.ty.as_ref().and_then(|t| t.array_shape.as_ref()).is_some_and(|shape| {
                    shape.dims.iter().any(|d| matches!(d, juxc_ast::ArrayDim::Fixed(_)))
                });
                if fixed {
                    if let Some(dynamic) = self.fixed_array_escape(&v.name.text, &statements[i + 1..]) {
                        self.fixed_array_dynamic_decls.insert(v.span, dynamic);
                    }
                }
            }
        }
    }

    /// Whether the array local `name` flows into a runtime-sized array slot
    /// anywhere in `rest` (the statements after its declaration, nested ones
    /// included): passed as an argument to a `T[]` parameter, used to
    /// initialize or assign a `T[]` variable, or returned from a function
    /// declared to return `T[]`. The answer is, per dimension outermost
    /// first, whether that slot's dimension is runtime-sized; `None` when the
    /// array never leaves fixed-size slots.
    ///
    /// A fixed array and a runtime-sized one lower to different Rust storage
    /// (`[T; N]` and `Vec<T>`), and an array is a reference (§6.5.2): handing
    /// a copy to the `T[]` slot would make the callee's writes vanish. Storing
    /// the local runtime-sized from the start keeps one array under both
    /// names, and the language allows it: `T[N]` in a declaration constrains
    /// the length, it does not ask for fixed storage.
    fn fixed_array_escape(&self, name: &str, rest: &[Stmt]) -> Option<Vec<bool>> {
        fn dynamic_dims(t: &juxc_ast::TypeRef) -> Option<Vec<bool>> {
            let shape = t.array_shape.as_ref()?;
            let dims: Vec<bool> = shape.dims.iter().map(|d| matches!(d, juxc_ast::ArrayDim::Dynamic)).collect();
            dims.iter().any(|d| *d).then_some(dims)
        }
        let is_name = |e: &Expr| matches!(e, Expr::Path(qn) if qn.segments.len() == 1 && qn.segments[0].text == name);
        let return_dims = match &self.current_return_type {
            Some(juxc_ast::ReturnType::Type(t)) => dynamic_dims(t),
            _ => None,
        };
        let mut found: Option<Vec<bool>> = None;
        let scope = Block { statements: rest.to_vec(), span: Span::DUMMY };
        juxc_ast::visit::for_each_node(&scope, &mut |node| {
            if found.is_some() {
                return;
            }
            match node {
                juxc_ast::visit::Node::Expr(Expr::Call(c)) => {
                    for (i, arg) in c.args.iter().enumerate() {
                        if is_name(arg) {
                            if let Some(dims) = self.callee_param_type(&c.callee, i).as_ref().and_then(dynamic_dims) {
                                found = Some(dims);
                            }
                        }
                    }
                }
                juxc_ast::visit::Node::Stmt(Stmt::VarDecl(v)) if v.init.as_ref().is_some_and(is_name) => {
                    found = v.ty.as_ref().and_then(dynamic_dims);
                }
                juxc_ast::visit::Node::Stmt(Stmt::Assign(a)) if a.op.is_none() && is_name(&a.value) => {
                    if let Some(juxc_tycheck::Ty::Array { kind: juxc_tycheck::ArrayKind::Dynamic, .. }) =
                        self.expr_types.get(&expr_span_of(&a.target))
                    {
                        found = Some(vec![true]);
                    }
                }
                juxc_ast::visit::Node::Stmt(Stmt::Return(Some(e), _)) if is_name(e) => {
                    found = return_dims.clone();
                }
                _ => {}
            }
        });
        found
    }

    /// Emit a single statement. The writer's current indent level is
    /// the statement's depth — the caller is responsible for emitting
    /// the leading indent before the statement text starts (via
    /// [`Writer::emit_indent`]), and for bumping the writer's level
    /// when nested blocks need to land one deeper.
    pub(crate) fn emit_stmt(&mut self, stmt: &Stmt) {
        // A `while` refinement (§T.6.5) ends at the first statement that
        // assigns the name: before it, or after a direct `x = e;` whose `e`
        // still reads the value. Mirrors the checker's `check_stmt`.
        if !self.loop_narrowed.is_empty() {
            let assigned = juxc_tycheck::assigned::names_assigned_in_stmt(stmt);
            let direct = juxc_tycheck::assigned::direct_assign_target(stmt);
            let ending: Vec<String> =
                self.loop_narrowed.iter().filter(|n| assigned.contains(*n)).cloned().collect();
            let (after, before): (Vec<String>, Vec<String>) =
                ending.into_iter().partition(|n| direct.as_deref() == Some(n.as_str()));
            for name in before.iter().chain(after.iter()) {
                self.end_loop_narrowing(name);
            }
            // `cur = cur.next;`: the target is the `Option` again, but the
            // value was proved present, so its reads of `cur` become `cur!!`.
            if let (Stmt::Assign(a), false) = (stmt, after.is_empty()) {
                let mut value = a.value.clone();
                assert_present_reads(&mut value, &after);
                let rewritten = AssignStmt { value, ..a.clone() };
                self.emit_stmt_scoped(&Stmt::Assign(rewritten));
                return;
            }
            self.emit_stmt_scoped(stmt);
            return;
        }
        self.emit_stmt_scoped(stmt);
    }

    /// Drop a `while` refinement: reads of `name` see the `Option` again.
    fn end_loop_narrowing(&mut self, name: &str) {
        self.loop_narrowed.retain(|n| n != name);
        self.expr_narrowed.retain(|n| n != name);
    }

    fn emit_stmt_scoped(&mut self, stmt: &Stmt) {
        // Which collection handles this statement borrows twice over, so the
        // call emitter knows where its scoping wrapper is needed and where it
        // would do harm. Saved and restored because a nested statement
        // (an `if` body, a loop body) computes its own.
        let conflicts = self.handle_conflicts_in(stmt);
        let prev_conflicts = std::mem::replace(&mut self.handle_conflict_receivers, conflicts);
        self.emit_stmt_inner(stmt);
        self.handle_conflict_receivers = prev_conflicts;
    }

    /// The receiver places this statement calls into a collection handle
    /// more than once, with at least one of those calls mutating.
    ///
    /// Only the statement's OWN expressions count. A nested block is a
    /// sequence of statements in its own right, each of which recomputes this
    /// for itself, and its borrows never overlap this one's.
    fn handle_conflicts_in(&self, stmt: &Stmt) -> std::collections::HashSet<String> {
        use std::collections::HashMap;
        let mut seen: HashMap<String, (u32, bool)> = HashMap::new();
        let mut note = |e: &Expr| {
            let Expr::Call(c) = e else { return };
            let Expr::Field(f) = &*c.callee else { return };
            if !self.expr_is_collection_handle(&f.object) {
                return;
            }
            let Some(key) = Self::receiver_place_key(&f.object) else {
                return;
            };
            let mutates = self
                .collection_handle_borrow(&f.object, &f.field.text)
                .is_some_and(|b| b == ".borrow_mut()");
            let slot = seen.entry(key).or_insert((0, false));
            slot.0 += 1;
            slot.1 |= mutates;
        };
        for e in Self::stmt_own_exprs(stmt) {
            crate::worker::walk_expr(e, &mut note);
        }
        seen.into_iter()
            .filter(|(_, (n, mutates))| *n >= 2 && *mutates)
            .map(|(k, _)| k)
            .collect()
    }

    /// The expressions a statement evaluates ITSELF, not counting those in
    /// any block it contains.
    fn stmt_own_exprs(stmt: &Stmt) -> Vec<&Expr> {
        match stmt {
            Stmt::Expr(e) | Stmt::Throw(e, _) | Stmt::Return(Some(e), _) | Stmt::Yield(e, _) => {
                vec![e]
            }
            Stmt::VarDecl(v) => v.init.iter().collect(),
            Stmt::Assign(a) => vec![&a.target, &a.value],
            Stmt::If(i) => vec![&i.condition],
            Stmt::While(w) => vec![&w.condition],
            Stmt::DoWhile(d) => vec![&d.condition],
            Stmt::ForEach(f) => vec![&f.iter],
            Stmt::ForC(f) => f.cond.iter().collect(),
            Stmt::SuperCall(args, _) => args.iter().collect(),
            Stmt::Labeled { stmt, .. } => Self::stmt_own_exprs(stmt),
            _ => Vec::new(),
        }
    }

    /// Text identifying a receiver PLACE - `d`, `this.items`, `a.b.c` - so two
    /// mentions of the same collection in one statement can be recognised as
    /// one. `None` for anything that is not a chain of plain names, which is
    /// then left un-wrapped: the guard keeps its statement lifetime, exactly
    /// as it did before handles existed.
    pub(crate) fn receiver_conflicts_in_statement(&self, recv: &Expr) -> bool {
        Self::receiver_place_key(recv).is_some_and(|k| self.handle_conflict_receivers.contains(&k))
    }

    pub(crate) fn receiver_place_key(e: &Expr) -> Option<String> {
        match e {
            Expr::This(_) => Some("this".to_string()),
            Expr::Path(qn) => Some(
                qn.segments
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect::<Vec<_>>()
                    .join("."),
            ),
            Expr::Field(f) => Some(format!(
                "{}.{}",
                Self::receiver_place_key(&f.object)?,
                f.field.text
            )),
            _ => None,
        }
    }

    /// The value half of `return value;`: `value` shaped for the enclosing
    /// function's return type (`current_return_type`), with the `Some`
    /// wrap, interface coercion, numeric widening and handle share-clone
    /// that slot needs. `yield` (§M.2) reuses it with the generator's
    /// element type standing in as the return type.
    fn emit_returned_value(&mut self, e: &Expr) {
        // `return () -> parse(s);` from a `() -> void` function.
        // Inside a lambda body the return type in hand is the
        // enclosing function's, not this return's, so leave it.
        if !self.in_lambda_body {
            if let Some(juxc_ast::ReturnType::Type(t)) = self.current_return_type.clone() {
                self.arm_void_lambda_slot(Some(&t), e);
            }
        }
        // Nullable-return coercion: when the enclosing
        // fn returns `T?` (lowered as `Option<T>`) and
        // the value being returned isn't already a
        // `null` literal, wrap it in `Some(...)` so the
        // type-check passes. A `return null;` already
        // lowers to `return None;` via `emit_literal`.
        let wrap_some = self.return_wants_some_wrap(e);
        // Sealed-upcast coercion: `return new Err(...)`
        // inside a `Result`-returning function wraps
        // through `.into()` so the auto-`From<Err> for
        // Result` impl produces `Result::Err(err)`.
        let wrap_upcast = self.return_needs_sealed_upcast(e);
        // Interface return slot: a class value is wrapped in
        // `Rc<dyn Trait>`, an interface value is `Rc`-cloned — so
        // a `Shape`-returning factory hands back the same
        // trait-object representation locals / params use.
        let ret_iface_ty = match &self.current_return_type {
            Some(juxc_ast::ReturnType::Type(t))
            | Some(juxc_ast::ReturnType::AsyncType(t))
                if !matches!(
                    self.iface_coercion_to(t, e),
                    crate::analysis::IfaceCoercion::None,
                ) =>
            {
                Some(t.clone())
            }
            _ => None,
        };
        // **A multi-armed value carries the wrap into its ARMS.**
        // `return cond ? value : maybeNull;` has one arm that is
        // already `Option`-shaped and one that is not, so a single
        // `Some(...)` around the whole expression is wrong on
        // whichever side it does not fit. The ternary and switch
        // emitters already wrap per arm and skip arms that are
        // already nullable — hand them the target instead.
        let arm_wrap = self.return_type_is_nullable()
            && ret_iface_ty.is_none()
            && matches!(e, Expr::Ternary(_) | Expr::Switch(_));
        // A nullable dyn return (`Animal? f() { return new Dog(); }`)
        // is `Some`-wrapped INSIDE the coercion helper — don't add a
        // second `Some(...)` here.
        let do_some = wrap_some && ret_iface_ty.is_none() && !arm_wrap;
        if do_some {
            self.w.push_str("Some(");
        }
        if let Some(ret_ty) = ret_iface_ty {
            self.emit_expr_coerced_to_iface(&ret_ty, e);
        } else {
            // **Numeric widening on return.** `return <int>;` into a
            // `long`/`double` slot needs an `as <T>` cast: tycheck
            // accepts the widening but Rust does not implicitly widen,
            // so the bare value would leak (rustc E0308). Only widens
            // (never narrows); skipped under nullable/sealed wraps.
            // Under the `Some(...)` of an `int?` return the value
            // converts to the inner `int` the same way: a `uint` loop
            // index returned as an `int?` was `Some(usize)`.
            let target = if do_some {
                self.nullable_return_inner_primitive()
            } else {
                self.return_type_primitive()
            };
            // A conditional's arms each convert to the slot (see
            // `arm_numeric_target`); the whole expression has no cast of its
            // own then.
            let arms_convert = matches!(e, Expr::Ternary(_) | Expr::Switch(_));
            if arms_convert {
                self.arm_numeric_target = target;
            }
            let widen = if !wrap_upcast && !arms_convert {
                target.and_then(|t| self.numeric_widen_or_arm(e, t))
            } else {
                None
            };
            // `as` binds tighter than every binary operator, so a
            // widened binary expression needs its own parens or the
            // cast lands on the right operand alone.
            let widen_inner =
                widen.is_some() && crate::exprs::cast_needs_inner_parens(e);
            if widen.is_some() {
                self.w.push('(');
                if widen_inner {
                    self.w.push('(');
                }
            }
            let prev_nullable_target = self.emitting_nullable_target;
            if arm_wrap {
                self.emitting_nullable_target = true;
            }
            self.emit_expr(e);
            self.emitting_nullable_target = prev_nullable_target;
            // **Wrapper-class share-on-return (§CR.4.1).** A
            // `return <wrapped place>;` (a `Path`/`this` local or
            // an `xs[i]` index read of a wrapped class) must hand
            // the caller a SHARED handle, not move out of the
            // place — append the cheap `Rc` refcount-bump clone.
            // Skipped under `Some(...)`/upcast wraps, which only
            // fire for nullable / sealed shapes (never a bare
            // wrapped place) — the helper would return false there
            // anyway, but gating keeps the emit unambiguous.
            if !wrap_some
                && !wrap_upcast
                && (self.wrapper_value_needs_clone(e)
                    || self.value_place_needs_clone(e))
            {
                self.w.push_str(".clone()");
            }
            if wrap_upcast {
                self.w.push_str(".into()");
            }
            if let Some(cast) = widen {
                if widen_inner {
                    self.w.push(')');
                }
                self.w.push_str(" as ");
                self.w.push_str(cast);
                self.w.push(')');
            }
        }
        if do_some {
            self.w.push(')');
        }
    }

    /// `yield value;` (§M.2): hand the value to the generator's consumer and
    /// suspend until it asks for the next one. The value is shaped for the
    /// element type exactly as `return value;` would shape it for a function
    /// returning that type.
    ///
    /// A value that reads through a borrow (`n * 10` in a method is
    /// `__jux_this.0.borrow().n * 10`) is computed into a local first, so the
    /// borrow ends at that `;` instead of being held across the suspension,
    /// where the consumer may well change the object before asking again.
    fn emit_yield(&mut self, value: &Expr) {
        let element = self.generator_element.clone().map(juxc_ast::ReturnType::Type);
        let saved = std::mem::replace(&mut self.current_return_type, element);
        // Only a literal or a plain local is borrow-free. A bare name may
        // also be a field read through `this` (`yield balance;`), or a
        // shared-cell local read through its cell.
        let direct = match value {
            Expr::Literal(_) => true,
            Expr::Path(qn) if qn.segments.len() == 1 => {
                let name = qn.segments[0].text.as_str();
                let class_member = self.enclosing_class.clone().is_some_and(|class| {
                    self.lookup_class_field_owner_in_chain(&class, name).is_some()
                        || self.bare_name_is_property_in_chain(&class, name)
                });
                !class_member && !self.ref_locals.contains(name)
            }
            _ => false,
        };
        if direct {
            self.w.push_str("__jux_co.yield_(");
            self.emit_returned_value(value);
            self.w.push_str(").await;\n");
        } else {
            self.w.push_str("let __jux_item = ");
            self.emit_returned_value(value);
            self.w.push_str(";\n");
            self.w.line("__jux_co.yield_(__jux_item).await;");
        }
        self.current_return_type = saved;
    }

    fn emit_stmt_inner(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::IfCfg(_) => unreachable!(
                "`if cfg` reached the backend: the driver's cfg pass replaces every one"
            ),
            Stmt::Expr(e) => {
                self.emit_expr(e);
                self.w.push_str(";\n");
                // `assert(x != null);` (§T.6.2): past it, `x` reads as its
                // contents. The shadow lasts to the end of the block, which
                // `emit_block_contents` restores, as for a guard clause.
                if let Some(cond) = juxc_ast::assert_condition(e) {
                    let proven = self.null_narrowed_locals(cond, true);
                    self.shadow_narrowed(&proven);
                }
            }
            Stmt::Return(value, _) => {
                // **Try-body return threading.** Inside a `try` block's
                // `catch_unwind` closure a `return` can't exit the
                // enclosing fn — it threads the value out as
                // `Some(value)` (`return;` in a void fn → `Some(())`),
                // and the try lowering's post-`finally` step performs
                // the real return. See `emit_try`.
                let in_try = self.in_try_closure;
                // **Catch-arm return parking** (§X.3.2): a `return`
                // in a catch body must run the try's `finally` first.
                // The value parks in `__jux_ret` and the dispatch
                // block breaks; the post-`finally` tail performs the
                // real return. (Inside a nested try's closure the
                // closure-threading takes precedence.)
                let park = self.in_catch_arm;
                // **Constructor early return.** The builder yields the value it
                // assembled, so a bare `return;` in a constructor body returns
                // that instead of nothing.
                if value.is_none() && !park && !self.in_try_closure {
                    if let Some(alias) = self.ctor_builder_alias.clone() {
                        self.w.push_str("return ");
                        self.w.push_str(&alias);
                        self.w.push_str(";
");
                        return;
                    }
                }
                if park {
                    self.w.push_str("{ __jux_ret = ");
                } else {
                    self.w.push_str("return");
                }
                let channel_wrap = in_try || park;
                if value.is_none() && channel_wrap {
                    if park {
                        self.w.push_str("Some(()); break '__jux_catch; }\n");
                    } else {
                        self.w.push_str(" Some(());\n");
                    }
                    return;
                }
                if let Some(e) = value {
                    if !park {
                        self.w.push(' ');
                    }
                    if channel_wrap {
                        self.w.push_str("Some(");
                    }
                    self.emit_returned_value(e);
                    if channel_wrap {
                        self.w.push(')');
                    }
                }
                if park {
                    self.w.push_str("; break '__jux_catch; }\n");
                } else {
                    self.w.push_str(";\n");
                }
            }
            Stmt::Yield(value, _) => self.emit_yield(value),
            Stmt::VarDecl(var) => self.emit_var_decl(var),
            Stmt::If(if_stmt) => self.emit_if(if_stmt),
            Stmt::While(w) => self.emit_while(w),
            Stmt::DoWhile(d) => self.emit_do_while(d),
            // Labeled loop: Rust spells it `'label: while …`. The label
            // parks in `pending_loop_label`; the inner loop's emitter
            // attaches it directly to its loop keyword (for `for_c`
            // that's the INNER `loop`, past the init-scope block).
            Stmt::Labeled { label, stmt } => {
                self.pending_loop_label = Some(label.text.clone());
                self.emit_stmt(stmt);
            }
            Stmt::ForEach(f) => self.emit_for_each(f),
            Stmt::ForC(f) => self.emit_for_c(f),
            Stmt::Assign(a) => self.emit_assign(a),
            // Loop-control statements — the optional label targets an
            // enclosing `Stmt::Labeled` loop (`break outer;` →
            // `break 'outer;`). Inside a `try` lowering the escape may
            // thread through a `__jux_loopctl` channel instead — see
            // `emit_loop_escape`.
            Stmt::Break(label, _) => {
                self.emit_loop_escape(true, label.as_ref().map(|l| l.text.as_str()));
                self.w.push('\n');
            }
            Stmt::Continue(label, _) => {
                self.emit_loop_escape(false, label.as_ref().map(|l| l.text.as_str()));
                self.w.push('\n');
            }
            Stmt::SuperCall(_, _) => {
                // `super(args);` is lifted out of the body by
                // `emit_constructor` into the child struct's literal
                // (`__parent: Parent::new(args)`). Any super call that
                // reaches this point is dead — extract it before
                // calling `emit_stmt`. The arm exists for exhaustive
                // matching; emitting nothing keeps generated Rust
                // valid even if a future refactor leaves one behind.
            }
            Stmt::Throw(e, _) => {
                // Typed payload: the thrown value goes through
                // `std::panic::panic_any` with its concrete type
                // preserved. The catch_unwind in any enclosing
                // `try` block downcasts the payload to the catch
                // clause's declared type (`Box<dyn Any +
                // Send>.downcast::<T>()`), so `catch (T ex)` binds
                // `ex` as the actual `T` instance — fields and
                // methods on it work as written.
                //
                // For panic-aborted binaries the rendered panic
                // header still needs a printable representation;
                // every user class derives `Debug` so the
                // default-hook output reads like the value's
                // `{:?}` form. We don't synthesize an extra
                // String payload here — the typed object IS the
                // payload, and the catch-site recovers it
                // verbatim.
                if let Some((binder, depth)) = self.catch_rethrow.clone() {
                    if matches!(e, Expr::Path(qn) if qn.segments.len() == 1 && qn.segments[0].text == binder) {
                        // `throw e;` of a sliced binder: restore the slice
                        // into the whole payload and rethrow the concrete
                        // exception it came from.
                        self.w.push_str("{ __jux_full");
                        for _ in 0..depth {
                            self.w.push_str(".__parent");
                        }
                        self.w.push_str(" = ");
                        self.w.push_str(&to_rust_ident(&binder));
                        if self.in_catch_arm {
                            self.w.push_str("; __jux_unhandled = Some(::std::boxed::Box::new(__jux_full) as ::std::boxed::Box<dyn ::std::any::Any + ::std::marker::Send>); break '__jux_catch; }\n");
                        } else {
                            // Inside a closure (a protected catch body or a
                            // nested try's body): no dispatch block to break
                            // out of, so the whole payload unwinds from here.
                            self.w.push_str("; std::panic::resume_unwind(::std::boxed::Box::new(__jux_full)); }\n");
                        }
                        return;
                    }
                }
                if self.in_catch_arm {
                    // **Catch-arm throw parking** (§X.3.2): the new
                    // exception runs `finally` first, then propagates
                    // — same channel an unmatched payload uses.
                    self.w
                        .push_str("{ __jux_unhandled = Some(::std::boxed::Box::new(");
                    self.emit_expr(e);
                    self.w.push_str(
                        ") as ::std::boxed::Box<dyn ::std::any::Any + ::std::marker::Send>); break '__jux_catch; }\n",
                    );
                    return;
                }
                self.w.push_str("std::panic::panic_any(");
                self.emit_expr(e);
                self.w.push_str(");\n");
            }
            Stmt::Try(t) => self.emit_try(t),
            // A bare `{ … }` lowers to a bare Rust block: a scope, whose
            // locals end with it. The same shape as `unsafe`, without the
            // keyword and without changing what is permitted inside.
            Stmt::Block(block) => {
                // `name: { … }` (§A.2.8) parks its label like a labeled loop;
                // Rust spells a labeled block `'name: { … }`, and `break name;`
                // inside it becomes `break 'name;`.
                self.emit_pending_loop_label();
                self.w.push_str("{\n");
                self.w.indent_inc();
                self.emit_block_contents(block);
                self.w.indent_dec();
                self.w.emit_indent();
                self.w.push_str("}\n");
            }
            Stmt::Unsafe(block) => {
                // `unsafe { … }` lowers verbatim to a Rust `unsafe { … }`
                // block — the body's statements (which may call `unsafe`
                // foreign fns or use raw-pointer ops) emit unchanged inside.
                self.w.push_str("unsafe {\n");
                self.w.indent_inc();
                self.emit_block_contents(block);
                self.w.indent_dec();
                self.w.emit_indent();
                self.w.push_str("}\n");
            }
        }
    }

    /// Lower a **try-expression** (§X.3.3) — the value-producing
    /// form. The try block runs inside `catch_unwind` with its
    /// trailing expression as the closure's value; on unwind, the
    /// catch dispatch runs inside a value-labelled block where each
    /// matching arm `break`s with ITS trailing expression; an
    /// unmatched payload resumes the unwind (re-throw).
    pub(crate) fn emit_try_expr(&mut self, t: &juxc_ast::TryStmt) {
        // Split a block into (leading stmts, trailing value expr).
        // Tycheck guarantees the trailing-expression shape; fall back
        // to unit-yield on malformed recovery trees.
        fn split_tail(b: &juxc_ast::Block) -> (&[juxc_ast::Stmt], Option<&Expr>) {
            match b.statements.split_last() {
                Some((juxc_ast::Stmt::Expr(tail), rest)) => (rest, Some(tail)),
                _ => (&b.statements[..], None),
            }
        }
        let (body_stmts, body_tail) = split_tail(&t.body);
        self.w
            .push_str("match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {\n");
        self.w.indent_inc();
        let prev_catch_arm = self.in_catch_arm;
        self.in_catch_arm = false;
        for stmt in body_stmts {
            self.emit_source_marker(stmt_span(stmt));
            self.w.emit_indent();
            self.emit_stmt(stmt);
        }
        if let Some(tail) = body_tail {
            self.w.emit_indent();
            self.emit_expr(tail);
            self.w.push('\n');
        }
        self.in_catch_arm = prev_catch_arm;
        self.w.indent_dec();
        self.w.emit_indent();
        self.w.push_str("})) {\n");
        self.w.indent_inc();
        self.w.line("Ok(__jux_v) => __jux_v,");
        self.w.line("Err(__jux_payload) => '__jux_catch_v: {");
        self.w.indent_inc();
        self.w.line(
            "let mut __jux_payload_slot: Option<::std::boxed::Box<dyn ::std::any::Any + ::std::marker::Send>> = Some(__jux_payload);",
        );
        for clause in &t.catches {
            let mut clause_tys = vec![&clause.ty];
            clause_tys.extend(clause.alt_tys.iter());
            let binder_fqn = self.catch_binder_fqn(&clause_tys);
            let mut muts = std::collections::HashSet::new();
            crate::analysis::collect_mutated_names(&clause.body, &mut muts, &self.user_mut_methods);
            let binder_mut = muts.contains(&clause.name.text);
            for ty in clause_tys {
                let arm_fqn = self.resolve_catch_ty_fqn(ty);
                let depth = match (&arm_fqn, &binder_fqn) {
                    (Some(a), Some(b)) => self.extends_chain_distance(a, b).unwrap_or(0),
                    _ => 0,
                };
                self.w
                    .line("if let Some(__jux_p) = __jux_payload_slot.take() {");
                self.w.indent_inc();
                self.w.emit_indent();
                self.emit_catch_downcast_head(ty);
                self.emit_type_as_rust(ty);
                self.w.push_str(">() {\n");
                self.emit_try_expr_arm(clause, depth, binder_mut);
                for sub_fqn in self.catch_subclass_fqns(ty) {
                    let sub_depth = match &binder_fqn {
                        Some(b) => self.extends_chain_distance(&sub_fqn, b).unwrap_or(0),
                        None => 0,
                    };
                    self.w
                        .line("if let Some(__jux_p) = __jux_payload_slot.take() {");
                    self.w.indent_inc();
                    self.w.emit_indent();
                    self.w.push_str("match __jux_p.downcast::<");
                    self.emit_fqn_path_in_rust(&sub_fqn, sub_fqn.contains('.'));
                    self.w.push_str(">() {\n");
                    self.emit_try_expr_arm(clause, sub_depth, binder_mut);
                }
            }
        }
        // No clause matched — re-throw (§X.3.3). `resume_unwind`
        // diverges, so the labelled block's type stays the arms'.
        self.w.line(
            "std::panic::resume_unwind(__jux_payload_slot.take().expect(\"unmatched try-expression payload\"))",
        );
        self.w.indent_dec();
        self.w.line("}");
        self.w.indent_dec();
        self.w.emit_indent();
        self.w.push('}');
    }

    /// One value-yielding downcast arm of a try-expression's catch
    /// dispatch: bind (slicing to the binder's static type), run the
    /// clause's leading statements, `break` the value block with the
    /// trailing expression.
    fn emit_try_expr_arm(
        &mut self,
        clause: &juxc_ast::CatchClause,
        slice_depth: usize,
        binder_mut: bool,
    ) {
        self.w.indent_inc();
        self.w.emit_indent();
        self.w.push_str("Ok(__jux_boxed) => {\n");
        self.w.indent_inc();
        self.w.emit_indent();
        self.w.push_str("let ");
        if binder_mut {
            self.w.push_str("mut ");
        }
        self.w.push_str(&to_rust_ident(&clause.name.text));
        self.w.push_str(" = (*__jux_boxed)");
        for _ in 0..slice_depth {
            self.w.push_str(".__parent");
        }
        self.w.push_str(";\n");
        let (stmts, tail) = match clause.body.statements.split_last() {
            Some((juxc_ast::Stmt::Expr(tail), rest)) => (rest, Some(tail)),
            _ => (&clause.body.statements[..], None),
        };
        for stmt in stmts {
            self.emit_source_marker(stmt_span(stmt));
            self.w.emit_indent();
            self.emit_stmt(stmt);
        }
        self.w.emit_indent();
        self.w.push_str("break '__jux_catch_v ");
        if let Some(tail) = tail {
            self.emit_expr(tail);
        } else {
            self.w.push_str("()");
        }
        self.w.push_str(";\n");
        self.w.indent_dec();
        self.w.line("}");
        self.w
            .line("Err(__jux_rest) => { __jux_payload_slot = Some(__jux_rest); }");
        self.w.indent_dec();
        self.w.line("}");
        self.w.indent_dec();
        self.w.line("}");
    }

    /// A catch body run under its own `catch_unwind`, for a try that has a
    /// `finally` (§X.3.2). Inside the closure a `throw` is a plain panic,
    /// which the closure catches, so every way out of the body by exception
    /// takes one path: the payload parks in `__jux_unhandled`, `finally`
    /// runs, and the unwind resumes after it. A `return` threads out of the
    /// closure as `Some(value)` and parks in `__jux_ret`, as the try body's
    /// return does.
    ///
    /// ```text
    /// if let Err(__jux_q) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
    ///     /* catch body */
    /// })) {
    ///     __jux_unhandled = Some(__jux_q);
    /// }
    /// ```
    fn emit_protected_catch_body(&mut self, body: &juxc_ast::Block) {
        let returns = block_contains_fn_return(body);
        let prev_arm = std::mem::replace(&mut self.in_catch_arm, false);
        let prev_try = std::mem::replace(&mut self.in_try_closure, returns);
        // A `break` / `continue` out of the body leaves this closure through
        // the try's loop-control channel (region `CatchClosure`): set the
        // flag, `return` from the closure, and the dispatch after `finally`
        // makes the real jump. The closure returns `Option<R>` exactly when
        // the body has a `return`, so the escape's `return` follows that.
        let saved_channel = match self.try_loopctl.last_mut() {
            Some(ch) if ch.region == LoopCtlRegion::Catch => {
                let saved = (ch.region, ch.closure_has_ret);
                ch.region = LoopCtlRegion::CatchClosure;
                ch.closure_has_ret = returns;
                Some(saved)
            }
            _ => None,
        };
        // A body that `await`s runs as an `async` block awaited in place
        // (its own `catch_unwind` from `futures::FutureExt`): `return`
        // leaves it the same way it leaves a closure, so the return and
        // loop-control channels work unchanged.
        let awaits = crate::analysis::block_contains_await(body);
        self.w.emit_indent();
        self.w.push_str(if returns { "match " } else { "if let Err(__jux_q) = " });
        self.w.push_str(if awaits {
            "futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async {\n"
        } else {
            "std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {\n"
        });
        self.w.indent_inc();
        self.emit_block_contents(body);
        // The closure's value when the body falls off its end: no return.
        if returns && !ends_in_exit(body) {
            self.w.line("None");
        }
        self.w.indent_dec();
        self.in_try_closure = prev_try;
        self.in_catch_arm = prev_arm;
        if let (Some((region, has_ret)), Some(ch)) = (saved_channel, self.try_loopctl.last_mut()) {
            ch.region = region;
            ch.closure_has_ret = has_ret;
        }
        self.w.emit_indent();
        let close = if awaits { "})).await {\n" } else { "})) {\n" };
        if returns {
            self.w.push_str(close);
            self.w.indent_inc();
            self.w.line("Ok(__jux_catch_ret) => { __jux_ret = __jux_catch_ret; }");
            self.w.line("Err(__jux_q) => { __jux_unhandled = Some(__jux_q); }");
            self.w.indent_dec();
            self.w.line("}");
        } else {
            self.w.push_str(close);
            self.w.indent_inc();
            self.w.line("__jux_unhandled = Some(__jux_q);");
            self.w.indent_dec();
            self.w.line("}");
        }
    }

    /// One `downcast` match's arms for a catch clause: bind the
    /// recovered value, run the body, break out of the dispatch
    /// block; thread the payload onward on miss. Closes the match
    /// AND its enclosing `if let` (the caller opened both).
    ///
    /// `protect` runs the body inside its own `catch_unwind` (the try
    /// has a `finally`): whatever the body throws parks in
    /// `__jux_unhandled`, so `finally` runs before it propagates.
    fn emit_catch_arm_body(
        &mut self,
        binder: &str,
        body: &juxc_ast::Block,
        slice_depth: usize,
        binder_mut: bool,
        protect: bool,
    ) {
        self.w.indent_inc();
        self.w.emit_indent();
        self.w.push_str("Ok(__jux_boxed) => {\n");
        self.w.indent_inc();
        self.w.emit_indent();
        // A body that rethrows its binder keeps the whole payload beside the
        // slice, so the rethrow can hand the concrete exception on.
        let rethrows = slice_depth > 0 && block_rethrows(body, binder);
        if rethrows {
            self.w.line("let mut __jux_full = *__jux_boxed;");
            self.w.emit_indent();
        }
        self.w.push_str("let ");
        if binder_mut {
            self.w.push_str("mut ");
        }
        self.w.push_str(binder);
        self.w.push_str(if rethrows { " = __jux_full" } else { " = (*__jux_boxed)" });
        // Upcast slice: a subclass payload binds the BASE slice the
        // body was type-checked against (`__parent` per inheritance
        // step).
        for _ in 0..slice_depth {
            self.w.push_str(".__parent");
        }
        if rethrows && protect {
            self.w.push_str(".clone()");
        }
        self.w.push_str(";\n");
        let prev_arm = self.in_catch_arm;
        let prev_rethrow = std::mem::replace(
            &mut self.catch_rethrow,
            rethrows.then(|| (binder.to_string(), slice_depth)),
        );
        if protect {
            self.emit_protected_catch_body(body);
            self.catch_rethrow = prev_rethrow;
            // The protected form always completes normally: a throw or a
            // return inside it came out as a value, parked above.
            self.w.line("break '__jux_catch;");
            self.w.indent_dec();
            self.w.line("}");
            self.w
                .line("Err(__jux_rest) => { __jux_payload_slot = Some(__jux_rest); }");
            self.w.indent_dec();
            self.w.line("}");
            self.w.indent_dec();
            self.w.line("}");
            return;
        }
        self.in_catch_arm = true;
        self.emit_block_contents(body);
        self.catch_rethrow = prev_rethrow;
        self.in_catch_arm = prev_arm;
        // Trailing `break '__jux_catch;` is the arm's normal-completion exit:
        // once a catch matches, stop dispatching the remaining clauses. Omit it
        // when the Jux body provably diverges (every path `throw`s/`return`s) —
        // a Jux `throw` already lowers to `break '__jux_catch;` and a `return`
        // to a Rust return, so the trailing break would be `unreachable_code`.
        // The check is conservative (kept whenever fall-through is possible), so
        // control can never escape the dispatch block uncaught.
        if juxc_tycheck::return_check::body_can_fall_through(body) {
            self.w.line("break '__jux_catch;");
        }
        self.w.indent_dec();
        self.w.line("}");
        self.w
            .line("Err(__jux_rest) => { __jux_payload_slot = Some(__jux_rest); }");
        self.w.indent_dec();
        self.w.line("}");
        self.w.indent_dec();
        self.w.line("}");
    }

    /// Resolve a catch-clause TypeRef to its FQN key in the class
    /// table — multi-segment paths join verbatim; bare names try the
    /// exact key, then the unique-suffix scan.
    fn resolve_catch_ty_fqn(&self, ty: &juxc_ast::TypeRef) -> Option<String> {
        if ty.name.segments.len() > 1 {
            return Some(
                ty.name
                    .segments
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect::<Vec<_>>()
                    .join("."),
            );
        }
        let bare = ty.name.segments.first()?.text.clone();
        if self.symbols.classes.contains_key(&bare) {
            return Some(bare);
        }
        self.resolve_bare_type_fqn(&bare)
    }

    /// Open a catch clause's own-type arm: `match <payload>.downcast::<`,
    /// the caller writes the type and the rest.
    ///
    /// A Rust `Err` thrown by a foreign call travels as a `JuxForeignError`
    /// (Bindgen G.5.4), so the payload goes through an adapter first. It
    /// carries the Jux exception the error surfaces as (gap 38): a clause for
    /// a Jux exception class takes that exception out when it is one of the
    /// class's (`catch (NumberFormatException e)` on a failed parse,
    /// `catch (Exception e)` on any foreign error), and leaves the payload
    /// whole otherwise, so a later clause can still take it. A clause naming
    /// the foreign type itself unwraps the Rust value when it is one.
    fn emit_catch_downcast_head(&mut self, ty: &juxc_ast::TypeRef) {
        let fqn = self.resolve_catch_ty_fqn(ty);
        // A library's error type is as often an ENUM as a struct (naga's
        // `back::spv::Error`), and a clause naming one gets the Rust value
        // just the same.
        let foreign = fqn.as_deref().is_some_and(|f| {
            self.symbols.classes.get(f).is_some_and(|c| c.is_external)
                || self.symbols.enums.get(f).is_some_and(|e| e.is_external)
        });
        let jux_class = fqn.as_deref().is_some_and(|f| self.symbols.classes.contains_key(f));
        self.w.push_str("match ");
        if foreign {
            self.w.push_str("crate::__jux_foreign_error_of::<");
            self.emit_type_as_rust(ty);
            self.w.push_str(">(__jux_p)");
        } else if jux_class {
            self.w.push_str("crate::__jux_foreign_as::<");
            self.emit_type_as_rust(ty);
            self.w.push_str(">(__jux_p)");
        } else {
            self.w.push_str("__jux_p");
        }
        self.w.push_str(".downcast::<");
    }

    /// Number of `extends` steps from `from` up to `to` (0 when they
    /// are the same class); `None` when `to` isn't an ancestor.
    pub(crate) fn extends_chain_distance(&self, from: &str, to: &str) -> Option<usize> {
        let mut cur = from.to_string();
        let mut depth = 0usize;
        loop {
            if cur == to {
                return Some(depth);
            }
            if depth > 64 {
                return None;
            }
            depth += 1;
            cur = self.symbols.classes.get(&cur)?.extends_fqn.clone()?;
        }
    }

    /// The catch binder's static type as an FQN: the declared type
    /// for a single-type clause, or the most specific common
    /// superclass of a multi-catch's alternatives (§X.3.6) — chain
    /// intersection, mirroring tycheck's computation.
    fn catch_binder_fqn(&self, tys: &[&juxc_ast::TypeRef]) -> Option<String> {
        let fqns: Vec<String> = tys
            .iter()
            .map(|t| self.resolve_catch_ty_fqn(t))
            .collect::<Option<Vec<_>>>()?;
        if fqns.len() == 1 {
            return Some(fqns[0].clone());
        }
        let chain = |start: &str| -> Vec<String> {
            let mut out = Vec::new();
            let mut cur = Some(start.to_string());
            let mut depth = 0usize;
            while let Some(n) = cur {
                if depth > 64 {
                    break;
                }
                depth += 1;
                cur = self
                    .symbols
                    .classes
                    .get(&n)
                    .and_then(|c| c.extends_fqn.clone());
                out.push(n);
            }
            out
        };
        let first = chain(&fqns[0]);
        let rest: Vec<Vec<String>> = fqns[1..].iter().map(|f| chain(f)).collect();
        first
            .iter()
            .find(|cand| rest.iter().all(|ch| ch.contains(cand)))
            .cloned()
    }

    /// Every known transitive SUBCLASS of the catch type `ty`, by
    /// FQN, sorted for deterministic emission. Drives the §X.3.4
    /// subtype-matching arms — `Any::downcast` is exact-type, so the
    /// clause tries each concrete descendant explicitly.
    fn catch_subclass_fqns(&self, ty: &juxc_ast::TypeRef) -> Vec<String> {
        let base_fqn: String = if ty.name.segments.len() > 1 {
            ty.name
                .segments
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join(".")
        } else {
            let bare = match ty.name.segments.first() {
                Some(s) => s.text.clone(),
                None => return Vec::new(),
            };
            if self.symbols.classes.contains_key(&bare) {
                bare
            } else {
                match self.resolve_bare_type_fqn(&bare) {
                    Some(fqn) => fqn,
                    None => return Vec::new(),
                }
            }
        };
        self.subclass_fqns_of(&base_fqn)
    }

    /// Every known transitive subclass of the class `base_fqn`, sorted. The
    /// by-name form of [`Self::catch_subclass_fqns`], for code that has an FQN
    /// rather than a written type -- turning a task's panic payload back into
    /// an `Exception`, which has to try every concrete descendant exactly as a
    /// `catch (Exception e)` clause does.
    pub(crate) fn subclass_fqns_of(&self, base_fqn: &str) -> Vec<String> {
        let base_fqn = base_fqn.to_string();
        let mut out: Vec<String> = self
            .symbols
            .classes
            .keys()
            .filter(|fqn| **fqn != base_fqn)
            .filter(|fqn| {
                // Walk the extends chain up from the candidate.
                let mut cur = self
                    .symbols
                    .classes
                    .get(*fqn)
                    .and_then(|c| c.extends_fqn.clone());
                let mut depth = 0usize;
                while let Some(p) = cur {
                    if depth > 64 {
                        return false;
                    }
                    depth += 1;
                    if p == base_fqn {
                        return true;
                    }
                    cur = self
                        .symbols
                        .classes
                        .get(&p)
                        .and_then(|c| c.extends_fqn.clone());
                }
                false
            })
            .cloned()
            .collect();
        out.sort();
        out
    }

    /// Emit a `break`/`continue` statement's text (NO trailing
    /// newline — callers add it so the dispatch emitter can inline the
    /// escape inside an `if … { … }` one-liner).
    ///
    /// **O2 interception.** When the innermost in-region
    /// [`TryLoopCtl`] channel was opened at the CURRENT loop depth,
    /// the escape targets a loop outside that try's machinery and
    /// can't be emitted directly. Instead:
    ///
    /// - **Body region** (inside the `catch_unwind` closure):
    ///   `{ __jux_loopctl_N = code; return …; }` — the early return
    ///   exits the closure; the carrier shape (`return None;` for a
    ///   return-threading closure, bare `return;` otherwise) keeps the
    ///   closure's type. ASYNC channels store through the
    ///   `_…_body` `Arc<AtomicU8>` clone instead (O9).
    /// - **Catch region** (inside the `'__jux_catch` dispatch block):
    ///   `{ __jux_loopctl_N = code; break '__jux_catch; }` (async:
    ///   `.store(code, Relaxed)` on the original handle).
    ///
    /// `emit_try`'s post-`finally` dispatch re-issues the real escape
    /// — through THIS same method, so a try nested inside another
    /// try's closure threads outward channel by channel.
    ///
    /// Channels whose region is `Off` are skipped (we're in their
    /// machinery or `finally`, which emit outside the closure) — an
    /// enclosing channel may still apply.
    pub(crate) fn emit_loop_escape(&mut self, is_break: bool, label: Option<&str>) {
        let depth = self.loop_emit_depth;
        let intercept = self
            .try_loopctl
            .iter_mut()
            .rev()
            .find(|ch| ch.region != LoopCtlRegion::Off)
            .filter(|ch| ch.base_depth == depth)
            .map(|ch| {
                let key = (is_break, label.map(|s| s.to_string()));
                let code = match ch.escapes.iter().position(|e| *e == key) {
                    Some(i) => i + 1,
                    None => {
                        ch.escapes.push(key);
                        ch.escapes.len()
                    }
                };
                (
                    ch.flag.clone(),
                    code,
                    matches!(ch.region, LoopCtlRegion::Body | LoopCtlRegion::CatchClosure),
                    ch.region == LoopCtlRegion::Body,
                    ch.closure_has_ret,
                    ch.is_async,
                )
            });
        if let Some((flag, code, in_body, in_try_body, has_ret, is_async)) = intercept {
            self.w.push_str("{ ");
            if is_async {
                // Atomic store (O9). Body region writes through the
                // `_`-prefixed clone moved into the `async move`
                // block; catch arms (protected or not) emit outside it
                // and use the original handle.
                if in_try_body {
                    self.w.push('_');
                }
                self.w.push_str(&flag);
                if in_try_body {
                    self.w.push_str("_body");
                }
                self.w.push_str(".store(");
                self.w.push_str(&code.to_string());
                self.w.push_str(", ::std::sync::atomic::Ordering::Relaxed)");
            } else {
                self.w.push_str(&flag);
                self.w.push_str(" = ");
                self.w.push_str(&code.to_string());
            }
            if in_body {
                if has_ret {
                    self.w.push_str("; return None; }");
                } else {
                    self.w.push_str("; return; }");
                }
            } else {
                self.w.push_str("; break '__jux_catch; }");
            }
            return;
        }
        self.w.push_str(if is_break { "break" } else { "continue" });
        if let Some(l) = label {
            self.w.push_str(" '");
            self.w.push_str(&escaped_label(l));
        }
        self.w.push(';');
    }

    /// Lower a Jux `try / catch / finally` statement to Rust using
    /// `std::panic::catch_unwind` as the unwinding mechanism. The
    /// shape per spec §X.3.2:
    ///
    /// ```text
    /// try B0 catch (T1 e1) B1 ... finally Bf
    /// ```
    ///
    /// becomes:
    ///
    /// ```text
    /// {
    ///     let __jux_try_result = std::panic::catch_unwind(
    ///         std::panic::AssertUnwindSafe(|| { B0 })
    ///     );
    ///     match __jux_try_result {
    ///         Ok(_) => {}
    ///         Err(__payload) => {
    ///             let e1: String = /* downcast __payload to String */;
    ///             B1
    ///         }
    ///     }
    ///     Bf
    /// }
    /// ```
    ///
    /// **Phase-1 caveat.** The caught name is bound as `String`
    /// regardless of the declared catch type — the full
    /// typed-exception story lands when the Result-mode pass
    /// arrives. Single catch only in this shape; multi-catch and
    /// per-type filtering chain as `else if`/`match` arms.
    pub(crate) fn emit_try(&mut self, t: &juxc_ast::TryStmt) {
        // Two lowering shapes, chosen by whether the try body
        // contains an `await`:
        //
        //   - **Sync**: `std::panic::catch_unwind(AssertUnwindSafe(||
        //     { body }))`. The closure captures locals by
        //     reference; `body` mutations on outer vars
        //     propagate.
        //   - **Async**: `AssertUnwindSafe(async move { body })
        //     .catch_unwind().await` (from `futures::FutureExt`).
        //     The async block captures locals by move, so try
        //     bodies that need to mutate outer state in an async
        //     context must thread the value out via the result
        //     instead.
        //
        // **Java control-flow semantics** (§X.3):
        //   - a `return` inside the try body computes its value, runs
        //     `finally`, then returns — the closure can't return from
        //     the enclosing fn, so the body's returns thread out as
        //     `Some(value)` (the `in_try_closure` flag rewrites them)
        //     and a post-`finally` `if let` performs the real return;
        //   - an UNMATCHED (or uncaught — no catch clauses) exception
        //     runs `finally` FIRST, then resumes unwinding — the
        //     payload parks in `__jux_unhandled` across the finally.
        let is_async = crate::analysis::block_contains_await(&t.body);
        // The return channel is needed when the BODY returns (threads
        // through the closure) OR any CATCH body returns (parks from
        // the dispatch arm — §X.3.2: finally runs before the return).
        let has_ret = block_contains_fn_return(&t.body)
            || t.catches.iter().any(|c| block_contains_fn_return(&c.body));
        // O2/O9: loop-control channel — needed when the body or a
        // catch arm `break`s/`continue`s a loop OUTSIDE this try (the
        // closure / dispatch block traps direct loop control). Sync
        // tries use a `u8` flag captured by reference; async tries use
        // an `Arc<AtomicU8>` whose clone moves into the `async move`
        // block (O9 — the by-`move` capture is why a plain local can't
        // thread out).
        let wants_loopctl = try_needs_loopctl(t);
        // Wrap the whole thing in a block so locals introduced by
        // the lowering don't leak.
        self.w.push_str("{\n");
        self.w.indent_inc();
        if wants_loopctl {
            // Flag local — 0 = no escape; other codes are assigned in
            // first-encounter order by `emit_loop_escape` and
            // dispatched after `finally` below. Named by channel
            // stack depth so nested try machineries never shadow.
            let flag = format!("__jux_loopctl_{}", self.try_loopctl.len());
            self.w.emit_indent();
            if is_async {
                // Atomic channel (O9): the `_body` clone is what the
                // `async move` block captures; the original stays
                // available to the catch arms and the post-`finally`
                // dispatch. Single-underscore prefix on the clone so
                // a try whose only escapes sit in catch arms doesn't
                // warn about the unused moved-in handle.
                self.w.push_str("let ");
                self.w.push_str(&flag);
                self.w
                    .push_str(" = ::std::sync::Arc::new(::std::sync::atomic::AtomicU8::new(0));\n");
                self.w.emit_indent();
                self.w.push_str("let _");
                self.w.push_str(&flag);
                self.w.push_str("_body = ");
                self.w.push_str(&flag);
                self.w.push_str(".clone();\n");
            } else {
                self.w.push_str("let mut ");
                self.w.push_str(&flag);
                self.w.push_str(": u8 = 0;\n");
            }
            self.try_loopctl.push(TryLoopCtl {
                flag,
                is_async,
                base_depth: self.loop_emit_depth,
                closure_has_ret: has_ret,
                region: LoopCtlRegion::Body,
                escapes: Vec::new(),
            });
        }
        if has_ret {
            // Return-value channel — `Option<RetT>`, `None` = the body
            // ran to completion without returning. Inside a LAMBDA
            // body (S9) the channel's type comes from inference: the
            // lambda's return type isn't in `current_return_type`
            // (that's the enclosing function's), and the threaded
            // `Some(v)` values pin it for rustc.
            self.w.emit_indent();
            if self.in_lambda_body {
                self.w.push_str("let mut __jux_ret = None;\n");
            } else {
                self.w.push_str("let mut __jux_ret: Option<");
                match self.current_return_type.clone() {
                    Some(juxc_ast::ReturnType::Type(rt))
                    | Some(juxc_ast::ReturnType::AsyncType(rt)) => {
                        self.emit_return_type_as_rust(&rt);
                    }
                    _ => self.w.push_str("()"),
                }
                self.w.push_str("> = None;\n");
            }
        }
        // Unhandled-exception channel — holds the payload across the
        // `finally` body so propagation happens AFTER it runs.
        self.w.line(
            "let mut __jux_unhandled: Option<::std::boxed::Box<dyn ::std::any::Any + ::std::marker::Send>> = None;",
        );
        // S10: the `async move` block would STEAL wrapper-class
        // handles referenced in the body (`c.inc()` moves `c`'s only
        // `Rc` clone in; any use after the try is E0382). Shadow each
        // such binding with a share-clone first — the block moves the
        // clone, the original stays live, both point at the same
        // `RefCell`. Same rule as lambda captures (`emit_lambda`).
        if is_async {
            let mut names: Vec<String> = Vec::new();
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            crate::exprs::collect_bare_names_block(&t.body, &mut |n| {
                if seen.insert(n.to_string()) {
                    names.push(n.to_string());
                }
            });
            names.retain(|n| {
                self.local_types
                    .iter()
                    .rev()
                    .find_map(|s| s.get(n))
                    .and_then(|ty| match ty {
                        juxc_tycheck::Ty::User { name, .. } => {
                            Some(name.rsplit('.').next().unwrap_or(name).to_string())
                        }
                        _ => None,
                    })
                    .map(|c| {
                        // Builtin runtime HANDLES (streams, channels,
                        // mutexes, atomics) share exactly like wrapper
                        // classes — without the rebind the async block
                        // steals the only handle.
                        self.is_wrapper_class(&c)
                            || matches!(
                                c.as_str(),
                                "Stream" | "Channel" | "AsyncMutex" | "AtomicInt" | "AtomicLong",
                            )
                            || c == "jux.std.concurrent.Mutex"
                    })
                    .unwrap_or(false)
            });
            for name in &names {
                self.w.emit_indent();
                self.w.push_str("let ");
                self.w.push_str(&to_rust_ident(name));
                self.w.push_str(" = ");
                self.w.push_str(&to_rust_ident(name));
                self.w.push_str(".clone();\n");
            }
        }
        self.w.emit_indent();
        if has_ret {
            if self.in_lambda_body {
                // S9: inferred — see the `__jux_ret` channel above.
                self.w.push_str("let __jux_try_result = ");
            } else {
                self.w
                    .push_str("let __jux_try_result: std::thread::Result<Option<");
                match self.current_return_type.clone() {
                    Some(juxc_ast::ReturnType::Type(rt))
                    | Some(juxc_ast::ReturnType::AsyncType(rt)) => {
                        self.emit_return_type_as_rust(&rt);
                    }
                    _ => self.w.push_str("()"),
                }
                self.w.push_str(">> = ");
            }
        } else {
            self.w
                .push_str("let __jux_try_result: std::thread::Result<()> = ");
        }
        let prev_try_flag = self.in_try_closure;
        self.in_try_closure = has_ret;
        // A nested try inside a catch arm: its body's throws/returns
        // belong to ITS machinery, not the enclosing arm's parking.
        let prev_catch_arm = self.in_catch_arm;
        self.in_catch_arm = false;
        if is_async {
            // `futures::FutureExt::catch_unwind(...)` is fully
            // qualified so we don't need a `use` statement at the
            // emit site. `AssertUnwindSafe<Fut>` impls `Future +
            // UnwindSafe`, satisfying the extension trait's bound.
            self.w.push_str(
                "futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async move {\n",
            );
            self.w.indent_inc();
            self.emit_block_contents(&t.body);
            if has_ret && !ends_in_exit(&t.body) {
                self.w.line("None");
            }
            self.w.indent_dec();
            self.w.emit_indent();
            self.w.push_str("})).await;\n");
        } else {
            self.w
                .push_str("std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {\n");
            self.w.indent_inc();
            self.emit_block_contents(&t.body);
            if has_ret && !ends_in_exit(&t.body) {
                self.w.line("None");
            }
            self.w.indent_dec();
            self.w.emit_indent();
            self.w.push_str("}));\n");
        }
        self.in_try_closure = prev_try_flag;
        self.in_catch_arm = prev_catch_arm;
        // O2: emission is past the closure — catch arm bodies emit
        // inside the `'__jux_catch` dispatch block next, where an
        // escape threads via `break '__jux_catch` instead of an early
        // closure return.
        if wants_loopctl {
            if let Some(ch) = self.try_loopctl.last_mut() {
                ch.region = LoopCtlRegion::Catch;
            }
        }
        // Match on the result and run the appropriate catch.
        self.w.emit_indent();
        self.w.push_str("match __jux_try_result {\n");
        self.w.indent_inc();
        if has_ret {
            self.w
                .line("Ok(__jux_body_ret) => { __jux_ret = __jux_body_ret; }");
        } else {
            self.w.line("Ok(_) => {}");
        }
        self.w.emit_indent();
        self.w.push_str("Err(__jux_payload) => {\n");
        self.w.indent_inc();
        // Typed-payload dispatch: try each catch clause in source
        // order. Each clause attempts `downcast::<T>()`; on success
        // it binds the catch name to the recovered typed value and
        // breaks out of the labelled block. On failure, the payload
        // threads through to the next clause. If no clause matches
        // the payload parks in `__jux_unhandled` — `finally` runs,
        // THEN the panic resumes (mirrors Java's "finally before
        // propagation").
        //
        // A labelled block (`'__jux_catch: { ... break '__jux_catch;
        // ... }`) is the cleanest way to express "stop dispatch
        // after the first match" without nesting matches arbitrarily
        // deep.
        if t.catches.is_empty() {
            // No catch clauses (try/finally form). Park the payload —
            // `finally` runs below, then the unwind resumes.
            self.w.line("__jux_unhandled = Some(__jux_payload);");
        } else {
            // Fully qualify `::std::boxed::Box` so a user class
            // named `Box` doesn't shadow it. `std::panic::catch_unwind`
            // hands back the typed-erased payload as `Box<dyn Any +
            // Send>`; we keep the same Box type to feed back into
            // `resume_unwind` if no catch matches.
            self.w.line(
                "let mut __jux_payload_slot: Option<::std::boxed::Box<dyn ::std::any::Any + ::std::marker::Send>> = Some(__jux_payload);",
            );
            self.w.line("'__jux_catch: {");
            self.w.indent_inc();
            for clause in &t.catches {
                // Pull the payload back out, try the downcast, and
                // either run the body (consuming the value) or thread
                // the unrecovered payload back to the slot.
                //
                // `Any::downcast` matches the payload's EXACT type, so
                // a `catch (T e)` clause must also try every known
                // SUBCLASS of `T` (§X.3.4: a clause catches its type
                // and all subtypes) — one downcast arm per type, each
                // running the same body. The binder holds the
                // concrete value; inherited methods work via the
                // copy-down pass, and a rethrow keeps the original.
                //
                // A multi-catch (`catch (E1 | E2 e)`, §X.3.6) expands
                // each listed alternative the same way; alternatives
                // are pairwise unrelated (E0721) so at most one arm
                // can ever match.
                let mut clause_tys = vec![&clause.ty];
                clause_tys.extend(clause.alt_tys.iter());
                // The binder's STATIC type: the declared type for a
                // single-type clause; the most specific common
                // supertype of the alternatives for a multi-catch
                // (§X.3.6) — same computation tycheck used to type
                // the body. Every arm binds a value of exactly this
                // type by slicing the concrete payload's `__parent`
                // chain, so the (shared) body compiles uniformly.
                let binder_fqn = self.catch_binder_fqn(&clause_tys);
                // Bind mutably only when the body actually mutates
                // the binder (e.g. `e.addSuppressed(...)`).
                let mut muts = std::collections::HashSet::new();
                crate::analysis::collect_mutated_names(
                    &clause.body,
                    &mut muts,
                    &self.user_mut_methods,
                );
                let binder_mut = muts.contains(&clause.name.text);
                // **A catch body that throws still runs `finally` first
                // (§X.3.2).** With a `finally` present the body runs under
                // its own `catch_unwind`, so an exception it raises (a
                // `throw`, a `?: throw`, or a call that throws) parks in
                // `__jux_unhandled` like an unmatched payload does. A
                // `break`/`continue` out of the body leaves the closure
                // through the try's loop-control channel, and a body that
                // `await`s is protected as an awaited `async` block.
                let protect = t.finally.is_some()
                    && (wants_loopctl || !block_contains_jump(&clause.body));
                for ty in clause_tys {
                    let arm_fqn = self.resolve_catch_ty_fqn(ty);
                    let depth = match (&arm_fqn, &binder_fqn) {
                        (Some(a), Some(b)) => self.extends_chain_distance(a, b).unwrap_or(0),
                        _ => 0,
                    };
                    self.w
                        .line("if let Some(__jux_p) = __jux_payload_slot.take() {");
                    self.w.indent_inc();
                    self.w.emit_indent();
                    self.emit_catch_downcast_head(ty);
                    self.emit_type_as_rust(ty);
                    self.w.push_str(">() {\n");
                    self.emit_catch_arm_body(&clause.name.text, &clause.body, depth, binder_mut, protect);
                    for sub_fqn in self.catch_subclass_fqns(ty) {
                        let sub_depth = match &binder_fqn {
                            Some(b) => self.extends_chain_distance(&sub_fqn, b).unwrap_or(0),
                            None => 0,
                        };
                        self.w
                            .line("if let Some(__jux_p) = __jux_payload_slot.take() {");
                        self.w.indent_inc();
                        self.w.emit_indent();
                        self.w.push_str("match __jux_p.downcast::<");
                        self.emit_fqn_path_in_rust(&sub_fqn, sub_fqn.contains('.'));
                        self.w.push_str(">() {\n");
                        self.emit_catch_arm_body(
                            &clause.name.text,
                            &clause.body,
                            sub_depth,
                            binder_mut,
                            protect,
                        );
                    }
                }
            }
            // No clause matched — park the payload; `finally` runs
            // first, then the unwind resumes below.
            self.w.line(
                "if let Some(__jux_p) = __jux_payload_slot.take() { __jux_unhandled = Some(__jux_p); }",
            );
            self.w.indent_dec();
            self.w.line("}");
        }
        self.w.indent_dec();
        self.w.line("}");
        self.w.indent_dec();
        self.w.line("}");
        // O2: the dispatch block is closed — `finally` emits inline
        // (outside both the closure and the labeled block), where
        // plain loop control is already legal. Suspend this channel;
        // an ENCLOSING one may still intercept.
        if wants_loopctl {
            if let Some(ch) = self.try_loopctl.last_mut() {
                ch.region = LoopCtlRegion::Off;
            }
        }
        // Finally: emit its body verbatim after the match. Runs
        // in both success and failure paths — and BEFORE an
        // unmatched exception resumes or a try-body `return`
        // completes (Java ordering).
        let fin_closure = t.finally.as_ref().filter(|fin| {
            !block_contains_fn_return(fin) && !block_contains_jump(fin) && !crate::analysis::block_contains_await(fin)
        });
        if let Some(fin) = fin_closure {
            // **A `finally` that throws while an exception propagates does
            // not replace it (§X.3.2).** The body becomes a closure run on
            // both paths: on the propagating one it runs under
            // `catch_unwind`, and what it throws is added to the original's
            // `suppressed` list before the original resumes. A `finally`
            // that leaves the function or a loop keeps the inline form below,
            // since a closure cannot carry that jump.
            let mut muts = std::collections::HashSet::new();
            crate::analysis::collect_mutated_names(fin, &mut muts, &self.user_mut_methods);
            let binding = if muts.is_empty() { "let" } else { "let mut" };
            self.w.line(&format!("{binding} __jux_finally = || {{"));
            self.w.indent_inc();
            self.emit_block_contents(fin);
            self.w.indent_dec();
            self.w.line("};");
            self.w.line("if let Some(__jux_p) = __jux_unhandled {");
            self.w.indent_inc();
            let callee = if muts.is_empty() { "&__jux_finally" } else { "&mut __jux_finally" };
            self.w.line(&format!(
                "if let Err(__jux_q) = std::panic::catch_unwind(std::panic::AssertUnwindSafe({callee})) {{"
            ));
            self.w.indent_inc();
            self.w.line("if let (Some(__jux_original), Some(__jux_thrown)) =");
            self.w.line("    (crate::__jux_exception_part(&*__jux_p), crate::__jux_exception_part(&*__jux_q))");
            self.w.line("{");
            self.w.indent_inc();
            // `__suppressed` is a shared array handle, so the push is seen by
            // whoever catches the original (the payload is only borrowed here).
            self.w.line("__jux_original.__suppressed.borrow_mut().push(__jux_thrown.clone());");
            self.w.indent_dec();
            self.w.line("}");
            self.w.indent_dec();
            self.w.line("}");
            self.w.line("std::panic::resume_unwind(__jux_p);");
            self.w.indent_dec();
            self.w.line("}");
            self.w.line("__jux_finally();");
        } else {
            if let Some(fin) = &t.finally {
                self.emit_block_contents(fin);
            }
            // Resume an unmatched/uncaught exception now that `finally`
            // ran.
            self.w
                .line("if let Some(__jux_p) = __jux_unhandled { std::panic::resume_unwind(__jux_p); }");
        }
        // Complete a `return` the try body initiated. When THIS try
        // is itself nested inside another try's closure, the real
        // return threads outward as `Some(...)` again — the restored
        // `in_try_closure` flag picks the shape.
        if has_ret {
            self.w.emit_indent();
            if self.in_try_closure {
                self.w.push_str(
                    "if let Some(__jux_ret_v) = __jux_ret { return Some(__jux_ret_v); }\n",
                );
            } else {
                self.w
                    .push_str("if let Some(__jux_ret_v) = __jux_ret { return __jux_ret_v; }\n");
            }
        }
        // O2: re-issue the real `break`/`continue` the body or a
        // catch arm requested — AFTER `finally` ran (Java ordering).
        // The escape goes back through `emit_loop_escape`: when THIS
        // try sits inside another try's closure, the channel just
        // popped no longer applies and the enclosing one intercepts,
        // threading the escape outward one machinery layer at a time.
        if wants_loopctl {
            let ch = self
                .try_loopctl
                .pop()
                .expect("loopctl channel pushed above");
            for (i, (is_break, label)) in ch.escapes.iter().enumerate() {
                self.w.emit_indent();
                self.w.push_str("if ");
                self.w.push_str(&ch.flag);
                if ch.is_async {
                    self.w
                        .push_str(".load(::std::sync::atomic::Ordering::Relaxed)");
                }
                self.w.push_str(" == ");
                self.w.push_str(&(i + 1).to_string());
                self.w.push_str(" { ");
                self.emit_loop_escape(*is_break, label.as_deref());
                self.w.push_str(" }\n");
            }
        }
        self.w.indent_dec();
        self.w.emit_indent();
        self.w.push_str("}\n");
    }

    /// Lower `for (var name : iter) { body }` to Rust's `for name in iter { body }`.
    ///
    /// **Type annotations:** Rust's `for` pattern doesn't accept a type
    /// annotation in the same shape as a `let`. For now we drop the
    /// `var_type` (if any) and let Rust infer from the iterator's
    /// `Item` type. If users need an explicit type, they can write
    /// `for x in iter { let x: int = x; … }` — a future enhancement.
    ///
    /// **Two shapes, chosen by element type:**
    ///
    /// 1. **Copy elements** (`int`, `bool`, `char`, `float`, …) →
    ///    `for &x in &iter { … }`. Pattern-derefs the borrowed item
    ///    so `x` is a value-typed binding without an allocation.
    ///    Zero overhead, exactly what hand-written Rust would say.
    /// 2. **Non-Copy elements** (`String`, user classes, records,
    ///    enums with payloads) → `for x in iter.iter().cloned() { … }`.
    ///    Clones each item so the body sees an owned `T`, matching
    ///    Jux's "Java-shaped" expectation that the loop variable
    ///    behaves like a value. Every user type derives `Clone`, so
    ///    the bound holds.
    ///
    /// In both cases the source array stays usable after the loop —
    /// we borrow it, not move it.
    ///
    /// **Ranges** (`0..10`) keep their naked form. They're cheap-to-
    /// move self-iterators with `Item = isize`; no borrow needed.
    /// When a for-each iterates an ITERATOR rather than an iterable (a
    /// generator's `Iterator<T>` result, §M.2.1, or an object of a class
    /// implementing `Iterator<T>`), the element type the loop binds:
    /// `Some(Some(T))` when it is known, `Some(None)` when it is not.
    fn for_each_iterator_element(&self, iter: &Expr) -> Option<Option<Ty>> {
        let Some(Ty::User { name, generic_args }) = self.expr_types.get(&expr_span_of(iter)) else {
            return None;
        };
        let bare = name.rsplit('.').next().unwrap_or(name);
        if bare == "Iterator" && generic_args.len() == 1 && !self.symbols.classes.contains_key(name.as_str()) {
            return Some(generic_args.first().cloned());
        }
        // A class that IS an iterator (and not also an iterable, whose
        // `iterator()` the loop below prefers).
        // A FOREIGN iterator (one that implements Rust's `Iterator`) is walked
        // by Rust's own `for`, see `foreign_iterator_next`.
        if self.symbols.classes.get(name.as_str()).is_some_and(|c| !c.is_external)
            && self.symbols.lookup_method(name, "iterator").is_none()
            && juxc_tycheck::ty::class_implements_interface(name, "Iterator", &self.symbols)
        {
            return Some(None);
        }
        None
    }

    /// `for (var x : it)` over an iterator: drain it, one `next()` per pass.
    ///
    ///   { let __jux_it = it; ['label:] while let Some(x) = __jux_it.next() { body } }
    ///
    /// A named iterator is share-cloned in (an `Rc` bump): the loop advances
    /// the same cursor, so after a `break` the variable resumes where the
    /// loop stopped, as it would in Java.
    fn emit_for_each_over_iterator(&mut self, f: &ForEachStmt, element: Option<Ty>) {
        let label = self.pending_loop_label.take();
        self.w.push_str("{\n");
        self.w.indent_inc();
        self.w.emit_indent();
        self.w.push_str("let __jux_it = ");
        self.emit_expr_with_parent_prec(&f.iter, u8::MAX, false);
        if matches!(f.iter, Expr::Path(_)) {
            self.w.push_str(".clone()");
        }
        self.w.push_str(";\n");
        self.w.emit_indent();
        if let Some(l) = label {
            self.w.push('\'');
            self.w.push_str(&escaped_label(&l));
            self.w.push_str(": ");
        }
        self.w.push_str("while let Some(");
        self.w.push_str(&to_rust_ident(&f.var_name.text));
        self.w.push_str(") = __jux_it.next() {\n");
        self.w.indent_inc();
        self.local_types.push(std::collections::HashMap::new());
        if let Some(ty @ Ty::User { .. }) = &element {
            if let Some(scope) = self.local_types.last_mut() {
                scope.insert(f.var_name.text.clone(), ty.clone());
            }
        }
        self.loop_emit_depth += 1;
        self.emit_block_contents(&f.body);
        self.loop_emit_depth -= 1;
        self.local_types.pop();
        self.w.indent_dec();
        self.w.line("}");
        self.w.indent_dec();
        self.w.line("}");
    }

    pub(crate) fn emit_for_each(&mut self, f: &ForEachStmt) {
        // §18.6.3 `for await (var x : stream)` — one-shot pull loop
        // over a `Stream<T>`:
        //
        //   {
        //       let __jux_stream = <iter>.clone();
        //       ['label:] while let Some(x) = __jux_stream.next().await { body }
        //   }
        //
        // The handle `.clone()` is an `Rc` bump — a bare local stays
        // usable after the loop, and a combinator-chain expression
        // lands in a fresh temp. `next()` borrows the inner `RefCell`
        // only INSIDE the call, so nothing is held across the body
        // (no H6-style snapshot needed — and none would make sense
        // for an async sequence). A pending loop label binds the
        // `while`, not the wrapper block, so `break 'label` works.
        // `yield* stream;` in an async generator (§M.2.3) pulls the stream
        // exactly as `for await` does.
        let delegates_to_stream = f.is_yield_delegation()
            && matches!(
                self.expr_types.get(&crate::exprs::expr_span_of(&f.iter)),
                Some(Ty::User { name, .. }) if name.rsplit('.').next() == Some("Stream")
            );
        if f.is_await || delegates_to_stream {
            let label = self.pending_loop_label.take();
            self.w.push_str("{\n");
            self.w.indent_inc();
            self.w.emit_indent();
            self.w.push_str("let __jux_stream = ");
            self.emit_expr_with_parent_prec(&f.iter, u8::MAX, false);
            self.w.push_str(".clone();\n");
            self.w.emit_indent();
            if let Some(l) = label {
                self.w.push('\'');
                self.w.push_str(&escaped_label(&l));
                self.w.push_str(": ");
            }
            self.w.push_str("while let Some(");
            self.w.push_str(&to_rust_ident(&f.var_name.text));
            self.w.push_str(") = __jux_stream.next().await {\n");
            self.w.indent_inc();
            // Register the loop variable's element type (the stream's
            // generic arg) so wrapper-class elements deref correctly —
            // same rule as the collection for-each below.
            let elem_ty = match self.expr_types.get(&crate::exprs::expr_span_of(&f.iter)) {
                Some(Ty::User { name, generic_args })
                    if name.rsplit('.').next() == Some("Stream") =>
                {
                    generic_args.first().cloned()
                }
                _ => None,
            };
            self.local_types.push(std::collections::HashMap::new());
            if let Some(ty @ Ty::User { .. }) = &elem_ty {
                if let Some(scope) = self.local_types.last_mut() {
                    scope.insert(f.var_name.text.clone(), ty.clone());
                }
            }
            self.loop_emit_depth += 1;
            self.emit_block_contents(&f.body);
            self.loop_emit_depth -= 1;
            self.local_types.pop();
            self.w.indent_dec();
            self.w.line("}");
            self.w.indent_dec();
            self.w.line("}");
            return;
        }
        if let Some(element) = self.for_each_iterator_element(&f.iter) {
            self.emit_for_each_over_iterator(f, element);
            return;
        }
        // **A range whose bounds read a shared container** (`0..v.len()` on
        // a `Vec`, an array, a class field) borrows its `RefCell` to do so.
        // Rust keeps the temporaries of a `for` head alive for the WHOLE
        // loop, so `v[i] = 7` in the body panicked with "already borrowed".
        // The range is evaluated first, in its own statement, which drops
        // the guard before the first iteration:
        //
        //     let __jux_range = 0..v.borrow().len() as isize;
        //     for i in __jux_range { .. }
        //
        // Only a head that actually takes a guard is hoisted, so an ordinary
        // `for i in 0..n` keeps its plain form.
        // The head is written once, here, and reused below either way.
        let range_head: Option<String> = if matches!(&f.iter, Expr::Range(r) if r.step.is_none()) {
            let saved = std::mem::replace(&mut self.w, crate::writer::Writer::new());
            self.emit_expr(&f.iter);
            let text = std::mem::replace(&mut self.w, saved).into_string();
            if text.contains(".borrow") || text.contains(".lock()") {
                self.w.push_str("let __jux_range = ");
                self.w.push_str(&text);
                self.w.push_str(";\n");
                self.w.emit_indent();
                Some("__jux_range".to_string())
            } else {
                Some(text)
            }
        } else {
            None
        };
        // The label goes on the LOOP, never on a block wrapped around it for
        // the head's bindings: `continue 'outer` needs a loop label, and a
        // labelled block took it for the stepped range and the snapshot.
        let loop_label: Option<String> = self.pending_loop_label.take();
        let put_label = |me: &mut Self| {
            if let Some(l) = &loop_label {
                me.w.push('\'');
                me.w.push_str(&escaped_label(l));
                me.w.push_str(": ");
            }
        };
        // Stepped range (§M.6): sign-aware while loop — positive
        // steps count up to the bound, negative steps count down,
        // zero throws a catchable ArithmeticException (ERRATA.md E1).
        if let Expr::Range(r) = &f.iter {
            if let Some(step) = &r.step {
                let var = f.var_name.text.clone();
                self.w.push_str("{\n");
                self.w.indent_inc();
                self.w.emit_indent();
                self.w.push_str("let __jux_step: isize = ");
                self.emit_expr(step);
                self.w.push_str(";\n");
                self.w.line(
                    "if __jux_step == 0 { std::panic::panic_any(crate::jux::std::exceptions::ArithmeticException::new(\"range step must be non-zero\".to_string())); }",
                );
                self.w.emit_indent();
                self.w.push_str("let __jux_end: isize = ");
                self.emit_expr(&r.end);
                self.w.push_str(";\n");
                self.w.emit_indent();
                self.w.push_str("let mut ");
                self.w.push_str(&var);
                self.w.push_str(": isize = ");
                self.emit_expr(&r.start);
                self.w.push_str(";\n");
                self.w.emit_indent();
                put_label(self);
                if r.inclusive {
                    self.w.push_str(&format!(
                        "while (__jux_step > 0 && {var} <= __jux_end) || (__jux_step < 0 && {var} >= __jux_end) {{\n",
                    ));
                } else {
                    self.w.push_str(&format!(
                        "while (__jux_step > 0 && {var} < __jux_end) || (__jux_step < 0 && {var} > __jux_end) {{\n",
                    ));
                }
                self.w.indent_inc();
                self.loop_emit_depth += 1;
                self.emit_block_contents(&f.body);
                self.loop_emit_depth -= 1;
                self.w.emit_indent();
                self.w.push_str(&var);
                self.w.push_str(" += __jux_step;\n");
                self.w.indent_dec();
                self.w.line("}");
                self.w.indent_dec();
                self.w.emit_indent();
                self.w.push_str("}\n");
                return;
            }
        }
        // A numeric range becomes a Rust range loop. A range over a user type
        // is its `operator..` (§O.2.4), whose result is walked like any other
        // iterable by the general path below.
        if matches!(&f.iter, Expr::Range(r) if self.user_range_operator(r).is_none()) {
            put_label(self);
            self.w.push_str("for ");
            self.w.push_str(&to_rust_ident(&f.var_name.text));
            self.w.push_str(" in ");
            match &range_head {
                Some(head) => self.w.push_str(head),
                None => self.emit_expr(&f.iter),
            }
            self.w.push_str(" {\n");
            self.w.indent_inc();
            self.loop_emit_depth += 1;
            self.emit_block_contents(&f.body);
            self.loop_emit_depth -= 1;
            self.w.indent_dec();
            self.w.emit_indent();
            self.w.push_str("}\n");
            return;
        }

        // **User iterable** (§O.6/§K.5): the receiver's class
        // declares `iterator()` — drive the protocol directly:
        //
        //   { let mut __jux_it = recv.iterator();
        //     while let Some(x) = __jux_it.next() { body } }
        //
        // `next()` returns Jux `T?` (= Option<T>), so `while let`
        // IS the exhaustion check.
        if let Some(Ty::User { name, .. }) = self.expr_types.get(&expr_span_of(&f.iter)) {
            let speaks_protocol = self.symbols.lookup_method(name, "iterator").is_some()
                || self
                    .symbols
                    .interfaces
                    .get(name.as_str())
                    .map(|i| i.methods.contains_key("iterator"))
                    .unwrap_or(false);
            if speaks_protocol {
                self.w.push_str(
                    "{
",
                );
                self.w.indent_inc();
                self.w.emit_indent();
                self.w.push_str("let mut __jux_it = ");
                self.emit_expr_with_parent_prec(&f.iter, u8::MAX, false);
                self.w.push_str(
                    ".iterator();
",
                );
                self.w.emit_indent();
                put_label(self);
                self.w.push_str("while let Some(");
                self.w.push_str(&to_rust_ident(&f.var_name.text));
                self.w.push_str(
                    ") = __jux_it.next() {
",
                );
                self.w.indent_inc();
                self.loop_emit_depth += 1;
                self.emit_block_contents(&f.body);
                self.loop_emit_depth -= 1;
                self.w.indent_dec();
                self.w.line("}");
                self.w.indent_dec();
                self.w.emit_indent();
                self.w.push_str(
                    "}
",
                );
                return;
            }
        }
        // Three lowering shapes:
        //
        // - **Copy element type** (`int`, `bool`, `char`, `f64`, …):
        //   `for &x in &xs { … }`. Pattern-derefs the borrowed
        //   item; zero overhead.
        // - **Non-Copy element type, body never moves x**:
        //   `for x in &xs { … }`. The loop variable binds as
        //   `&T`; auto-deref covers method calls, `==`, format
        //   args, etc. Saves the `.iter().cloned()` heap clone
        //   per iteration.
        // - **Non-Copy element type, body moves x**: fall back to
        //   `for x in xs.iter().cloned() { … }` so `x` is owned
        //   and the move sites compile.
        //
        // "Moves x" = the loop variable appears as the immediate
        // value in a position that consumes ownership: a fn-call
        // arg, a `new T` arg, a var-decl init, an assignment rhs,
        // a return value, or a super-call arg. Reads through `.`
        // / `[]` / comparisons / format don't move it.
        let element_is_copy = match self.expr_types.get(&expr_span_of(&f.iter)) {
            Some(Ty::Array { element, .. }) => match element.as_ref() {
                Ty::Primitive(_) => true,
                Ty::User { name, .. } => self.enum_is_copy(name),
                _ => false,
            },
            // A `rust.std` sequence collection (`Vec<int>`, `VecDeque<int>`,
            // `HashSet<int>`, `BTreeSet<int>`) whose element is a Copy primitive
            // takes the same pattern-deref fast-path as an array: `for &x in &xs`
            // binds `x` BY VALUE, so `x == 2` / `x + 1` work (a bare `for x in
            // &xs` would bind `&int`, and `&i32 == i32` / `&i32 + i32` mix ref and
            // value — the gap arrays didn't have).
            Some(Ty::User { name, generic_args })
                if name.starts_with("rust.std")
                    && matches!(
                        name.rsplit('.').next().unwrap_or(name),
                        "Vec" | "VecDeque" | "HashSet" | "BTreeSet",
                    ) =>
            {
                match generic_args.first() {
                    Some(Ty::Primitive(_)) => true,
                    Some(Ty::User { name, .. }) => self.enum_is_copy(name),
                    _ => false,
                }
            }
            _ => false,
        };
        // A record element is a value: the loop variable is a copy, which is
        // also what lets `acc + p` hand it to a by-value `operator+` (a
        // borrowed `&V` is not a `V`).
        let element_is_record = match self.expr_types.get(&expr_span_of(&f.iter)) {
            Some(Ty::Array { element, .. }) => {
                matches!(element.as_ref(), Ty::User { name, .. } if self.type_name_is_value_type(name))
            }
            Some(Ty::User { generic_args, .. }) => {
                matches!(generic_args.first(), Some(Ty::User { name, .. }) if self.type_name_is_value_type(name))
            }
            _ => false,
        };
        // A TYPE-PARAMETER element (`for (var item : items)` over a `K[]` in a
        // generic function) is bound owned. Borrowed it would be `&K`, and Rust
        // has no `&K == K` or `&K + K` for a parameter the way it does through
        // auto-deref on a concrete type, so `item == target` failed to compile.
        // `K` always carries `Clone` (§T.2.1); for a class the clone is a
        // refcount bump.
        let element_is_param = match self.expr_types.get(&expr_span_of(&f.iter)) {
            Some(Ty::Array { element, .. }) => matches!(element.as_ref(), Ty::Param(_)),
            Some(Ty::User { generic_args, .. }) => matches!(generic_args.first(), Some(Ty::Param(_))),
            _ => false,
        };
        let body_moves_var = !element_is_copy
            && (element_is_record || element_is_param || body_moves_path(&f.body, &f.var_name.text));

        // **Re-entrancy guard.** When the iterable is a collection field read
        // through a wrapper's `.0.borrow()` (`for (n : this.items) …`), iterating
        // it directly (`for n in &self.0.borrow().items`) holds that read-guard
        // across the whole body. Any in-body call that re-enters the same object
        // and takes `borrow_mut()` — even to a *different* field — then panics
        // `already borrowed`. Snapshot the collection into an owned local first
        // (cloning detaches the Rc element handles; element mutation still aliases
        // the live objects) so the field borrow drops before the body runs. This
        // also gives iterate-a-snapshot semantics if the body adds to the field.
        // **Collection handle (§6.5.1).** A collection is a reference type, so
        // the iterable is an `Rc<RefCell<…>>` and the sequence lives inside the
        // cell. A for-each walks a SHALLOW SNAPSHOT of that sequence: the
        // elements are shared exactly as they always are (an element that is
        // itself a handle is a refcount bump, not a copy), but the sequence is
        // captured at loop entry.
        //
        // Holding the cell's read guard across the body instead would be
        // cheaper, and it would answer "mutate the collection you are
        // iterating" with a `RefCell already borrowed` panic - Java's
        // `ConcurrentModificationException`, in a message naming Rust machinery
        // the Jux programmer never wrote. Snapshotting makes that program well
        // defined instead: the loop walks the elements that were there when it
        // started, and the mutation is visible after it.
        let handle = self.expr_is_collection_handle(&f.iter);
        let snapshot = handle || self.for_each_iter_reads_through_borrow(&f.iter);
        if snapshot {
            self.w.push_str("{\n");
            self.w.indent_inc();
            self.w.emit_indent();
            self.w.push_str("let __jux_fe_iter = ");
            self.emit_expr(&f.iter);
            // A handle's own `.clone()` only bumps the refcount, so reach
            // through the cell for the sequence itself. Every guard here is a
            // temporary in a `let` initializer, so all of them drop at the
            // semicolon, before the body runs.
            self.w.push_str(if handle {
                ".borrow().clone();\n"
            } else {
                ".clone();\n"
            });
            self.w.emit_indent();
        }

        // Borrow-iterate (`&<iter>`) is valid ONLY when the iterable is a
        // borrowable collection PLACE (`&Vec`/`&[T]`/`&HashMap` are
        // `IntoIterator`) or the snapshotted local. A non-place by-value
        // temporary must be iterated BY VALUE: notably an iterator expression
        // like `s.chars()` — `&Chars` is NOT `IntoIterator` (rustc E0277) — and
        // by-value also works for a function that returns a collection.
        // A range VALUE (M.6.1) is its own iterator: walked from a copy, so
        // the variable still holds the whole range afterwards.
        let range_value = matches!(
            self.receiver_ty_of(&f.iter),
            Some(Ty::User { name, .. })
                if matches!(name.as_str(), "ExclusiveRange" | "InclusiveRange" | "SteppedRange")
        );
        let iter_is_place = !range_value
            && (snapshot || matches!(&f.iter, Expr::Path(_) | Expr::Field(_) | Expr::Index(_)));
        // **A head that reads through a cell guard** (`for (var raw :
        // text.lines())` in a method: `self.0.borrow().text.clone().lines()`).
        // Rust keeps the temporaries of a `for` head alive for the WHOLE loop,
        // so the object's guard was held across the body, and any write to the
        // object in it -- a call of one of its own methods that changes it --
        // stopped with "already in use" (ERRATA E23, E150). The value
        // read through the guard is bound first, and the loop walks what the
        // rest of the head makes of it; the binding lives as long as the loop,
        // which is what an iterator borrowing it (`lines()`) needs.
        let fe_head: Option<String> = if !snapshot && !range_value && !iter_is_place {
            self.for_each_head_hoist(&f.iter)
        } else {
            None
        };
        let hoisted = fe_head.is_some();
        // **A map walks OWNED entries.** A foreign map (`HashMap`, `BTreeMap`,
        // a crate's `Map<K, V>`) iterated by reference yields `(&K, &V)`, and
        // Jux has no reference types to hold them: `show(entry.0, entry.1)`
        // handed a `&String` to a `String` parameter (B18). Each entry is
        // copied out as the `(K, V)` pair the Jux program sees; a class value
        // inside is a handle, so its copy is a refcount bump.
        if iter_is_place && self.for_each_iterates_map_entries(&f.iter) {
            put_label(self);
            self.w.push_str("for ");
            self.w.push_str(&to_rust_ident(&f.var_name.text));
            self.w.push_str(" in ");
            if snapshot {
                self.w.push_str("__jux_fe_iter");
            } else {
                self.emit_expr(&f.iter);
            }
            self.w.push_str(".iter().map(|(k, v)| (k.clone(), v.clone())) {\n");
            self.w.indent_inc();
            self.local_types.push(std::collections::HashMap::new());
            self.loop_emit_depth += 1;
            self.emit_block_contents(&f.body);
            self.loop_emit_depth -= 1;
            self.local_types.pop();
            self.w.indent_dec();
            self.w.emit_indent();
            self.w.push_str("}\n");
            if snapshot {
                self.w.indent_dec();
                self.w.emit_indent();
                self.w.push_str("}\n");
            }
            return;
        }
        put_label(self);
        self.w.push_str("for ");
        if element_is_copy && iter_is_place {
            self.w.push('&');
        }
        self.w.push_str(&to_rust_ident(&f.var_name.text));
        self.w.push_str(" in ");
        if iter_is_place {
            if element_is_copy {
                self.w.push('&');
            } else if !body_moves_var && !snapshot {
                // Borrow-iter: yields `&T`, so `x.method()` / `format!("{}", x)`
                // all work through auto-deref / `Display`.
                self.w.push('&');
            }
            // A SNAPSHOT is already a private copy of the sequence, so it is
            // walked by value and the loop variable is the `T` the Jux program
            // wrote. Borrowing it yielded `&String`, which compares with
            // nothing: `for (var held : carried) { if (held == item) }` on a
            // `Vec<String>` field failed with "can't compare `&String` with
            // `String`" (rustc E0277).
        }
        if snapshot {
            self.w.push_str("__jux_fe_iter");
        } else if let Some(head) = &fe_head {
            self.w.push_str(head);
        } else if range_value {
            self.emit_expr_with_parent_prec(&f.iter, u8::MAX, false);
            self.w.push_str(".clone()");
        } else {
            self.emit_expr(&f.iter);
        }
        if iter_is_place && body_moves_var {
            self.w.push_str(".iter().cloned()");
        }
        self.w.push_str(" {\n");
        self.w.indent_inc();
        // A Rust iterator whose items are `Result`s (`read_dir` yields
        // `io::Result<DirEntry>`) throws each `Err` like any other `Result`
        // from Rust (Bindgen G.5.4, G.6.4.2), so the loop variable is the
        // `Ok` value the program declared (B28).
        if self.foreign_iterator_next(&f.iter).is_some_and(|m| m.is_foreign_result) {
            let v = to_rust_ident(&f.var_name.text);
            self.w.line(&format!(
                "let {v} = {v}.unwrap_or_else(|__e| crate::__jux_raise!(__e));"
            ));
        }
        // Register the loop variable's element type in `local_types` for the
        // body, so a wrapper-class element (`for (var t : todos)` over a
        // `Vec<Todo>`) resolves `t.title` to the `t.0.borrow().title` deref
        // instead of a bare `t.title` (rustc "no field on &Todo"). Pushed as
        // its own scope so it doesn't leak past the loop.
        let elem_ty = self.for_each_element_ty(&f.iter);
        self.local_types.push(std::collections::HashMap::new());
        // Register whatever the element type is, not only a class. A `char`
        // loop variable needs it as much as a wrapper one does: without a type
        // the numeric-promotion pass sees an untyped operand and skips the
        // whole expression, so `ch - '0'` reached Rust as one `char` minus
        // another.
        if let Some(ty) = &elem_ty {
            if let Some(scope) = self.local_types.last_mut() {
                scope.insert(f.var_name.text.clone(), ty.clone());
            }
        }
        // A loop variable over `T?` elements is an `Option` the way a nullable
        // local is. Unregistered, `x ?? 0` took `x` for a plain value and
        // lowered to `x` alone, dropping the fallback. It shadows an outer
        // name of either kind for the body only.
        let var_nullable = f.var_type.as_ref().is_some_and(|t| t.nullable)
            || matches!(elem_ty, Some(Ty::Nullable(_)));
        let outer_var_nullable = if var_nullable {
            !self.nullable_locals.insert(f.var_name.text.clone())
        } else {
            self.nullable_locals.remove(&f.var_name.text)
        };
        self.loop_emit_depth += 1;
        self.emit_block_contents(&f.body);
        self.loop_emit_depth -= 1;
        if outer_var_nullable {
            self.nullable_locals.insert(f.var_name.text.clone());
        } else {
            self.nullable_locals.remove(&f.var_name.text);
        }
        self.local_types.pop();
        self.w.indent_dec();
        self.w.emit_indent();
        self.w.push_str("}\n");
        if snapshot || hoisted {
            self.w.indent_dec();
            self.w.emit_indent();
            self.w.push_str("}\n");
        }
    }

    /// For a for-each head that is a method-call chain whose innermost
    /// receiver is read through a cell guard, write `{ let __jux_fe_recv =
    /// <receiver>;` and return the head with that receiver replaced by the
    /// binding. `None`, writing nothing, for any other head.
    fn for_each_head_hoist(&mut self, iter: &Expr) -> Option<String> {
        // The innermost receiver of the chain that is not itself a call: the
        // read that takes the guard and hands back an owned value.
        let mut cur = iter;
        let mut recv: Option<&Expr> = None;
        while let Expr::Call(c) = cur {
            let Expr::Field(f) = c.callee.as_ref() else { break };
            recv = Some(&f.object);
            cur = &f.object;
        }
        let recv = recv.filter(|r| !matches!(r, Expr::Call(_)))?;
        let render = |me: &mut Self, e: &Expr| {
            let saved = std::mem::replace(&mut me.w, crate::writer::Writer::new());
            let prev = std::mem::take(&mut me.emitting_format_arg);
            me.emit_expr(e);
            me.emitting_format_arg = prev;
            std::mem::replace(&mut me.w, saved).into_string()
        };
        let guarded = |t: &str| t.contains(".borrow") || t.contains(".lock()");
        let recv_text = render(self, recv);
        // Only an owned read can be bound.
        if !guarded(&recv_text) || !recv_text.ends_with(".clone()") {
            return None;
        }
        // The head again, reading the binding where it read the receiver. The
        // binding keeps the receiver's span, so it has the receiver's type.
        let span = crate::exprs::expr_span_of(recv);
        let name = juxc_ast::Ident { text: "__jux_fe_recv".to_string(), span };
        let bound = Expr::Path(juxc_ast::QualifiedName { segments: vec![name], span });
        let mut head = iter.clone();
        {
            let mut cur = &mut head;
            loop {
                let Expr::Call(c) = cur else { break };
                let Expr::Field(f) = c.callee.as_mut() else { break };
                if matches!(f.object.as_ref(), Expr::Call(_)) {
                    cur = f.object.as_mut();
                } else {
                    *f.object = bound;
                    break;
                }
            }
        }
        self.local_types.push(std::collections::HashMap::new());
        if let (Some(ty), Some(scope)) = (self.expr_types.get(&span).cloned(), self.local_types.last_mut()) {
            scope.insert("__jux_fe_recv".to_string(), ty);
        }
        let head_text = render(self, &head);
        self.local_types.pop();
        if guarded(&head_text) || !head_text.contains("__jux_fe_recv") {
            return None;
        }
        self.w.push_str("{
");
        self.w.indent_inc();
        self.w.emit_indent();
        self.w.push_str("let __jux_fe_recv = ");
        self.w.push_str(&recv_text);
        self.w.push_str(";
");
        self.w.emit_indent();
        Some(head_text)
    }

    /// Whether a for-each iterable is a FOREIGN map, whose by-reference
    /// iteration yields `(&K, &V)`: `HashMap<K, V, S>`, `BTreeMap<K, V, A>`,
    /// serde_json's `Map<K, V>`.
    ///
    /// Read off the crate's own declaration rather than a list of names: a
    /// Rust map declares its key and value parameters first, as `K` and `V`,
    /// and bindgen keeps the Rust parameter names. The parameter COUNT cannot
    /// tell, since `Vec<T, A>` has two as well.
    fn for_each_iterates_map_entries(&self, iter: &Expr) -> bool {
        let Some(Ty::User { name, .. }) = self.receiver_ty_of(iter) else {
            return false;
        };
        self.lookup_class_by_bare_or_fqn(name.rsplit('.').next().unwrap_or(&name))
            .is_some_and(|c| {
                let params: Vec<&str> = c.generic_params.iter().map(|g| g.name.text.as_str()).collect();
                c.is_external && params.starts_with(&["K", "V"])
            })
    }

    /// True iff a for-each iterable is a collection field read through a wrapper
    /// class's `.0.borrow()` guard — `this.items` / `obj.items` where the owner
    /// uses the `Rc<RefCell>` representation. Such an iterable must be snapshotted
    /// into an owned local before the loop so the read-borrow drops before the
    /// body runs (see [`Self::emit_for_each`]).
    fn for_each_iter_reads_through_borrow(&self, iter: &Expr) -> bool {
        if let Expr::Field(fe) = iter {
            return self.receiver_is_wrapper_class(&fe.object)
                && self
                    .wrapper_field_parent_depth(&fe.object, &fe.field.text)
                    .is_some();
        }
        false
    }

    /// The element type of a for-each iterable: the element of an array, or the
    /// first generic argument of a `Vec<T>` / `HashSet<T>` / `List<T>` receiver.
    /// `None` when the iterable's type wasn't recorded or carries no element
    /// type. Drives the loop-variable [`Self::local_types`] registration above.
    /// The `next()` of a FOREIGN iterator a for-each walks: a stub type that
    /// implements Rust's `Iterator` (bindgen surfaces its `next()`, Bindgen
    /// G.6.4.2) and is not an iterable of its own.
    pub(crate) fn foreign_iterator_next(
        &self,
        iter: &Expr,
    ) -> Option<&juxc_tycheck::symbol_table::MethodSig> {
        let Some(Ty::User { name, .. }) = self.receiver_ty_of(iter) else {
            return None;
        };
        let fqn = if self.symbols.classes.contains_key(&name) {
            name.clone()
        } else {
            self.resolve_bare_class_fqn(name.rsplit('.').next().unwrap_or(&name))?
        };
        if !self.symbols.classes.get(&fqn).is_some_and(|c| c.is_external) {
            return None;
        }
        if self.external_type_method(&fqn, "iterator").is_some() {
            return None;
        }
        self.external_type_method(&fqn, "next")
            .filter(|m| m.params.is_empty())
    }

    fn for_each_element_ty(&self, iter: &Expr) -> Option<Ty> {
        // A foreign iterator's element is its `next()` result, `?` peeled.
        if let Some(m) = self.foreign_iterator_next(iter) {
            if let juxc_ast::ReturnType::Type(t) = &m.return_type {
                let mut elem = t.clone();
                elem.nullable = false;
                let ty = juxc_tycheck::ty_from_ref_in_env(&elem, &self.symbols);
                if !matches!(ty, Ty::Unknown) {
                    return Some(ty);
                }
            }
        }
        // Prefer the iterable's recorded type.
        if let Some(elem) = self
            .expr_types
            .get(&expr_span_of(iter))
            .and_then(Self::element_of)
        {
            return Some(elem);
        }
        // A field-access iterable (`obj.field`) often has no `expr_types` entry;
        // resolve the field's declared type from the receiver's class instead.
        if let Expr::Field(f) = iter {
            if let Some(class) = self.receiver_class_ast(&f.object) {
                if let Some(field_ty) = class
                    .fields
                    .iter()
                    .find(|fd| fd.name.text == f.field.text)
                    .and_then(|fd| fd.ty.as_ref())
                {
                    let ty = self.ty_from_written_ref(field_ty);
                    return Self::element_of(&ty);
                }
            }
        }
        // `for (var ch : text.chars())` -- the element is a `char`, and saying
        // so is what lets the loop variable take part in numeric promotion.
        // Without it `ch - '0'` had one typed operand and one untyped one, so
        // promotion was skipped and Rust was asked to subtract a `char` from a
        // `char`.
        if let Expr::Call(c) = iter {
            if let Expr::Field(f) = &*c.callee {
                if f.field.text == "chars"
                    && matches!(self.receiver_ty_of(&f.object), Some(Ty::String))
                {
                    return Some(Ty::Primitive(juxc_tycheck::Primitive::Char));
                }
            }
        }
        None
    }

    /// The element type of an iterable type: an array's element or the first
    /// generic argument of a `Vec<T>` / `HashSet<T>` / `List<T>`.
    fn element_of(ty: &Ty) -> Option<Ty> {
        match ty {
            Ty::Array { element, .. } => Some((**element).clone()),
            Ty::User { generic_args, .. } if !generic_args.is_empty() => {
                Some(generic_args[0].clone())
            }
            _ => None,
        }
    }

    /// Lower `var name = init ;` to `let name = init ;` (or `let mut`
    /// when this binding is reassigned anywhere in the function body).
    ///
    /// The mutability decision comes from [`Self::mutated_in_fn`], which
    /// is populated by [`collect_mutated_names`] in [`Self::emit_fn_decl`]
    /// before this method is called. The effect: bindings that never get
    /// reassigned emit as plain `let`, which silences Rust's
    /// `unused_mut` lint and reads better.
    ///
    /// We emit Rust without a type annotation and let the Rust compiler
    /// infer it. Once tycheck carries a real type for each `VarDecl`, we
    /// can emit explicit annotations here.
    /// Reset `pointer_locals` for a new function/method/constructor body and
    /// seed it with the raw-pointer parameters (declared `T*`). Called at each
    /// per-body reset site alongside the `nullable_locals` / `ref_locals`
    /// resets, so pointer-ness of params drives the `p == null` peephole too.
    pub(crate) fn seed_pointer_params(&mut self, params: &[juxc_ast::Param]) {
        self.pointer_locals.clear();
        for p in params {
            if p.ty.ptr_depth > 0 {
                self.pointer_locals.insert(p.name.text.clone(), p.ty.ptr_depth);
            }
        }
    }

    /// For `var x = <temporary>.m(...)` where `m` returns a borrow of its
    /// receiver (`@RustRefOut`) and the result is kept as that borrow (its
    /// type is not `Clone`, so nothing copies it out), emit
    /// `let __jux_recv_N = <temporary>;` and hand back the declaration
    /// rewritten to call `m` on that binding.
    ///
    /// Only a TEMPORARY receiver is hoisted. A local variable already lives
    /// long enough, and hoisting it would move it. Nothing is cloned: the
    /// temporary was going to be evaluated anyway, it just stops being
    /// dropped early.
    fn hoist_borrowed_receiver(&mut self, var: &VarDecl) -> Option<VarDecl> {
        // `board.snapshot().peek_pixels()!!` -- the assertion wraps the call
        // and changes nothing about what it borrows.
        let (call, asserted) = match &var.init {
            Some(Expr::Call(call)) => (call, None),
            Some(Expr::NotNullAssert(inner, span)) => match &**inner {
                Expr::Call(call) => (call, Some(*span)),
                _ => return None,
            },
            _ => return None,
        };
        let Expr::Field(f) = &*call.callee else { return None };
        if matches!(&*f.object, Expr::Path(_) | Expr::This(_)) {
            return None;
        }
        let Some(juxc_tycheck::Ty::User { name: recv_ty, .. }) = self.receiver_ty_of(&f.object)
        else {
            return None;
        };
        let carries = self.external_method_carries_borrow(&recv_ty, &f.field.text);
        if !carries {
            if !self.external_method_returns_borrow(&recv_ty, &f.field.text) {
                return None;
            }
            // A `&T` result that is `Clone` is copied out by the ordinary
            // path and holds no borrow.
            if let Some(juxc_tycheck::Ty::User { name: result_ty, .. }) =
                self.expr_types.get(&call.span)
            {
                if self.class_is_rust_clone(result_ty) {
                    return None;
                }
            }
        }
        let hidden = format!("__jux_recv_{}", call.span.start);
        // `Surface::canvas` takes `&mut self`; the binding has to allow it.
        let exclusive = self.external_method_mutates_receiver(&recv_ty, &f.field.text);
        self.w.push_str(if exclusive { "let mut " } else { "let " });
        self.w.push_str(&hidden);
        self.w.push_str(" = ");
        let prev = std::mem::take(&mut self.emitting_format_arg);
        self.emit_expr(&f.object);
        self.emitting_format_arg = prev;
        self.w.push_str(";
");
        self.w.emit_indent();
        if let Some(scope) = self.local_types.last_mut() {
            scope.insert(
                hidden.clone(),
                juxc_tycheck::Ty::User { name: recv_ty, generic_args: Vec::new() },
            );
        }
        let mut new_callee = f.clone();
        new_callee.object = Box::new(Self::temp_path(&hidden, expr_span_of(&f.object)));
        let mut new_call = call.clone();
        new_call.callee = Box::new(Expr::Field(new_callee));
        let mut rewritten = var.clone();
        let new_init = Expr::Call(new_call);
        rewritten.init = Some(match asserted {
            Some(span) => Expr::NotNullAssert(Box::new(new_init), span),
            None => new_init,
        });
        Some(rewritten)
    }

    pub(crate) fn emit_var_decl(&mut self, var: &VarDecl) {
        // The safe lowering level writes a primitive's or a String's type out
        // (GAPS.md gap 34).
        if let Some(typed) = self.safe_typed_var(var) {
            self.emit_var_decl(&typed);
            return;
        }
        self.declared_local_names.insert((self.current_unit_idx, var.name.text.clone()));
        // A `T[N]` local that some later statement hands to a `T[]` slot:
        // store it as that slot's runtime-sized handle (the rest of the
        // declaration is emitted as usual, from the rewritten type).
        if let Some(dynamic) = self.fixed_array_dynamic_decls.remove(&var.span) {
            let mut rewritten = var.clone();
            if let Some(shape) = rewritten.ty.as_mut().and_then(|t| t.array_shape.as_mut()) {
                for (dim, make_dynamic) in shape.dims.iter_mut().zip(dynamic.iter()) {
                    if *make_dynamic {
                        *dim = juxc_ast::ArrayDim::Dynamic;
                    }
                }
            }
            // A brace initializer took its shape from the declared type when
            // it was parsed; give it the new one, one brace level per
            // dimension.
            fn reshape(e: &mut Expr, dynamic: &[bool]) {
                if let (Expr::NewArrayLit(lit), Some(first)) = (e, dynamic.first()) {
                    if *first {
                        lit.fixed = false;
                    }
                    for element in &mut lit.elements {
                        reshape(element, &dynamic[1..]);
                    }
                }
            }
            if let Some(init) = rewritten.init.as_mut() {
                reshape(init, &dynamic);
            }
            self.emit_var_decl(&rewritten);
            return;
        }
        // `var c = a; c *= 10.0;` where `a` is a polymorphic base class: the
        // operator returns the base's `Rc<dyn <Base>Kind>` handle, so a local
        // that is ASSIGNED later must be that handle too, exactly as the
        // declared form `Vec2 c = a;` is. Without a written type the local
        // took the initializer's concrete shape and the reassignment failed
        // in rustc (E0308). Give it the type it was inferred to have.
        if var.ty.is_none() && !var.is_ref && self.reassigned_var_decls.contains(&var.span) {
            if let Some(init) = &var.init {
                if let Some(juxc_tycheck::Ty::User { name, generic_args }) =
                    self.expr_types.get(&expr_span_of(init)).cloned()
                {
                    let bare = name.rsplit('.').next().unwrap_or(&name).to_string();
                    if generic_args.is_empty() && self.is_poly_base_class(&bare) {
                        let span = var.name.span;
                        let mut typed = var.clone();
                        typed.ty = Some(juxc_ast::TypeRef {
                            name: juxc_ast::QualifiedName {
                                segments: name
                                    .split('.')
                                    .map(|s| juxc_ast::Ident { text: s.to_string(), span })
                                    .collect(),
                                span,
                            },
                            generic_args: Vec::new(),
                            nullable: false,
                            array_shape: None,
                            fn_shape: None,
                            ptr_depth: 0,
                            span,
                        });
                        self.emit_var_decl(&typed);
                        return;
                    }
                }
            }
        }
        let holds_concrete_polybase = var.ty.is_none()
            && matches!(&var.init, Some(Expr::NewObject(n))
                if n.class_name.segments.last().is_some_and(|s| self.is_poly_base_class(&s.text)));
        if holds_concrete_polybase {
            self.concrete_polybase_locals.insert(var.name.text.clone());
        } else {
            self.concrete_polybase_locals.remove(&var.name.text);
        }
        // `ref` local (§M.13): the slot is an `Rc<RefCell<T>>` shared
        // reference. Initializing from another `ref` binding shares
        // the handle; a plain value wraps into a fresh object. The
        // name is registered in `ref_locals` so reads clone out and
        // assignments store through. The same lowering also serves a
        // FnMut mutable-capture local (`forced_cell_locals`) — a local
        // captured by a closure AND reassigned — so the closure mutates
        // a shared cell observed by the outer scope.
        if var.is_ref || self.forced_cell_locals.contains(&var.name.text) {
            if let Some(ty_ref) = &var.ty {
                let ty = self.ty_from_written_ref(ty_ref);
                if let Some(scope) = self.local_types.last_mut() {
                    scope.insert(var.name.text.clone(), ty);
                }
            }
            self.w.push_str("let ");
            self.w.push_str(&to_rust_ident(&var.name.text));
            self.w.push_str(" = ");
            // Initializing from another `ref` binding -- a local, a
            // parameter, or a `ref` field, instance or static -- ALIASES it
            // (§M.13.2): the new name shares the same cell.
            let aliased = match var.init.as_ref() {
                Some(init) => self.emit_ref_alias_source(init),
                None => false,
            };
            if !aliased {
                self.w.push_str("std::rc::Rc::new(crate::JuxCell::new(");
                if let Some(init) = &var.init {
                    let prev = std::mem::take(&mut self.emitting_format_arg);
                    self.arm_void_lambda_slot(var.ty.as_ref(), init);
                    self.emit_expr(init);
                    self.emitting_format_arg = prev;
                }
                self.w.push_str("))");
            }
            self.w.push_str(";\n");
            self.ref_locals.insert(var.name.text.clone());
            // A `ref T?` cell holds an `Option<T>`; the nullable set drives
            // the `Some(…)` lift on store and the `!!` / `?.` reads, exactly
            // as it does for a plain nullable local.
            let nullable = var.ty.as_ref().is_some_and(|t| t.nullable)
                || var.init.as_ref().is_some_and(|e| self.expression_is_already_nullable(e));
            if nullable {
                self.nullable_locals.insert(var.name.text.clone());
            } else {
                self.nullable_locals.remove(&var.name.text);
            }
            return;
        }
        // `var canvas = board.surface().canvas();` -- a borrow taken from a
        // TEMPORARY. Rust drops the temporary at the end of the `let`, and the
        // borrow with it, so the local is unusable. Binding the temporary to a
        // hidden local of its own first gives the borrow something to live
        // on, for exactly as long as the variable does.
        if let Some(rewritten) = self.hoist_borrowed_receiver(var) {
            self.emit_var_decl(&rewritten);
            return;
        }
        // Record the local's declared type in the backend's
        // `local_types` map so `@Intrinsic` dispatch can resolve
        // the receiver class when `expr_types` lookups are
        // unreliable (interp-string synthetic-source collisions).
        // Falls back to `Ty::Unknown` for the `var x = …` form
        // where no type was written.
        // Whether this local's type is an external (`rust.std` / crate) type —
        // used below to mark it `mut` conservatively (§G.9.2).
        let mut external_local = false;
        if let Some(ty_ref) = &var.ty {
            let ty = self.ty_from_written_ref(ty_ref);
            external_local = self.is_external_user_ty(&ty);
            if let Some(scope) = self.local_types.last_mut() {
                scope.insert(var.name.text.clone(), ty);
            }
            // Raw-pointer local (`int* p`, `Point* ptr`): remember the name so
            // a later `p == null` lowers to the `*mut T` `is_null()` test
            // rather than `Option::is_none()` (the lowered `Ty` drops
            // `ptr_depth`, so this set is the only signal left). §L.6.
            if ty_ref.ptr_depth > 0 {
                self.pointer_locals.insert(var.name.text.clone(), ty_ref.ptr_depth);
            }
        } else if let Some(init) = &var.init {
            // `var q = p + 1;` over a raw pointer is a pointer too; without
            // the record, `q - p` or `q[i]` further down lowered as integer
            // arithmetic on `*mut T`.
            let depth = self.pointer_depth(init);
            if depth > 0 {
                self.pointer_locals.insert(var.name.text.clone(), depth);
            }
            // `var x = init;` carries no written type — recover one from
            // the initializer's inferred type so name-keyed receiver
            // resolution (`local_types`) still works for inferred locals.
            // This is what makes the wrapper-class `.0.borrow()` rewrite
            // fire for `var i = new Inner(...); print($"${i.field}")`,
            // where the interpolated `i`'s span collides in `expr_types`
            // but its NAME reliably maps to the right class here. Only a
            // `Ty::User` is worth recording (it's the only kind the
            // wrapper / stdlib-dispatch receiver lookups consult).
            if let Some(ty @ juxc_tycheck::Ty::User { .. }) =
                self.expr_types.get(&expr_span_of(init)).cloned()
            {
                external_local = self.is_external_user_ty(&ty);
                if let Some(scope) = self.local_types.last_mut() {
                    scope.insert(var.name.text.clone(), ty);
                }
            } else if let Some(prim) = self.operand_primitive(init) {
                // A `var` over a PRIMITIVE records that primitive for the same
                // reason: `$name` interpolation synthesizes a span, so the
                // `expr_types` lookup for the interpolated name misses and the
                // name-keyed `local_types` is the only source left.
                //
                // Without the record, `var v = 2.0; print($"$v");` did not know
                // `v` was a double, so the arg took the plain `{}` slot and
                // printed `2`, where `${v}`, `print(v)` and the declared
                // `double v = 2.0;` spelling all printed `2.0`. A float keeping
                // its decimal point is LANG-V1 §3.4, and the bare `$name` form
                // was the one path that did not know it was looking at one.
                //
                // `operand_primitive` answers from the checker's inferred type
                // where there is one, and structurally for the literal-only
                // initializers that carry a DUMMY span and have no recorded
                // type at all.
                if let Some(scope) = self.local_types.last_mut() {
                    scope.insert(var.name.text.clone(), juxc_tycheck::Ty::Primitive(prim));
                }
            }
        }
        self.w.push_str("let ");
        // §G.9.2: a local of an external (`rust.std` / crate) type is marked
        // `mut` conservatively. bindgen drops the `&mut self` receiver disposition
        // (§G.3.4), so the mutation analysis can't tell a `p.reserve(…)` (mutates)
        // from a `p.len()` (doesn't); marking external locals `mut` lets the
        // mutating calls compile. The crate prelude `#![allow(unused_mut)]`
        // absorbs the over-marking on read-only uses.
        //
        // Safe level (gap 34, sweep C): every local is `mut`, whatever the
        // mutation analysis judged. The test hook `mutability` makes that
        // analysis answer "never written" (a `&mut` lend of a non-`mut`
        // binding, gap 30 L8/L9), which only the safe answer overrides.
        let judged_mut = self.mutated_in_fn.contains(&var.name.text)
            && !self.broken_by(crate::BreakKind::Mutability, var.span);
        if judged_mut || external_local || self.safe_at(var.span) {
            self.w.push_str("mut ");
        }
        self.w.push_str(&to_rust_ident(&var.name.text));
        // Java-style typed local (`int x = 5;`) carries an explicit
        // type annotation; emit it as `let x: T = init;`. The `var`
        // form leaves `ty == None` and we let Rust infer.
        let declared_nullable = var.ty.as_ref().is_some_and(|t| t.nullable);
        // Inferred nullability for `var` (no explicit type):
        // when the init expression is itself `Option<T>`-shaped
        // (a nullable-returning call, a `?.`-chain, a known
        // nullable local, etc.), the resulting binding also has
        // nullable shape. Seed `nullable_locals` so downstream
        // sites can recognize reads of this binding.
        let init_is_nullable = var
            .init
            .as_ref()
            .is_some_and(|e| self.expression_is_already_nullable(e));
        // A raw-pointer local (`T* p`) is NOT a nullable `Option` slot, even
        // when initialized from `null` (which reads as "already nullable").
        // Misclassifying it would make a later `p = &x` wrap in `Some(...)`
        // against a `*mut T` slot. Pointer-ness is tracked separately in
        // `pointer_locals` (§L.6).
        let is_ptr_local = var.ty.as_ref().is_some_and(|t| t.ptr_depth > 0);
        if !is_ptr_local && (declared_nullable || init_is_nullable) {
            self.nullable_locals.insert(var.name.text.clone());
        }
        if let Some(ty) = &var.ty {
            self.w.push_str(": ");
            // A local's declared type is a value slot — an interface-typed
            // local lowers to `Rc<dyn Trait>`.
            self.emit_value_type_as_rust(ty);
        } else if var.init.as_ref().is_some_and(untyped_literal_arith) {
            // `var n = 1;` is an `int` (ERRATA E15), but Rust gives an
            // unconstrained integer literal `i32`: `var acc = 1;` doubled past
            // 2^31 panicked in debug and printed `0` in release, and `var z =
            // 3000000000;` did not compile. Say the type.
            self.w.push_str(": isize");
        }
        if let Some(init) = &var.init {
            self.w.push_str(" = ");
            // A `null` initializer in a raw-pointer slot (`T* p = null;`,
            // `RawHandle* h = null;`) lowers to Rust's null pointer, not
            // `Option::None` (§L.6.1: `null` is the sole `T*` literal). The
            // general null lowering below would emit `None`, the wrong type
            // for a `*mut T`.
            if var.ty.as_ref().is_some_and(|t| t.ptr_depth > 0) && is_null_literal(init) {
                self.w.push_str("std::ptr::null_mut();\n");
                return;
            }
            // When the declared type is nullable (`T?` → `Option<T>`)
            // and the init isn't a `null` literal, wrap in `Some(...)`
            // so the assignment type-checks. A `null` init already
            // lowers to `None` via `emit_literal`, so no wrap there.
            // **Interface value slot.** When the local's declared type is an
            // interface (`Shape a = new Circle(...)`), the init must be
            // adapted into the `Rc<dyn Trait>` representation — a class value
            // is wrapped (`Rc::new(..) as Rc<dyn Trait>`), an interface value
            // is `Rc`-cloned. The coercion helper folds in the share-clone,
            // so we bypass the plain wrapper-clone path below for these.
            let iface_target = var.ty.as_ref().filter(|t| {
                !matches!(
                    self.iface_coercion_to(t, init),
                    crate::analysis::IfaceCoercion::None,
                )
            });
            // A nullable dyn local (`Animal? a = new Dog()`) is `Some`-wrapped
            // INSIDE the coercion helper — only add the bare-nullable `Some(...)`
            // when we're NOT routing through that helper. An init that is
            // *already* `Option`-shaped (`Animal? r = maybeAnimal()`) flows
            // through unwrapped — wrapping it would yield `Some(Some(...))`.
            // **A multi-armed value carries the wrap into its ARMS.**
            // `String? s = cond ? "x" : null;` has one arm that is already
            // `Option`-shaped and one that is not, so a single `Some(...)`
            // around the whole conditional is wrong on whichever side it does
            // not fit. The ternary and switch emitters wrap per arm and skip
            // an arm that is nullable already, so hand them the target
            // instead. `return` has done this since it was written; a local
            // declaration had not, so the same expression compiled in one and
            // failed in the other.
            let arm_wrap = declared_nullable
                && iface_target.is_none()
                && matches!(init, Expr::Ternary(_) | Expr::Switch(_));
            let wrap_some = declared_nullable
                && !is_null_literal(init)
                && !self.expression_is_already_nullable(init)
                && iface_target.is_none()
                && !arm_wrap;
            if wrap_some {
                self.w.push_str("Some(");
            }
            if self.string_slot_owns_foreign_value(var.ty.as_ref(), init) {
                // `final String line = raw.trim();` where `raw` came out of an
                // iterator whose type was never discovered: the Rust value is
                // a borrowed `&str`, and the slot is an owned `String`.
                self.emit_expr(init);
                self.w.push_str(".to_string()");
            } else if let Some(decl_ty) = iface_target {
                self.emit_expr_coerced_to_iface(&decl_ty.clone(), init);
            } else {
                // §5.6: a `new T[N]` flowing into a DYNAMIC array slot
                // (`int[] a = …`) lowers to a heap `vec![…]`. The flag
                // is read by `emit_new_array`; a `var` / fixed-array
                // (`int[N]`) slot leaves it clear (stack array). The full
                // LHS shape is carried so a multi-dim `new T[a][b]` picks
                // fixed/dynamic INDEPENDENTLY per dimension.
                let lhs_shape = var.ty.as_ref().and_then(|t| t.array_shape.clone());
                let saved_array_target = self.set_array_target_shape(lhs_shape);
                // Numeric coercion into a typed local: `int n = v.len();`
                // (uint -> int) or `long x = intExpr;` (int -> long widening).
                // Cast the init to the declared numeric type when it differs
                // (widen or same-width signedness); never narrows. Under the
                // nullable `Some(...)` wrap the cast goes inside it:
                // `int? n = w;` with a `uint w` is `Some((w) as isize)`.
                let num_widen = var
                    .ty
                    .as_ref()
                    .filter(|_| wrap_some || !declared_nullable)
                    .and_then(|t| {
                        let mut inner = t.clone();
                        inner.nullable = false;
                        self.type_ref_primitive(&inner)
                    })
                    .and_then(|target| self.numeric_widen_or_arm(init, target));
                let widen_inner =
                    num_widen.is_some() && crate::exprs::cast_needs_inner_parens(init);
                if num_widen.is_some() {
                    self.w.push('(');
                    if widen_inner {
                        self.w.push('(');
                    }
                }
                let prev_nullable_target = self.emitting_nullable_target;
                if arm_wrap {
                    self.emitting_nullable_target = true;
                }
                self.arm_void_lambda_slot(var.ty.as_ref(), init);
                // `var s = ui.spacing_mut();` keeps the `&mut Spacing` the
                // accessor lends, so `s.item_spacing = v` reaches the `Ui`
                // (LEAKS L10). A copy took every write and dropped it.
                let keeps_borrow = self.init_is_mut_accessor(init);
                let prev_keep = std::mem::replace(
                    &mut self.keep_mut_accessor_borrow,
                    keeps_borrow.then(|| crate::exprs::expr_span_of(init)),
                );
                self.emit_expr(init);
                self.keep_mut_accessor_borrow = prev_keep;
                // `var u = ui;` where `ui` is a borrow makes `u` the same
                // borrow, lent on the same way (`&mut *u`).
                let aliases_borrow = matches!(init, Expr::Path(qn)
                    if qn.segments.len() == 1 && self.byref_param_names.contains(&qn.segments[0].text));
                if keeps_borrow || aliases_borrow {
                    self.byref_param_names.insert(var.name.text.clone());
                }
                self.emitting_nullable_target = prev_nullable_target;
                self.restore_array_target(saved_array_target);
                // **Wrapper-class share-on-assignment (§CR.4.1).** When the
                // init re-reads an existing wrapper-class binding
                // (`var y = x;`, `var y = obj.child;`, `var y = this;`),
                // the two bindings must SHARE the same instance — Java
                // reference semantics. A bare move would invalidate the
                // source. Append `.clone()` (a cheap `Rc` refcount bump)
                // so both handles stay live and point at the same
                // `RefCell`. Fresh values (`new C(...)`, a call result)
                // are already owned handles and don't need the clone.
                //
                // A `Field` read of a wrapper-class field already gets its
                // `.clone()` from `emit_field`'s class-field auto-clone, so
                // the shared helper covers only the bare-`Path` / `this` and
                // index-read (`var r = xs[0]`) places the field path doesn't.
                // The same holds under a nullable slot's `Some(…)`: `Node? n =
                // a;` and `Vec<int>? nv = v;` name the object `a` / `v` name,
                // and moving it into the `Option` left the source unusable
                // (rustc E0382).
                if self.wrapper_value_needs_clone(init) || self.value_place_needs_clone(init) {
                    self.w.push_str(".clone()");
                }
                // **Base-class upcast.** A subclass initializer in a
                // base-typed local is converted to the base's own shape:
                // `Suit s = new Black();` becomes `Black::new().into()`, which
                // for a polymorphic base is the identity-preserving
                // `Rc<dyn SuitKind>` conversion. The return and argument paths
                // already did this; a local declaration did not, so the most
                // ordinary use of a sealed hierarchy failed to compile.
                if !wrap_some
                    && var
                        .ty
                        .as_ref()
                        .is_some_and(|t| self.expr_needs_sealed_upcast_to(t, init))
                {
                    self.w.push_str(".into()");
                }
                if let Some(cast) = num_widen {
                    if widen_inner {
                        self.w.push(')');
                    }
                    self.w.push_str(" as ");
                    self.w.push_str(cast);
                    self.w.push(')');
                }
            }
            if wrap_some {
                self.w.push(')');
            }
        } else if let Some(ty) = &var.ty {
            // No initializer (`int n;`): seed a default. This makes the local
            // usable as an `out <place>` argument right away (Rust `&mut n`
            // needs an initialized binding) and removes a latent rustc
            // use-before-assign error for an otherwise-unassigned typed local.
            self.w.push_str(" = ");
            self.emit_default_value_for(ty);
        }
        self.w.push_str(";\n");
    }

    /// `while (cond) { body }` Jux → `while cond { body }` Rust.
    ///
    /// **Cosmetic special case:** when the Jux source uses the literal
    /// constant `true` as the condition (the canonical "loop forever"
    /// idiom), we emit Rust's dedicated `loop { … }` keyword instead of
    /// `while true { … }`. Both produce identical machine code, but `loop`
    /// is what a Rust developer would write and what clippy would
    /// recommend. The shape change matters for readability of the emitted
    /// source, not for semantics.
    ///
    /// We only special-case the **literal** `true` token — `while (1 == 1)`
    /// stays as a `while` even though it's also always true. Recognizing
    /// always-true expressions would need const evaluation, which is a
    /// later phase.
    /// Lower a C-style `for (init; cond; update) body`. We can't map it to a
    /// Rust `while` directly because `continue` must still run the UPDATE — in
    /// Rust a `continue` skips to the condition. So we hoist the update to the
    /// TOP of the loop, guarded by a first-iteration flag:
    ///
    /// ```text
    /// { <init>
    ///   let mut __first = true;
    ///   loop {
    ///     if !__first { <update> }
    ///     __first = false;
    ///     if !(<cond>) { break; }
    ///     <body>
    ///   } }
    /// ```
    ///
    /// `continue` jumps to the loop top → runs the update → re-checks the
    /// condition → body (exactly C semantics); `break` exits the loop. The
    /// outer `{ }` scopes the init's loop variable.
    pub(crate) fn emit_for_c(&mut self, f: &juxc_ast::ForCStmt) {
        // The label (if any) belongs on the INNER `loop`, not the
        // init-scope block — a Rust block label can't `continue`.
        let label = self.pending_loop_label.take();
        self.w.push_str("{\n");
        self.w.indent_inc();
        // Init clause.
        if let Some(init) = f.init.as_deref() {
            self.w.emit_indent();
            self.emit_stmt(init);
        }
        self.w.line("let mut __jux_for_first = true;");
        if let Some(l) = &label {
            self.w.emit_indent();
            self.w.push('\'');
            self.w.push_str(&escaped_label(l));
            self.w.push_str(": loop {\n");
        } else {
            self.w.line("loop {");
        }
        self.w.indent_inc();
        // Update (skipped on the first iteration).
        if let Some(upd) = f.update.as_deref() {
            self.w.line("if !__jux_for_first {");
            self.w.indent_inc();
            self.w.emit_indent();
            self.emit_stmt(upd);
            self.w.indent_dec();
            self.w.line("}");
        }
        self.w.line("__jux_for_first = false;");
        // Condition check (empty cond → always true → no break).
        if let Some(cond) = &f.cond {
            self.w.emit_indent();
            self.w.push_str("if !(");
            self.emit_expr(cond);
            self.w.push_str(") {\n");
            self.w.indent_inc();
            self.w.line("break;");
            self.w.indent_dec();
            self.w.line("}");
        }
        // Body.
        self.loop_emit_depth += 1;
        self.emit_block_contents(&f.body);
        self.loop_emit_depth -= 1;
        self.w.indent_dec();
        self.w.line("}");
        self.w.indent_dec();
        self.w.emit_indent();
        self.w.push_str("}\n");
    }

    /// Emit a parked loop label (`'name: `) if the enclosing statement
    /// was `Stmt::Labeled` — see `pending_loop_label`.
    pub(crate) fn emit_pending_loop_label(&mut self) {
        if let Some(l) = self.pending_loop_label.take() {
            self.w.push('\'');
            self.w.push_str(&escaped_label(&l));
            self.w.push_str(": ");
        }
    }

    pub(crate) fn emit_while(&mut self, w: &WhileStmt) {
        self.emit_pending_loop_label();
        if matches!(w.condition, Expr::Literal(Literal::Bool(true))) {
            self.w.push_str("loop {\n");
        } else {
            self.w.push_str("while ");
            self.emit_expr(&w.condition);
            self.w.push_str(" {\n");
        }
        self.w.indent_inc();
        self.loop_emit_depth += 1;
        // `while (x != null)` (§T.6.5): reads of `x` in the body are the value
        // until a statement assigns it; `emit_stmt` ends that.
        let proven = self.null_narrowed_locals(&w.condition, true);
        let saved = (self.expr_narrowed.clone(), self.loop_narrowed.clone());
        self.expr_narrowed.extend(proven.iter().cloned());
        self.loop_narrowed.extend(proven);
        self.emit_block_contents(&w.body);
        (self.expr_narrowed, self.loop_narrowed) = saved;
        self.loop_emit_depth -= 1;
        self.w.indent_dec();
        self.w.emit_indent();
        self.w.push_str("}\n");
    }

    /// `do block while (cond);` → Rust has no do-while, so the body
    /// runs inside a `loop` with the exit test at the BOTTOM —
    /// preserving Java's run-at-least-once + check-after semantics:
    ///
    ///   loop { <body> if !(cond) { break; } }
    ///
    /// A literal-`true` condition drops the dead test entirely.
    pub(crate) fn emit_do_while(&mut self, d: &juxc_ast::DoWhileStmt) {
        self.emit_pending_loop_label();
        self.w.push_str("loop {\n");
        self.w.indent_inc();
        self.loop_emit_depth += 1;
        self.emit_block_contents(&d.body);
        self.loop_emit_depth -= 1;
        if !matches!(d.condition, Expr::Literal(Literal::Bool(true))) {
            self.w.emit_indent();
            self.w.push_str("if !(");
            self.emit_expr(&d.condition);
            self.w.push_str(") {\n");
            self.w.indent_inc();
            self.w.line("break;");
            self.w.indent_dec();
            self.w.line("}");
        }
        self.w.indent_dec();
        self.w.emit_indent();
        self.w.push_str("}\n");
    }

    /// `target = value ;` Jux → `target = value;` Rust.
    ///
    /// The target is whatever the parser validated as an lvalue —
    /// today: simple name (single-segment `Path`), array index
    /// (`Index`), or field access (`Field`, including `this.field`).
    ///
    /// Post Fix 1 the RHS of a String-typed assignment is always an
    /// owned `String` value (literal self-coerces inside
    /// `emit_literal`; identifiers refer to `String`-typed bindings).
    /// No `.to_string()` injection is needed here anymore.
    /// Emit an assignment's RHS value, appending `.clone()` when the
    /// value is a bare reference to an owned constructor parameter
    /// that a LATER statement still reads (`this.name = name;
    /// print(name);` — the move would poison the later read). The
    /// liveness set is maintained by `emit_ctor_body_stmts` and is
    /// empty outside constructor bodies, so this is a no-op
    /// everywhere else.
    fn emit_assign_rhs(&mut self, value: &Expr) {
        // The value reads the local it is about to replace: evaluate it first
        // (see `assign_rhs_reads_target`). A `let` statement drops its
        // temporaries, the `borrow()` guard among them, before the next line.
        if std::mem::take(&mut self.assign_rhs_reads_target) {
            self.w.push_str("{ let next = ");
            self.emit_expr(value);
            self.w.push_str("; next }");
            return;
        }
        self.emit_expr(value);
        if let Expr::Path(qn) = value {
            // A local that is still read after this store must be copied into
            // the slot, not moved out of: `ctor_live_after` is the constructor
            // form of that question, `value_place_needs_clone` the general one.
            if qn.segments.len() == 1
                && (self.ctor_live_after.contains(&qn.segments[0].text)
                    || self.value_place_needs_clone(value))
                && !self.wrapper_value_needs_clone(value)
            {
                self.w.push_str(".clone()");
            }
        }
    }

    /// Set `dynamic_array_target` / `target_array_shape` from an LHS array
    /// shape (so a `new T[…]` init/RHS heaps to `vec![…]` when the slot is a
    /// dynamic `T[]`), returning the previous values. Pair every call with
    /// [`Self::restore_array_target`]. Shared by the `let`-binding path and
    /// the assignment path so both lower `new T[…]` identically.
    pub(crate) fn set_array_target_shape(
        &mut self,
        lhs_shape: Option<juxc_ast::ArrayShape>,
    ) -> (bool, Option<juxc_ast::ArrayShape>) {
        let prev = (self.dynamic_array_target, self.target_array_shape.take());
        // Only the OUTERMOST dimension decides the outer wrapper (`Vec` vs
        // fixed array); inner dims are read per-dim from the full shape.
        self.dynamic_array_target = lhs_shape
            .as_ref()
            .is_some_and(|s| matches!(s.outer(), juxc_ast::ArrayDim::Dynamic));
        self.target_array_shape = lhs_shape;
        prev
    }

    /// Restore the array-target flags saved by [`Self::set_array_target_shape`].
    pub(crate) fn restore_array_target(&mut self, prev: (bool, Option<juxc_ast::ArrayShape>)) {
        self.dynamic_array_target = prev.0;
        self.target_array_shape = prev.1;
    }

    /// The declared array shape of an assignment's LHS when it is a class
    /// FIELD (`this.buf` / `obj.buf`) — used to heap a `new T[…]` RHS into a
    /// dynamic `T[]` field. `None` for non-field / non-array targets (locals
    /// are handled by the `let`-binding path, and a runtime-sized `new` heaps
    /// regardless of the slot).
    fn assign_lhs_array_shape(&self, target: &Expr) -> Option<juxc_ast::ArrayShape> {
        let Expr::Field(tf) = target else { return None };
        let bare = if matches!(&*tf.object, Expr::This(_)) {
            self.enclosing_class.clone()?
        } else {
            self.receiver_class_bare(&tf.object)?
        };
        let (fsig, _) = self.lookup_field_by_bare_or_fqn(&bare, &tf.field.text)?;
        fsig.ty.array_shape.clone()
    }

    /// Arm the void-target marker when `value`, an expression-bodied lambda,
    /// is written into a slot of the function type `slot` that returns `void`:
    /// the lambda then emits `{ expr; }`, so the closure's type is `Fn() -> ()`
    /// like the slot's. Consumed by the lambda emitter.
    pub(crate) fn arm_void_lambda_slot(&mut self, slot: Option<&juxc_ast::TypeRef>, value: &Expr) {
        if crate::exprs::is_expression_lambda(value)
            && slot.is_some_and(crate::exprs::type_ref_is_void_fn)
        {
            self.lambda_void_target = true;
        }
    }

    pub(crate) fn emit_assign(&mut self, a: &AssignStmt) {
        // `Sub.count = v` writes the static `Base` declares.
        if let Expr::Field(tf) = &a.target {
            if let Some(rehomed) = self.rehome_inherited_static(tf) {
                let a = AssignStmt { target: Expr::Field(rehomed), ..a.clone() };
                self.emit_assign(&a);
                return;
            }
        }
        // `a += b` on a type with its own `operator+` (§O.2.3): compound
        // assignment IS the binary operator followed by a plain assignment,
        // never a separately overloadable `+=`. Rust's `AddAssign` family is
        // not implemented for a user type, so lower it as `a = a + b`, where
        // the `+` dispatches to the operator like any other `+`.
        if let Some(op) = a.op {
            if crate::exprs::binary::binary_operator_kind(op)
                .is_some_and(|kind| self.expr_declares_operator(&a.target, kind))
                || self.symbols.free_operator_calls.contains_key(&a.span)
            {
                let desugared = AssignStmt {
                    target: a.target.clone(),
                    op: None,
                    value: Expr::Binary(juxc_ast::BinaryExpr {
                        op,
                        left: Box::new(a.target.clone()),
                        right: Box::new(a.value.clone()),
                        span: a.span,
                    }),
                    span: a.span,
                };
                self.emit_assign(&desugared);
                return;
            }
        }
        // `cur = cur.next!!;`: the new value reads the local being replaced.
        let prev_reads_target = self.assign_rhs_reads_target;
        self.assign_rhs_reads_target = (a.op.is_none() && Self::value_reads_local_through_member(a))
            || self.value_reads_ref_root_of_place(a);
        self.emit_assign_outer(a);
        self.assign_rhs_reads_target = prev_reads_target;
    }

    /// True when `a` assigns a bare local and its value reads that same local
    /// through a member (`cur.next`, `node.left!!`, `n.child(0)`), which is
    /// what takes a `borrow()` on it. A value that IS the local, or never
    /// mentions it, needs nothing.
    fn value_reads_local_through_member(a: &AssignStmt) -> bool {
        let Expr::Path(qn) = &a.target else { return false };
        if qn.segments.len() != 1 || matches!(a.value, Expr::Path(_)) {
            return false;
        }
        let name = qn.segments[0].text.as_str();
        let mut reads = false;
        juxc_ast::visit::for_each_expr_in(&a.value, &mut |e| {
            if let Expr::Field(f) = e {
                if matches!(&*f.object, Expr::Path(p) if p.segments.len() == 1 && p.segments[0].text == name) {
                    reads = true;
                }
            }
        });
        reads
    }

    /// When `e` names a `ref` binding (§M.13) -- a `ref` local or parameter,
    /// or a `ref` field read through an object or a class -- write its SHARED
    /// HANDLE (an `Rc` clone, so the result aliases the same cell) and
    /// return `true`. Anything else writes nothing and returns `false`; the
    /// caller then wraps the value in a fresh cell.
    ///
    /// One helper for every place a `ref` slot is filled from another one: a
    /// `ref` local's initializer and a `ref` parameter's argument. Before it,
    /// the local path knew only `ref` locals, so `ref int s = p.counter;`
    /// silently copied the field instead of aliasing it.
    pub(crate) fn emit_ref_alias_source(&mut self, e: &Expr) -> bool {
        match e {
            Expr::Path(qn) if qn.segments.len() == 1 && self.ref_locals.contains(qn.segments[0].text.as_str()) => {
                self.w.push_str(&to_rust_ident(&qn.segments[0].text));
                self.w.push_str(".clone()");
                true
            }
            Expr::Field(ff) if self.field_decl_is_ref(&ff.object, &ff.field.text) => {
                let prev = std::mem::replace(&mut self.emitting_ref_handle, true);
                self.emit_expr(e);
                self.emitting_ref_handle = prev;
                true
            }
            _ => false,
        }
    }

    /// True when `a` writes a place rooted at a `ref` binding (`p.x = …`,
    /// `p.items[i] = …`, §M.13) and its value reads that same binding
    /// (`p.x = p.x + 1`). The store takes `p.borrow_mut()`, and a `borrow()`
    /// taken by the value lives to the end of the statement, so the value
    /// has to be evaluated in a `let` of its own first (the same
    /// evaluate-first form as [`Self::value_reads_local_through_member`]).
    fn value_reads_ref_root_of_place(&self, a: &AssignStmt) -> bool {
        let mut root = &a.target;
        loop {
            match root {
                Expr::Field(f) => root = &f.object,
                Expr::Index(ix) => root = &ix.array,
                _ => break,
            }
        }
        if std::ptr::eq(root, &a.target) {
            return false;
        }
        let Expr::Path(qn) = root else { return false };
        if qn.segments.len() != 1 || !self.ref_locals.contains(qn.segments[0].text.as_str()) {
            return false;
        }
        let name = qn.segments[0].text.as_str();
        let mut reads = false;
        juxc_ast::visit::for_each_expr_in(&a.value, &mut |e| {
            if matches!(e, Expr::Path(p) if p.segments.len() == 1 && p.segments[0].text == name) {
                reads = true;
            }
        });
        reads
    }

    fn emit_assign_outer(&mut self, a: &AssignStmt) {
        // `action = () -> parse(s);` into a `() -> void` slot discards the
        // body's value, as the declaration of that slot does.
        if crate::exprs::is_expression_lambda(&a.value) {
            let target_ty = match &a.target {
                Expr::Path(qn) if qn.segments.len() == 1 => self
                    .local_types
                    .iter()
                    .rev()
                    .find_map(|scope| scope.get(qn.segments[0].text.as_str()))
                    .filter(|ty| !matches!(ty, juxc_tycheck::Ty::Unknown))
                    .cloned(),
                _ => None,
            }
            .or_else(|| self.expr_types.get(&expr_span_of(&a.target)).cloned());
            if let Some(juxc_tycheck::Ty::Fn { return_type, .. }) = &target_ty {
                if matches!(**return_type, juxc_tycheck::Ty::Void) {
                    self.lambda_void_target = true;
                }
            }
        }
        // §5.6: `target = new T[…]` into a DYNAMIC array slot (`T[] field`)
        // must heap the allocation (`vec![…]`) to match the slot's `Vec<T>`
        // lowering — even for a const size (otherwise a fixed `[T; N]` value
        // is assigned to a `Vec<T>` field, a type error). Mirror the
        // `let`-binding path; the guaranteed restore keeps the flag from
        // leaking to later statements regardless of which branch
        // `emit_assign_impl` returns from.
        if matches!(a.value, Expr::NewArray(_)) {
            if let Some(shape) = self.assign_lhs_array_shape(&a.target) {
                let saved = self.set_array_target_shape(Some(shape));
                self.emit_assign_impl(a);
                self.restore_array_target(saved);
                return;
            }
        }
        self.emit_assign_impl(a);
    }

    fn emit_assign_impl(&mut self, a: &AssignStmt) {
        // A store into an erased class's type-parameter field from outside its
        // generic body boxes the value (ERRATA E141).
        if let Expr::Field(f) = &a.target {
            if a.op.is_none() && self.erasure_active() {
                self.mark_link_field_store(f, &a.value);
            }
            if a.op.is_none() && self.erased_field_slot(f) {
                let bounds = self.erased_field_bounds(f);
                self.erase_on_emit.insert(
                    Self::erase_key(&a.value),
                    crate::erasure::EraseMark { written: None, bounds, decl_params: Vec::new(), param: String::new() },
                );
            }
        }
        // **Bare implicit-`this` instance-field write** (`field = v` inside a
        // method, Java implicit `this`). A bare single-segment target that is
        // neither a local/param/ref-local nor a property but DOES name a
        // non-static instance field of the enclosing class is normalized to
        // the explicit `this.field = v` form so it routes through the
        // wrapper store-through path and takes a `borrow_mut()`. Without the
        // rewrite a bare target fell to the generic place-write path, which
        // emits a read-only `.0.borrow()` and trips rustc E0594 ("cannot
        // assign to data in dereference of `Ref<…>`"). Placed first so every
        // downstream target shape (compound desugar, nullable wrap, §P fire,
        // poly-base `__set_`) sees the canonical `this.field` form.
        if let Expr::Path(qn) = &a.target {
            if qn.segments.len() == 1 {
                let name = qn.segments[0].text.clone();
                let shadowed = self.current_fn_params.contains(&name)
                    || self.local_types.iter().any(|s| s.contains_key(&name))
                    || self.nullable_locals.contains(&name)
                    || self.ref_locals.contains(&name);
                let this_expr = Expr::This(juxc_source::Span::DUMMY);
                let is_property = self
                    .enclosing_class
                    .clone()
                    .and_then(|c| self.lookup_class_ast_by_bare_or_fqn(&c))
                    .map(|cd| cd.properties.iter().any(|p| p.name.text == name))
                    .unwrap_or(false);
                if !shadowed
                    && !is_property
                    && self.wrapper_field_parent_depth(&this_expr, &name).is_some()
                {
                    let rewritten = AssignStmt {
                        target: Expr::Field(juxc_ast::FieldExpr {
                            object: Box::new(this_expr),
                            field: qn.segments[0].clone(),
                            safe: false,
                            span: a.span,
                        }),
                        op: a.op,
                        value: a.value.clone(),
                        span: a.span,
                    };
                    self.emit_assign(&rewritten);
                    return;
                }
            }
        }
        // `p += n` / `p -= n` on a raw pointer (and `p++`, which arrives as
        // `p += 1`) desugars to `p = p + n`, which lowers to an `offset`
        // (§L.6.2): Rust has no compound assignment on pointers.
        if matches!(a.op, Some(juxc_ast::BinaryOp::Add) | Some(juxc_ast::BinaryOp::Sub))
            && self.expr_is_raw_pointer(&a.target)
        {
            let desugared = AssignStmt {
                target: a.target.clone(),
                op: None,
                value: Expr::Binary(juxc_ast::BinaryExpr {
                    op: a.op.unwrap(),
                    left: Box::new(a.target.clone()),
                    right: Box::new(a.value.clone()),
                    span: a.span,
                }),
                span: a.span,
            };
            self.emit_assign(&desugared);
            return;
        }
        // Integer `/=` and `%=` desugar to `target = target / value` so
        // the compound forms get the same checked lowering as the binary
        // ops (`__jux_idiv`/`__jux_irem` — zero divisor throws a
        // catchable ArithmeticException, ERRATA.md E1). Every plain-`=`
        // target shape (local, field, static, wrapper) already exists,
        // so recursing with the rewritten statement reuses them all.
        // `operator[]=` targets are excluded: their compound branch
        // below must hoist the read to avoid E0499, so it special-cases
        // Div/Rem itself.
        if matches!(
            a.op,
            Some(juxc_ast::BinaryOp::Div) | Some(juxc_ast::BinaryOp::Rem),
        ) && self.operand_is_float(&a.target) == Some(false)
            && !matches!(&a.target, Expr::Index(ix)
                if self.expr_declares_operator(&ix.array, juxc_ast::OperatorKind::IndexSet))
        {
            let desugared = AssignStmt {
                target: a.target.clone(),
                op: None,
                value: Expr::Binary(juxc_ast::BinaryExpr {
                    op: a.op.unwrap(),
                    left: Box::new(a.target.clone()),
                    right: Box::new(a.value.clone()),
                    span: a.span,
                }),
                span: a.span,
            };
            self.emit_assign(&desugared);
            return;
        }
        // PROPERTY compound assigns (S4): `obj.Count += 1` desugars to
        // `obj.Count = obj.Count + 1` so the read routes through the
        // getter and the write through the setter — firing observers
        // and bindings like any other set. Without this the compound
        // form fell through to the raw wrapper-field write, which both
        // bypassed the setter AND named a nonexistent field (E0609).
        if let Some(op) =
            a.op.filter(|_| self.assign_target_is_property_with_setter(&a.target))
        {
            let desugared = AssignStmt {
                target: a.target.clone(),
                op: None,
                value: Expr::Binary(juxc_ast::BinaryExpr {
                    op,
                    left: Box::new(a.target.clone()),
                    right: Box::new(a.value.clone()),
                    span: a.span,
                }),
                span: a.span,
            };
            self.emit_assign(&desugared);
            return;
        }
        // AsyncMutex guard write (§18.3): `guard.value = v` (and the
        // compound forms) assign through the deref.
        if let Expr::Field(tf) = &a.target {
            if tf.field.text == "value" {
                let recv_ty = self
                    .expr_types
                    .get(&expr_span_of(&tf.object))
                    .cloned()
                    .or_else(|| {
                        if let Expr::Path(qn) = &*tf.object {
                            if qn.segments.len() == 1 {
                                return self
                                    .local_types
                                    .iter()
                                    .rev()
                                    .find_map(|s| s.get(&qn.segments[0].text).cloned());
                            }
                        }
                        None
                    });
                if let Some(Ty::User { name, .. }) = recv_ty {
                    if name == "__AsyncMutexGuard" {
                        self.w.push_str("*");
                        self.emit_expr(&tf.object);
                        self.w.push(' ');
                        if let Some(op) = a.op {
                            self.w.push_str(op.as_rust_str());
                        }
                        self.w.push_str("= ");
                        let prev = self.emitting_format_arg;
                        self.emitting_format_arg = false;
                        self.emit_expr(&a.value);
                        self.emitting_format_arg = prev;
                        self.w.push_str(";\n");
                        return;
                    }
                }
            }
        }
        // `operator[]=` dispatch (§O.2.4): `obj[i] = v` on a user type
        // declaring the overload becomes `obj.__op_index_set(i, v)`.
        //
        // Compound forms (`obj[i] += v`) used to inline the read into the
        // set call: `obj.__op_index_set(i, obj.__op_index(i) + v)`. That
        // triggers E0499 — Rust's borrow checker sees `&mut obj` (for the
        // outer `__op_index_set`) and `&obj` (for the inner `__op_index`)
        // alive at the same time.
        //
        // Fix: hoist the new value into a `let __jux_tmp` BEFORE calling
        // `__op_index_set`. The index `i` is cloned for the read step so it
        // remains available for the write step even when it's not `Copy`.
        // Plain `=` doesn't need the hoist (no read step, no aliasing).
        if let Expr::Index(ix) = &a.target {
            if self.expr_declares_operator(&ix.array, juxc_ast::OperatorKind::IndexSet) {
                let prev = self.emitting_format_arg;
                self.emitting_format_arg = false;
                if let Some(op) = a.op {
                    // Compute the new value into a temporary so the mutable
                    // borrow for `__op_index_set` doesn't alias the shared
                    // borrow taken by `__op_index`. Integer `/=`/`%=` route
                    // the read-op-value through the checked division
                    // helpers (ERRATA.md E1) like every other assign shape.
                    let checked_div =
                        matches!(op, juxc_ast::BinaryOp::Div | juxc_ast::BinaryOp::Rem,)
                            && self.operand_is_float(&a.target) == Some(false);
                    self.w.push_str("let __jux_tmp = ");
                    if checked_div {
                        self.w.push_str(if matches!(op, juxc_ast::BinaryOp::Div) {
                            "crate::__jux_idiv("
                        } else {
                            "crate::__jux_irem("
                        });
                    }
                    self.emit_expr_with_parent_prec(&ix.array, u8::MAX, false);
                    self.w.push_str(".__op_index(");
                    self.emit_expr(&ix.index);
                    // Clone the index for the read so it's still available
                    // (and unmodified) for the write step below.
                    self.w.push_str(".clone()");
                    self.w.push(')');
                    if checked_div {
                        self.w.push_str(", ");
                    } else {
                        self.w.push(' ');
                        self.w.push_str(op.as_rust_str());
                        self.w.push(' ');
                    }
                    self.emit_expr(&a.value);
                    if self.wrapper_value_needs_clone(&a.value) {
                        self.w.push_str(".clone()");
                    }
                    if checked_div {
                        self.w.push(')');
                    }
                    self.w.push_str(";\n");
                    self.w.emit_indent();
                    self.emit_expr_with_parent_prec(&ix.array, u8::MAX, false);
                    self.w.push_str(".__op_index_set(");
                    self.emit_expr(&ix.index);
                    self.w.push_str(", __jux_tmp");
                } else if matches!(&a.value, Expr::Literal(_) | Expr::Path(_)) {
                    // Plain `=` with a trivial value — no read step,
                    // nothing in the value can touch the receiver.
                    self.emit_expr_with_parent_prec(&ix.array, u8::MAX, false);
                    self.w.push_str(".__op_index_set(");
                    self.emit_expr(&ix.index);
                    self.w.push_str(", ");
                    self.emit_expr(&a.value);
                    if self.wrapper_value_needs_clone(&a.value) {
                        self.w.push_str(".clone()");
                    }
                } else {
                    // Plain `=` with a compound value (S12): hoist it
                    // first. The value may read the SAME receiver
                    // (`g[1] = g[0] + g.total()`), and two-phase
                    // borrows don't cover a `&mut`-needing call inside
                    // the `__op_index_set` args — inline emission
                    // trips E0499.
                    self.w.push_str("let __jux_tmp = ");
                    self.emit_expr(&a.value);
                    if self.wrapper_value_needs_clone(&a.value) {
                        self.w.push_str(".clone()");
                    }
                    self.w.push_str(";\n");
                    self.w.emit_indent();
                    self.emit_expr_with_parent_prec(&ix.array, u8::MAX, false);
                    self.w.push_str(".__op_index_set(");
                    self.emit_expr(&ix.index);
                    self.w.push_str(", __jux_tmp");
                }
                self.emitting_format_arg = prev;
                self.w.push_str(");\n");
                return;
            }
        }
        // **Static-block first-use trigger (§S.4.1).** Writing a static field is
        // an observable use, so run the class's once-guarded `__static_init()`
        // before the write. (`__static_init` is re-entrancy-safe, so a write
        // from inside the static block itself is a harmless no-op.) Emitted as
        // a leading statement; the assignment follows after re-indenting.
        if let Expr::Field(tf) = &a.target {
            if let Expr::Path(qn) = &*tf.object {
                if let Some(class_fqn) = self.path_resolves_to_class_in_emit(qn) {
                    let needs = self
                        .symbols
                        .classes
                        .get(&class_fqn)
                        .map(|c| {
                            c.has_static_init
                                && c.fields
                                    .get(tf.field.text.as_str())
                                    .map(|f| f.is_static)
                                    .unwrap_or(false)
                        })
                        .unwrap_or(false);
                    if needs {
                        self.emit_fqn_path_in_rust(&class_fqn, qn.segments.len() > 1);
                        self.w.push_str("::__static_init();\n");
                        self.w.emit_indent();
                    }
                }
            }
        }
        // **Direct write to a `!Send` (thread_local) static slot** —
        // `Registry.global = new Counter()`. The thread_local form has
        // no place expression to assign into, so the write routes
        // through the slot's own `RefCell`:
        //   Class_field.with(|__s| { *__s.borrow_mut() = <rhs>; });
        // Compound ops keep their operator on the deref'd place.
        // (Chained writes `Registry.global.n = 5` don't come here —
        // the target root is read as an rvalue handle and the write
        // goes through the OBJECT's wrapper RefCell.)
        if let Expr::Field(tf) = &a.target {
            if let Expr::Path(qn) = &*tf.object {
                if let Some(class_fqn) = self.path_resolves_to_class_in_emit(qn) {
                    let tl_field = self
                        .symbols
                        .classes
                        .get(&class_fqn)
                        .and_then(|c| c.fields.get(tf.field.text.as_str()))
                        .filter(|fs| fs.is_static)
                        .filter(|fs| self.static_field_is_thread_local(fs.is_ref, &fs.ty))
                        .map(|fs| (fs.ty.clone(), self.static_is_late(fs.is_ref, &fs.ty, fs.default.is_some()), fs.is_final))
                        .filter(|(_, late, is_final)| !is_final || *late)
                        .map(|(ty, late, _)| (ty, late));
                    if let Some((slot_ty, late)) = tl_field {
                        self.emit_fqn_path_in_rust(&class_fqn, qn.segments.len() > 1);
                        self.w.push('_');
                        self.w.push_str(&to_rust_ident(&tf.field.text));
                        self.w.push_str(".with(|__s| { *__s.borrow_mut() ");
                        if let Some(op) = a.op {
                            self.w.push_str(op.as_rust_str());
                        }
                        self.w.push_str("= ");
                        // S13: a nullable slot (`static Reg? global`) is an
                        // `Option<T>` cell — a non-null value needs the
                        // `Some(…)` lift, exactly like nullable field
                        // assigns elsewhere.
                        // An empty static (`static_is_late`) holds an
                        // `Option` too, which a write fills.
                        let wrap = (slot_ty.nullable || late)
                            && a.op.is_none()
                            && !is_null_literal(&a.value)
                            && !self.expression_is_already_nullable(&a.value);
                        if wrap {
                            self.w.push_str("Some(");
                        }
                        if late && wrap {
                            // The slot's own type, so a class value bound for
                            // an interface slot is converted to it.
                            self.emit_expr_coerced_to_iface(&slot_ty, &a.value);
                        } else {
                            self.emit_assign_rhs(&a.value);
                        }
                        if self.wrapper_value_needs_clone(&a.value) {
                            self.w.push_str(".clone()");
                        }
                        if wrap {
                            self.w.push(')');
                        }
                        self.w.push_str("; });\n");
                        return;
                    }
                }
            }
        }
        // Same interception for the BARE-NAME form inside the class's
        // own body (`g = new Counter();` inside `class Reg` ≡
        // `Reg.g = …`): a thread_local static slot has no place
        // expression, so the generic lvalue path would emit the
        // `.with(…clone())` READ shape as a target (rustc E0070).
        if let Expr::Path(qn) = &a.target {
            if qn.segments.len() == 1 {
                if let Some(class_name) = self.enclosing_class.clone() {
                    let name = &qn.segments[0].text;
                    let shadowed = self.current_fn_params.contains(name)
                        || self.local_types.iter().any(|s| s.contains_key(name));
                    let tl = if shadowed {
                        None
                    } else {
                        self.lookup_class_by_bare_or_fqn(&class_name)
                            .and_then(|c| c.fields.get(name.as_str()))
                            .filter(|fs| fs.is_static)
                            .filter(|fs| self.static_field_is_thread_local(fs.is_ref, &fs.ty))
                            .map(|fs| (fs.ty.clone(), self.static_is_late(fs.is_ref, &fs.ty, fs.default.is_some()), fs.is_final))
                            .filter(|(_, late, is_final)| !is_final || *late)
                            .map(|(ty, late, _)| (ty, late))
                    };
                    if let Some((slot_ty, late)) = tl {
                        self.w.push_str(&class_name);
                        self.w.push('_');
                        self.w.push_str(&to_rust_ident(name));
                        self.w.push_str(".with(|__s| { *__s.borrow_mut() ");
                        if let Some(op) = a.op {
                            self.w.push_str(op.as_rust_str());
                        }
                        self.w.push_str("= ");
                        // S13: nullable slot — see the qualified-name
                        // branch above.
                        // An empty static (`static_is_late`) holds an
                        // `Option` too, which a write fills.
                        let wrap = (slot_ty.nullable || late)
                            && a.op.is_none()
                            && !is_null_literal(&a.value)
                            && !self.expression_is_already_nullable(&a.value);
                        if wrap {
                            self.w.push_str("Some(");
                        }
                        if late && wrap {
                            // The slot's own type, so a class value bound for
                            // an interface slot is converted to it.
                            self.emit_expr_coerced_to_iface(&slot_ty, &a.value);
                        } else {
                            self.emit_assign_rhs(&a.value);
                        }
                        if self.wrapper_value_needs_clone(&a.value) {
                            self.w.push_str(".clone()");
                        }
                        if wrap {
                            self.w.push(')');
                        }
                        self.w.push_str("; });\n");
                        return;
                    }
                }
            }
        }
        // **Property-setter routing (JUX-MISSING-DEFS §M.7).** When the
        // target is `obj.Prop` and `Prop` names a property with a
        // settable accessor (`set` / `init`), lower the write to a call
        // on the synthesized setter: `obj.__set_Prop(value)`. This runs
        // BEFORE the wrapper-field-write branch so custom setters (with
        // validation) actually fire instead of the write hitting the
        // backing field directly. Constructor bodies don't reach here
        // for auto-properties — the desugarer rewrote `this.AutoProp`
        // to the backing field `this.__prop_AutoProp` before emission.
        // Plain `=` only (compound `+=` on a property isn't in §M.7).
        if a.op.is_none() {
            if let Expr::Field(tf) = &a.target {
                if !tf.safe {
                    if let Some(prop) = self
                        .property_on_receiver(&tf.object, &tf.field.text)
                        .cloned()
                    {
                        if prop.setter.is_some() {
                            self.emit_property_setter_call(
                                &tf.object,
                                &tf.field.text,
                                &a.value,
                                prop.ty.nullable,
                            );
                            return;
                        }
                        // Read-only property write outside the ctor —
                        // tycheck already fired the diagnostic; fall
                        // through to a backing-field write so the
                        // emitted Rust still type-checks (best-effort).
                        if prop.has_backing_field {
                            self.emit_property_backing_write(&tf.object, &tf.field.text, a);
                            return;
                        }
                    }
                }
            }
            // **Bare-name property write** (`Loading = true;` inside a
            // method — implicit `this`, §M.7/§P.9). Routes to the
            // synthesized setter exactly like `this.Loading = …`.
            // Guarded against shadowing: a parameter or local with the
            // same name wins (it's an ordinary variable assignment).
            if let Expr::Path(qn) = &a.target {
                if qn.segments.len() == 1 {
                    let name = qn.segments[0].text.clone();
                    let shadowed = self.current_fn_params.contains(&name)
                        || self.local_types.iter().any(|s| s.contains_key(&name))
                        || self.nullable_locals.contains(&name);
                    if !shadowed {
                        let prop = self
                            .enclosing_class
                            .clone()
                            .and_then(|c| self.lookup_class_ast_by_bare_or_fqn(&c))
                            .and_then(|cd| {
                                cd.properties.iter().find(|p| p.name.text == name).cloned()
                            });
                        if let Some(prop) = prop {
                            if prop.setter.is_some() {
                                if prop.is_static {
                                    let setter = juxc_ast::desugar_static_setter_name(&name);
                                    self.w.push_str("Self::");
                                    self.w.push_str(&setter);
                                    self.w.push('(');
                                    self.emit_property_setter_arg(&a.value, prop.ty.nullable);
                                    self.w.push_str(");\n");
                                } else {
                                    let this_expr = Expr::This(juxc_source::Span::DUMMY);
                                    self.emit_property_setter_call(
                                        &this_expr,
                                        &name,
                                        &a.value,
                                        prop.ty.nullable,
                                    );
                                }
                                return;
                            }
                        }
                    }
                }
            }
        }
        // `ref` FIELD store-through (§M.13): `obj.x = v` where `x` is
        // a `ref` field writes INTO the shared cell. The owner is read
        // with a SHARED borrow (the handle itself never changes); the
        // RHS evaluates into a temp first, like every store-through.
        if let Expr::Field(tf) = &a.target {
            if self.field_decl_is_ref(&tf.object, &tf.field.text) {
                let prev = self.emitting_format_arg;
                self.emitting_format_arg = false;
                // A nullable `ref` field holds an `Option<T>`: lift a plain
                // value into it, as every nullable store does.
                let wrap = self
                    .receiver_class_bare(&tf.object)
                    .or_else(|| self.enclosing_class.clone())
                    .is_some_and(|cls| self.class_field_is_nullable_in_chain(&cls, &tf.field.text))
                    && a.op.is_none()
                    && !is_null_literal(&a.value)
                    && !self.expression_is_already_nullable(&a.value);
                self.w.push_str("{ let __jux_v = ");
                if wrap {
                    self.w.push_str("Some(");
                }
                self.emit_assign_rhs(&a.value);
                if wrap {
                    self.w.push(')');
                }
                self.w.push_str("; *");
                let depth = if self.receiver_is_wrapper_class(&tf.object) {
                    self.wrapper_field_parent_depth(&tf.object, &tf.field.text)
                } else {
                    None
                };
                self.emitting_method_receiver = true;
                self.emit_expr(&tf.object);
                self.emitting_method_receiver = false;
                if let Some(d) = depth {
                    self.w.push_str(".0");
                    self.w.push_str(self.recv_read(&tf.object));
                    for _ in 0..d {
                        self.w.push_str(".__parent");
                    }
                }
                self.w.push('.');
                self.w.push_str(&to_rust_ident(&tf.field.text));
                self.w.push_str(".borrow_mut() ");
                if let Some(op) = a.op {
                    self.w.push_str(op.as_rust_str());
                }
                self.w.push_str("= __jux_v; }\n");
                self.emitting_format_arg = prev;
                return;
            }
        }
        // `ref` binding store-through (§M.13): `x = v` on a `ref`
        // local/param writes INTO the shared cell, so every alias
        // observes it. The RHS evaluates into a temp first — it may
        // read the same cell (`x = x + 1`), and an inline RHS read's
        // borrow guard would overlap the store's `borrow_mut`.
        if let Expr::Path(qn) = &a.target {
            if qn.segments.len() == 1 && self.ref_locals.contains(&qn.segments[0].text) {
                let name = qn.segments[0].text.clone();
                let prev = self.emitting_format_arg;
                self.emitting_format_arg = false;
                // A nullable `ref` slot (`ref int? n`) holds an `Option<T>`:
                // storing a plain value lifts it, exactly as a nullable
                // local or field store does.
                let wrap = self.nullable_locals.contains(&name)
                    && a.op.is_none()
                    && !is_null_literal(&a.value)
                    && !self.expression_is_already_nullable(&a.value);
                self.w.push_str("{ let __jux_v = ");
                if wrap {
                    self.w.push_str("Some(");
                }
                self.emit_assign_rhs(&a.value);
                if wrap {
                    self.w.push(')');
                }
                self.w.push_str("; *");
                self.w.push_str(&to_rust_ident(&name));
                self.w.push_str(".borrow_mut() ");
                if let Some(op) = a.op {
                    self.w.push_str(op.as_rust_str());
                }
                self.w.push_str("= __jux_v; }\n");
                self.emitting_format_arg = prev;
                return;
            }
        }
        // String `+=` special-case: Rust's `String + String` and
        // `String += String` aren't implemented (only the
        // `&str`-RHS variants exist), and emitting the regular
        // `s += rhs` path would force the literal-coerce on the
        // RHS to produce a `String` that Rust then rejects. The
        // idiomatic form is `s.push_str(&rhs)` — works for both
        // `String` and `&str` RHS via `AsRef<str>` semantics.
        // A field of a class object is written through the object's cell,
        // which the wrapper-field store below does (appending there too).
        let target_in_cell = matches!(&a.target, Expr::Field(tf)
            if !tf.safe && self.receiver_is_wrapper_class(&tf.object));
        if matches!(a.op, Some(juxc_ast::BinaryOp::Add))
            && !target_in_cell
            && matches!(
                self.expr_types.get(&expr_span_of(&a.target)),
                Some(Ty::String),
            )
        {
            // A non-text right operand renders the way `s + x` renders it.
            // `s += 1` is the same operation as `s = s + 1` (§7.14), and
            // `push_str(&1)` is not: it does not compile. `__jux_show!`
            // resolves to `Display` where there is one and `Debug` otherwise,
            // which is exactly what the concat path already uses.
            let rhs_is_text = matches!(
                self.expr_types.get(&expr_span_of(&a.value)),
                Some(Ty::String),
            ) || matches!(&a.value, Expr::Literal(juxc_ast::Literal::String(..)));
            self.emitting_lvalue = true;
            self.emit_expr(&a.target);
            self.emitting_lvalue = false;
            // A string LITERAL is already the borrowed form, so it goes in as
            // itself: `s.push_str("b")`, not `s.push_str(&"b")`, which is what
            // a person would write and what the deref was quietly undoing.
            let literal_rhs = matches!(&a.value, Expr::Literal(juxc_ast::Literal::String(..)));
            self.w.push_str(if literal_rhs { ".push_str(" } else { ".push_str(&" });
            if !rhs_is_text {
                self.w.push_str("crate::__jux_show!(");
            }
            // Borrow context so a literal RHS stays `&str` (no
            // wasted `.to_string()`).
            let prev = self.emitting_format_arg;
            self.emitting_format_arg = true;
            self.emit_assign_rhs(&a.value);
            self.emitting_format_arg = prev;
            if !rhs_is_text {
                self.w.push(')');
            }
            self.w.push_str(");\n");
            return;
        }
        // Mutable-static target: evaluate the RHS first into a local
        // (releasing any locks the RHS itself takes), then acquire
        // the LHS lock once for the write. Without this scoping the
        // statement `Class.x = …` deadlocks whenever the RHS reads
        // the same mutable static (`x = x + 1`, `Class.x = Class.x`,
        // …) because the LHS's `MutexGuard` is a statement-scoped
        // temporary that's still live while the RHS runs. Compound
        // forms (`x += rhs`) get the same wrap so `x += x` doesn't
        // hit the same trap. See §CR.5.7 in
        // `JUX-CLASS-REPRESENTATION-ADDENDUM.md` for the lowering
        // contract.
        let target_is_mutable_static = self.target_is_mutable_static(&a.target);
        if target_is_mutable_static {
            self.w.push_str("{ let __jux_v = ");
            self.emit_assign_rhs(&a.value);
            self.w.push_str("; ");
            self.emitting_lvalue = true;
            self.emit_expr(&a.target);
            self.emitting_lvalue = false;
            if let Some(op) = a.op {
                self.w.push(' ');
                self.w.push_str(op.as_rust_str());
                self.w.push_str("= __jux_v");
            } else {
                self.w.push_str(" = __jux_v");
            }
            self.w.push_str("; }\n");
            return;
        }
        // Wrapper-class field write (§CR.4.1): `obj.f = v` where `obj`
        // is a wrapper-shape class. Field state lives inside
        // `Rc<RefCell<C_Inner>>`, so we evaluate the RHS into a
        // statement-scoped temp first (releasing any `borrow()` the
        // RHS itself takes — `obj.f = obj.g` must not deadlock the
        // RefCell), then take a one-statement `borrow_mut()` for the
        // write:
        //
        //   { let __jux_v = <rhs>; obj.0.borrow_mut().f = __jux_v; }
        //
        // Compound forms (`obj.f += rhs`) use the same wrap so
        // `obj.f += obj.f` releases the read borrow before the
        // write borrow is taken. This mirrors the mutable-static
        // scoped-temp shape above (§CR.5.7).
        // **Field WRITE through a polymorphic-base reference** → `__set_f(v)`.
        // A base-typed value is a `Rc<dyn …Kind>` that can't expose struct
        // fields; the generated setter writes through interior mutability. A
        // compound op (`+=`) becomes a read-modify-write through the accessors:
        // `r.__set_f(r.__get_f() OP v)`.
        if let Expr::Field(tf) = &a.target {
            if !tf.safe && !matches!(&*tf.object, Expr::This(_)) {
                if let Some(bare) = self.receiver_class_bare(&tf.object) {
                    if self.is_poly_base_class(&bare) {
                        let field_info =
                            self.lookup_field_by_bare_or_fqn(&bare, &tf.field.text)
                                .map(|(fsig, _)| {
                                    (
                                        // Every non-private field has the
                                        // accessors, as for a read (ERRATA
                                        // E138: a default-visibility
                                        // field was written in place).
                                        !matches!(fsig.visibility, juxc_ast::Visibility::Private),
                                        fsig.ty.clone(),
                                    )
                                });
                        if let Some((true, fty)) = field_info {
                            let field = tf.field.text.clone();
                            self.emit_expr(&tf.object);
                            self.w.push_str(".__set_");
                            self.w.push_str(&to_rust_ident(&field));
                            self.w.push('(');
                            if let Some(op) = a.op {
                                // Read-modify-write: `r.__get_f() OP value`.
                                self.emit_expr(&tf.object);
                                self.w.push_str(".__get_");
                                self.w.push_str(&to_rust_ident(&field));
                                self.w.push_str("() ");
                                self.w.push_str(op.as_rust_str());
                                self.w.push(' ');
                                self.emit_assign_rhs(&a.value);
                            } else if !matches!(
                                self.iface_coercion_to(&fty, &a.value),
                                crate::analysis::IfaceCoercion::None,
                            ) {
                                self.emit_expr_coerced_to_iface(&fty, &a.value);
                            } else {
                                self.emit_assign_rhs(&a.value);
                                if self.wrapper_value_needs_clone(&a.value) {
                                    self.w.push_str(".clone()");
                                }
                            }
                            self.w.push_str(");\n");
                            return;
                        }
                    }
                }
            }
        }
        if let Expr::Field(tf) = &a.target {
            if !tf.safe && self.receiver_is_wrapper_class(&tf.object) {
                // `weak` field store (§6.5): the slot holds a non-owning
                // `Weak`, so a class RHS is downgraded and `null` clears it to
                // an empty `Weak`. Only plain `=` is meaningful (a compound op
                // on a weak ref has no meaning — tycheck never produces one).
                // The RHS is computed into a temp first so any borrow it takes
                // is released before the `borrow_mut()` for the write.
                if a.op.is_none()
                    && self
                        .wrapper_weak_field_target(&tf.object, &tf.field.text)
                        .is_some()
                {
                    let depth = self
                        .wrapper_field_parent_depth(&tf.object, &tf.field.text)
                        .unwrap_or(0);
                    self.w.push_str("{ let __jux_v = ");
                    if matches!(&a.value, Expr::Literal(juxc_ast::Literal::Null)) {
                        self.w.push_str("std::rc::Weak::new()");
                    } else {
                        self.w.push_str("std::rc::Rc::downgrade(&(");
                        self.emit_expr(&a.value);
                        self.w.push_str(").0)");
                    }
                    self.w.push_str("; ");
                    self.emit_expr(&tf.object);
                    self.w.push_str(".0");
                    self.w.push_str(self.recv_write(&tf.object));
                    for _ in 0..depth {
                        self.w.push_str(".__parent");
                    }
                    self.w.push('.');
                    self.w.push_str(&to_rust_ident(&tf.field.text));
                    self.w.push_str(" = __jux_v; }\n");
                    return;
                }
                // Walk the `__parent` chain to the slot that actually
                // declares the field — inherited-field writes
                // (`child.parentField = v`) land deeper in the inner
                // (`child.0.borrow_mut().__parent.field = v`). A `None`
                // depth (no such instance field) shouldn't reach here
                // for a wrapper receiver, but fall back to depth 0 so
                // the emitted Rust still type-checks against the
                // receiver's own class.
                let depth = self
                    .wrapper_field_parent_depth(&tf.object, &tf.field.text)
                    .unwrap_or(0);
                // **Compound assignment keeps Java's order** (JLS 15.26.2): the
                // field's old value is read BEFORE the right side runs. Binding
                // only the right side first (the borrow-safe shape below) read
                // the field after it, so `n += inc()` with an `inc` that bumps
                // `n` added to the new value. When the right side may run Jux
                // code, the old value is bound first and stored back just
                // before the operator applies (ERRATA E119).
                let keep_old = a.op.is_some()
                    && matches!(&*tf.object, Expr::This(_) | Expr::Path(_))
                    && self.operand_may_run_jux_code(&a.value);
                if keep_old {
                    self.w.push_str("{ let __jux_old = ");
                    self.emit_expr(&a.target);
                    if self.wrapper_value_needs_clone(&a.target) || self.value_place_needs_clone(&a.target) {
                        self.w.push_str(".clone()");
                    }
                    self.w.push_str("; let __jux_v = ");
                } else {
                    self.w.push_str("{ let __jux_v = ");
                }
                let assign_nullable = a.op.is_none() && self.assign_target_is_nullable(&a.target);
                // Base/interface upcast (S8): a derived RHS stored into a
                // base- or interface-typed field must coerce exactly like the
                // general store path below (`.into()` for a concrete base,
                // `Rc<dyn …>` for an interface). Without this, a wrapper
                // class's field write skips the upcast the legacy Inline path
                // applied — e.g. a `RuntimeException` catch binder stored into
                // an `Exception?` field (now that every class is RcRefCell,
                // this store-through path is the only one such writes take).
                let iface_tref = if a.op.is_none() {
                    self.assign_iface_coercion_tref(&a.target, &a.value)
                } else {
                    None
                };
                if let Some(tref) = iface_tref {
                    self.emit_expr_coerced_to_iface(&tref, &a.value);
                } else {
                    self.emit_arg_with_nullable_wrap(&a.value, assign_nullable);
                    // Wrapper-class share-on-store: a wrapped place stored
                    // into a field hands the field a SHARED handle (§CR.4.1).
                    // A non-`Copy` value place with a later reader is copied in
                    // instead of moved out of the binding.
                    if !assign_nullable
                        && (self.wrapper_value_needs_clone(&a.value)
                            || self.value_place_needs_clone(&a.value))
                    {
                        self.w.push_str(".clone()");
                    }
                }
                self.w.push_str("; ");
                // LHS place expression with a MUTABLE borrow.
                let place_mark = self.w.mark();
                self.emit_expr(&tf.object);
                self.w.push_str(".0");
                self.w.push_str(self.recv_write(&tf.object));
                for _ in 0..depth {
                    self.w.push_str(".__parent");
                }
                self.w.push('.');
                self.w.push_str(&to_rust_ident(&tf.field.text));
                if keep_old {
                    let place = self.w.text_from(place_mark).to_string();
                    self.w.push_str(" = __jux_old; ");
                    self.w.push_str(&place);
                }
                // `buf += s` on a `String` field appends, as the local form
                // above does: Rust has no `String += String`.
                let class_of_field = if matches!(&*tf.object, Expr::This(_)) {
                    self.enclosing_class.clone()
                } else {
                    self.receiver_class_bare(&tf.object)
                };
                let string_field = class_of_field
                    .and_then(|c| self.lookup_class_field_ty_in_chain(&c, &tf.field.text))
                    .is_some_and(|ty| matches!(ty, Ty::String));
                if matches!(a.op, Some(juxc_ast::BinaryOp::Add)) && string_field {
                    let rhs_is_text = matches!(
                        self.expr_types.get(&expr_span_of(&a.value)),
                        Some(Ty::String),
                    ) || matches!(&a.value, Expr::Literal(juxc_ast::Literal::String(..)));
                    self.w.push_str(if rhs_is_text {
                        ".push_str(&__jux_v)"
                    } else {
                        ".push_str(&crate::__jux_show!(__jux_v))"
                    });
                } else if let Some(op) = a.op {
                    self.w.push(' ');
                    self.w.push_str(op.as_rust_str());
                    self.w.push_str("= __jux_v");
                } else {
                    self.w.push_str(" = __jux_v");
                }
                self.w.push_str("; }\n");
                return;
            }
        }
        // Wrapper-field INDEXED write into a FIXED array field —
        // `this.slots[i] = v` where `slots` is a `[T; N]`, which has no cell
        // of its own and so must be written through the owner's.
        //
        // A collection or dynamic-array field is a handle (§6.5.1) and does
        // NOT come here: it goes to `emit_handle_index_assign`, which hoists
        // the field read so the owner's guard dies before the store, and
        // which shapes the key correctly for a map. This branch used to take
        // both and hard-coded `(index) as usize`, so a map-typed field write
        // emitted `("a".to_string()) as usize`.
        if let Expr::Index(ix) = &a.target {
            if let Expr::Field(af) = &*ix.array {
                if self.expr_is_collection_handle(&ix.array) {
                    // Fall through to the statement-scoped handle path.
                } else {
                let depth = if self.receiver_is_wrapper_class(&af.object) {
                    self.wrapper_field_parent_depth(&af.object, &af.field.text)
                } else {
                    None
                };
                if let Some(depth) = depth {
                    let prev = self.emitting_format_arg;
                    self.emitting_format_arg = false;
                    // A collection field is a reference type (§6.5.1): the write
                    // lands in the COLLECTION's own cell, so the owner only needs
                    // a shared borrow to reach the handle. Taking the exclusive
                    // one here would make a write to one field conflict with a
                    // read of a sibling for no reason.
                    let handle = self.expr_is_collection_handle(&ix.array);
                    let checked = self.index_is_jux_sequence(&ix.array);
                    self.w.push_str("{ let __jux_v = ");
                    self.emit_assign_rhs(&a.value);
                    self.w.push_str(if checked { "; let __jux_i = crate::JuxIx((" } else { "; let __jux_i = (" });
                    self.emit_expr(&ix.index);
                    self.w.push_str(if checked { ") as i128); " } else { ") as usize; " });
                    self.emitting_method_receiver = true;
                    self.emit_expr(&af.object);
                    self.emitting_method_receiver = false;
                    self.w.push_str(".0");
                    self.w.push_str(if handle {
                        self.recv_read(&af.object)
                    } else {
                        self.recv_write(&af.object)
                    });
                    for _ in 0..depth {
                        self.w.push_str(".__parent");
                    }
                    self.w.push('.');
                    self.w.push_str(&to_rust_ident(&af.field.text));
                    if handle {
                        self.w.push_str(".borrow_mut()");
                    }
                    self.w.push_str("[__jux_i]");
                    if let Some(op) = a.op {
                        self.w.push(' ');
                        self.w.push_str(op.as_rust_str());
                        self.w.push_str("= __jux_v");
                    } else {
                        self.w.push_str(" = __jux_v");
                    }
                    self.w.push_str("; }\n");
                    self.emitting_format_arg = prev;
                    return;
                }
                }
            }
        }
        // **An indexed write through a §6.5 handle is statement-scoped.**
        // Handled before the generic path below, which would leave the store's
        // exclusive borrow live while the index and value are still being
        // evaluated.
        if self.emit_handle_index_assign(a) {
            return;
        }
        if self.emit_element_field_assign(a) {
            return;
        }
        // LHS: emit with the lvalue flag set so `emit_field` skips its
        // String-read `.clone()` insertion.
        self.emitting_lvalue = true;
        self.emit_expr(&a.target);
        self.emitting_lvalue = false;
        // Compound assignment lowers to Rust's matching `op=`:
        // `x += y`, `arr[i] *= n`, etc. Rust evaluates the place
        // expression exactly once even for side-effecting shapes
        // like `arr[next()] += 1`, so we don't have to introduce
        // any temp. The op spelling is the regular Rust binary
        // operator with `=` appended.
        let is_compound = a.op.is_some();
        if let Some(op) = a.op {
            self.w.push(' ');
            self.w.push_str(op.as_rust_str());
            self.w.push_str("= ");
        } else {
            self.w.push_str(" = ");
        }
        self.emit_assign_stored_value(&a.target, &a.value, is_compound);
        self.w.push_str(";\n");
    }

    /// True when emitting `e` provably takes NO cell borrow and has no side
    /// effects, so it may stay inline inside a place that already holds one.
    ///
    /// Deliberately the INVERSE of asking "does this alias the handle being
    /// written?" -- that is a question about runtime object identity, and no
    /// syntactic answer to it is right:
    ///
    /// ```jux
    /// int[] b = a;   a[i] = b[0];   // different names, one cell
    /// a[i] = this.rows[0];          // rows[0] IS a
    /// a[i] = compute();             // compute() reaches a
    /// ```
    ///
    /// So the question asked here is closed and conservative: anything not
    /// listed answers `false` and gets bound to a temporary first. Being wrong
    /// costs one redundant `let`; being wrong the other way was a runtime
    /// abort in the user's program.
    fn expr_takes_no_borrow(&self, e: &Expr) -> bool {
        match e {
            Expr::Literal(_) => true,
            // A bare LOCAL or PARAM emits as its own binding name and takes
            // no borrow. A bare FIELD does: implicit `this` makes it
            // `self.0.borrow()...`. Asked the negative way round, because
            // `local_types` is not populated for every binding shape at every
            // emission point, and a local missing from it would be hoisted
            // needlessly -- a `var i = 0;` used as an index is the common case.
            Expr::Path(qn) if qn.segments.len() == 1 => {
                let n = qn.segments[0].text.as_str();
                !self.bare_name_is_instance_member(n)
            }
            Expr::Unary(u) => self.expr_takes_no_borrow(&u.operand),
            Expr::Cast(c) => self.expr_takes_no_borrow(&c.value),
            Expr::Binary(b) => {
                self.expr_takes_no_borrow(&b.left) && self.expr_takes_no_borrow(&b.right)
            }
            // Field, Index, Call, This, interpolation, `new`, lambdas, switch:
            // every one of them can borrow, allocate, or run user code.
            _ => false,
        }
    }

    /// True when a bare single-segment name is an implicit-`this` member of
    /// the enclosing class -- a field or a property -- rather than a local,
    /// parameter or one of this lowering's own temporaries.
    ///
    /// A member read borrows the owner; a binding read does not.
    pub(crate) fn bare_name_is_instance_member(&self, name: &str) -> bool {
        // `__jux_` names are the backend's temporaries, all but the handle a
        // lifted anonymous class holds on the enclosing object, a field
        // (ERRATA E138).
        if (name.starts_with("__jux_") && name != juxc_tycheck::anon_lift::OUTER_FIELD)
            || self.current_fn_params.contains(name)
            || self.local_types.iter().any(|scope| scope.contains_key(name))
            || self.nullable_locals.contains(name)
            || self.ref_locals.contains(name)
        {
            return false;
        }
        let Some(cls) = self.enclosing_class.clone() else { return false };
        let Some(decl) = self.lookup_class_ast_by_bare_or_fqn(&cls) else { return false };
        decl.fields.iter().any(|fd| fd.name.text == name && !fd.is_static)
            || decl.properties.iter().any(|p| p.name.text == name)
    }

    /// A synthetic single-segment path, for referring to a temporary this
    /// lowering just bound.
    fn temp_path(name: &str, span: juxc_source::Span) -> Expr {
        Expr::Path(juxc_ast::QualifiedName {
            segments: vec![juxc_ast::Ident { text: name.to_string(), span }],
            span,
        })
    }

    /// Lower an indexed write THROUGH a collection or array handle with
    /// statement-scoped borrows, per `JUX-CLASS-REPRESENTATION-ADDENDUM.md`
    /// §CR.4.1 (NORMATIVE): "evaluate `expr` first, then take a one-statement
    /// `borrow_mut()` to store it".
    ///
    /// The receiver, index and value are each bound to a temporary -- in that
    /// order, which is the order `JUX-SEMANTICS-ADDENDUM.md` §S.1 already
    /// mandates for `arr[index] = value` -- unless they provably take no
    /// borrow. The store's `borrow_mut()` is then the only live guard on the
    /// cell, so `a[j] = a[j + 1]` and `outer[0][1] = outer[0][0]` mean what
    /// they say instead of aborting.
    ///
    /// Hoisting the RECEIVER is what makes the nested case work: reading
    /// `outer[0]` out of the outer cell clones the row handle, so the outer
    /// guard dies at the temporary's semicolon and only the row's borrow
    /// survives into the store.
    ///
    /// Returns true when it emitted the statement.
    /// A write to a FIELD of an element held in a collection handle
    /// (`cs[0].n = cs[1].m + 1;`, a `@layout(c)` struct array). The store
    /// takes `borrow_mut()` on the cell, and a value that reads the same cell
    /// would hold its `borrow()` alive into the store -- Rust evaluates the
    /// right side first, but its temporaries live to the end of the statement.
    /// The value goes into a temporary of its own statement first, the same
    /// shape `emit_handle_index_assign` gives a whole-element write.
    ///
    /// Returns true when it emitted the statement.
    fn emit_element_field_assign(&mut self, a: &AssignStmt) -> bool {
        let Expr::Field(tf) = &a.target else { return false };
        if tf.safe || self.receiver_is_wrapper_class(&tf.object) {
            return false;
        }
        let mut cursor = tf.object.as_ref();
        let mut through_handle = false;
        loop {
            match cursor {
                Expr::Field(f) => cursor = &f.object,
                Expr::Index(ix) => {
                    through_handle |= self.expr_is_collection_handle(&ix.array);
                    cursor = &ix.array;
                }
                _ => break,
            }
        }
        if !through_handle || self.expr_takes_no_borrow(&a.value) {
            return false;
        }
        self.w.emit_indent();
        self.w.push_str("{ let __jux_v = ");
        self.emit_assign_rhs(&a.value);
        self.w.push_str("; ");
        self.emitting_lvalue = true;
        self.emit_expr(&a.target);
        self.emitting_lvalue = false;
        match a.op {
            Some(op) => {
                self.w.push(' ');
                self.w.push_str(op.as_rust_str());
                self.w.push_str("= __jux_v; }
");
            }
            None => self.w.push_str(" = __jux_v; }
"),
        }
        true
    }

    fn emit_handle_index_assign(&mut self, a: &AssignStmt) -> bool {
        let Expr::Index(ix) = &a.target else { return false };
        // A fixed `[T; N]` local or a const context has no cell to borrow.
        if !self.expr_is_collection_handle(&ix.array) {
            return false;
        }
        let map_target = self.index_takes_ref_key(&ix.array);
        // A COMPOUND write to a map (`m[k] += 1`) is a read-modify-write that
        // `.insert` alone does not express. Left on the general path rather
        // than lowered to something that looks right and is not.
        if map_target && a.op.is_some() {
            return false;
        }
        let hoist_recv = !self.expr_takes_no_borrow(&ix.array);
        let hoist_idx = !self.expr_takes_no_borrow(&ix.index);
        let hoist_val = !self.expr_takes_no_borrow(&a.value);
        let block = hoist_recv || hoist_idx || hoist_val;
        let map_index = map_target;
        let is_compound = a.op.is_some();

        self.w.emit_indent();
        if block {
            self.w.push_str("{ ");
        }
        if hoist_recv {
            self.w.push_str("let __jux_c = ");
            self.emit_expr(&ix.array);
            // A bare local or parameter emits as its own binding name, so
            // binding it to a temporary would MOVE the handle and leave the
            // original unusable. Sharing it is an `Rc` refcount bump -- the
            // same thing every other handle read does. A field or element read
            // already clones on its way out of the owner's guard.
            if matches!(&*ix.array, Expr::Path(_)) {
                self.w.push_str(".clone()");
            }
            self.w.push_str("; ");
        }
        if hoist_idx {
            self.w.push_str("let __jux_i = ");
            let prev = std::mem::take(&mut self.emitting_format_arg);
            self.emit_expr(&ix.index);
            self.emitting_format_arg = prev;
            self.w.push_str("; ");
        }
        if hoist_val {
            self.w.push_str("let __jux_v = ");
            self.emit_assign_stored_value(&a.target, &a.value, is_compound);
            self.w.push_str("; ");
        }
        // The store. Exactly one borrow, taken last.
        if hoist_recv {
            self.w.push_str("__jux_c");
        } else {
            self.emitting_method_receiver = true;
            self.emit_expr(&ix.array);
            self.emitting_method_receiver = false;
        }
        self.w.push_str(".borrow_mut()");
        let key = if hoist_idx {
            Self::temp_path("__jux_i", a.span)
        } else {
            ix.index.as_ref().clone()
        };
        // **A map write is an insert.** Rust's `HashMap` implements `Index`
        // but deliberately not `IndexMut` -- indexing a missing key would have
        // to invent a value -- so `m[k] = v` cannot lower to an indexed store
        // at all. `.insert(k, v)` is what the program means.
        if map_index {
            self.w.push_str(".insert(");
            let prev = std::mem::take(&mut self.emitting_format_arg);
            self.emit_expr(&key);
            self.emitting_format_arg = prev;
            self.w.push_str(", ");
            if hoist_val {
                self.w.push_str("__jux_v");
            } else {
                self.emit_assign_stored_value(&a.target, &a.value, is_compound);
            }
            self.w.push_str(if block { "); }\n" } else { ");\n" });
            return true;
        }
        let checked = self.index_is_jux_sequence(&ix.array);
        self.emit_index_key(map_index, checked, &key);
        if let Some(op) = a.op {
            self.w.push(' ');
            self.w.push_str(op.as_rust_str());
            self.w.push_str("= ");
        } else {
            self.w.push_str(" = ");
        }
        if hoist_val {
            self.w.push_str("__jux_v");
        } else {
            self.emit_assign_stored_value(&a.target, &a.value, is_compound);
        }
        self.w.push_str(if block { "; }\n" } else { ";\n" });
        true
    }

    /// Emit an assignment's stored VALUE with every coercion the target slot
    /// demands: nullable `Some(..)` lift, interface / base upcast, numeric
    /// widening, and the wrapper-class share-clone.
    ///
    /// Shared by the inline store and by the hoisting path, so a value bound
    /// to a temporary gets exactly what an inline one would. The previous
    /// hoist rewrote the value to a synthetic `__jux_av` path and re-entered
    /// the store, where every one of these consults the VALUE's type and finds
    /// nothing for a name the program never wrote -- silently dropping the
    /// coercion.
    pub(crate) fn emit_assign_stored_value(
        &mut self,
        target: &Expr,
        value: &Expr,
        is_compound: bool,
    ) {
        // The value reads the local it replaces (`cur = cur.next!!;`):
        // evaluate it in its own `let` so its `borrow()` guard is gone before
        // the store (see `assign_rhs_reads_target`).
        if std::mem::take(&mut self.assign_rhs_reads_target) {
            self.w.push_str("{ let next = ");
            self.emit_assign_stored_value_inner(target, value, is_compound);
            self.w.push_str("; next }");
            return;
        }
        self.emit_assign_stored_value_inner(target, value, is_compound);
    }

    /// [`Self::emit_assign_stored_value`] without the evaluate-first wrapper.
    fn emit_assign_stored_value_inner(
        &mut self,
        target: &Expr,
        value: &Expr,
        is_compound: bool,
    ) {
        let a_target = target;
        let a_value = value;
        // Nullable-field assign coercion: when the LHS is a field
        // whose declared type is `T?` and the RHS isn't already
        // nullable-shaped, wrap RHS in `Some(...)`. Skipped for
        // compound forms (`obj.x += y`) because `Option<T> +=` has
        // no sensible meaning and rustc will surface the misuse.
        let assign_nullable = !is_compound && self.assign_target_is_nullable(a_target);
        // Interface-typed LHS (`s = new Square(...)` where `s: Shape`):
        // coerce the RHS into the `Rc<dyn Trait>` representation instead of
        // the plain value + wrapper-clone path. The target's interface name
        // comes from its inferred type; we synthesize a bare `TypeRef` to
        // feed the shared coercion helper.
        let iface_tref = if is_compound {
            None
        } else {
            self.assign_iface_coercion_tref(a_target, a_value)
        };
        if !is_compound
            && matches!(a_value, Expr::Literal(juxc_ast::Literal::Null))
            && self.assign_target_is_raw_pointer(a_target)
        {
            // A `null` assigned to a raw-pointer field is a null pointer, not
            // `None` (§L.6.1). No wrapper-clone / nullable-wrap applies.
            self.w.push_str("std::ptr::null_mut()");
        } else if let Some(tref) = iface_tref {
            self.emit_expr_coerced_to_iface(&tref, a_value);
        } else {
            // Numeric coercion into a typed target: `m = v.len();` (uint -> int)
            // or `longVar = intExpr;` (int -> long widening). Cast the RHS to the
            // target's numeric type when it differs; never narrows. A compound
            // assignment widens its operand the same way (`d += anInt`, `d++`),
            // since Rust has no `f64 += isize`. Skipped for nullable assigns.
            // Into a nullable numeric slot the cast goes inside the `Some(...)`:
            // `slot = w;` with `int? slot` and `uint w` is `Some((w) as isize)`.
            let num_widen = if assign_nullable {
                match self.receiver_ty_of(a_target) {
                    Some(Ty::Nullable(inner)) => match *inner {
                        Ty::Primitive(p) if !self.expression_is_already_nullable(a_value) => {
                            self.numeric_widen_or_arm(a_value, p)
                        }
                        _ => None,
                    },
                    _ => None,
                }
            } else {
                self.operand_primitive(a_target)
                    .and_then(|t| self.numeric_widen_or_arm(a_value, t))
            };
            if let (true, Some(cast)) = (assign_nullable, num_widen) {
                self.w.push_str("Some((");
                self.emit_expr(a_value);
                self.w.push_str(") as ");
                self.w.push_str(cast);
                self.w.push(')');
                return;
            }
            let widen_inner =
                num_widen.is_some() && crate::exprs::cast_needs_inner_parens(a_value);
            if num_widen.is_some() {
                self.w.push('(');
                if widen_inner {
                    self.w.push('(');
                }
            }
            self.emit_arg_with_nullable_wrap(a_value, assign_nullable);
            // Wrapper-class share-on-assign (§CR.4.1): when the RHS is a
            // wrapped place (`Path`/`this` local or `xs[i]` index read), the
            // assignment must SHARE the same instance — append the cheap `Rc`
            // refcount-bump clone instead of moving out of the place. Skipped
            // for compound forms (`x += y` has no wrapped-place meaning) and
            // when the value was lifted into `Some(...)` (a nullable field
            // never takes a bare wrapped place; the helper returns false too).
            if !is_compound
                && !assign_nullable
                && (self.wrapper_value_needs_clone(a_value) || self.value_place_needs_clone(a_value))
            {
                self.w.push_str(".clone()");
            } else if !is_compound && !assign_nullable {
                // Owned ctor param still read by a later statement —
                // clone instead of moving (see `emit_assign_rhs`).
                if let Expr::Path(qn) = a_value {
                    if qn.segments.len() == 1 && self.ctor_live_after.contains(&qn.segments[0].text)
                    {
                        self.w.push_str(".clone()");
                    }
                }
            }
            if let Some(cast) = num_widen {
                if widen_inner {
                    self.w.push(')');
                }
                self.w.push_str(" as ");
                self.w.push_str(cast);
                self.w.push(')');
            }
        }
    }

    /// The interface / base-class upcast target for an assignment store, or
    /// `None` when the RHS needs no coercion (a plain same-type assign). The
    /// LHS's inferred type drives it: an interface / polymorphic-base slot
    /// takes the `Rc<dyn …>` wrap, and a CONCRETE base-class slot takes the
    /// `From<Sub> for Base` `.into()` upcast (S8 — e.g. a `RuntimeException`
    /// catch binder stored into an `Exception?` field). A `T?` LHS is peeled
    /// so the synthesized `TypeRef` carries the slot's nullability (the
    /// coercion helper then wraps `Some(...)` exactly when the slot is
    /// `Option`-shaped). Callers MUST gate on non-compound assigns: `+=` has
    /// no upcast meaning. Shared by the general store path and the
    /// wrapper-field store-through path so both apply the same coercion.
    /// The declared type of an assignment target that names a field of the
    /// class being emitted, written bare (`format`) or as `this.format`, and
    /// not shadowed by a parameter or local of the same name.
    fn own_field_type_ref(&self, target: &Expr) -> Option<juxc_ast::TypeRef> {
        let name = match target {
            Expr::Path(qn) if qn.segments.len() == 1 => {
                let n = qn.segments[0].text.as_str();
                let shadowed = self.current_fn_params.contains(n)
                    || self.local_types.iter().any(|s| s.contains_key(n))
                    || self.nullable_locals.contains(n);
                if shadowed {
                    return None;
                }
                n
            }
            Expr::Field(f) if matches!(f.object.as_ref(), Expr::This(_)) => f.field.text.as_str(),
            _ => return None,
        };
        let class = self.enclosing_class.as_deref()?;
        if let Some(field) = self.lookup_class_by_bare_or_fqn(class)?.fields.get(name) {
            return (!field.is_static).then(|| field.ty.clone());
        }
        // An inherited one: a parent's field initializer run against the
        // child's handle (ERRATA E139).
        let fqn = self.resolve_bare_class_fqn(class).unwrap_or_else(|| class.to_string());
        let (field, _) = self.symbols.lookup_field(&fqn, name)?;
        (!field.is_static).then(|| field.ty.clone())
    }

    fn assign_iface_coercion_tref(&self, target: &Expr, value: &Expr) -> Option<juxc_ast::TypeRef> {
        // An `any` / `any?` target (§T.1.2) boxes the value, whatever it is.
        let any_slot = match self.expr_recorded_ty(target) {
            Some(juxc_tycheck::Ty::Any) => Some(false),
            Some(juxc_tycheck::Ty::Nullable(inner)) if matches!(*inner, juxc_tycheck::Ty::Any) => Some(true),
            _ => None,
        };
        if let Some(nullable) = any_slot {
            let mut tref = crate::analysis::synth_iface_type_ref("any", crate::exprs::expr_span_of(target));
            tref.nullable = nullable;
            return Some(tref);
        }
        // A lambda stored into one of the enclosing class's own fields
        // (`format = (n) -> ...` or `this.sink = (s) -> ...` in a constructor
        // or method): the checker records no type for an implicit-`this`
        // target, so the field's declared type is the slot (LANG-V1 §7.9.1).
        if matches!(value, Expr::Lambda(_)) {
            if let Some(fty) = self.own_field_type_ref(target) {
                if !matches!(self.iface_coercion_to(&fty, value), crate::analysis::IfaceCoercion::None) {
                    return Some(fty);
                }
            }
        }
        let Some(ty) = self.expr_types.get(&crate::exprs::expr_span_of(target)).cloned() else {
            // Nor for any other value stored into one (`l = new Impl(this)`
            // replayed in a constructor's `new`, ERRATA E138): the
            // field's declared type is the slot.
            let fty = self.own_field_type_ref(target)?;
            return (!matches!(self.iface_coercion_to(&fty, value), crate::analysis::IfaceCoercion::None)).then_some(fty);
        };
        let (inner, slot_nullable) = match ty {
            juxc_tycheck::Ty::Nullable(inner) => (*inner, true),
            other => (other, false),
        };
        let juxc_tycheck::Ty::User { ref name, .. } = inner else {
            return None;
        };
        let bare = name.rsplit('.').next().unwrap_or(name).to_string();
        let mut tref =
            crate::analysis::synth_iface_type_ref(&bare, crate::exprs::expr_span_of(target));
        tref.nullable = slot_nullable;
        // A lambda filling a GENERIC single-method interface (LANG-V1 §7.9.1,
        // `format = (n) -> "#" + n` into a `Mapper<int, String>`) implements
        // it at the slot's type arguments, so they have to come along; the
        // bare name alone matched no instantiation and the closure reached
        // rustc unconverted.
        if matches!(value, Expr::Lambda(_)) {
            if let Some(full) = crate::types::ty_to_type_ref(&inner, crate::exprs::expr_span_of(target)) {
                tref.generic_args = full.generic_args;
            }
        }
        if matches!(
            self.iface_coercion_to(&tref, value),
            crate::analysis::IfaceCoercion::None,
        ) {
            None
        } else {
            Some(tref)
        }
    }

    /// True when an assignment target resolves to a PROPERTY with a
    /// settable accessor — either `obj.Prop` (any receiver) or a
    /// bare `Prop` inside the declaring class (implicit `this`,
    /// unshadowed). Drives the S4 compound-assign desugar: such
    /// targets must read through the getter and write through the
    /// setter rather than touching a backing field directly.
    fn assign_target_is_property_with_setter(&self, target: &Expr) -> bool {
        match target {
            Expr::Field(tf) if !tf.safe => self
                .property_on_receiver(&tf.object, &tf.field.text)
                .map(|p| p.setter.is_some())
                .unwrap_or(false),
            Expr::Path(qn) if qn.segments.len() == 1 => {
                let name = &qn.segments[0].text;
                let shadowed = self.current_fn_params.contains(name)
                    || self.local_types.iter().any(|s| s.contains_key(name))
                    || self.nullable_locals.contains(name);
                if shadowed {
                    return false;
                }
                self.enclosing_class
                    .clone()
                    .and_then(|c| self.lookup_class_ast_by_bare_or_fqn(&c))
                    .and_then(|cd| {
                        cd.properties
                            .iter()
                            .find(|p| p.name.text == *name)
                            .map(|p| p.setter.is_some())
                    })
                    .unwrap_or(false)
            }
            _ => false,
        }
    }

    /// Emit a property write as a call to the synthesized setter
    /// (`obj.__set_Prop(value)` for an instance property, or
    /// `Class::__set_Prop(value)` for a static one). The value is
    /// emitted as a regular call argument so String literals coerce
    /// and wrapper-class places share correctly.
    pub(crate) fn emit_property_setter_call(
        &mut self,
        receiver: &Expr,
        prop_name: &str,
        value: &Expr,
        nullable: bool,
    ) {
        let setter = juxc_ast::desugar_static_setter_name(prop_name);
        // Static property: `Class.Prop = v` where `Class` is a path
        // resolving to a class → `Class::__set_Prop(v)`.
        if let Expr::Path(qn) = receiver {
            if let Some(class_fqn) = self.path_resolves_to_class_in_emit(qn) {
                self.emit_fqn_path_in_rust(&class_fqn, qn.segments.len() > 1);
                self.w.push_str("::");
                self.w.push_str(&setter);
                self.w.push('(');
                self.emit_property_setter_arg(value, nullable);
                self.w.push_str(");\n");
                return;
            }
        }
        // Instance property: `obj.__set_Prop(v)`. The setter is an
        // inherent `&self` method on the (possibly wrapper) newtype;
        // its body takes the statement-scoped `borrow_mut()`.
        self.emit_expr(receiver);
        // Wrapper-class share-on-receiver isn't needed — a method call
        // borrows the receiver, it doesn't move it.
        self.w.push('.');
        self.w.push_str(&setter);
        self.w.push('(');
        self.emit_property_setter_arg(value, nullable);
        self.w.push_str(");\n");
    }

    /// Emit a single setter argument, applying the same value-position
    /// coercions a normal call argument gets: the `Some(...)` lift when the
    /// property type is nullable (`int? K { get; set; }`, so `K = 10` lowers
    /// to `__set_K(Some(10))`), plus the wrapper-class share-clone otherwise.
    fn emit_property_setter_arg(&mut self, value: &Expr, nullable: bool) {
        if nullable {
            self.emit_arg_with_nullable_wrap(value, true);
            return;
        }
        self.emit_expr(value);
        if self.wrapper_value_needs_clone(value) || self.value_place_needs_clone(value) {
            self.w.push_str(".clone()");
        }
    }

    /// Best-effort fallback write of a read-only auto-property's
    /// backing field, used only when tycheck has *already* fired the
    /// access-control diagnostic (so the program won't actually build,
    /// but the emitted Rust stays well-formed). Mirrors the regular
    /// field-write path against the `__prop_<Name>` backing slot.
    pub(crate) fn emit_property_backing_write(
        &mut self,
        receiver: &Expr,
        prop_name: &str,
        a: &AssignStmt,
    ) {
        let backing = juxc_ast::desugar_backing_field_name(prop_name);
        let synthetic_target = Expr::Field(juxc_ast::FieldExpr {
            object: Box::new(receiver.clone()),
            field: juxc_ast::Ident {
                text: backing,
                span: juxc_source::Span::DUMMY,
            },
            safe: false,
            span: juxc_source::Span::DUMMY,
        });
        let rewritten = AssignStmt {
            target: synthetic_target,
            op: a.op,
            value: a.value.clone(),
            span: a.span,
        };
        // Re-enter the regular assign path; the synthetic target names
        // a real backing field, so no property routing re-fires.
        self.emit_assign(&rewritten);
    }

    /// True iff the assignment target resolves to a non-`final`
    /// `static` class field — i.e. one of the
    /// `LazyLock<Mutex<T>>`-lowered slots. Recognized in two shapes:
    ///
    /// - **Qualified** `Class.field` — `Expr::Field` whose object is
    ///   a `Path` resolving to a class FQN, and the named field is
    ///   `is_static && !is_final`.
    /// - **Bare-name** `field` inside `class Class { … }` — single-
    ///   segment `Expr::Path` that matches a static field on
    ///   `self.enclosing_class`.
    ///
    /// Both shapes share the same Mutex-deadlock concern, so they
    /// share the temp-binding wrap in [`Self::emit_assign`].
    pub(crate) fn target_is_mutable_static(&self, target: &Expr) -> bool {
        match target {
            Expr::Field(f) => {
                let Expr::Path(qn) = f.object.as_ref() else {
                    return false;
                };
                let Some(class_fqn) = self.path_resolves_to_class_in_emit(qn) else {
                    return false;
                };
                let Some(class) = self.symbols.classes.get(&class_fqn) else {
                    return false;
                };
                let Some(field) = class.fields.get(f.field.text.as_str()) else {
                    return false;
                };
                field.is_static && !field.is_final
            }
            Expr::Path(qn) if qn.segments.len() == 1 => {
                let Some(class_name) = &self.enclosing_class else {
                    return false;
                };
                // Up the `extends` chain: a subclass constructor replaying its
                // parent's body writes the parent's static by its bare name, and
                // missing it there took the lock twice in one statement.
                matches!(
                    self.lookup_class_field_owner_in_chain(class_name, &qn.segments[0].text),
                    Some((_, true, false))
                )
            }
            _ => false,
        }
    }

    /// True iff the assignment target is a class/record field whose
    /// declared type carries the `nullable` flag. Walks the field
    /// expression to find the receiver's class via `expr_types`,
    /// then looks up the field on that class. Conservative — a
    /// miss (no class info, no such field) returns false so the
    /// caller won't add a wrap and rustc will surface any real
    /// mismatch.
    pub(crate) fn assign_target_is_nullable(&self, target: &Expr) -> bool {
        // An ELEMENT slot of a `T?[]`: the array holds `Option<T>`, so a
        // non-null value stored into it needs the same lift a nullable field
        // gets. Without it `xs[0] = 7` handed a bare value to an `Option`
        // slot, which is the one way to build such an array.
        if let Expr::Index(ix) = target {
            if let Some(juxc_tycheck::Ty::Array { element, .. }) =
                self.expr_types.get(&expr_span_of(&ix.array))
            {
                return matches!(**element, juxc_tycheck::Ty::Nullable(_));
            }
            return false;
        }
        // Bare-Path target — a LOCAL with a `T?` declared type
        // (`maybe = a;` where `C? maybe`). The nullable-locals set is
        // the live source of truth (smart-cast narrowing removes a
        // name for the narrowed region, where a raw assign would be
        // assigning into the unwrapped binding).
        if let Expr::Path(qn) = target {
            if qn.segments.len() != 1 {
                return false;
            }
            let name = &qn.segments[0].text;
            // A nullable LOCAL (`C? maybe; maybe = a;`).
            if self.nullable_locals.contains(name) {
                return true;
            }
            // Implicit-`this` write to a nullable INSTANCE field (Java style,
            // `options = new Opts();` where `Opts? options`). Only when the bare
            // name isn't shadowed by a param/local — those are ordinary variable
            // assignments. Walk the `extends` chain so an inherited nullable
            // field coerces too.
            let shadowed = self.current_fn_params.contains(name)
                || self.local_types.iter().any(|s| s.contains_key(name));
            if !shadowed {
                if let Some(class) = self.enclosing_class.clone() {
                    return self.class_field_is_nullable_in_chain(&class, name);
                }
            }
            return false;
        }
        let Expr::Field(f) = target else { return false };
        // Receiver class name. An explicit/synthesized `this.field` (the latter
        // produced by the bare implicit-`this` write normalization in
        // `emit_assign_impl`) carries no `expr_types` entry for its `This`
        // object, so resolve it through `enclosing_class`; every other receiver
        // reads its recorded type. Without the `This` arm a normalized bare
        // write to a nullable field would skip the `Some(...)` lift (E0308).
        let name = if matches!(&*f.object, Expr::This(_)) {
            let Some(cls) = self.enclosing_class.clone() else {
                return false;
            };
            cls
        } else {
            let Some(juxc_tycheck::Ty::User { name, .. }) =
                self.expr_types.get(&expr_span_of(&f.object))
            else {
                return false;
            };
            name.clone()
        };
        // Walk the receiver class's `extends` chain (Java semantics) so a write
        // to an INHERITED nullable field coerces the same as a direct one.
        if self.class_field_is_nullable_in_chain(&name, &f.field.text) {
            return true;
        }
        if let Some(record) = self.symbols.records.get(&name) {
            if let Some(c) = record.components.iter().find(|c| c.name == f.field.text) {
                return c.ty.nullable;
            }
        }
        false
    }

    /// True when an assignment target is a **raw-pointer field** (`obj.ptr`,
    /// `this.ptr` where `ptr` is declared `T*`). Used so `obj.ptr = null` lowers
    /// to `std::ptr::null_mut()` instead of `None` (§L.6.1). Mirrors
    /// [`Self::assign_target_is_nullable`]'s field resolution but reads the
    /// declared `TypeRef`'s `ptr_depth` (which the erased `Ty` drops).
    pub(crate) fn assign_target_is_raw_pointer(&self, target: &Expr) -> bool {
        let Expr::Field(f) = target else { return false };
        let Some(juxc_tycheck::Ty::User { name, .. }) =
            self.expr_types.get(&expr_span_of(&f.object))
        else {
            return false;
        };
        if let Some(class) = self.symbols.classes.get(name) {
            if let Some(field) = class.fields.get(&f.field.text) {
                return field.ty.ptr_depth > 0;
            }
        }
        false
    }

    /// Lower `if (cond) { … } else if (…) { … } else { … }` to its
    /// directly-corresponding Rust form. Rust uses no parentheses around
    /// `if` conditions, so we drop them.
    ///
    /// **Null smart-cast** (Kotlin-style): when the condition is
    /// `name != null` for a bare identifier `name`, lower the head
    /// to `if let Some(name) = name` so the binding inside the
    /// `then` block sees the unwrapped inner type. Pairs with the
    /// `is_some()`/`is_none()` peephole in `emit_binary` — the
    /// peephole stays the right shape for boolean-context uses
    /// (`var ok = x != null;`), while this branch handles the
    /// narrower `if` form.
    /// Emit the `let Some(<binder>) = …` head of a type-test smart-cast (the
    /// caller prepends `if ` / ` else if `). For a `dyn` source it's the
    /// runtime hook `<value>.__jux_as_T()`; for a concrete source the test is a
    /// statically-true upcast, so the binder gets `Some(<value coerced to T>)`.
    fn emit_typetest_binder_head(&mut self, t: &juxc_ast::TypeTestExpr) {
        let binder = t.binder.as_ref().expect("binder present");
        let target =
            t.ty.name
                .segments
                .last()
                .map(|s| s.text.clone())
                .unwrap_or_default();
        self.w.push_str("let Some(");
        self.w.push_str(&to_rust_ident(&binder.text));
        self.w.push_str(") = ");
        if self.expr_is_any(&t.value) {
            self.emit_any_type_test_get(&t.value, &t.ty);
            return;
        }
        let src = self.cast_source_bare(&t.value);
        // A dynamic-dispatch source narrows via its runtime hook — UNLESS the
        // target is the value's own static type (`if (z => Animal za)` where `z`
        // is already `Animal`). That's an identity test: always matches, and no
        // `__jux_as_<Self>` hook exists (hooks are generated only for subtypes).
        // Bind the value itself; the iface coercion clones the dyn handle.
        let dyn_downcast = src.as_deref().is_some_and(|s| self.source_is_dyn(s) && !self.class_is_a(s, &target));
        // **`null` is an instance of nothing** (JUX-LANG-V1 §7.12): a nullable
        // source binds only when it holds a value, and the test is then made
        // on that value, held in a fresh local `__jux_tt`.
        if self.expression_is_already_nullable(&t.value) {
            let inner = self
                .expr_types
                .get(&crate::exprs::expr_span_of(&t.value))
                .cloned()
                .or_else(|| self.receiver_ty_of(&t.value))
                .map(crate::exprs::field::strip_nullable);
            self.w.push_str("(match (");
            self.emit_expr(&t.value);
            self.w.push_str(").clone() { Some(__jux_tt) => ");
            if dyn_downcast {
                let call = self.hook_call(src.as_deref().unwrap_or_default(), &target, "&*__jux_tt");
                self.w.push_str(&call);
            } else {
                let local = Expr::Path(juxc_ast::QualifiedName {
                    segments: vec![juxc_ast::Ident { text: "__jux_tt".to_string(), span: juxc_source::Span::DUMMY }],
                    span: juxc_source::Span::DUMMY,
                });
                let mut scope = std::collections::HashMap::new();
                if let Some(ty) = inner {
                    scope.insert("__jux_tt".to_string(), ty);
                }
                self.local_types.push(scope);
                self.w.push_str("Some(");
                self.emit_expr_coerced_to_iface(&t.ty, &local);
                self.w.push(')');
                self.local_types.pop();
            }
            self.w.push_str(", None => None })");
            return;
        }
        if dyn_downcast {
            let mark = self.w.len();
            self.emit_expr(&t.value);
            let text = self.w.split_off_from(mark);
            let call = self.hook_call(src.as_deref().unwrap_or_default(), &target, &Self::hook_recv(&t.value, &text));
            self.w.push_str(&call);
        } else {
            self.w.push_str("Some(");
            self.emit_expr_coerced_to_iface(&t.ty, &t.value);
            self.w.push(')');
        }
    }

    /// Whether narrowing a nullable local must SHARE its payload rather than
    /// consume it -- true when the payload is not `Copy`.
    ///
    /// The same question `not_null_operand_shares` asks about a `!!` operand,
    /// keyed on the name instead of an expression, because that is what the
    /// `if let` has in hand.
    pub(crate) fn nullable_local_shares(&self, name: &str) -> bool {
        // Asked the safe way round: share UNLESS the payload is known to be
        // `Copy`. A `var` binding is not always in `local_types` -- an
        // inferred one often is not -- and the two answers are not
        // symmetric. A needless `.clone()` on an `Option<isize>` compiles to
        // nothing; a missing one does not compile at all.
        let ty = self
            .local_types
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).cloned());
        !matches!(
            ty,
            Some(juxc_tycheck::Ty::Nullable(ref t))
                if matches!(
                    **t,
                    juxc_tycheck::Ty::Primitive(_)
                )
        )
    }

    /// Whether `name` is an enum the backend derives `Copy` for.
    ///
    /// Mirrors the derive's own rule (`decls/enums.rs`): `Copy` is added when
    /// every payload slot across every variant supports it, which a
    /// unit-variant enum satisfies vacuously. Kept as a question about the
    /// declaration rather than a list of known enums, so the two answers
    /// cannot drift apart.
    pub(crate) fn enum_is_copy(&self, name: &str) -> bool {
        let bare = name.rsplit('.').next().unwrap_or(name);
        let sig = self.symbols.enums.get(name).or_else(|| {
            self.symbols
                .enums
                .iter()
                .find(|(k, _)| k.rsplit('.').next() == Some(bare))
                .map(|(_, v)| v)
        });
        let Some(sig) = sig else { return false };
        sig.variants
            .values()
            .flat_map(|v| v.payload.iter())
            .all(crate::analysis::field_supports_copy)
    }

    /// Whether the name in a `x != null` / `x == null` test can be an
    /// `Option` the test unwraps. A raw pointer (`int* p`) and a function
    /// pointer compare with `null` as themselves (§L.6.1, §L.6.4): narrowing
    /// one to `if let Some(p) = p` does not compile. The checker's recorded
    /// type decides; a name it could not type keeps the narrowing.
    fn null_test_operand_may_be_option(&self, cond: &Expr) -> bool {
        let Expr::Binary(b) = cond else { return false };
        let operand = if matches!(*b.left, Expr::Literal(Literal::Null)) { &b.right } else { &b.left };
        if let Expr::Path(qn) = operand.as_ref() {
            if qn.segments.len() == 1 && self.pointer_locals.contains_key(&qn.segments[0].text) {
                return false;
            }
        }
        !matches!(
            self.expr_types.get(&crate::exprs::expr_span_of(operand)),
            Some(t) if !matches!(t, juxc_tycheck::Ty::Nullable(_) | juxc_tycheck::Ty::Unknown)
        )
    }

    /// The nullable locals `cond` proves present when it evaluates to
    /// `outcome`: the names [`null_tested_names`] finds that are `Option`s
    /// here, each once.
    pub(crate) fn null_narrowed_locals(&self, cond: &Expr, outcome: bool) -> Vec<String> {
        let mut names = Vec::new();
        null_tested_names(cond, outcome, &mut names);
        let mut out: Vec<String> = Vec::new();
        for name in names {
            if self.nullable_locals.contains(name)
                && !self.pointer_locals.contains_key(name)
                && !out.iter().any(|n| n == name)
            {
                out.push(name.to_string());
            }
        }
        out
    }

    /// Whether the nullable local `name` reads as its contents right here:
    /// inside an operand a null test proved it for, or in a branch where it
    /// was shadowed with them.
    pub(crate) fn local_is_narrowed(&self, name: &str) -> bool {
        self.expr_narrowed.iter().any(|n| n == name) || !self.nullable_locals.contains(name)
    }

    /// `let x = x.unwrap();` for each name, sharing a non-`Copy` payload so
    /// the outer binding is still whole after the block, and marking the
    /// names non-null for the block. Returns the names to put back.
    fn shadow_narrowed(&mut self, names: &[String]) -> Vec<String> {
        let mut restored = Vec::new();
        for name in names {
            if !self.nullable_locals.contains(name) {
                continue;
            }
            let ident = to_rust_ident(name);
            let share = if self.nullable_local_shares(name) { ".clone()" } else { "" };
            self.w.line(&format!("let {ident} = {ident}{share}.unwrap();"));
            self.nullable_locals.remove(name);
            restored.push(name.clone());
        }
        restored
    }

    /// True when `name` is a local or parameter in scope here, as opposed to
    /// a field reached through implicit `this`.
    pub(crate) fn name_is_local_binding(&self, name: &str) -> bool {
        self.nullable_locals.contains(name)
            || self.local_types.iter().any(|scope| scope.contains_key(name))
            || self.current_fn_params.iter().any(|p| p == name)
    }

    pub(crate) fn emit_if(&mut self, if_stmt: &IfStmt) {
        // Smart-cast bookkeeping: when the condition is `name !=
        // null`, `name` inside the `then` block is the unwrapped
        // inner `T` (no longer `Option<T>`). Remove it from
        // `nullable_locals` for the duration of the body so
        // format-arg JuxOpt wrapping and elvis null-checks treat
        // it correctly. Restore on the way out so the rest of the
        // function still sees the original nullable shape.
        let cast_name: Option<String> = match_simple_not_null_check(&if_stmt.condition)
            .filter(|_| self.null_test_operand_may_be_option(&if_stmt.condition))
            // Only a LOCAL or parameter can be rebound by `if let`. A bare name
            // that is an implicit-`this` field (`if (head != null)` in a
            // method) is a read through `self`; binding it as `head` left the
            // generated `if let Some(head) = head` with no `head` to read.
            .filter(|n| self.name_is_local_binding(n))
            .map(|s| s.to_string());
        let was_nullable = cast_name
            .as_ref()
            .is_some_and(|n| self.nullable_locals.contains(n));
        // The mirror test, `x == null`, proves the binding non-null on the
        // OTHER side: in the `else`, and -- when the then-branch always
        // leaves -- for everything after the `if`. That second form is the
        // guard clause, and it is how most Java-family code is written.
        let null_name: Option<String> = match_simple_null_check(&if_stmt.condition)
            .map(|s| s.to_string())
            .filter(|n| self.nullable_locals.contains(n));
        let guard_narrows = null_name.is_some()
            && if_stmt.else_branch.is_none()
            && juxc_tycheck::return_check::guard_leaves(&if_stmt.then_block);
        // A condition that is a chain rather than one test
        // (`it != null && it.qty() < 5`, `a == null || b == null`) narrows
        // the same way (§7.10), but cannot be an `if let`: the names it
        // proves present are shadowed with their contents inside the branch
        // they are proved for, and past a guard clause.
        let compound = cast_name.is_none()
            && null_name.is_none()
            && !matches!(&if_stmt.condition, Expr::TypeTest(t) if t.binder.is_some());
        // A branch that reassigns a name keeps its `Option` there, as the
        // checker keeps its `T?`.
        let then_assigned = juxc_tycheck::assigned::names_assigned_in(&if_stmt.then_block);
        let then_narrowed: Vec<String> = if compound {
            self.null_narrowed_locals(&if_stmt.condition, true)
                .into_iter()
                .filter(|n| !then_assigned.contains(n))
                .collect()
        } else {
            Vec::new()
        };
        let else_narrowed =
            if compound { self.null_narrowed_locals(&if_stmt.condition, false) } else { Vec::new() };

        // Type-test smart-cast: `if (x => Dog d) { … }` lowers to
        // `if let Some(d) = x.__jux_as_Dog() { … }` — `d` is a fresh `Dog`
        // sharing `x`'s inner cell (mutations reflect). The bare (no-binder)
        // `x => Dog` condition falls through to the plain path below.
        let typetest_binder = match &if_stmt.condition {
            Expr::TypeTest(t) if t.binder.is_some() => Some(t),
            _ => None,
        };
        if let Some(t) = typetest_binder {
            self.w.push_str("if ");
            self.emit_typetest_binder_head(t);
            self.w.push_str(" {\n");
        } else if let Some(name) = &cast_name {
            self.w.push_str("if let Some(");
            self.w.push_str(&to_rust_ident(name));
            self.w.push_str(") = ");
            self.w.push_str(&to_rust_ident(name));
            // `if let Some(x) = x` CONSUMES the option, so a second
            // `if (x != null)` on the same binding was a use-after-move on
            // a program that only ever read it. Share the payload instead --
            // for a class or a collection that is a refcount bump, the same
            // answer `!!` gives.
            if self.nullable_local_shares(name) {
                self.w.push_str(".clone()");
            }
            self.w.push_str(" {\n");
        } else {
            self.w.push_str("if ");
            self.emit_expr(&if_stmt.condition);
            self.w.push_str(" {\n");
        }
        // Apply the smart-cast: inside the `then` block the
        // binding is no longer nullable.
        if let Some(name) = &cast_name {
            if was_nullable {
                self.nullable_locals.remove(name);
            }
        }
        self.w.indent_inc();
        let restored_then = self.shadow_narrowed(&then_narrowed);
        self.emit_block_contents(&if_stmt.then_block);
        self.nullable_locals.extend(restored_then);
        self.w.indent_dec();
        // Restore: outside the block, the binding regains its
        // declared nullable type for subsequent uses (the next
        // else-arm, code after the if).
        if let Some(name) = &cast_name {
            if was_nullable {
                self.nullable_locals.insert(name.clone());
            }
        }
        self.w.emit_indent();
        self.w.push('}');

        // Walk an arbitrarily-long else-if chain without recursing into
        // `emit_stmt`: each nested IfStmt becomes another `} else if …`
        // segment on the same source line.
        let mut else_branch = if_stmt.else_branch.as_deref();
        while let Some(branch) = else_branch {
            match branch {
                ElseBranch::If(inner) => {
                    // `else if (x => Dog d)` → `else if let Some(d) =
                    // x.__jux_as_Dog()`; the bare/non-typetest case stays a
                    // plain `else if <cond>`.
                    let binder_test = match &inner.condition {
                        Expr::TypeTest(t) if t.binder.is_some() => Some(t),
                        _ => None,
                    };
                    if let Some(t) = binder_test {
                        self.w.push_str(" else if ");
                        self.emit_typetest_binder_head(t);
                        self.w.push_str(" {\n");
                    } else {
                        self.w.push_str(" else if ");
                        self.emit_expr(&inner.condition);
                        self.w.push_str(" {\n");
                    }
                    self.w.indent_inc();
                    // `else if (x != null)` proves `x` for its own branch.
                    let inner_assigned = juxc_tycheck::assigned::names_assigned_in(&inner.then_block);
                    let inner_narrowed: Vec<String> = if binder_test.is_none() {
                        self.null_narrowed_locals(&inner.condition, true)
                            .into_iter()
                            .filter(|n| !inner_assigned.contains(n))
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let restored_inner = self.shadow_narrowed(&inner_narrowed);
                    self.emit_block_contents(&inner.then_block);
                    self.nullable_locals.extend(restored_inner);
                    self.w.indent_dec();
                    self.w.emit_indent();
                    self.w.push('}');
                    else_branch = inner.else_branch.as_deref();
                }
                ElseBranch::Block(block) => {
                    self.w.push_str(" else {\n");
                    self.w.indent_inc();
                    // `if (x == null) { .. } else { .. }` -- the else is the
                    // branch where `x` is there. Shadow the `Option` with its
                    // contents so the body reads the plain value (§7.10).
                    if let Some(name) = null_name.as_deref() {
                        self.emit_unwrap_shadow(name);
                        self.nullable_locals.remove(name);
                    }
                    let restored_else = self.shadow_narrowed(&else_narrowed);
                    self.emit_block_contents(block);
                    self.nullable_locals.extend(restored_else);
                    self.w.indent_dec();
                    self.w.emit_indent();
                    self.w.push('}');
                    else_branch = None;
                }
            }
        }
        self.w.push('\n');
        // The guard clause. Past this point the null case has already left,
        // so the binding holds a value for the rest of the block -- and
        // `emit_block_contents` is what puts `nullable_locals` back at the
        // block's end, which is exactly the scope §7.10 gives the narrowing.
        if guard_narrows {
            if let Some(name) = null_name.as_deref() {
                self.w.emit_indent();
                self.emit_unwrap_shadow(name);
                self.nullable_locals.remove(name);
            }
        }
        if compound
            && if_stmt.else_branch.is_none()
            && juxc_tycheck::return_check::guard_leaves(&if_stmt.then_block)
        {
            self.shadow_narrowed(&else_narrowed);
        }
    }

    /// `let x = x.unwrap();` -- shadow a narrowed `T?` binding with its
    /// contents, on its own line at the current indent.
    ///
    /// The name stays the one the Jux source wrote, so every later read emits
    /// unchanged and the lowered Rust reads the way a person would have
    /// written it. `unwrap` is not a leap of faith here: the only paths that
    /// reach this line are ones the null test has already ruled out.
    fn emit_unwrap_shadow(&mut self, name: &str) {
        let ident = to_rust_ident(name);
        // A binding the body assigns again (`best = x;` in a max loop) needs
        // its shadow mutable too.
        let binding = if self.mutated_in_fn.contains(name) { "let mut" } else { "let" };
        self.w.line(&format!("{binding} {ident} = {ident}.unwrap();"));
    }
}

/// Reach into a [`Stmt`] for its source span. Used by source-map
/// marker emission. Several `Stmt` variants store their span on the
/// inner payload (`IfStmt.span`, `VarDecl.span`, …); two (`Break`,
/// `Continue`) carry a bare `Span`; `SuperCall` puts the span second
/// in the tuple. For `Stmt::Expr` and `Stmt::Return(Some, _)` we forward
/// to [`expr_span_of`] on the inner expression. `Stmt::Return(None, _)`
/// has no expression span — falls back to `Span::DUMMY` so the
/// marker emission skips it cleanly.
/// Whether `block` contains `throw <binder>;` outside any nested lambda.
fn block_rethrows(block: &juxc_ast::Block, binder: &str) -> bool {
    fn stmt_rethrows(stmt: &Stmt, binder: &str) -> bool {
        match stmt {
            Stmt::Throw(Expr::Path(qn), _) => qn.segments.len() == 1 && qn.segments[0].text == binder,
            Stmt::If(i) => {
                block_rethrows(&i.then_block, binder)
                    || match i.else_branch.as_deref() {
                        Some(ElseBranch::Block(b)) => block_rethrows(b, binder),
                        Some(ElseBranch::If(inner)) => stmt_rethrows(&Stmt::If(inner.clone()), binder),
                        None => false,
                    }
            }
            Stmt::While(w) => block_rethrows(&w.body, binder),
            Stmt::DoWhile(d) => block_rethrows(&d.body, binder),
            Stmt::ForC(f) => block_rethrows(&f.body, binder),
            Stmt::ForEach(f) => block_rethrows(&f.body, binder),
            Stmt::Block(b) | Stmt::Unsafe(b) => block_rethrows(b, binder),
            Stmt::Labeled { stmt, .. } => stmt_rethrows(stmt, binder),
            _ => false,
        }
    }
    block.statements.iter().any(|s| stmt_rethrows(s, binder))
}

/// Make a Jux loop label safe to emit as a Rust label. A Jux label that
/// happens to spell a Rust keyword (`loop`, `match`, `move`, `ref`, …) would
/// emit an invalid Rust label (`'loop:`), so prefix exactly those. Non-keyword
/// labels pass through unchanged, keeping the emitted Rust readable. The break /
/// continue sites and the loop-header site MUST agree, so both route here.
pub(crate) fn escaped_label(l: &str) -> String {
    const RUST_KEYWORDS: &[&str] = &[
        "as", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false",
        "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
        "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
        "union", "unsafe", "use", "where", "while", "async", "await", "box", "do", "final",
        "macro", "override", "priv", "try", "typeof", "unsized", "virtual", "yield",
    ];
    if RUST_KEYWORDS.contains(&l) {
        format!("__jux_lbl_{l}")
    } else {
        l.to_string()
    }
}

pub(crate) fn stmt_span(stmt: &Stmt) -> Span {
    match stmt {
        Stmt::IfCfg(c) => c.span,
        Stmt::Expr(e) => expr_span_of(e),
        Stmt::Return(Some(e), _) => expr_span_of(e),
        Stmt::Return(None, _) => Span::DUMMY,
        Stmt::Yield(_, span) => *span,
        Stmt::VarDecl(v) => v.span,
        Stmt::If(i) => i.span,
        Stmt::While(w) => w.span,
        Stmt::DoWhile(d) => d.span,
        Stmt::Labeled { label, .. } => label.span,
        Stmt::ForEach(f) => f.span,
        Stmt::ForC(f) => f.span,
        Stmt::Assign(a) => a.span,
        Stmt::Break(_, s) => *s,
        Stmt::Continue(_, s) => *s,
        Stmt::SuperCall(_, s) => *s,
        Stmt::Throw(_, s) => *s,
        Stmt::Try(t) => t.span,
        Stmt::Block(b) | Stmt::Unsafe(b) => b.span,
    }
}

/// True when `block` contains a function-level `return` — the signal
/// that a `try` body needs the `Option<RetT>` return-threading shape
/// (see `RustEmitter::emit_try`). Walks every statement form
/// recursively, INCLUDING nested `try` blocks (their post-`finally`
/// re-return lands inside the outer closure too) and switch-statement
/// arm blocks. Lambda bodies are SKIPPED — a `return` there belongs to
/// the lambda, not the enclosing function.
/// True when `block` contains a `break` or `continue` anywhere, a loop inside
/// it included. Conservative on purpose: its one caller only needs to know
/// that a closure is certainly safe for the block.
pub(crate) fn block_contains_jump(block: &juxc_ast::Block) -> bool {
    fn stmt_jumps(s: &Stmt) -> bool {
        match s {
            Stmt::Break(..) | Stmt::Continue(..) => true,
            Stmt::If(i) => {
                if block_contains_jump(&i.then_block) {
                    return true;
                }
                let mut cursor = i.else_branch.as_deref();
                while let Some(branch) = cursor {
                    match branch {
                        juxc_ast::ElseBranch::If(inner) => {
                            if block_contains_jump(&inner.then_block) {
                                return true;
                            }
                            cursor = inner.else_branch.as_deref();
                        }
                        juxc_ast::ElseBranch::Block(b) => return block_contains_jump(b),
                    }
                }
                false
            }
            Stmt::While(w) => block_contains_jump(&w.body),
            Stmt::DoWhile(d) => block_contains_jump(&d.body),
            Stmt::Labeled { stmt, .. } => stmt_jumps(stmt),
            Stmt::ForEach(f) => block_contains_jump(&f.body),
            Stmt::ForC(f) => block_contains_jump(&f.body),
            Stmt::Try(t) => {
                block_contains_jump(&t.body)
                    || t.catches.iter().any(|c| block_contains_jump(&c.body))
                    || t.finally.as_ref().is_some_and(block_contains_jump)
            }
            Stmt::Block(b) | Stmt::Unsafe(b) => block_contains_jump(b),
            Stmt::Expr(juxc_ast::Expr::Switch(sw)) => sw.arms.iter().any(|arm| match &arm.body {
                juxc_ast::SwitchBody::Block(b) => block_contains_jump(b),
                juxc_ast::SwitchBody::Expr(_) => false,
            }),
            _ => false,
        }
    }
    block.statements.iter().any(stmt_jumps)
}

/// True when `block`'s last statement is a plain `return` or `throw`, both of
/// which lower to Rust that never completes. A try lowering uses it to leave
/// out the closure's trailing `None`, which would be unreachable code there.
/// Narrower than `body_can_fall_through` on purpose: an `if`/`else` or a
/// nested `try` that diverges in Jux may still complete in the Rust shape,
/// and a missing `None` would then be a type error rather than a warning.
pub(crate) fn ends_in_exit(block: &juxc_ast::Block) -> bool {
    matches!(block.statements.last(), Some(Stmt::Return(..)) | Some(Stmt::Throw(..)))
}

pub(crate) fn block_contains_fn_return(block: &juxc_ast::Block) -> bool {
    block_contains_return_where(block, &|_| true)
}

/// True when `block` contains a function-level `return <expr>` (a return
/// CARRYING a value, not a bare `return;`). Used by the lambda emitter's
/// tail-try patch-up (O1): only a value-returning lambda needs the
/// `unreachable!()` type-coercion footer — a void lambda may legally
/// fall through past its try.
pub(crate) fn block_contains_valued_return(block: &juxc_ast::Block) -> bool {
    block_contains_return_where(block, &|opt| opt.is_some())
}

/// Shared walker behind [`block_contains_fn_return`] /
/// [`block_contains_valued_return`] — `pred` inspects each `return`'s
/// optional value expression and decides whether it counts.
fn block_contains_return_where(
    block: &juxc_ast::Block,
    pred: &dyn Fn(&Option<juxc_ast::Expr>) -> bool,
) -> bool {
    block
        .statements
        .iter()
        .any(|s| stmt_contains_return_where(s, pred))
}

fn stmt_contains_return_where(s: &Stmt, pred: &dyn Fn(&Option<juxc_ast::Expr>) -> bool) -> bool {
    match s {
        Stmt::Return(opt, _) => pred(opt),
        Stmt::If(i) => {
            if block_contains_return_where(&i.then_block, pred) {
                return true;
            }
            let mut cursor = i.else_branch.as_deref();
            while let Some(branch) = cursor {
                match branch {
                    juxc_ast::ElseBranch::If(inner) => {
                        if block_contains_return_where(&inner.then_block, pred) {
                            return true;
                        }
                        cursor = inner.else_branch.as_deref();
                    }
                    juxc_ast::ElseBranch::Block(b) => {
                        return block_contains_return_where(b, pred);
                    }
                }
            }
            false
        }
        Stmt::While(w) => block_contains_return_where(&w.body, pred),
        Stmt::DoWhile(d) => block_contains_return_where(&d.body, pred),
        Stmt::Labeled { stmt, .. } => stmt_contains_return_where(stmt, pred),
        Stmt::ForEach(f) => block_contains_return_where(&f.body, pred),
        Stmt::ForC(f) => block_contains_return_where(&f.body, pred),
        Stmt::Try(t) => {
            block_contains_return_where(&t.body, pred)
                || t.catches
                    .iter()
                    .any(|c| block_contains_return_where(&c.body, pred))
                || t.finally
                    .as_ref()
                    .map(|f| block_contains_return_where(f, pred))
                    .unwrap_or(false)
        }
        Stmt::Unsafe(b) => block_contains_return_where(b, pred),
        Stmt::Expr(juxc_ast::Expr::Switch(sw)) => sw.arms.iter().any(|arm| match &arm.body {
            juxc_ast::SwitchBody::Block(b) => block_contains_return_where(b, pred),
            juxc_ast::SwitchBody::Expr(_) => false,
        }),
        _ => false,
    }
}

/// An expression built only from unsuffixed integer literals (`1`, `-1`,
/// `3 * 1000`), whose type Rust would pick as `i32` when nothing else pins it.
fn untyped_literal_arith(e: &Expr) -> bool {
    match e {
        Expr::Binary(b) => {
            matches!(
                b.op,
                juxc_ast::BinaryOp::Add
                    | juxc_ast::BinaryOp::Sub
                    | juxc_ast::BinaryOp::Mul
                    | juxc_ast::BinaryOp::Div
                    | juxc_ast::BinaryOp::Rem
            ) && untyped_literal_arith(&b.left)
                && untyped_literal_arith(&b.right)
        }
        other => juxc_tycheck::infer::untyped_int_literal(other),
    }
}

/// Wrap every read of one of `names` inside `e` in `!!` (Type system §T.6.5):
/// the right side of the `x = e;` that ends a `while` refinement still reads
/// `x` as proved present, while the assignment's target is the `Option`
/// again. Lambdas are left alone, as a refinement does not reach into one
/// (§T.6.4).
fn assert_present_reads(e: &mut Expr, names: &[String]) {
    let recurse = |e: &mut Expr| assert_present_reads(e, names);
    match e {
        Expr::Path(qn) if qn.segments.len() == 1 && names.contains(&qn.segments[0].text) => {
            let span = qn.span;
            let read = std::mem::replace(e, Expr::This(span));
            *e = Expr::NotNullAssert(Box::new(read), span);
        }
        Expr::Field(f) => recurse(&mut f.object),
        Expr::Call(c) => {
            recurse(&mut c.callee);
            c.args.iter_mut().for_each(recurse);
        }
        Expr::Binary(b) => {
            recurse(&mut b.left);
            recurse(&mut b.right);
        }
        Expr::Unary(u) => recurse(&mut u.operand),
        Expr::Index(i) => {
            recurse(&mut i.array);
            recurse(&mut i.index);
        }
        Expr::Cast(c) => recurse(&mut c.value),
        Expr::Elvis(el) => {
            recurse(&mut el.value);
            recurse(&mut el.fallback);
        }
        Expr::Ternary(t) => {
            recurse(&mut t.condition);
            recurse(&mut t.then_branch);
            recurse(&mut t.else_branch);
        }
        _ => {}
    }
}
