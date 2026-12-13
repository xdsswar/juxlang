//! Call-sugar expansion — rewrite **named arguments** and **omitted
//! default-valued parameters** into plain positional calls.
//!
//! The checker ([`crate::check::Checker`]) records an expansion plan
//! (a [`crate::ArgSource`] per parameter slot) for every call that
//! used sugar, keyed by the call's span. This module applies those
//! plans to the AST in place: it walks every statement and expression
//! of every declaration, and at each `Expr::Call` / `Expr::NewObject`
//! whose span has a plan it re-orders the explicit arguments into
//! their parameter slots and splices in clones of the omitted
//! parameters' default expressions (§S.1.3 call-site evaluation —
//! a fresh clone per call, never a shared value).
//!
//! Running this between tycheck and the backend means every
//! downstream consumer — aliasing analysis, mutation inference,
//! emission — sees ordinary positional calls and needs zero
//! named-arg/default knowledge. The emitted Rust is the fully
//! expanded call, which also keeps it readable.
//!
//! ## Span notes
//!
//! - A spliced default expression keeps its **declaration-site**
//!   span. The checker type-checked the default at the declaration,
//!   so `expr_types` lookups for it hit those entries — consistent
//!   wherever the clone lands.
//! - Default expressions may themselves contain sugar calls; the
//!   walker recurses into spliced arguments, and the plan map carries
//!   entries for those decl-site spans, so nesting expands fully.

use std::collections::HashMap;

use juxc_ast::{
    Block, CompilationUnit, ElseBranch, Expr, FnDecl, InterpSegment, LambdaBody, Stmt,
    SwitchBody, TopLevelDecl,
};
use juxc_source::Span;

use crate::ArgSource;

/// Apply the checker's call-sugar expansion plans to every unit in
/// place. `plans` is [`crate::TypeCheckResult::call_expansions`].
/// A no-op when the map is empty (the common case — most programs
/// have no named-arg/default call sites).
pub fn apply_call_expansions(
    units: &mut [CompilationUnit],
    plans: &HashMap<Span, Vec<ArgSource>>,
) {
    if plans.is_empty() {
        return;
    }
    rewrite_units(units, &Rewrites { plans, components: &HashMap::new(), destructuring: false, anon: None, outer: None, late: None, private: None, awaits: None, struct_types: None });
}

/// Rewrite each `task.await()` the checker found (`spans`, call spans) as
/// `await task`: ASYNC §18.1.4 declares the method as the keyword's other
/// spelling, so everything after the checker (the suspension analyses, the
/// lowering) sees one form.
pub fn apply_task_awaits(units: &mut [CompilationUnit], spans: &std::collections::HashSet<Span>) {
    if spans.is_empty() {
        return;
    }
    rewrite_units(
        units,
        &Rewrites {
            plans: &HashMap::new(),
            components: &HashMap::new(),
            destructuring: false,
            anon: None,
            outer: None,
            late: None,
            private: None,
            awaits: Some(spans),
            struct_types: None,
        },
    );
}

/// Rename the positional component reads the parser writes for a record
/// destructuring (`__jux_component_N`, see `juxc_ast::record_destructure_temp`)
/// to the component names the checker resolved.
/// `components` is [`crate::TypeCheckResult::component_names`], keyed by the
/// field identifier's span. The destructuring temporaries also lose their
/// written type here (see the `Stmt::VarDecl` arm of the walker).
pub fn apply_component_names(units: &mut [CompilationUnit], components: &HashMap<Span, String>) {
    rewrite_units(units, &Rewrites { plans: &HashMap::new(), components, destructuring: true, anon: None, outer: None, late: None, private: None, awaits: None, struct_types: None });
}

/// Assert every read of a field `late_fields` gave a nullable slot:
/// `w.go()` is `w!!.go()` (ERRATA E139). A store into it is left as it
/// is.
pub(crate) fn rewrite_late_reads(units: &mut [CompilationUnit], reads: &crate::late_fields::LateReads<'_>) {
    let rewrites = Rewrites {
        plans: &HashMap::new(),
        components: &HashMap::new(),
        destructuring: false,
        anon: None,
        outer: None,
        late: Some(reads),
        private: None,
        awaits: None, struct_types: None,
    };
    for unit in units.iter_mut().filter(|u| !u.is_external) {
        for item in &mut unit.items {
            expand_top_level(item, &rewrites);
        }
    }
}

/// Rename each private member reached through a dispatch value to its hidden
/// stand-in (`crate::private_dispatch`, ERRATA E139).
pub(crate) fn rename_private_dispatch(
    units: &mut [CompilationUnit],
    walk: &crate::private_dispatch::PrivateDispatch<'_>,
) {
    let rewrites = Rewrites {
        plans: &HashMap::new(),
        components: &HashMap::new(),
        destructuring: false,
        anon: None,
        outer: None,
        late: None,
        private: Some(walk),
        awaits: None, struct_types: None,
    };
    for unit in units.iter_mut().filter(|u| !u.is_external) {
        for item in &mut unit.items {
            expand_top_level(item, &rewrites);
        }
    }
}

/// In a lifted anonymous class's member body, make every bare `names` read,
/// write and call go through the enclosing object's handle:
/// `count++` is `__jux_outer.count++`, `refresh()` is
/// `__jux_outer.refresh()` (ERRATA E138). The caller leaves out the
/// names the body declares for itself.
pub fn rewrite_outer_refs(block: &mut juxc_ast::Block, names: &std::collections::HashSet<String>) {
    if names.is_empty() {
        return;
    }
    expand_block(
        block,
        &Rewrites {
            plans: &HashMap::new(),
            components: &HashMap::new(),
            destructuring: false,
            anon: None,
            outer: Some(names),
            late: None,
            private: None,
            awaits: None, struct_types: None,
        },
    );
}

/// What an anonymous class's `new` expression becomes when it is lifted
/// (`crate::anon_lift`): the named class, its type arguments, and the
/// captured locals passed after the written arguments.
pub struct AnonSite {
    pub class_name: juxc_ast::QualifiedName,
    pub generic_args: Vec<juxc_ast::TypeRef>,
    pub capture_args: Vec<Expr>,
}

/// Rewrite every `new T(..) { body }` whose span has a site in `sites` to
/// construct the lifted class instead, and hand back each body, by span, for
/// the lifted class to take (ERRATA E137).
pub fn lift_anonymous_classes(
    units: &mut [CompilationUnit],
    sites: HashMap<Span, AnonSite>,
) -> HashMap<Span, juxc_ast::AnonymousBody> {
    let anon = std::cell::RefCell::new((sites, HashMap::new()));
    rewrite_units(
        units,
        &Rewrites {
            plans: &HashMap::new(),
            components: &HashMap::new(),
            destructuring: false,
            anon: Some(&anon),
            outer: None,
            late: None,
            private: None,
            awaits: None, struct_types: None,
        },
    );
    anon.into_inner().1
}

/// What one walk over the AST applies: call-sugar plans keyed by call span,
/// and component renames keyed by field-identifier span. Either may be empty.
pub(crate) struct Rewrites<'a> {
    plans: &'a HashMap<Span, Vec<ArgSource>>,
    components: &'a HashMap<Span, String>,
    /// Whether this walk also finishes record-destructuring temporaries.
    destructuring: bool,
    /// Anonymous classes to lift, and the bodies taken from them.
    #[allow(clippy::type_complexity)]
    anon: Option<&'a std::cell::RefCell<(HashMap<Span, AnonSite>, HashMap<Span, juxc_ast::AnonymousBody>)>>,
    /// Bare names that mean the enclosing object's members, read through
    /// `__jux_outer` (ERRATA E138).
    outer: Option<&'a std::collections::HashSet<String>>,
    /// Reads of the fields `late_fields` gave a nullable slot, each asserted
    /// set (ERRATA E139).
    late: Option<&'a crate::late_fields::LateReads<'a>>,
    /// Private members reached through a dispatch value, renamed to their
    /// hidden stand-ins (ERRATA E139).
    private: Option<&'a crate::private_dispatch::PrivateDispatch<'a>>,
    /// `task.await()` calls, by span, each rewritten as `await task` (ASYNC
    /// §18.1.4: the method is the keyword's other spelling).
    awaits: Option<&'a std::collections::HashSet<Span>>,
    /// The type of each contextual struct value (`{ x: 1, y: 2 }`), by the
    /// value's span (`juxc_ast::anon`).
    struct_types: Option<&'a HashMap<Span, (juxc_ast::QualifiedName, Vec<juxc_ast::TypeRef>)>>,
}

/// Give each contextual struct value `{ x: 1, y: 2 }` the type its place
/// expects (`types`, by the value's span), worked out by the driver from
/// the program text before anything resolves names (`juxc_ast::anon`).
pub fn apply_struct_types(
    units: &mut [CompilationUnit],
    types: &HashMap<Span, (juxc_ast::QualifiedName, Vec<juxc_ast::TypeRef>)>,
) {
    if types.is_empty() {
        return;
    }
    rewrite_units(
        units,
        &Rewrites {
            plans: &HashMap::new(),
            components: &HashMap::new(),
            destructuring: false,
            anon: None,
            outer: None,
            late: None,
            private: None,
            awaits: None,
            struct_types: Some(types),
        },
    );
}

fn rewrite_units(units: &mut [CompilationUnit], plans: &Rewrites<'_>) {
    for unit in units {
        for item in &mut unit.items {
            expand_top_level(item, plans);
        }
    }
}

fn expand_top_level(item: &mut TopLevelDecl, plans: &Rewrites<'_>) {
    match item {
        TopLevelDecl::Function(f) => expand_fn(f, plans),
        TopLevelDecl::Class(c) => {
            for nested in &mut c.nested_types {
                expand_top_level(nested, plans);
            }
            for field in &mut c.fields {
                if let Some(init) = &mut field.default {
                    expand_expr(init, plans);
                }
            }
            for ctor in &mut c.constructors {
                for p in &mut ctor.params {
                    if let Some(d) = &mut p.default {
                        expand_expr(d, plans);
                    }
                }
                expand_block(&mut ctor.body, plans);
            }
            for m in &mut c.methods {
                expand_fn(m, plans);
            }
            for op in &mut c.operators {
                if let Some(body) = &mut op.body {
                    expand_block(body, plans);
                }
            }
            for b in &mut c.init_blocks {
                expand_block(b, plans);
            }
            for b in &mut c.static_init_blocks {
                expand_block(b, plans);
            }
        }
        TopLevelDecl::Enum(e) => {
            for m in &mut e.methods {
                expand_fn(m, plans);
            }
            for op in &mut e.operators {
                if let Some(body) = &mut op.body {
                    expand_block(body, plans);
                }
            }
            for c in &mut e.constants {
                if let Some(init) = &mut c.default {
                    expand_expr(init, plans);
                }
            }
        }
        TopLevelDecl::Record(r) => {
            for m in &mut r.methods {
                expand_fn(m, plans);
            }
            for op in &mut r.operators {
                if let Some(body) = &mut op.body {
                    expand_block(body, plans);
                }
            }
        }
        TopLevelDecl::Interface(i) => {
            // Default/static interface methods carry bodies.
            for m in &mut i.methods {
                expand_fn(m, plans);
            }
            for field in &mut i.fields {
                if let Some(init) = &mut field.default {
                    expand_expr(init, plans);
                }
            }
        }
        TopLevelDecl::Const(c) => expand_expr(&mut c.value, plans),
        _ => {}
    }
}

fn expand_fn(f: &mut FnDecl, plans: &Rewrites<'_>) {
    // Param defaults can contain sugar calls of their own.
    for p in &mut f.params {
        if let Some(d) = &mut p.default {
            expand_expr(d, plans);
        }
    }
    if let Some(body) = &mut f.body {
        expand_block(body, plans);
    }
}

fn expand_block(block: &mut Block, plans: &Rewrites<'_>) {
    for stmt in &mut block.statements {
        expand_stmt(stmt, plans);
    }
}

fn expand_stmt(stmt: &mut Stmt, plans: &Rewrites<'_>) {
    match stmt {
        Stmt::Expr(e) | Stmt::Yield(e, _) => expand_expr(e, plans),
        Stmt::Return(e, _) => {
            if let Some(e) = e {
                expand_expr(e, plans);
            }
        }
        Stmt::VarDecl(v) => {
            // A record-destructuring temporary: its written type was only the
            // pattern's record NAME, checked already. Left in place a generic
            // record would be emitted raw (`Box` for `Box<String>`), so the
            // initializer's type carries it from here on.
            if plans.destructuring && juxc_ast::record_destructure_arity(&v.name.text).is_some() {
                v.ty = None;
            }
            if let Some(init) = &mut v.init {
                expand_expr(init, plans);
            }
        }
        Stmt::If(i) => expand_if(i, plans),
        Stmt::While(w) => {
            expand_expr(&mut w.condition, plans);
            expand_block(&mut w.body, plans);
        }
        Stmt::DoWhile(d) => {
            expand_block(&mut d.body, plans);
            expand_expr(&mut d.condition, plans);
        }
        Stmt::ForEach(f) => {
            expand_expr(&mut f.iter, plans);
            expand_block(&mut f.body, plans);
        }
        Stmt::Assign(a) => {
            // A store into a late field stays a store; what it is reached
            // through is still read.
            if plans.late.is_some_and(|l| l.hits(&a.target)) {
                if let Expr::Field(f) = &mut a.target {
                    expand_expr(&mut f.object, plans);
                }
            } else {
                expand_expr(&mut a.target, plans);
            }
            expand_expr(&mut a.value, plans);
        }
        Stmt::Labeled { stmt, .. } => expand_stmt(stmt, plans),
        Stmt::SuperCall(args, _) => {
            for a in args {
                expand_expr(a, plans);
            }
        }
        Stmt::Throw(e, _) => expand_expr(e, plans),
        Stmt::Try(t) => {
            expand_block(&mut t.body, plans);
            for c in &mut t.catches {
                expand_block(&mut c.body, plans);
            }
            if let Some(f) = &mut t.finally {
                expand_block(f, plans);
            }
        }
        Stmt::Block(b) | Stmt::Unsafe(b) => expand_block(b, plans),
        Stmt::ForC(f) => {
            if let Some(init) = &mut f.init {
                expand_stmt(init, plans);
            }
            if let Some(cond) = &mut f.cond {
                expand_expr(cond, plans);
            }
            if let Some(update) = &mut f.update {
                expand_stmt(update, plans);
            }
            expand_block(&mut f.body, plans);
        }
        Stmt::Break(..) | Stmt::Continue(..) => {}
        // Resolved to its branch by the driver's cfg pass before this runs.
        Stmt::IfCfg(_) => {}
    }
}

fn expand_if(i: &mut juxc_ast::IfStmt, plans: &Rewrites<'_>) {
    expand_expr(&mut i.condition, plans);
    expand_block(&mut i.then_block, plans);
    if let Some(else_branch) = &mut i.else_branch {
        match &mut **else_branch {
            ElseBranch::If(elif) => expand_if(elif, plans),
            ElseBranch::Block(b) => expand_block(b, plans),
        }
    }
}

fn expand_expr(expr: &mut Expr, plans: &Rewrites<'_>) {
    if let Some((class, field)) = plans.late.and_then(|l| l.hit(expr)) {
        if let Expr::Field(f) = expr {
            expand_expr(&mut f.object, plans);
        }
        let span = crate::check::expr_span_pub(expr);
        // `read ?: throw new NullPointerException(..)`: an unset field read
        // during construction is the exception Java raises there, which the
        // program can catch (ERRATA E140, E141). The `?:` has its own span, a point at the read's
        // end, so the read and the result keep separate types.
        let at = Span { start: span.end, end: span.end, file: span.file };
        let bare = class.rsplit('.').next().unwrap_or(&class);
        let bare = bare.rsplit("__").next().unwrap_or(bare);
        let message = format!("field '{field}' of {bare} read before it was initialized");
        let ident = |text: &str| juxc_ast::Ident { text: text.to_string(), span: Span::DUMMY };
        let throw = Expr::Throw(
            Box::new(Expr::NewObject(juxc_ast::NewObjectExpr {
                class_name: juxc_ast::QualifiedName {
                    segments: vec![ident("NullPointerException")],
                    span: Span::DUMMY,
                },
                generic_args: Vec::new(),
                args: vec![Expr::Literal(juxc_ast::Literal::String(message))],
                arg_names: vec![None],
                anonymous_body: None,
                eval_order: Vec::new(),
                span: Span::DUMMY,
            })),
            Span::DUMMY,
        );
        let read = std::mem::replace(expr, Expr::This(Span::DUMMY));
        *expr = Expr::Elvis(juxc_ast::ElvisExpr { value: Box::new(read), fallback: Box::new(throw), span: at });
        return;
    }
    match expr {
        // `typeof(expr)` (§5.9.10) — recurse into the operand.
        Expr::TypeOf(inner, _) => expand_expr(inner, plans),
        // `out <place>` (§M.4) — recurse into the place.
        Expr::Out(inner, _) => expand_expr(inner, plans),
        Expr::Call(c) if plans.awaits.is_some_and(|a| a.contains(&c.span)) => {
            if let Expr::Field(f) = c.callee.as_mut() {
                let span = c.span;
                let mut task = std::mem::replace(f.object.as_mut(), Expr::This(Span::DUMMY));
                expand_expr(&mut task, plans);
                *expr = Expr::Await(Box::new(task), span);
            }
        }
        Expr::Call(c) => {
            // Apply this call's plan FIRST (it re-orders/splices the
            // argument vector), then recurse into the result so
            // spliced defaults containing sugar calls expand too.
            if let Some(plan) = plans.plans.get(&c.span) {
                c.eval_order = splice_args(&mut c.args, &mut c.arg_names, plan);
            }
            match (&mut *c.callee, plans.private) {
                // A callee names a method before a field.
                (Expr::Field(f), Some(p)) => {
                    if let Some(hidden) = p.rename(f, true) {
                        f.field.text = hidden;
                    }
                    expand_expr(&mut f.object, plans);
                }
                _ => expand_expr(&mut c.callee, plans),
            }
            for a in &mut c.args {
                expand_expr(a, plans);
            }
        }
        Expr::NewObject(n) => {
            if let Some((name, generics)) = plans.struct_types.and_then(|t| t.get(&n.span)) {
                if n.class_name.segments.first().is_some_and(|s| s.text == juxc_ast::anon::CONTEXTUAL) {
                    n.class_name = name.clone();
                    n.generic_args = generics.clone();
                }
            }
            if let Some(plan) = plans.plans.get(&n.span) {
                // Constructors share the §S.1.4 lexical-order contract;
                // `NewObjectExpr` carries its own `eval_order`.
                n.eval_order = splice_args(&mut n.args, &mut n.arg_names, plan);
            }
            for a in &mut n.args {
                expand_expr(a, plans);
            }
            if let Some(body) = &mut n.anonymous_body {
                for m in &mut body.methods {
                    expand_fn(m, plans);
                }
                for b in &mut body.init_blocks {
                    expand_block(b, plans);
                }
            }
            if let Some(anon) = plans.anon {
                let site = anon.borrow_mut().0.remove(&n.span);
                let body = if site.is_some() { n.anonymous_body.take() } else { None };
                if let (Some(site), Some(body)) = (site, body) {
                    anon.borrow_mut().1.insert(n.span, body);
                    n.class_name = site.class_name;
                    n.generic_args = site.generic_args;
                    let written = n.args.len();
                    for a in site.capture_args {
                        n.args.push(a);
                        n.arg_names.push(None);
                    }
                    if !n.eval_order.is_empty() {
                        n.eval_order.extend(written..n.args.len());
                    }
                }
            }
        }
        Expr::Binary(b) => {
            expand_expr(&mut b.left, plans);
            expand_expr(&mut b.right, plans);
        }
        Expr::Unary(u) => expand_expr(&mut u.operand, plans),
        Expr::Range(r) => {
            expand_expr(&mut r.start, plans);
            expand_expr(&mut r.end, plans);
            if let Some(s) = &mut r.step {
                expand_expr(s, plans);
            }
        }
        Expr::Cast(c) => expand_expr(&mut c.value, plans),
        Expr::SizeOf(s) => expand_expr(&mut s.operand, plans),
        Expr::NewArray(n) => {
            expand_expr(&mut n.size, plans);
            for inner in &mut n.inner_sizes {
                expand_expr(inner, plans);
            }
        }
        Expr::NewArrayLit(n) => {
            for e in &mut n.elements {
                expand_expr(e, plans);
            }
        }
        Expr::Index(i) => {
            expand_expr(&mut i.array, plans);
            expand_expr(&mut i.index, plans);
        }
        Expr::Field(f) => {
            if let Some(name) = plans.components.get(&f.field.span) {
                f.field.text = name.clone();
            }
            if let Some(hidden) = plans.private.and_then(|p| p.rename(f, false)) {
                f.field.text = hidden;
            }
            expand_expr(&mut f.object, plans)
        }
        // `++place` / `place++` — recurse into the place so any
        // call-sugar (named/default args) inside an index/receiver
        // expands (`arr[make(x: 1)]++`).
        Expr::IncDec(i) => expand_expr(&mut i.target, plans),
        Expr::InterpString(s) => {
            for seg in &mut s.segments {
                if let InterpSegment::Expr(e) = seg {
                    expand_expr(e, plans);
                }
            }
        }
        Expr::TypeTest(t) => expand_expr(&mut t.value, plans),
        Expr::Switch(s) => {
            expand_expr(&mut s.scrutinee, plans);
            for arm in &mut s.arms {
                if let Some(g) = &mut arm.guard {
                    expand_expr(g, plans);
                }
                match &mut arm.body {
                    SwitchBody::Expr(e) => expand_expr(e, plans),
                    SwitchBody::Block(b) => expand_block(b, plans),
                }
            }
        }
        Expr::Lambda(l) => match &mut l.body {
            LambdaBody::Expr(e) => expand_expr(e, plans),
            LambdaBody::Block(b) => expand_block(b, plans),
        },
        Expr::Elvis(e) => {
            expand_expr(&mut e.value, plans);
            expand_expr(&mut e.fallback, plans);
        }
        Expr::Ternary(t) => {
            expand_expr(&mut t.condition, plans);
            expand_expr(&mut t.then_branch, plans);
            expand_expr(&mut t.else_branch, plans);
        }
        Expr::Await(e, _) => expand_expr(e, plans),
        Expr::NotNullAssert(e, _) => expand_expr(e, plans),
        Expr::Throw(e, _) => expand_expr(e, plans),
        Expr::TupleLit(elems, _) => {
            for e in elems {
                expand_expr(e, plans);
            }
        }
        Expr::ErrorProp(inner, _) => expand_expr(inner, plans),
        Expr::TryExpr(t) => {
            expand_block(&mut t.body, plans);
            for c in &mut t.catches {
                expand_block(&mut c.body, plans);
            }
            if let Some(f) = &mut t.finally {
                expand_block(f, plans);
            }
        }
        Expr::Path(qn)
            if qn.segments.len() == 1 && plans.outer.is_some_and(|o| o.contains(&qn.segments[0].text)) =>
        {
            let seg = qn.segments[0].clone();
            let span = qn.span;
            // The handle's own span is a zero-width point at the name's
            // start, so the two expressions keep separate types.
            let at = Span { start: span.start, end: span.start, file: span.file };
            *expr = Expr::Field(juxc_ast::FieldExpr {
                object: Box::new(Expr::Path(juxc_ast::QualifiedName {
                    segments: vec![juxc_ast::Ident { text: crate::anon_lift::OUTER_FIELD.to_string(), span: at }],
                    span: at,
                })),
                field: seg,
                safe: false,
                span,
            });
        }
        Expr::Literal(_)
        | Expr::Path(_)
        | Expr::This(_)
        | Expr::Super(_)
        | Expr::MethodRef(_) => {}
    }
}

/// Rebuild a call's argument vector from its expansion plan:
/// `Explicit(i)` slots take the original `args[i]` (moving it),
/// `Default(e)` slots take a fresh clone of the declaration's
/// default expression. Labels are cleared — the result is a plain
/// positional call.
/// Apply the plan, returning the **lexical evaluation order** (§S.1.4):
/// the slot indices in call-site source order, but ONLY when named
/// args were re-ordered relative to declaration order (so the backend
/// must hoist to preserve side-effect order). Empty otherwise — the
/// positional `args` already evaluate in source order.
fn splice_args(
    args: &mut Vec<Expr>,
    arg_names: &mut Vec<Option<juxc_ast::Ident>>,
    plan: &[ArgSource],
) -> Vec<usize> {
    // The lexical order is recoverable from an all-`Explicit` plan: the
    // `Explicit(i)` source index of each slot gives its written
    // position. If those source indices aren't already ascending the
    // call re-ordered its args, so the backend needs the hoist. A plan
    // containing defaults/variadics is left positional (defaults have
    // no lexical position; mixing them is a rarer, documented edge).
    let eval_order = if plan
        .iter()
        .all(|s| matches!(s, ArgSource::Explicit(_)))
    {
        let src: Vec<usize> = plan
            .iter()
            .map(|s| match s {
                ArgSource::Explicit(i) => *i,
                _ => unreachable!(),
            })
            .collect();
        let reordered = src.windows(2).any(|w| w[0] > w[1]);
        if reordered {
            // Slot indices sorted by ascending source (lexical) rank.
            let mut order: Vec<usize> = (0..src.len()).collect();
            order.sort_by_key(|&slot| src[slot]);
            order
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    // Move the originals out, leaving placeholders we never read twice
    // (the checker guarantees each Explicit index appears once).
    let mut originals: Vec<Option<Expr>> = args.drain(..).map(Some).collect();
    let mut rebuilt: Vec<Expr> = Vec::with_capacity(plan.len());
    for source in plan {
        match source {
            ArgSource::Explicit(i) => {
                if let Some(slot) = originals.get_mut(*i) {
                    if let Some(e) = slot.take() {
                        rebuilt.push(e);
                    }
                }
            }
            ArgSource::Default(e) => rebuilt.push(e.clone()),
            // Variadic slot — pack the listed args into a synthesized
            // dynamic-array literal of the element type (§E.1.2.1).
            // Span: the first packed arg's (or DUMMY for an empty
            // pack) — synthesized nodes must not alias the call's own
            // span in the span-keyed type map.
            ArgSource::Variadic { element_type, indices } => {
                let mut elements = Vec::with_capacity(indices.len());
                for &i in indices {
                    if let Some(slot) = originals.get_mut(i) {
                        if let Some(e) = slot.take() {
                            elements.push(e);
                        }
                    }
                }
                let span = elements
                    .first()
                    .map(crate::check::expr_span_pub)
                    .unwrap_or(juxc_source::Span::DUMMY);
                rebuilt.push(Expr::NewArrayLit(juxc_ast::NewArrayLitExpr {
                    element_type: element_type.clone(),
                    elements,
                    fixed: false,
                    span,
                }));
            }
        }
    }
    *args = rebuilt;
    arg_names.clear();
    eval_order
}
