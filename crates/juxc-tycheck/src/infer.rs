//! Phase C of the type checker — **expression inference**.
//!
//! [`infer_expr`] walks one [`Expr`] bottom-up and returns its inferred
//! [`Ty`]. [`infer_block`] walks a [`Block`] for its **side effects on
//! the env** — declaring locals as it descends through statements so
//! that subsequent expressions inside the block can be inferred against
//! the correct local-binding types.
//!
//! ## Silent failure
//!
//! Phase C is the inference phase, not the diagnostic phase. **No
//! diagnostics are emitted from this module.** When inference can't
//! determine a type — unknown name, unsupported expression shape,
//! field lookup on a non-class receiver — we return [`Ty::Unknown`]
//! and let Phase D produce the user-facing error at the point where
//! the type is actually needed.
//!
//! ## What the walker doesn't cover (yet)
//!
//! - **Arithmetic coercion** between operands of different numeric
//!   widths. We currently return the left operand's type for any
//!   arithmetic op; Phase D will introduce a real common-type rule.
//! - **Multi-segment paths**. `foo.bar.baz` as an expression returns
//!   `Unknown`. Once imports/qualified-name resolution lands this can
//!   resolve module-level constants or static members.
//! - **`Range` and `null` literals** — neither has a first-class type
//!   in the v1 spec; they stay `Unknown`.
//! - **Cross-extends generic substitution**. When `Dog extends
//!   Animal<int>` and `Animal<T>` exposes `get() -> T`, calling
//!   `d.get()` on a `Dog` still returns `Ty::Param("T")` rather than
//!   `int`. Substitution only fires when the member is declared on the
//!   receiver's own class — threading the extends-clause args needs a
//!   distinct pass that builds the full inheritance substitution chain.

use juxc_ast::{
    BinaryExpr, BinaryOp, Block, CallExpr, CastExpr, ElseBranch, Expr, FieldExpr, FloatKind,
    FloatLit, IndexExpr, IntKind, IntLit, Literal, NewArrayExpr, NewArrayLitExpr, NewObjectExpr,
    OperatorKind, ReturnType, Stmt, SwitchBody, TypeRef, UnaryExpr, UnaryOp,
};

use crate::env::TypeEnv;
use crate::symbol_table::{FunctionSig, MethodSig, ParamSig, SymbolTable};
use crate::ty::{
    compose_extends_substitution, explicit_generic_arg_map, infer_generic_args, lower_member_type,
    primitive_from_name, substitute, substitute_via_inference, ty_from_ref, ArrayKind, Primitive,
    Ty, Wildcard,
};

// ============================================================================
// Expression inference
// ============================================================================

/// The result type of a Rust method on a primitive value (`x.powf(2.0)` on
/// a `double`), from the `rust.std` surface of the primitive (Bindgen
/// G.6.4.4). `None` when the primitive has no such method.
pub fn primitive_rust_method(prim: Primitive, method_name: &str, symbols: &SymbolTable) -> Option<Ty> {
    let class = symbols.primitive_methods_class(prim.rust_name())?;
    let method = symbols.classes.get(class)?.methods.get(method_name)?;
    if method.is_static {
        return None;
    }
    match &method.return_type {
        ReturnType::Type(t) => Some(lower_member_type(t, class, symbols)),
        _ => Some(Ty::Void),
    }
}

/// The type of the top-level constant a bare `name` reads, when there is
/// one: an import or the current package first, then a package-less constant.
/// `None` when no constant has the name, or when its type is not known (an
/// inferred constant whose initializer is not a literal).
fn const_type(name: &str, env: &TypeEnv, symbols: &SymbolTable) -> Option<Ty> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(fqn) = env.unqualified.get(name) {
        candidates.push(fqn.clone());
    }
    if !env.current_package.is_empty() {
        candidates.push(format!("{}.{name}", env.current_package.join(".")));
    }
    candidates.push(name.to_string());
    let sig = candidates.iter().find_map(|fqn| symbols.consts.get(fqn))?;
    sig.ty_known.then(|| ty_from_ref(&sig.ty, env, symbols))
}

/// Method-overload pick (§T.3): count first, then ARGUMENT TYPES.
///
/// Members whose acceptable-count range covers the call are the
/// candidates; with one candidate the count decided (the historical
/// Phase-1 rule). With several, each candidate is scored against the
/// inferred argument types — `2` per exact parameter match, `1` per
/// merely-compatible one, disqualified on any incompatible parameter —
/// and the best score wins (`add(7)` picks `add(int)` over
/// `add(double)`; `add(2.5)` picks `add(double)`). A tie resolves to
/// the FIRST declared candidate (deterministic; identical-shape groups
/// were already rejected at the declaration with E0450).
///
/// Returns the group index (drives `name__ovK` emission) and the
/// picked signature. `None` when the name has no overload group or no
/// member accepts the count.
pub(crate) fn select_method_overload_typed(
    symbols: &SymbolTable,
    class_name: &str,
    method_name: &str,
    c: &CallExpr,
    env: &TypeEnv,
) -> Option<(usize, MethodSig)> {
    // The group is the MERGED one — a subclass dispatches its parent's
    // overloads too, and an override sits at the index its parent's
    // declaration had, so the picked index names the right emitted member.
    let group = symbols.merged_method_overloads(class_name, method_name);
    if group.len() < 2 {
        // Not overloaded from here: `lookup_method` resolves it, and index 0
        // is the plain name.
        return None;
    }
    let lists: Vec<&[ParamSig]> = group.iter().map(|m| m.params.as_slice()).collect();
    let k = best_overload_by_args(&lists, c, env, symbols)?;
    Some((k, group[k].clone()))
}

/// Free-function overload pick (§T.3.1, which names free functions in the
/// candidate set alongside methods). `None` when the name is not overloaded,
/// which the caller reads as "the single signature in `symbols.functions`".
pub(crate) fn select_function_overload_typed(
    symbols: &SymbolTable,
    fqn: &str,
    c: &CallExpr,
    env: &TypeEnv,
) -> Option<(usize, FunctionSig)> {
    let group = symbols.function_overload_group(fqn)?;
    let lists: Vec<&[ParamSig]> = group.iter().map(|fs| fs.params.as_slice()).collect();
    let k = best_overload_by_args(&lists, c, env, symbols)?;
    Some((k, group[k].clone()))
}

/// The §T.3 pick, over nothing but parameter lists.
///
/// Filter to the members whose acceptable-argument-count range covers the
/// call, then, with more than one left, score each against the inferred
/// argument types -- 2 for an exact parameter match, 1 for a merely
/// assignable one, disqualified on a mismatch -- and take the best. A tie or
/// a total washout falls back to the first applicable member, so a call
/// always resolves to something and the argument checks report the real
/// problem rather than "no such function".
///
/// Shared by methods and free functions on purpose: the rule is about a
/// parameter list, not about what declares it.
fn best_overload_by_args(
    param_lists: &[&[ParamSig]],
    c: &CallExpr,
    env: &TypeEnv,
    symbols: &SymbolTable,
) -> Option<usize> {
    let count = c.args.len();
    let candidates: Vec<usize> = param_lists
        .iter()
        .enumerate()
        .filter(|(_, params)| {
            let (lo, hi) = crate::symbol_table::ctor_arity_range(params);
            count >= lo && hi.map_or(true, |h| count <= h)
        })
        .map(|(k, _)| k)
        .collect();
    match candidates.len() {
        0 => None,
        1 => Some(candidates[0]),
        _ => {
            let arg_tys: Vec<Ty> = c.args.iter().map(|a| infer_expr(a, env, symbols)).collect();
            // §T.3.3: the most specific applicable member wins outright.
            if let OverloadSpecificity::Unique(k) = most_specific_overload(param_lists, &candidates, &arg_tys, env, symbols) {
                return Some(k);
            }
            let mut best: Option<(i32, usize)> = None;
            for k in &candidates {
                let params = param_lists[*k];
                let mut score = 0i32;
                let mut ok = true;
                for (i, at) in arg_tys.iter().enumerate() {
                    // Defaults / varargs tails score neutrally.
                    let Some(p) = params.get(i) else { continue };
                    let pt = ty_from_ref(&p.ty, env, symbols);
                    if pt == *at {
                        score += 2;
                    } else if crate::check::compatible(&pt, at, symbols) {
                        score += 1;
                    } else {
                        ok = false;
                        break;
                    }
                }
                if !ok {
                    continue;
                }
                if best.as_ref().map_or(true, |(bs, _)| score > *bs) {
                    best = Some((score, *k));
                }
            }
            best.map(|(_, k)| k).or(Some(candidates[0]))
        }
    }
}

/// The outcome of §T.3.3 specificity ordering over the applicable members.
pub(crate) enum OverloadSpecificity {
    /// One applicable member is more specific than every other.
    Unique(usize),
    /// Several applicable members, none more specific than the rest.
    Tied(Vec<usize>),
    /// No member accepts the argument types (argument checks report it).
    NoneApplicable,
}

/// §T.3.3 over the members `candidates` of `param_lists` (already filtered by
/// argument count). A member is APPLICABLE when every argument's type is
/// assignable to its parameter. Member `f` is MORE SPECIFIC than `g` when each
/// of `f`'s parameters is assignable to `g`'s and at least one differs, so
/// `f(Dog)` beats `f(Animal)` and `log(int)` beats `log(long)` for `42`.
pub(crate) fn most_specific_overload(
    param_lists: &[&[ParamSig]],
    candidates: &[usize],
    arg_tys: &[Ty],
    env: &TypeEnv,
    symbols: &SymbolTable,
) -> OverloadSpecificity {
    let param_ty = |k: usize, i: usize| param_lists[k].get(i).map(|p| ty_from_ref(&p.ty, env, symbols));
    // An argument whose type is unknown fits anything; it cannot rank members.
    let applicable: Vec<usize> = candidates
        .iter()
        .copied()
        .filter(|&k| {
            arg_tys.iter().enumerate().all(|(i, at)| match param_ty(k, i) {
                Some(pt) => matches!(at, Ty::Unknown) || pt == *at || crate::check::compatible(&pt, at, symbols),
                None => true,
            })
        })
        .collect();
    if applicable.is_empty() {
        return OverloadSpecificity::NoneApplicable;
    }
    let more_specific = |f: usize, g: usize| {
        let mut strictly = false;
        for i in 0..arg_tys.len() {
            let (Some(fp), Some(gp)) = (param_ty(f, i), param_ty(g, i)) else { continue };
            if fp == gp {
                continue;
            }
            // Rule 3, concrete over generic: a type parameter accepts anything,
            // so it is never the more specific side against a concrete type. A
            // method's own `<T>` is out of scope here and lowers to `Unknown`,
            // which counts the same way.
            let generic = |t: &Ty| matches!(t, Ty::Param(_) | Ty::Unknown);
            match (generic(&fp), generic(&gp)) {
                (true, false) => return false,
                (false, true) => {
                    strictly = true;
                    continue;
                }
                _ => {}
            }
            if !crate::check::compatible(&gp, &fp, symbols) {
                return false;
            }
            strictly = true;
        }
        strictly
    };
    if let Some(&winner) = applicable
        .iter()
        .find(|&&f| applicable.iter().all(|&g| g == f || more_specific(f, g)))
    {
        return OverloadSpecificity::Unique(winner);
    }
    let maximal: Vec<usize> = applicable
        .iter()
        .copied()
        .filter(|&f| !applicable.iter().any(|&g| g != f && more_specific(g, f)))
        .collect();
    OverloadSpecificity::Tied(maximal)
}

/// The members of an overloaded call that tie under §T.3.3, when there is such
/// a tie (E0475); empty when the call resolves or no member applies.
pub(crate) fn ambiguous_overloads(
    param_lists: &[&[ParamSig]],
    c: &CallExpr,
    env: &TypeEnv,
    symbols: &SymbolTable,
) -> Vec<usize> {
    let count = c.args.len();
    let candidates: Vec<usize> = param_lists
        .iter()
        .enumerate()
        .filter(|(_, params)| {
            let (lo, hi) = crate::symbol_table::ctor_arity_range(params);
            count >= lo && hi.map_or(true, |h| count <= h)
        })
        .map(|(k, _)| k)
        .collect();
    if candidates.len() < 2 {
        return Vec::new();
    }
    let arg_tys: Vec<Ty> = c.args.iter().map(|a| infer_expr(a, env, symbols)).collect();
    // Unknown argument types leave the question open; do not guess.
    if arg_tys.iter().any(|t| matches!(t, Ty::Unknown)) {
        return Vec::new();
    }
    match most_specific_overload(param_lists, &candidates, &arg_tys, env, symbols) {
        OverloadSpecificity::Tied(members) if members.len() > 1 => members,
        _ => Vec::new(),
    }
}

/// Infer the type of `expr` against `env` and `symbols`.
///
/// Returns [`Ty::Unknown`] for any expression the walker can't yet
/// figure out — never panics, never emits diagnostics. See the module
/// doc for the full coverage table.
/// A FIELD CHAIN that spells a class's fully-qualified name
/// (`demo.pkg.Crate`), as the multi-segment path it really is.
///
/// The parser cannot tell `demo.pkg.Crate.make()` from a chain of field reads
/// -- whether `demo` is a local or a package is a resolution fact -- so it
/// produces `((demo).pkg).Crate`. Read as fields, `demo` types as an unknown
/// local and the whole call slips through unchecked; emitted as fields, rustc
/// reads `demo` as a value. Re-shaped, it is exactly the `Path` an imported
/// `Crate.make()` is.
///
/// `is_local` answers whether the chain's first name is a variable in scope. A
/// local wins over a package of the same name, as it does in Java, so such a
/// chain is left alone.
pub fn field_chain_class_path(
    e: &Expr,
    is_local: &dyn Fn(&str) -> bool,
    owner_fqn: &dyn Fn(&str) -> Option<String>,
    symbols: &SymbolTable,
) -> Option<juxc_ast::QualifiedName> {
    let mut segments: Vec<juxc_ast::Ident> = Vec::new();
    let mut cursor = e;
    loop {
        match cursor {
            Expr::Field(f) if !f.safe => {
                segments.push(f.field.clone());
                cursor = &f.object;
            }
            Expr::Path(qn) => {
                for seg in qn.segments.iter().rev() {
                    segments.push(seg.clone());
                }
                break;
            }
            _ => return None,
        }
    }
    segments.reverse();
    // `package.Class` at the least; one segment is an ordinary path already.
    if segments.len() < 2 || is_local(&segments[0].text) {
        return None;
    }
    let joined = segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(".");
    let span = segments[0].span.join(segments[segments.len() - 1].span);
    if symbols.is_type_name(&joined) {
        return Some(juxc_ast::QualifiedName { segments, span });
    }
    // A NESTED type named through its owner (`Order.Status`, M.9): the first
    // segment is the owner, resolved in the caller's context, and the rest
    // is the lifted `Owner__Nested` name -- the same rule type positions
    // use, so `Order.Status.Shipped` reaches the variant a bare `Status`
    // reaches from inside `Order`.
    //
    // The owner may itself be written in full (`shop.orders.Order.Status`),
    // so every split is tried, longest owner first: a prefix that is a type,
    // or a single bare name resolved in the caller's context, followed by a
    // nested remainder.
    let texts: Vec<&str> = segments.iter().map(|s| s.text.as_str()).collect();
    let lifted = (1..texts.len()).rev().find_map(|split| {
        let owner = if split == 1 {
            owner_fqn(texts[0])?
        } else {
            let prefix = texts[..split].join(".");
            symbols.is_type_name(&prefix).then_some(prefix)?
        };
        let candidate = format!("{owner}__{}", texts[split..].join("__"));
        symbols.is_type_name(&candidate).then_some(candidate)
    })?;
    let segments = lifted
        .split('.')
        .map(|text| juxc_ast::Ident {
            text: text.to_string(),
            span,
        })
        .collect();
    Some(juxc_ast::QualifiedName { segments, span })
}

/// The library function a call with ONE explicit type argument turns into the
/// typed `assertThrows<E>(f)` (JUX-TESTING-ADDENDUM §TS.3). Resolved, not
/// spelled: an alias of this function is the typed form too, and a user
/// function that happens to share the name is not.
pub const TYPED_ASSERT_THROWS_FQN: &str = "jux.std.testing.assertThrows";

/// The root of the throwable hierarchy `assertThrows<E>` accepts.
pub const EXCEPTION_FQN: &str = "jux.std.exceptions.Exception";

/// The standard `Result` enum (§K.4), whose `Result.from(() -> ...)`
/// (EXCEPTIONS §X.5.4) is a compiler intrinsic rather than a library static.
pub const RESULT_FQN: &str = "jux.std.result.Result";

/// Whether `c` is written `Result.from(...)`: a call of `from` on the bare type
/// name `Result`. What `Result` names is the caller's question.
pub fn is_result_from_shape(c: &CallExpr) -> bool {
    match c.callee.as_ref() {
        Expr::Field(f) => {
            f.field.text == "from"
                && matches!(f.object.as_ref(), Expr::Path(qn) if qn.segments.len() == 1 && qn.segments[0].text == "Result")
        }
        _ => false,
    }
}

/// What a function value passed where no parameter type is known produces:
/// a zero-parameter lambda's body (a lambda has no type of its own in Phase
/// 1), or the return type of any other function value.
pub(crate) fn produced_value_type(arg: Option<&Expr>, env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    match arg {
        Some(Expr::Lambda(l)) if l.params.is_empty() => match &l.body {
            juxc_ast::LambdaBody::Expr(e) => infer_expr(e, env, symbols),
            juxc_ast::LambdaBody::Block(b) => match b.statements.last() {
                Some(Stmt::Expr(tail)) => infer_expr(tail, env, symbols),
                Some(Stmt::Return(Some(e), _)) => infer_expr(e, env, symbols),
                _ => Ty::Void,
            },
        },
        Some(other) => match infer_expr(other, env, symbols) {
            Ty::Fn { return_type, .. } => *return_type,
            t => t,
        },
        None => Ty::Unknown,
    }
}

/// The type of `Result.from(f)` (EXCEPTIONS §X.5.4): `Result<T, E>`, `T` what
/// `f` produces and `E` the one explicit type argument, else `Exception`.
/// Local to the call: the checker fills the type argument in from a written
/// target type before anything is inferred (`crate::result_from`), so no
/// expected type has to flow into inference.
pub fn result_from_type(c: &CallExpr, env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    let value = produced_value_type(c.args.first(), env, symbols);
    let error = match c.explicit_generic_args.as_slice() {
        [e] => ty_from_ref(e, env, symbols),
        _ => Ty::User { name: EXCEPTION_FQN.to_string(), generic_args: Vec::new() },
    };
    Ty::User { name: RESULT_FQN.to_string(), generic_args: vec![value, error] }
}

/// The fully-qualified name a bare TYPE name means in `env`: an import or
/// same-package sibling, the name itself, or a same-package-preferring scan.
/// The owner-resolution step of nested-type access, shared with
/// [`ty_from_ref`]'s own type-position rule.
pub fn owner_type_fqn(name: &str, env: &TypeEnv, symbols: &SymbolTable) -> Option<String> {
    env.unqualified
        .get(name)
        .cloned()
        .filter(|f| symbols.is_type_name(f))
        .or_else(|| symbols.is_type_name(name).then(|| name.to_string()))
        .or_else(|| symbols.find_visible_fqn_by_bare_in(name, &env.current_package.join(".")))
}

/// `expr` with a fully-qualified class receiver re-shaped into a path (see
/// [`field_chain_class_path`]), or `None` when there is nothing to re-shape.
///
/// Covers the two positions a class can be the receiver in: a static call
/// (`demo.pkg.Crate.make()`) and a static field read (`demo.pkg.Crate.LIMIT`).
pub fn reshape_qualified_class_receiver(
    expr: &Expr,
    is_local: &dyn Fn(&str) -> bool,
    owner_fqn: &dyn Fn(&str) -> Option<String>,
    symbols: &SymbolTable,
) -> Option<Expr> {
    match expr {
        Expr::Call(c) => {
            let Expr::Field(f) = &*c.callee else { return None };
            if matches!(&*f.object, Expr::Path(_)) {
                return None;
            }
            let qn = field_chain_class_path(&f.object, is_local, owner_fqn, symbols)?;
            let mut callee = f.clone();
            callee.object = Box::new(Expr::Path(qn));
            Some(Expr::Call(juxc_ast::CallExpr {
                callee: Box::new(Expr::Field(callee)),
                ..c.clone()
            }))
        }
        Expr::Field(f) => {
            if matches!(&*f.object, Expr::Path(_)) {
                return None;
            }
            let qn = field_chain_class_path(&f.object, is_local, owner_fqn, symbols)?;
            let mut out = f.clone();
            out.object = Box::new(Expr::Path(qn));
            Some(Expr::Field(out))
        }
        _ => None,
    }
}

pub fn infer_expr(expr: &Expr, env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    // A fully-qualified class receiver reads as a chain of fields; type it as
    // the class path it is.
    if let Some(reshaped) =
        reshape_qualified_class_receiver(
            expr,
            &|n| env.lookup(n).is_some(),
            &|n| owner_type_fqn(n, env, symbols),
            symbols,
        )
    {
        return infer_expr(&reshaped, env, symbols);
    }
    match expr {
        Expr::Literal(lit) => infer_literal(lit),
        // `typeof(expr)` (§5.9.10) — a compile-time String of the
        // operand's static type name.
        Expr::TypeOf(..) => Ty::String,
        // `out <place>` (§M.4) — the argument's type is the place's type, so
        // the existing call-arg type check (E0410) fires on a mismatch.
        Expr::Out(inner, _) => infer_expr(inner, env, symbols),
        // Tuple literal (§5.3) — encoded as the `__tuple` sentinel
        // user-type with the element types as generic args (same
        // encoding `ty_from_ref` produces for `(A, B)` type refs),
        // so compatibility falls out of the ordinary name+args rule.
        Expr::TupleLit(elems, _) => Ty::User {
            name: juxc_ast::TUPLE_SENTINEL.to_string(),
            generic_args: elems.iter().map(|e| infer_expr(e, env, symbols)).collect(),
        },
        // `expr?` (§X.4.1): Ok-value of a Result operand, or the
        // non-null value of a nullable one.
        Expr::ErrorProp(inner, _) => match infer_expr(inner, env, symbols) {
            Ty::Nullable(boxed) => *boxed,
            Ty::User { name, generic_args }
                if name.rsplit('.').next() == Some("Result") && generic_args.len() == 2 =>
            {
                generic_args[0].clone()
            }
            _ => Ty::Unknown,
        },
        // Try-expression (§X.3.3): the value is the try block's
        // trailing expression (the catch blocks must produce the
        // same shape; rustc verifies exact agreement).
        Expr::TryExpr(t) => match t.body.statements.last() {
            Some(juxc_ast::Stmt::Expr(tail)) => infer_expr(tail, env, symbols),
            _ => Ty::Unknown,
        },
        Expr::Path(qn) => {
            // Single-segment path → look up as a local. Multi-segment
            // paths could resolve to enum-variants or imported names,
            // but neither is wired up yet — both yield Unknown.
            if qn.segments.len() == 1 {
                let name = &qn.segments[0].text;
                if let Some(ty) = env.lookup(name) {
                    return ty.clone();
                }
                // Enclosing-class static fallback: inside a class
                // body, a bare name may refer to a static field of
                // the current class (Java rule — `a` ≡ `Test.a`
                // inside `class Test`). The walker uses the FQN
                // stored in `env.current_class` and consults the
                // symbol table directly so we pick up the same
                // type substitution `infer_field`'s class-static
                // branch produces for the qualified form.
                if let Some(class_fqn) = &env.current_class {
                    if let Some(class) = symbols.classes.get(class_fqn) {
                        if let Some(field) = class.fields.get(name.as_str()) {
                            if field.is_static {
                                return lower_member_type(&field.ty, class_fqn, symbols);
                            }
                        }
                    }
                    // An instance field, declared here or inherited, read
                    // without `this.`: the same type `this.name` has, generic
                    // substitution through `extends Base<T>` included. It was
                    // Unknown, so the backend could not see that a bare
                    // `items` was an array and `items.length` lowered to a
                    // `len()` on the handle instead of on the buffer inside.
                    // A PROPERTY read bare is the same `this.Name` read: an
                    // auto-property with no initializer is `T?` (§M.7.3.1),
                    // and a bare `Age + 1` has to see that as `c.Age + 1` does.
                    let instance_property = symbols
                        .lookup_property(class_fqn, name)
                        .is_some_and(|(p, _)| !p.is_static);
                    // A record's component read bare inside its own body is
                    // `this.cents` too. Unknown here lost the numeric
                    // promotion, so `cents * k` (long times int) reached rustc.
                    let record_component = symbols
                        .records
                        .get(class_fqn)
                        .is_some_and(|r| r.components.iter().any(|c| &c.name == name));
                    if instance_property
                        || record_component
                        || symbols.lookup_field(class_fqn, name).is_some_and(|(f, _)| !f.is_static)
                    {
                        let this_field = juxc_ast::FieldExpr {
                            object: Box::new(Expr::This(qn.span)),
                            field: qn.segments[0].clone(),
                            safe: false,
                            span: qn.span,
                        };
                        return infer_field(&this_field, env, symbols);
                    }
                    // A RECORD's component read by its bare name (§O.8.1) is
                    // `this.items` too. Left Unknown, the backend could not
                    // see that `items[0]` indexes an array handle (E0608).
                    let is_component = symbols
                        .records
                        .get(class_fqn)
                        .is_some_and(|r| r.components.iter().any(|c| c.name == *name));
                    if is_component {
                        let this_field = juxc_ast::FieldExpr {
                            object: Box::new(Expr::This(qn.span)),
                            field: qn.segments[0].clone(),
                            safe: false,
                            span: qn.span,
                        };
                        return infer_field(&this_field, env, symbols);
                    }
                }
                // A top-level constant (`const double Pi = 3.14;`) read by
                // name has its declared type. It was Unknown, so `String s =
                // Pi;` passed juxc and `(Pi * r).toFixed(2)` was not seen as a
                // double: both reached rustc.
                if let Some(ty) = const_type(name, env, symbols) {
                    return ty;
                }
            }
            Ty::Unknown
        }
        Expr::This(_) => infer_this(env, symbols),
        Expr::Super(_) => infer_super(env, symbols),
        // `x => T` is a runtime type test — always boolean.
        Expr::TypeTest(_) => Ty::Primitive(Primitive::Bool),
        // Safe navigation makes the RESULT nullable, whatever the member's own
        // type says (§7.10; `ERRATA.md` E5 marks the `findName(42)?.length()`
        // example -- an `int?` from a method returning a non-nullable `int` --
        // normative). Without this a `var n = s?.length();` bound an `int`
        // that could hold null, which is the one thing the type was there to
        // rule out.
        Expr::Field(f) => {
            let safe = f.safe && receiver_is_nullable(&f.object, env, symbols);
            nullable_if_safe(safe, infer_field(f, env, symbols))
        }
        Expr::Index(i) => infer_index(i, env, symbols),
        Expr::Call(c) => {
            let safe = matches!(&*c.callee, Expr::Field(f)
                if f.safe && receiver_is_nullable(&f.object, env, symbols));
            nullable_if_safe(safe, infer_call(c, env, symbols))
        }
        Expr::NewObject(n) => infer_new_object(n, env, symbols),
        Expr::NewArray(n) => infer_new_array(n, env, symbols),
        Expr::NewArrayLit(n) => infer_new_array_lit(n, env, symbols),
        Expr::Cast(c) => infer_cast(c, env, symbols),
        // `a..b` on a user type is its `operator..` (§O.2.4): the
        // expression has the operator's declared result type.
        Expr::Range(r) => {
            let kind = if r.inclusive { OperatorKind::RangeInclusive } else { OperatorKind::Range };
            let start = infer_expr(&r.start, env, symbols);
            if let Some(t) = lookup_user_operator_return_type(&start, kind, env, symbols) {
                return t;
            }
            // A range of numbers or chars is a value (MISSING-DEFS M.6.1):
            // `ExclusiveRange<T>`, `InclusiveRange<T>`, or with a `step`,
            // `SteppedRange<T>`, where `T` is the type the bounds meet in.
            let end = infer_expr(&r.end, env, symbols);
            let element = match (&start, &end) {
                (Ty::Primitive(Primitive::Char), Ty::Primitive(Primitive::Char)) => Some(Primitive::Char),
                _ => numeric_operands_type(&r.start, &start, &r.end, &end),
            };
            match element {
                Some(p) => Ty::User {
                    name: range_type_name(r.inclusive, r.step.is_some()).to_string(),
                    generic_args: vec![Ty::Primitive(p)],
                },
                None => Ty::Unknown,
            }
        }
        Expr::Unary(u) => infer_unary(u, env, symbols),
        Expr::Binary(b) => infer_binary(b, env, symbols),
        // A size in bytes is a `uint` (LANG-V1 5.9.1), which is also what the
        // emitted `std::mem::size_of` gives (`usize`). Typing it `int` let
        // `int s = sizeof(i32);` pass here and fail in rustc.
        Expr::SizeOf(_) => Ty::Primitive(Primitive::Uint),
        Expr::InterpString(_) => Ty::String,
        Expr::Switch(s) => {
            // Numeric arms meet in one type (§S.2.6), as the arms of `? :`
            // do: `switch (k) { case 1 -> aLong; default -> anInt; }` is a
            // `long`. Anything else takes the first arm's type. Arm bindings
            // are not in scope here, so an arm that reads one types as
            // `Unknown` and takes no part; the checker, which has them,
            // records the real arm types.
            let arm_types: Vec<(&Expr, Ty)> = s
                .arms
                .iter()
                .filter_map(|a| match &a.body {
                    SwitchBody::Expr(e) => Some((&**e, infer_expr(e, env, symbols))),
                    SwitchBody::Block(_) => None,
                })
                .collect();
            if arm_types.len() == s.arms.len() && arm_types.len() > 1 {
                if let ArmsNumeric::Meet(p) = unify_numeric_arms(&arm_types) {
                    return Ty::Primitive(p);
                }
            }
            if let Some(first) = s.arms.first() {
                match &first.body {
                    SwitchBody::Expr(e) => infer_expr(e, env, symbols),
                    SwitchBody::Block(_) => Ty::Void,
                }
            } else {
                Ty::Unknown
            }
        }
        // Lambda — Phase-1 returns `Ty::Unknown`. A proper
        // `Ty::Fn { params, return }` lands when call-site type
        // checking actually consumes the result (e.g. when
        // passing a lambda to a `Fn`-typed param). Today the
        // emitted Rust closure infers its own type at compile
        // time, so the lack of a precise Jux-side type is
        // observationally a no-op.
        Expr::Lambda(_) => Ty::Unknown,
        // Elvis: result type is the fallback's type. Both sides are
        // expected to share an inner type (Phase 1 doesn't enforce
        // it yet — that's a future tycheck refinement).
        // `a ?? b` removes the null from `a`, so it is typed from `a` (§7.10).
        // Taking the FALLBACK's type instead looks equivalent and is not: it
        // makes `n ?? "zero"` on an `int?` type as `String`, and the mismatch
        // then surfaces from rustc rather than from Jux.
        Expr::Elvis(e) => {
            let value = infer_expr(&e.value, env, symbols);
            let Ty::Nullable(inner) = value else {
                // Not nullable: the operator is redundant and the fallback is
                // unreachable, so the result is what `a` already was.
                return value;
            };
            // A nullable FALLBACK keeps the result nullable -- one of the two
            // outcomes can still be null.
            match infer_expr(&e.fallback, env, symbols) {
                Ty::Nullable(_) => Ty::Nullable(inner),
                _ => *inner,
            }
        }
        // Method reference: a function-typed value. Phase 1
        // doesn't track function types as a concrete `Ty`
        // variant beyond what `Ty::Unknown` allows for
        // higher-order callbacks; emitting `Unknown` keeps the
        // call-site flow open for the backend to wire up.
        Expr::MethodRef(_) => Ty::Unknown,
        // Ternary: two numeric arms meet in one type (§S.2.6, JLS 15.25):
        // `t ? 1 : 2.0` is a `double`. Any other pair takes the then-branch's
        // type; the else-branch should unify, and rustc surfaces a real
        // mismatch on the emitted `if`.
        Expr::Ternary(t) => {
            let then_ty = infer_expr(&t.then_branch, env, symbols);
            let else_ty = infer_expr(&t.else_branch, env, symbols);
            // Two arms of one primitive type give that type (JLS 15.25):
            // `b ? 'a' : 'b'` is a `char`. Binary numeric promotion is for
            // arms that differ; applied to two `char`s it made an `int`.
            if let (Ty::Primitive(a), Ty::Primitive(b)) = (&then_ty, &else_ty) {
                if a == b && !untyped_int_literal(&t.then_branch) && !untyped_int_literal(&t.else_branch) {
                    return then_ty;
                }
            }
            numeric_operands_type(&t.then_branch, &then_ty, &t.else_branch, &else_ty)
                .map(Ty::Primitive)
                .unwrap_or(then_ty)
        }
        // `await expr` resolves to the operand's value type. In a
        // proper Future model the operand would be `Future<T>` and
        // this would unwrap to `T`; Phase 1 doesn't track Future
        // shapes structurally — `expr` is already typed as `T` at
        // its definition site (the `async T` return type lowers to
        // `T` everywhere outside the emission boundary), so the
        // operand's type is the right answer.
        // A `Task<T>` (§18.1.4) is the one future shape Phase 1 does name, so
        // awaiting one peels it; everything else is already typed by its value.
        Expr::Await(inner, _) => match infer_expr(inner, env, symbols) {
            Ty::User { name, generic_args }
                if name == juxc_ast::TASK_SENTINEL && generic_args.len() == 1 =>
            {
                generic_args.into_iter().next().unwrap_or(Ty::Unknown)
            }
            other => other,
        },
        // `expr!!` asserts non-null: the result type is the operand's
        // type with the nullable layer peeled (conversion table T? -> T).
        // `throw e` as the fallback of `?:` (Â§T.6.2) never produces a value;
        // `Unknown` fits any slot, so the `?:` keeps its left side's type.
        Expr::Throw(..) => Ty::Unknown,
        Expr::NotNullAssert(inner, _) => match infer_expr(inner, env, symbols) {
            Ty::Nullable(t) => *t,
            other => other,
        },
        // `++place` / `place++` (§A `incdec`, value form). The result
        // is the operand's own (numeric) type — `var y = x++;` gives `y`
        // the type of `x`, and prefix/postfix don't change that (only
        // WHICH value, old vs new, is yielded). The numeric/assignable
        // validation lives in `check_expr`; inference just forwards the
        // place's type so downstream var-decl inference works.
        Expr::IncDec(i) => infer_expr(&i.target, env, symbols),
    }
}

/// Map a literal onto its Ty.
///
/// - **Int**: the suffix decides — `42L` → `long`, `42u` → `uint`, etc.
///   Unsuffixed → `int`.
/// - **Float**: `1.5f` → `float`, otherwise `double`.
/// - **String**: always `Ty::String`.
/// - **Bool**: `Ty::Primitive(Bool)`.
/// - **Null**: `Unknown` — Jux doesn't have a first-class null type.
pub fn infer_literal(lit: &Literal) -> Ty {
    match lit {
        Literal::Int(IntLit { kind, .. }) => Ty::Primitive(primitive_from_int_kind(*kind)),
        Literal::Float(FloatLit { kind, .. }) => Ty::Primitive(primitive_from_float_kind(*kind)),
        Literal::String(_) => Ty::String,
        Literal::Bool(_) => Ty::Primitive(Primitive::Bool),
        Literal::Char(_) => Ty::Primitive(Primitive::Char),
        // `null` has no concrete inner type until context fixes
        // it (e.g. `String? x = null;`). We model it as a nullable
        // wrapper around `Unknown`; the compatibility predicate
        // treats `Nullable(Unknown)` as a wildcard `null` value
        // that fits any `T?` slot. The inner stays `Unknown` so
        // type-error printers know to elide it.
        Literal::Null => Ty::Nullable(Box::new(Ty::Unknown)),
    }
}

/// Translate the lexer-supplied int-suffix into a [`Primitive`]. Used
/// only by [`infer_literal`].
fn primitive_from_int_kind(kind: Option<IntKind>) -> Primitive {
    match kind {
        None => Primitive::Int,
        Some(IntKind::Byte) => Primitive::Byte,
        Some(IntKind::UByte) => Primitive::Ubyte,
        Some(IntKind::Short) => Primitive::Short,
        Some(IntKind::UShort) => Primitive::Ushort,
        Some(IntKind::UInt) => Primitive::Uint,
        Some(IntKind::Long) => Primitive::Long,
        Some(IntKind::ULong) => Primitive::Ulong,
    }
}

/// Translate the lexer-supplied float-suffix into a [`Primitive`].
fn primitive_from_float_kind(kind: Option<FloatKind>) -> Primitive {
    match kind {
        None => Primitive::Double,
        Some(FloatKind::Float) => Primitive::Float,
    }
}

/// `this` inside a class context lowers to `Ty::User { name: <class>, … }`
/// with each in-scope generic parameter materialized as a
/// [`Ty::Param`]. Outside a class context we return `Unknown` —
/// the parser already rejects `this` outside a class, but we stay
/// silent here per Phase C's no-diagnostics rule.
///
/// Generic-arg ordering note: the env stores generic params in a
/// `HashSet`, which has no defined iteration order, so the args list
/// we produce here is **unordered**. That's acceptable for Phase C —
/// downstream code that cares about ordering (e.g. Phase D's
/// signature unification) will need to read the params off the
/// symbol table directly.
fn infer_this(env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    let Some(name) = &env.current_class else {
        return Ty::Unknown;
    };
    // `this` inside `Cache<K, V>` is `Cache<K, V>`, its arguments in the
    // order the declaration lists them. They used to be read off the env's
    // in-scope generic parameters, a `HashSet`: the order changed from run to
    // run, so `this.cb` on a `(K, V) -> void` field sometimes substituted as
    // `(V, K) -> void` and the same file failed about half the time. That set
    // also holds a generic METHOD's own parameters, which are not arguments
    // of the class.
    let declared = symbols
        .classes
        .get(name)
        .map(|c| &c.generic_params)
        .or_else(|| symbols.records.get(name).map(|r| &r.generic_params))
        .or_else(|| symbols.interfaces.get(name).map(|i| &i.generic_params));
    let generic_args = match declared {
        Some(params) => params.iter().map(|p| Ty::Param(p.name.text.clone())).collect(),
        None => match env.lookup("this") {
            Some(Ty::User { generic_args, .. }) => generic_args.clone(),
            _ => Vec::new(),
        },
    };
    Ty::User {
        name: name.clone(),
        generic_args,
    }
}

/// Infer the type of `super` — the **superclass** of the enclosing class
/// (§6.9.4). A `super.method(args)` call then resolves the method on the
/// parent type via the ordinary call-inference path, which is exactly the
/// static-dispatch semantics `super` requires: it picks the nearest ancestor
/// definition regardless of the current class's override. `Unknown` outside a
/// class or when the class has no superclass (a bare `super` there is rejected
/// by the checker).
fn infer_super(env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    let Some(current) = &env.current_class else {
        return Ty::Unknown;
    };
    match symbols
        .classes
        .get(current)
        .and_then(|c| c.extends_fqn.clone())
    {
        Some(parent_fqn) => Ty::User {
            name: parent_fqn,
            generic_args: Vec::new(),
        },
        None => Ty::Unknown,
    }
}

/// `object.field`. Three shapes are recognized:
///
/// 1. **`.length` on an array** — every array carries a `length` of
///    type `int`. Special-cased before consulting the symbol table.
/// 2. **Field on a user class** — walks the `extends` chain
///    ([`SymbolTable::lookup_field`]) so a `Dog extends Animal` can read
///    Animal's fields. When the field is declared on the receiver's own
///    class AND the receiver carries concrete generic arguments, the
///    field's type is **substituted** through the receiver's generic
///    args before being returned: a `Box<int>` with `T value` reads as
///    `int`, not `Ty::Param("T")`.
/// 3. **Component on a record** — same idea, but records have no
///    inheritance, so no chain walk. Substitution still applies when
///    the record is generic and the receiver carries arguments.
///
/// Everything else (field on a primitive, field on an enum, etc.)
/// returns `Unknown`.
/// If `inner` (`recv.fieldName`) reads a **`weak`** field (§6.5), return that
/// field's declared type lowered in the receiver class's generic scope; else
/// `None`. Powers the `weakField.get()` → `T?` typing — mirrors the field-type
/// lowering in [`infer_field`] (lower in the declaring class's scope, then
/// compose the extends-chain substitution), but gated on `is_weak` so an
/// ordinary `obj.field.get()` is left untouched.
fn weak_field_target_ty(inner: &FieldExpr, env: &TypeEnv, symbols: &SymbolTable) -> Option<Ty> {
    let object_ty = infer_expr(&inner.object, env, symbols);
    let field_name = inner.field.text.as_str();
    if let Ty::User { name, generic_args } = &object_ty {
        if let Some((field, declaring_class)) = symbols.lookup_field(name, field_name) {
            if !field.is_weak {
                return None;
            }
            let raw = lower_member_type(&field.ty, declaring_class, symbols);
            if let Some((params, args)) =
                compose_extends_substitution(name, generic_args, declaring_class, symbols)
            {
                return Some(substitute(&raw, &params, &args));
            }
            return Some(raw);
        }
    }
    None
}

/// Wrap `ty` for a safe-navigated (`?.`) read.
///
/// FLATTENS: `a?.f()` where `f()` itself returns `T?` is `T?`, not `T??`.
/// `?.` introduces null for exactly one reason -- the receiver was null -- and
/// at the use site a second layer is indistinguishable from the first while
/// costing an extra unwrap. (Nullability does nest for GENERIC instantiation,
/// where the two layers mean different things -- `JUX-MISSING-DEFS-ADDENDUM.md`
/// §M.15.2 -- but that rule is about type arguments, not `?.` chains.)
/// The type member resolution should use for a `?.` receiver: the inner type,
/// since the operator reaches through the null.
/// True for a receiver the program knows nothing about: no type at all, or a
/// user type name that no declaration or stub defines (a foreign type a stub
/// refers to but never emitted). See the E80 rule in the method-call arm.
fn is_undiscovered(ty: &Ty, symbols: &SymbolTable) -> bool {
    match ty {
        Ty::Unknown => true,
        Ty::User { name, .. } => {
            !symbols.is_type_name_or_stdlib(name)
                && !symbols.is_type_name_or_stdlib(name.rsplit('.').next().unwrap_or(name))
        }
        _ => false,
    }
}

/// The type member resolution runs against for a receiver expression.
///
/// Two peels, both of them about reaching the type that actually declares the
/// member:
///
/// - a `?.` reaches THROUGH the null, so `s?.length()` resolves on `String`;
/// - a **producer wildcard is READ as its bound** (PECS, §T.4.8 / ERRATA E100).
///   A `Vec<? extends Animal>` element is an `Animal` as far as reading it goes,
///   so `a.nm2()` is typed by `Animal`'s declaration. Without the peel nothing
///   resolved and the whole chain typed as `Unknown`, which is how
///   `n += a.nm2().length()` reached the backend with no receiver type and came
///   out as the array `length` intrinsic: `a.nm2().len() as isize()`.
///
/// A CONSUMER wildcard (`? super B`) is left alone on purpose. It may be
/// written and not read, so there is no member surface to resolve against, and
/// peeling it to `B` would invent one.
fn peel_safe_receiver(safe: bool, ty: Ty) -> Ty {
    match ty {
        Ty::Nullable(inner) if safe => *inner,
        Ty::Wildcard(Wildcard::Extends(bound)) => *bound,
        other => other,
    }
}

/// The member surface of the bounded type parameter `param`: each of its
/// `extends` bounds lowered to a type, in the order written, with a bound that
/// names another type parameter (`<R extends K>`, §T.4.6 rule 4) replaced by
/// THAT parameter's bounds. Empty for an unbounded parameter.
///
/// A member reached through `T` is typed by the first bound that declares it
/// (ERRATA E135). The bounds of an intersection are checked for
/// agreement where they are declared, so the first one found is the answer.
pub(crate) fn param_bound_tys(param: &str, env: &TypeEnv, symbols: &SymbolTable) -> Vec<Ty> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut queue = vec![param.to_string()];
    while let Some(p) = queue.pop() {
        if !seen.insert(p.clone()) {
            continue;
        }
        let Some(bounds) = env.generic_bounds.get(&p) else { continue };
        for bound in bounds {
            match ty_from_ref(bound, env, symbols) {
                Ty::Param(other) => queue.push(other),
                Ty::Unknown => {}
                ty => out.push(ty),
            }
        }
    }
    out
}

fn receiver_is_nullable(obj: &Expr, env: &TypeEnv, symbols: &SymbolTable) -> bool {
    matches!(infer_expr(obj, env, symbols), Ty::Nullable(_))
}

fn nullable_if_safe(safe: bool, ty: Ty) -> Ty {
    if !safe {
        return ty;
    }
    match ty {
        // Already nullable, or nothing useful to wrap.
        Ty::Nullable(_) | Ty::Void | Ty::Unknown => ty,
        other => Ty::Nullable(Box::new(other)),
    }
}

fn infer_field(f: &FieldExpr, env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    // `I.super` (§T.8.3) is the receiver of `I.super.m()`: `this`, seen as
    // the interface `I` it implements.
    if let Some((_, ty)) = interface_super_receiver(f, env, symbols) {
        return ty;
    }
    // `ClassName.STATIC_FIELD` — when the receiver is a bare or
    // multi-segment path that resolves to a class FQN, look the
    // field up as a static member rather than as an instance field.
    // Instance access `obj.f` still flows through the regular
    // `infer_expr` path below; the two are distinguished by
    // whether the receiver expression names a type or a value.
    if let Expr::Path(qn) = f.object.as_ref() {
        if let Some(class_fqn) = path_resolves_to_class(qn, env, symbols) {
            if let Some(class) = symbols.classes.get(&class_fqn) {
                if let Some(field) = class.fields.get(f.field.text.as_str()) {
                    if field.is_static {
                        return lower_member_type(&field.ty, &class_fqn, symbols);
                    }
                }
            }
            if let Some(owner) = inherited_static_field_owner(symbols, &class_fqn, f.field.text.as_str()) {
                if let Some(field) = symbols.classes.get(&owner).and_then(|c| c.fields.get(f.field.text.as_str())) {
                    return lower_member_type(&field.ty, &owner, symbols);
                }
            }
        }
        // `IfaceName.FIELD` — interface fields are implicitly
        // `public static final`, so the receiver-as-type-name
        // path applies. Inferring as the field's declared type
        // matches the class-static branch above.
        if let Some(iface_fqn) = path_resolves_to_interface(qn, env, symbols) {
            if let Some(iface) = symbols.interfaces.get(&iface_fqn) {
                if let Some(field) = iface.fields.get(f.field.text.as_str()) {
                    return lower_member_type(&field.ty, &iface_fqn, symbols);
                }
            }
        }
        // Enum-variant access: `Color.Red`, `Token.Number`. The
        // path resolves to the enum type itself, so the result
        // type is `Ty::User { name: <enum> }` — same shape an
        // instance of the enum would carry. This is what powers
        // smart-cast on `var c = Color.Red` and feeds the
        // exhaustiveness check (`check_switch_exhaustive`) the
        // right scrutinee type.
        if qn.segments.len() == 1 {
            let enum_name = &qn.segments[0].text;
            // FQN-aware lookup: a bare `Tier` resolves to the
            // table's `probe.Tier` key, and we return THAT name so
            // exhaustiveness / variant checks downstream hit the
            // table directly.
            if let Some((fqn, e)) =
                symbols.lookup_enum_in(enum_name, &env.current_package.join("."))
            {
                if e.variants.contains_key(&f.field.text) {
                    return Ty::User {
                        name: fqn.to_string(),
                        generic_args: Vec::new(),
                    };
                }
            }
            // §K.11 primitive-type constants: `int.MAX_VALUE`,
            // `double.NAN`, … typed as the primitive itself. The
            // receiver is the type NAME (a keyword — no shadowing).
            if let Some(prim) = primitive_from_name(&qn.segments[0].text) {
                let is_float = matches!(
                    prim,
                    Primitive::Float | Primitive::Double | Primitive::F32 | Primitive::F64
                );
                let known = match f.field.text.as_str() {
                    "MIN_VALUE" | "MAX_VALUE" => !matches!(prim, Primitive::Bool | Primitive::Char),
                    "NAN" | "POSITIVE_INFINITY" | "NEGATIVE_INFINITY" | "EPSILON" => is_float,
                    _ => false,
                };
                if known {
                    return Ty::Primitive(prim);
                }
            }
        }
    }
    // A `?.` reaches THROUGH the null, so member resolution runs against the
    // receiver's inner type. Without peeling it, `s?.length()` on a `String?`
    // resolved no method at all and the whole chain typed as `Unknown` --
    // which then silently satisfied every later check.
    let object_ty = peel_safe_receiver(f.safe, infer_expr(&f.object, env, symbols));
    // A field read through a bounded type parameter (`t.id` on a
    // `<T extends Base & Scored>`) has the type the bound declares
    // (ERRATA E135): read it against each bound in turn.
    if let Ty::Param(param) = &object_ty {
        for bound in param_bound_tys(param, env, symbols) {
            if let Some(ty) = user_field_type(&bound, f.field.text.as_str(), symbols) {
                return ty;
            }
        }
    }
    // A range value's components (M.6.1).
    if let Ty::User { name, generic_args } = &object_ty {
        if let Some(element) = generic_args.first() {
            if let Some(t) = range_component_type(name, element, &f.field.text) {
                return t;
            }
        }
    }
    let field_name = f.field.text.as_str();

    // AsyncMutex guard (§18.3): `guard.value` is the protected T.
    if let Ty::User { name, generic_args } = &object_ty {
        if name == "__AsyncMutexGuard" && field_name == "value" {
            return generic_args.first().cloned().unwrap_or(Ty::Unknown);
        }
    }

    // Tuple element access — `pair.0` / `pair.1` (§5.3). The
    // receiver is the `__tuple` sentinel user-type; the numeric
    // field indexes its generic args.
    if let Ty::User { name, generic_args } = &object_ty {
        if name == juxc_ast::TUPLE_SENTINEL {
            if let Ok(idx) = field_name.parse::<usize>() {
                if let Some(elem) = generic_args.get(idx) {
                    return elem.clone();
                }
            }
            return Ty::Unknown;
        }
    }

    // §S.3.2: `s.bytes()[i]` is the byte at that position.
    // (Handled with the field rules because both are String-surface forms.)
    // §S.3.2: `s.byteLength` / `s.charLength` are PROPERTIES of a string, the
    // explicit forms `s.length` refuses to guess between.
    if matches!(object_ty, Ty::String) && matches!(field_name, "byteLength" | "charLength") {
        return Ty::Primitive(Primitive::Int);
    }
    // `.length` on any array → int.
    if let Ty::Array { .. } = &object_ty {
        if field_name == "length" {
            return Ty::Primitive(Primitive::Int);
        }
    }

    // Field on a user type.
    user_field_type(&object_ty, field_name, symbols).unwrap_or(Ty::Unknown)
}

/// The type of field (or property, or record component) `field_name` read
/// from a value of the user type `object_ty`, through its type arguments.
/// `None` when the type has no such member. Split out of [`infer_field`] so
/// a read through a bounded type parameter is typed by its bounds (ERRATA
/// E135).
fn user_field_type(object_ty: &Ty, field_name: &str, symbols: &SymbolTable) -> Option<Ty> {
    if let Ty::User { name, generic_args } = object_ty {
        if let Some((field, declaring_class)) = symbols.lookup_field(name, field_name) {
            // Lower in the declaring class's generic-param scope so a
            // `T value;` field reads as `Ty::Param("T")` rather than
            // `Unknown` when we're outside Box's body.
            let raw = lower_member_type(&field.ty, declaring_class, symbols);
            // Compose the substitution through the extends-chain so a
            // child's `extends Parent<int>` propagates `T → int` onto
            // an inherited field. When declaring_class == name the
            // composition reduces to one hop (the receiver's own
            // scope) and behaves like the previous direct path.
            if let Some((params, args)) =
                compose_extends_substitution(name, generic_args, declaring_class, symbols)
            {
                return Some(substitute(&raw, &params, &args));
            }
            return Some(raw);
        }
        // §M.7 / §P property read — `obj.Name`. The backing field is
        // mangled and the getter lives in `methods`, so the property's
        // declared type is the authoritative static type. Lower it in the
        // declaring class's scope and compose the extends substitution so an
        // inherited generic property reads through `extends Parent<int>`.
        if let Some((prop, declaring_class)) = symbols.lookup_property(name, field_name) {
            let raw = lower_member_type(&prop.ty, declaring_class, symbols);
            if let Some((params, args)) =
                compose_extends_substitution(name, generic_args, declaring_class, symbols)
            {
                return Some(substitute(&raw, &params, &args));
            }
            return Some(raw);
        }
        if let Some(record) = symbols.records.get(name) {
            // A destructuring read names its component by position until the
            // driver renames it (`juxc_ast::record_destructure_temp`).
            let component = record.components.iter().find(|c| c.name == field_name).or_else(|| {
                juxc_ast::record_component_index(field_name).and_then(|i| record.components.get(i))
            });
            if let Some(component) = component {
                let raw = lower_member_type(&component.ty, name, symbols);
                return Some(substitute(&raw, &record.generic_params, generic_args));
            }
        }
        // A property an interface declares (§M.7.10), read through an
        // interface-typed value or inherited as a default by a class.
        if let Some((getter, iface)) = symbols.lookup_interface_property(name, field_name) {
            if let juxc_ast::ReturnType::Type(t) = &getter.return_type {
                return Some(lower_member_type(t, iface, symbols));
            }
        }
    }
    None
}

/// `array[index]` returns the array's element type, or Unknown when
/// the LHS doesn't infer to an array.
fn infer_index(i: &IndexExpr, env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    let array_ty = infer_expr(&i.array, env, symbols);
    match array_ty {
        Ty::Array { element, .. } => *element,
        // `operator[]` (§O.2.4): the overload's declared return type.
        ref user @ Ty::User {
            ref name,
            ref generic_args,
        } => {
            if let Some(ret) =
                lookup_user_operator_return_type(user, OperatorKind::Index, env, symbols)
            {
                return ret;
            }
            // What the type's OWN `Index` impl produces, as bindgen read it
            // off the real impl (`@RustIndexOutput`). This is what types
            // `doc["releases"]` on serde_json's `Value`: without it the read
            // was `Unknown`, and an `Unknown` element told the backend
            // nothing, so it moved the element out of the borrow Rust's
            // `Index` returns (rustc E0507, leaked as the program's error).
            if let Some(ty) = symbols.index_output_ty(name, generic_args) {
                return ty;
            }
            // Builtin Rust-std container indexing (no user `operator[]`
            // declared): `Vec<T>`/`VecDeque<T>` index to the element,
            // `HashMap<K,V>`/`BTreeMap<K,V>` to the value. Without this
            // the element type is `Unknown` and the backend can't see a
            // wrapper-class element behind `xs[i]` (its field reads then
            // skip the `.0.borrow()` rewrite — a rustc E0609 leak).
            match name.rsplit('.').next().unwrap_or(name) {
                "Vec" | "VecDeque" => generic_args.first().cloned().unwrap_or(Ty::Unknown),
                "HashMap" | "BTreeMap" => generic_args.get(1).cloned().unwrap_or(Ty::Unknown),
                _ => Ty::Unknown,
            }
        }
        _ => Ty::Unknown,
    }
}

/// `callee(args…)`. Two callee shapes are handled:
///
/// 1. **Bare single-segment path** — looks up a top-level function in
///    `symbols.functions` and returns its declared return type.
/// 2. **Field-on-receiver** — looks up a method via the
///    [`SymbolTable::lookup_method`] inheritance walk (for classes) or
///    by direct name (for interfaces). When the method is found on the
///    receiver's own class and the receiver carries concrete generic
///    arguments, the return type is substituted through them — a
///    `Box<int>::get()` reads as `int` rather than `Ty::Param("T")`.
///
/// Anything else (call on a `Call` result, call on an `Index`, etc.)
/// returns `Unknown`. Overload resolution (multiple methods sharing a
/// name) lands in a later phase — the symbol-table builder still
/// rejects duplicates with `E0402`, so today there's at most one
/// candidate per name.
/// The type of an explicit named-operator call, `x.operator hash()` or
/// `x.operator string()` (§O.2.7), or `None` for any other call. The parser
/// keeps the operator as a member named `operator <name>`.
pub fn named_operator_call_type(c: &CallExpr) -> Option<Ty> {
    let Expr::Field(f) = &*c.callee else { return None };
    if !c.args.is_empty() {
        return None;
    }
    match f.field.text.as_str() {
        "operator hash" => Some(Ty::Primitive(Primitive::Int)),
        "operator string" => Some(Ty::String),
        _ => None,
    }
}

/// `Task<Vec<element>>` -- what the three §18.1.4 calls that fan out over a
/// collection resolve with (`parallel(items, f)`, `Task.all`, `Task.allSettled`).
///
/// The `Vec` is named the way the program's own `new Vec<int>()` is named,
/// through the unit's import map (the `rust.std` prelude puts `Vec` there): a
/// bare `Vec` and `rust.std.Vec` are the same declaration, but only the resolved
/// spelling matches what a declared slot, or a for-each over the result,
/// compares against.
/// The `Task<T>` a `spawn(f)` or `Worker.spawn(f)` gives back: `T` is what
/// `f` produces. A lambda has no type of its own in Phase 1, so its body is
/// read; an `async` call hands back what the call produces.
fn spawned_task_type(arg: Option<&Expr>, env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    let value = produced_value_type(arg, env, symbols);
    Ty::User {
        name: juxc_ast::TASK_SENTINEL.to_string(),
        generic_args: vec![value],
    }
}

fn task_of_vec(element: Ty, env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    let vec = env
        .unqualified
        .get("Vec")
        .filter(|fqn| symbols.classes.contains_key(*fqn))
        .cloned()
        .unwrap_or_else(|| "Vec".to_string());
    Ty::User {
        name: juxc_ast::TASK_SENTINEL.to_string(),
        generic_args: vec![Ty::User { name: vec, generic_args: vec![element] }],
    }
}

fn infer_call(c: &CallExpr, env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    // §O.2.7: `x.operator hash()` is an `int` and `x.operator string()` a
    // `String`, for every receiver -- a user type's own operator, or the one
    // every value has.
    if let Some(ty) = named_operator_call_type(c) {
        return ty;
    }
    // §S.3.2: `s.chars().nth(i)` finds a character or nothing.
    if let Expr::Field(outer) = &*c.callee {
        if outer.field.text == "nth" {
            if let Expr::Call(inner) = &*outer.object {
                if let Expr::Field(walk) = &*inner.callee {
                    if walk.field.text == "chars"
                        && inner.args.is_empty()
                        && matches!(infer_expr(&walk.object, env, symbols), Ty::String)
                    {
                        return Ty::Nullable(Box::new(Ty::Primitive(Primitive::Char)));
                    }
                }
            }
        }
    }
    // §K.11 static numeric built-ins on a primitive type NAME:
    // `double.fromBits(b)`, `float.fromBits(b)`, `char.fromCodePoint(cp)`.
    if let Some(ty) = primitive_static_call_type(c) {
        return ty;
    }
    // `u32.from_str("12")`: the static of the primitive's stub class.
    let shadowed = matches!(c.callee.as_ref(), Expr::Field(f) if matches!(f.object.as_ref(),
        Expr::Path(qn) if qn.segments.len() == 1 && env.lookup(&qn.segments[0].text).is_some()));
    if let Some((call, _)) = primitive_static_as_class_call(c, symbols, shadowed) {
        return infer_call(&call, env, symbols);
    }
    // `operator()` (§O.2.4): a callee whose type declares the call
    // overload produces the overload's return type. Checked before
    // the named-function path so a callable LOCAL wins over a
    // same-named free function (locals shadow).
    {
        let callee_ty = infer_expr(&c.callee, env, symbols);
        // A call through a function pointer (Layout-ABI §L.6.4) produces the
        // pointer's result type.
        if let Ty::FnPtr { return_type, .. } = callee_ty {
            return *return_type;
        }
        // A call through a function VALUE (a lambda or method reference in a
        // local, parameter or field, JUX-LANG-V1 §7.9) produces the function
        // type's result. Without it `f().x` had no type, and a class result's
        // field read skipped the handle deref.
        if let Ty::Fn { return_type, .. } = &callee_ty {
            return (**return_type).clone();
        }
        if matches!(callee_ty, Ty::User { .. }) {
            if let Some(ret) =
                lookup_user_operator_return_type(&callee_ty, OperatorKind::Call, env, symbols)
            {
                return ret;
            }
        }
    }
    match c.callee.as_ref() {
        // Top-level function — `helper(x)`.
        Expr::Path(qn) if qn.segments.len() == 1 => {
            let name = &qn.segments[0].text;
            // `spawn(f)` builtin (§18.1.3) gives a `Task<T>` over whatever `f`
            // produces. Checked BEFORE the function lookup so the rust.std
            // thread-spawn stub's `JoinHandle` doesn't capture the name.
            //
            // Carrying `T` is what lets `await t` be typed at all, and with it
            // everything a value of that type can do: `(await t).name` on a
            // class used to reach rustc as a field read against the newtype,
            // because the await had no type and neither did the local it
            // landed in. `Task` itself is not a Jux class, so method calls on
            // it go through the builtin short-circuit in `check`.
            if name == "spawn" {
                return spawned_task_type(c.args.first(), env, symbols);
            }
            if name == "withTimeout" {
                return Ty::Unknown;
            }
            // `parallel(items, f)` (§18.1.4, ERRATA E94) resolves with one
            // result per item, so its value is a `Task<Vec<R>>` over what `f`
            // produces. The type is what makes the result an ordinary Jux
            // collection: `Vec<R>` is a reference-type handle (§6.5.1), and
            // without saying so the backend emitted the handle and every use of
            // it went looking for a plain `Vec`.
            //
            // `R` is read off the lambda's body, the way `spawn`'s is: a lambda
            // has no type of its own in Phase 1. The §18.1.4 shape
            // `it -> f(it)` therefore types exactly, while a body that computes
            // from the element (`n -> n * 2`) lands on `Unknown`, since the
            // parameter is not bound in the env inference runs in. `Unknown`
            // fits every slot, so that costs precision, not correctness.
            //
            // Guarded on the name being the builtin and not a program's own
            // declaration, the way `transmute` is: a user function named
            // `parallel` is still that user's function.
            if name == "parallel"
                && symbols.lookup_function(name).is_none()
                && env.lookup(name).is_none()
            {
                if let Some(f) = juxc_ast::parallel_fan_out_fn(c) {
                    let element = match f {
                        Expr::Lambda(l) => match &l.body {
                            juxc_ast::LambdaBody::Expr(e) => infer_expr(e, env, symbols),
                            juxc_ast::LambdaBody::Block(b) => match b.statements.last() {
                                Some(Stmt::Expr(tail)) => infer_expr(tail, env, symbols),
                                _ => Ty::Void,
                            },
                        },
                        // A method reference has no `Ty` in Phase 1 (see
                        // `Expr::MethodRef` below), so the results are an
                        // unknown element type rather than a wrong one.
                        _ => Ty::Unknown,
                    };
                    return task_of_vec(element, env, symbols);
                }
            }
            // `transmute<A, B>(value)` (Layout-ABI §L.7.4) gives a `B`, unless
            // the program declares its own `transmute`.
            if name == "transmute" && symbols.lookup_function(name).is_none() && env.lookup(name).is_none() {
                return match c.explicit_generic_args.as_slice() {
                    [_, to] => ty_from_ref(to, env, symbols),
                    _ => Ty::Unknown,
                };
            }
            // `block_on(fut)` resolves to the future's value — for
            // typed runtime calls (m.lock(), ch.receive()) the
            // argument's inferred type IS the value type.
            if name == "block_on" {
                return c
                    .args
                    .first()
                    .map(|a| infer_expr(a, env, symbols))
                    .unwrap_or(Ty::Unknown);
            }
            // Resolved in the unit that WROTE the call, so a library unit's own
            // `f(…)` never picks up a user function of that name (§M.16).
            if let Some((fqn, only)) = symbols.lookup_function_for(
                name,
                &env.current_package.join("."),
                Some(&env.unqualified),
            ) {
                // `assertThrows<E>(f)` returns what it caught, typed as `E`
                // (§TS.3). The library function itself is not generic.
                if fqn == TYPED_ASSERT_THROWS_FQN && c.explicit_generic_args.len() == 1 {
                    return ty_from_ref(&c.explicit_generic_args[0], env, symbols);
                }
                // An overloaded name (§T.3.1) resolves to one member, and
                // members may differ in their return type -- `show(int)` and
                // `show(String)` need not both return `String`.
                let picked = select_function_overload_typed(symbols, fqn, c, env);
                let fn_sig = picked.as_ref().map_or(only, |(_, s)| s);
                // Generic inference (spec §T.4): when the callee is
                // generic and the call site didn't write explicit
                // `<…>`, try to recover the type args from the
                // argument types. Only the bare-param-name shape is
                // handled — see `infer_generic_args` for the rules.
                if fn_sig.generic_params.is_empty() {
                    return return_type_to_ty(&fn_sig.return_type, env, symbols);
                }
                // Lower the return type in a scratch env that has the
                // function's own generic params in scope — otherwise a
                // bare `T` return type lowers to `Ty::Unknown` in the
                // caller's env and substitution has nothing to grab.
                let base = return_type_to_ty_in_fn_scope(
                    &fn_sig.return_type,
                    &fn_sig.generic_params,
                    env,
                    symbols,
                );
                // Explicit call-site type args (`id<int>(5)`) bind the
                // params directly; otherwise recover them from the
                // argument types (spec §T.4).
                let inferred = if !c.explicit_generic_args.is_empty() {
                    explicit_generic_arg_map(
                        &fn_sig.generic_params,
                        &c.explicit_generic_args,
                        env,
                        symbols,
                    )
                } else {
                    let param_tys: Vec<&TypeRef> = fn_sig.params.iter().map(|p| &p.ty).collect();
                    let arg_tys: Vec<Ty> =
                        c.args.iter().map(|a| infer_expr(a, env, symbols)).collect();
                    infer_generic_args(&fn_sig.generic_params, &param_tys, &crate::generic_dispatch::args_as_param_types(symbols, &param_tys, &arg_tys))
                };
                return substitute_via_inference(&base, &fn_sig.generic_params, &inferred);
            }
            // Java's implicit `this`: inside a class, `peek()` naming one of
            // its methods (or a field of function type) is `this.peek()`, and
            // has that call's type. Left `Unknown`, `peek().text` lost the
            // class of its receiver.
            if let Some(class) = env.current_class.as_deref() {
                // An interface's default body calls its own methods the same
                // way (`items().push(k)`); untyped, the collection it returned
                // was used as a bare sequence (ERRATA E135).
                let on_this = symbols.lookup_method(class, name).is_some()
                    || symbols.lookup_field(class, name).is_some_and(|(f, _)| f.ty.closure_shape().is_some())
                    || symbols.interfaces.get(class).is_some_and(|i| {
                        i.methods.contains_key(name) || inherited_interface_method(symbols, i, name).is_some()
                    });
                if on_this && env.lookup(name).is_none() {
                    let this_call = CallExpr {
                        callee: Box::new(Expr::Field(FieldExpr {
                            object: Box::new(Expr::This(qn.span)),
                            field: qn.segments[0].clone(),
                            safe: false,
                            span: qn.span,
                        })),
                        ..c.clone()
                    };
                    return infer_call(&this_call, env, symbols);
                }
            }
            Ty::Unknown
        }
        // Method call — `obj.method(args)`.
        Expr::Field(field) => {
            let method_name = field.field.text.as_str();
            // `Task.all(..)` / `Task.allSettled(..)` (§18.1.4) resolve with one
            // element per task, so each is a `Task<Vec<..>>`. The type is what
            // makes the result an ordinary Jux collection: a `Vec` is a
            // reference-type handle (§6.5.1), and while these calls were
            // untyped, `var b = a;` on what one handed back reached rustc as
            // `error[E0382]: borrow of moved value` -- a plain Rust `Vec` had
            // been moved where every other Jux collection would have aliased.
            //
            // `allSettled`'s element is a `Result<T, Exception>`, which Phase 1
            // has no way to name from here, so it stays unknown; the collection
            // around it is the part that had to be said.
            if let Expr::Path(qn) = field.object.as_ref() {
                if qn.segments.len() == 1
                    && qn.segments[0].text == "Task"
                    && matches!(method_name, "all" | "allSettled")
                    && !symbols.classes.contains_key("Task")
                    && env.lookup("Task").is_none()
                {
                    let element = match method_name {
                        "all" => match c.args.first().map(|a| infer_expr(a, env, symbols)) {
                            Some(Ty::User { name, generic_args })
                                if name == juxc_ast::TASK_SENTINEL && generic_args.len() == 1 =>
                            {
                                generic_args.into_iter().next().unwrap_or(Ty::Unknown)
                            }
                            Some(other) => other,
                            None => Ty::Unknown,
                        },
                        _ => Ty::Unknown,
                    };
                    return task_of_vec(element, env, symbols);
                }
            }
            // `Worker.spawn(f)` (§18.2) hands back the same `Task<T>` as
            // `spawn` (ERRATA E136), so a written `Task<T>` slot takes
            // either.
            if let Expr::Path(qn) = field.object.as_ref() {
                if qn.segments.len() == 1
                    && qn.segments[0].text == "Worker"
                    && method_name == "spawn"
                    && env.lookup("Worker").is_none()
                    && !crate::ty::user_type_named(symbols, env, "Worker")
                {
                    return spawned_task_type(c.args.first(), env, symbols);
                }
            }
            // `Task.completed(v)` is a `Task` of `v`'s type. `Task.failed(e)`
            // says nothing about the value it never produces, so its `T` is
            // whatever the slot it lands in makes it.
            if let Expr::Path(qn) = field.object.as_ref() {
                if qn.segments.len() == 1
                    && qn.segments[0].text == "Task"
                    && matches!(method_name, "completed" | "failed")
                    && !symbols.classes.contains_key("Task")
                    && env.lookup("Task").is_none()
                {
                    let value = match (method_name, c.args.first()) {
                        ("completed", Some(v)) => infer_expr(v, env, symbols),
                        _ => Ty::Unknown,
                    };
                    return Ty::User {
                        name: juxc_ast::TASK_SENTINEL.to_string(),
                        generic_args: vec![value],
                    };
                }
            }
            // A task's own queries and combinators (§18.1.4). `map(f)` is a
            // `Task` of what `f` produces and `flatMap(f)` is the task `f`
            // produces. As with `spawn`, a lambda has no type of its own, so
            // its body is read; a body computing from the parameter lands on
            // `Unknown`, which costs precision, not correctness.
            if matches!(method_name, "isCancelled" | "isResolved" | "map" | "flatMap") {
                if let Ty::User { name, .. } = infer_expr(&field.object, env, symbols) {
                    if name == juxc_ast::TASK_SENTINEL {
                        let produced = || match c.args.first() {
                            Some(Expr::Lambda(l)) => match &l.body {
                                juxc_ast::LambdaBody::Expr(e) => infer_expr(e, env, symbols),
                                juxc_ast::LambdaBody::Block(b) => match b.statements.last() {
                                    Some(Stmt::Expr(tail)) => infer_expr(tail, env, symbols),
                                    Some(Stmt::Return(Some(e), _)) => infer_expr(e, env, symbols),
                                    _ => Ty::Unknown,
                                },
                            },
                            _ => Ty::Unknown,
                        };
                        return match method_name {
                            "map" => Ty::User {
                                name: juxc_ast::TASK_SENTINEL.to_string(),
                                generic_args: vec![produced()],
                            },
                            "flatMap" => match produced() {
                                Ty::User { name, generic_args }
                                    if name == juxc_ast::TASK_SENTINEL =>
                                {
                                    Ty::User { name, generic_args }
                                }
                                _ => Ty::User {
                                    name: juxc_ast::TASK_SENTINEL.to_string(),
                                    generic_args: vec![Ty::Unknown],
                                },
                            },
                            _ => Ty::Primitive(Primitive::Bool),
                        };
                    }
                }
            }
            // `task.blockingGet()` (§18.1.4) reads a task's value from sync
            // code, so it has the type the task carries. Left untyped, the
            // `Vec` handle `Task.all(..).blockingGet()` answers with was
            // iterated as though it were a plain sequence.
            // `task.await()` is `await task` (§18.1.4), and reads the same value.
            if matches!(method_name, "blockingGet" | "join" | "await") && c.args.is_empty() {
                if let Ty::User { name, generic_args } =
                    infer_expr(&field.object, env, symbols)
                {
                    if name == juxc_ast::TASK_SENTINEL && generic_args.len() == 1 {
                        return generic_args.into_iter().next().unwrap_or(Ty::Unknown);
                    }
                }
            }
            // `ClassName.staticMethod(args)` — receiver is a type
            // name, not a value. Resolve the static method
            // directly off the class's signature and return its
            // declared return type (lowered in the class's scope).
            if let Expr::Path(qn) = field.object.as_ref() {
                if let Some(class_fqn) = path_resolves_to_class(qn, env, symbols) {
                    // Overload-group pick (§T.3, count + types) —
                    // overloads may differ in return type, so the
                    // selected member's return drives inference.
                    let picked =
                        select_method_overload_typed(symbols, &class_fqn, method_name, c, env)
                            .map(|(_, m)| m);
                    if let Some(class) = symbols.classes.get(&class_fqn) {
                        if let Some(method) =
                            picked.or_else(|| class.methods.get(method_name).cloned())
                        {
                            if method.is_static {
                                // A generic static (`static <X, Y> Pair<X, Y>
                                // of(X x, Y y)`) is read through the types its
                                // call binds, as an instance method's is
                                // (ERRATA E135); left as `Pair<X, Y>`,
                                // `var p = Pair.of("a", 1)` had no field types.
                                let raw = return_type_in_method(
                                    &method.return_type,
                                    &class_fqn,
                                    &method.generic_params,
                                    symbols,
                                );
                                return method_infer_return(
                                    &raw,
                                    &method,
                                    &class_fqn,
                                    &c.args,
                                    &c.explicit_generic_args,
                                    env,
                                    symbols,
                                );
                            }
                        }
                    }
                }
            }
            // `EnumName.staticMethod(args)` — the same shape one level over:
            // an enum's statics live on `EnumSig`, not `ClassSig`, so the
            // class path above walks past them. `values()` is the one that
            // matters (§7.7.3), and leaving it untyped meant a `for-each` over
            // it did not know it had an array in its hands.
            if let Expr::Path(qn) = field.object.as_ref() {
                if qn.segments.len() == 1 {
                    let bare = qn.segments[0].text.as_str();
                    if let Some((enum_fqn, enum_sig)) = symbols.lookup_enum(bare) {
                        // `Result.from(() -> ...)` (§X.5.4), the intrinsic.
                        if enum_fqn == RESULT_FQN && method_name == "from" && env.lookup(bare).is_none() {
                            return result_from_type(c, env, symbols);
                        }
                        // `HttpResponse.Ok(200, "fine")` builds a value of the enum.
                        // Untyped, a later `var b = ok;` could not tell the value
                        // must be copied, and moved it instead.
                        if enum_sig.variants.contains_key(method_name) {
                            return Ty::User { name: enum_fqn.to_string(), generic_args: Vec::new() };
                        }
                        if let Some(method) = enum_sig.methods.get(method_name) {
                            if method.is_static {
                                let raw = return_type_in_method(
                                    &method.return_type,
                                    enum_fqn,
                                    &method.generic_params,
                                    symbols,
                                );
                                return method_infer_return(
                                    &raw,
                                    method,
                                    enum_fqn,
                                    &c.args,
                                    &c.explicit_generic_args,
                                    env,
                                    symbols,
                                );
                            }
                        }
                    }
                }
            }
            // `InterfaceName.staticMethod(args)`: an interface's statics live
            // on its own signature. Untyped, the result of `Shapes.all()` was
            // Unknown, and a for-each over a returned iterator lost its
            // element type.
            if let Expr::Path(qn) = field.object.as_ref() {
                if qn.segments.len() == 1 {
                    let bare = qn.segments[0].text.as_str();
                    let iface = symbols.interfaces.get_key_value(bare).or_else(|| {
                        symbols
                            .interfaces
                            .iter()
                            .find(|(k, _)| k.rsplit('.').next() == Some(bare))
                    });
                    if let Some((iface_fqn, iface)) = iface {
                        if let Some(method) = iface.methods.get(method_name).filter(|m| m.is_static) {
                            let raw = return_type_in_method(
                                &method.return_type,
                                iface_fqn,
                                &method.generic_params,
                                symbols,
                            );
                            return method_infer_return(
                                &raw,
                                method,
                                iface_fqn,
                                &c.args,
                                &c.explicit_generic_args,
                                env,
                                symbols,
                            );
                        }
                    }
                }
            }
            // `RecordName.staticMethod(args)`: a record's statics live on
            // `RecordSig`. Untyped, `Span.zero().length()` gave the backend
            // no receiver class, and the user `length()` lost to the array
            // built-in.
            if let Expr::Path(qn) = field.object.as_ref() {
                if qn.segments.len() == 1 && env.lookup(&qn.segments[0].text).is_none() {
                    let bare = qn.segments[0].text.as_str();
                    let record_fqn = env
                        .unqualified
                        .get(bare)
                        .filter(|fqn| symbols.records.contains_key(fqn.as_str()))
                        .cloned()
                        .or_else(|| {
                            symbols
                                .find_fqn_by_bare_in(bare, &env.current_package.join("."))
                                .filter(|fqn| symbols.records.contains_key(fqn.as_str()))
                        });
                    if let Some(record_fqn) = record_fqn {
                        if let Some(method) = symbols.records[&record_fqn].methods.get(method_name) {
                            if method.is_static {
                                let raw = return_type_in_method(
                                    &method.return_type,
                                    &record_fqn,
                                    &method.generic_params,
                                    symbols,
                                );
                                return method_infer_return(
                                    &raw,
                                    method,
                                    &record_fqn,
                                    &c.args,
                                    &c.explicit_generic_args,
                                    env,
                                    symbols,
                                );
                            }
                        }
                    }
                }
            }
            // `Stream.<ctor>` statics (§18.6.4) — `Stream` is a builtin,
            // not a class, so the class-static path above can't type it.
            // The element type comes from an explicit type arg
            // (`Stream.of<int>()`), else the first argument (`of`) or
            // its array element (`from`); `generate` infers `Unknown`
            // (the lambda's return isn't tracked — rustc pins it).
            if let Expr::Path(qn) = field.object.as_ref() {
                if qn.segments.len() == 1
                    && qn.segments[0].text == "Stream"
                    && !symbols.classes.contains_key("Stream")
                    && matches!(method_name, "of" | "from" | "generate")
                {
                    let elem = if let Some(t) = c.explicit_generic_args.first() {
                        ty_from_ref(t, env, symbols)
                    } else {
                        match method_name {
                            "of" => c
                                .args
                                .first()
                                .map(|a| infer_expr(a, env, symbols))
                                .unwrap_or(Ty::Unknown),
                            "from" => match c.args.first().map(|a| infer_expr(a, env, symbols)) {
                                Some(Ty::Array { element, .. }) => *element,
                                _ => Ty::Unknown,
                            },
                            _ => Ty::Unknown,
                        }
                    };
                    return Ty::User {
                        name: "Stream".to_string(),
                        generic_args: vec![elem],
                    };
                }
            }
            // Weak-field promotion (§6.5): `weakField.get()` → `T?`. A weak
            // field's strong view is reached only through `.get()`, which may
            // fail because the target may have been dropped — hence the
            // nullable result. Checked before the generic receiver path so the
            // bare weak-field read of `field.object` is never typed as a value.
            if method_name == "get" && c.args.is_empty() {
                if let Expr::Field(inner) = field.object.as_ref() {
                    if let Some(target) = weak_field_target_ty(inner, env, symbols) {
                        return Ty::nullable(target);
                    }
                }
                // Weak-PARAMETER promotion (§M.14.3): `weakParam.get()` → `T?`.
                // A weak param's `lookup` type is its class `T`; `.get()` is the
                // weak→strong promotion, nullable because the referent may be dead.
                if let Expr::Path(qn) = field.object.as_ref() {
                    if qn.segments.len() == 1 && env.weak_names.contains(&qn.segments[0].text) {
                        if let Some(target) = env.lookup(&qn.segments[0].text) {
                            return Ty::nullable(target.clone());
                        }
                    }
                }
            }
            let receiver_ty =
                peel_safe_receiver(field.safe, infer_expr(&field.object, env, symbols));
            // **A generic method on an undiscovered foreign value** (ERRATA
            // E80). A stub may name a type it never defines (core's `str`
            // iterators, `SplitN<P>` behind `s.splitn(3, '|')`), so nothing is
            // known about its methods. A zero-argument call with an explicit
            // type argument can only be building that type (`collect<Vec<T>>()`,
            // `into<PathBuf>()`, `sum<long>()`): nothing else could fix the
            // type parameter. Typing the result from it lets a `var` holding
            // it read as the collection it is.
            if c.args.is_empty() && !c.explicit_generic_args.is_empty() && is_undiscovered(&receiver_ty, symbols) {
                return ty_from_ref(&c.explicit_generic_args[0], env, symbols);
            }
            // Channel<T> (§18.3) — async-runtime builtin: `receive()`
            // yields `T?` (null when closed+drained); send/close are
            // void. Typed here so nullable machinery (Some-lifting,
            // `== null`, `!!`) works on channel reads.
            if let Ty::User { name, generic_args } = &receiver_ty {
                if name.rsplit('.').next() == Some("Channel") {
                    return match method_name {
                        "receive" => {
                            Ty::nullable(generic_args.first().cloned().unwrap_or(Ty::Unknown))
                        }
                        _ => Ty::Void,
                    };
                }
                // AsyncMutex<T> (§18.3): `lock()` yields the guard
                // (a sentinel user-type carrying T); `guard.value`
                // reads/writes route through infer_field below.
                if name.rsplit('.').next() == Some("AsyncMutex") && method_name == "lock" {
                    return Ty::User {
                        name: "__AsyncMutexGuard".to_string(),
                        generic_args: generic_args.clone(),
                    };
                }
                // Stream<T> (§18.6) — `next()` yields `T?` (null =
                // exhausted); combinators return streams (`mapAsync`
                // widens the element to Unknown — the lambda's return
                // isn't tracked; rustc pins it).
                if name.rsplit('.').next() == Some("Stream")
                    && !symbols.classes.contains_key("Stream")
                {
                    return match method_name {
                        "next" => {
                            Ty::nullable(generic_args.first().cloned().unwrap_or(Ty::Unknown))
                        }
                        "mapAsync" => Ty::User {
                            name: "Stream".to_string(),
                            generic_args: vec![Ty::Unknown],
                        },
                        "filterAsync" | "take" | "skip" | "chain" => receiver_ty.clone(),
                        _ => Ty::Unknown,
                    };
                }
            }
            if let Some(ty) = user_method_return(&receiver_ty, method_name, c, env, symbols) {
                return ty;
            }
            // A receiver typed by a bounded type parameter answers through its
            // bounds, in the order written (ERRATA E135).
            if let Ty::Param(param) = &receiver_ty {
                for bound in param_bound_tys(param, env, symbols) {
                    if let Some(ty) = user_method_return(&bound, method_name, c, env, symbols) {
                        return ty;
                    }
                }
            }
            // Stdlib method return-type fallback — covers
            // `String.trim()`, `xs.map(f)`, etc. so the chained
            // method call (`s.trim().startsWith(...)`) carries a
            // typed receiver through to the next stage of
            // inference. Without this the chain collapses to
            // `Unknown` after the first stdlib hop and the
            // backend can't dispatch.
            if let Some(ty) = infer_stdlib_method(&receiver_ty, method_name, &c.args, env, symbols)
            {
                return ty;
            }
            Ty::Unknown
        }
        _ => Ty::Unknown,
    }
}

/// The return type of `receiver.method_name(args)` on a user (or scanned
/// foreign) type: a class's own or inherited method, a record's, an
/// interface's (its `extends` chain included) or an enum's, read through the
/// receiver's type arguments. `None` when the type declares no such method.
///
/// Split out of [`infer_call`] so a receiver typed by a BOUNDED type parameter
/// can be answered by each of its bounds in turn (ERRATA E135): `t.age()`
/// on a `<T extends Named & Aged>` is an `int`, and left `Unknown` it reached
/// the backend untyped, which then wrote `t.age() + t.score()` with no numeric
/// promotion and rustc refused to add an `f64` to an `isize`.
fn user_method_return(
    receiver_ty: &Ty,
    method_name: &str,
    c: &CallExpr,
    env: &TypeEnv,
    symbols: &SymbolTable,
) -> Option<Ty> {
    if let Ty::User { name, generic_args } = &receiver_ty {
        // `clone()` on a scanned `Clone` type yields the SAME type. The
        // stub lists no `clone` method - it comes from the trait, which
        // the scan records on the type - so this is the only place the
        // call can resolve.
        if method_name == "clone" && c.args.is_empty() && symbols.type_is_rust_clone(name) {
            return Some(receiver_ty.clone());
        }
        // Walk the class extends-chain first.
        if let Some((method, declaring_class)) = symbols.lookup_method(name, method_name) {
            // Overload-group pick (§T.3, count + types): a
            // group's members may differ in return type.
            let method = &select_method_overload_typed(symbols, name, method_name, c, env)
                .map(|(_, m)| m)
                .unwrap_or_else(|| method.clone());
            // Lower in the declaring class's generic scope AND the
            // method's own generic params so both `T get()` (class
            // param) and `<U> U pick()` (method param) read as
            // `Param(..)`, not `Unknown` — the call-site inference then
            // substitutes the concrete type in.
            let raw = return_type_in_method(
                &method.return_type,
                declaring_class,
                &method.generic_params,
                symbols,
            );
            // Compose the substitution through the
            // extends-chain (see `infer_field` for the same
            // pattern). For a direct method on the receiver
            // this collapses to a single hop.
            let after_class = match compose_extends_substitution(
                name,
                generic_args,
                declaring_class,
                symbols,
            ) {
                Some((params, args)) => substitute(&raw, &params, &args),
                None => raw,
            };
            return Some(method_infer_return(
                &after_class,
                method,
                declaring_class,
                &c.args,
                &c.explicit_generic_args,
                env,
                symbols,
            ));
        }
        // Record methods — records can declare methods per
        // grammar §A.2.4. No inheritance chain (records don't
        // extend), but substitution applies for the record's
        // own generic params.
        if let Some(record) = symbols.records.get(name) {
            // §M.5 synthesized wither: `r.with(name: v, …)`
            // returns a NEW record of the same type. A
            // user-declared `with` method (below) shadows the
            // synthesized one.
            if method_name == "with" && !record.methods.contains_key("with") {
                return Some(receiver_ty.clone());
            }
            if let Some(method) = record.methods.get(method_name) {
                let raw = return_type_in_method(
                    &method.return_type,
                    name,
                    &method.generic_params,
                    symbols,
                );
                let after_class = substitute(&raw, &record.generic_params, generic_args);
                return Some(method_infer_return(
                    &after_class,
                    method,
                    name,
                    &c.args,
                    &c.explicit_generic_args,
                    env,
                    symbols,
                ));
            }
        }
        // Interface methods, walking the interface's own `extends`
        // chain: an interface does not extend a class, but it very
        // much extends other interfaces, and a default body written
        // against an inherited signature (`Greeter extends Named`
        // calling `this.name()`) has to find it. Before interface
        // bodies were checked at all this went unnoticed.
        if let Some(iface) = symbols.interfaces.get(name) {
            if let Some(method) = iface
                .methods
                .get(method_name)
                .or_else(|| inherited_interface_method(symbols, iface, method_name))
            {
                let raw = return_type_in_method(
                    &method.return_type,
                    name,
                    &method.generic_params,
                    symbols,
                );
                let after_class = substitute(&raw, &iface.generic_params, generic_args);
                return Some(method_infer_return(
                    &after_class,
                    method,
                    name,
                    &c.args,
                    &c.explicit_generic_args,
                    env,
                    symbols,
                ));
            }
        }
        // Enum methods (§A.2.5) — declared in the enum body
        // after the variant list. No inheritance chain; the
        // enum's own generic params substitute.
        if let Some(enum_sig) = symbols.enums.get(name) {
            if let Some(method) = enum_sig.methods.get(method_name) {
                let raw = return_type_in_method(
                    &method.return_type,
                    name,
                    &method.generic_params,
                    symbols,
                );
                return Some(method_infer_return(
                    &raw,
                    method,
                    name,
                    &c.args,
                    &c.explicit_generic_args,
                    env,
                    symbols,
                ));
            }
        }
    }
    None
}

/// Return type inference for `BUILTIN_*_METHODS` calls. Returns
/// `Some(Ty)` when `method_name` matches a known stdlib method on
/// a String or Array receiver, `None` otherwise.
///
/// Phase-1 coverage: enough to keep method chains typed end-to-end.
/// Receivers that aren't `Ty::String` or `Ty::Array { .. }` are
/// ignored.
fn infer_stdlib_method(
    receiver_ty: &Ty,
    method_name: &str,
    _args: &[Expr],
    _env: &TypeEnv,
    symbols: &SymbolTable,
) -> Option<Ty> {
    use crate::ty::Primitive;
    match receiver_ty {
        Ty::String => match method_name {
            // String → String
            "trim" | "toUpperCase" | "toLowerCase" | "replace" | "substring" | "repeat"
            | "substringBytes" | "to_string" | "clone" => Some(Ty::String),
            // String → uint. `len()` is the Rust `str::len()` byte count, which
            // returns `usize`; typing it `uint` keeps it consistent with the
            // emitted Rust (and with `Vec::len()`), so a mixed-type use coerces
            // through the binary-op promotion and `int x = s.len()` gives a clean
            // E0410 (use the `s.length` property, or a cast, for a signed length).
            "len" => Some(Ty::Primitive(Primitive::Uint)),
            // String → int
            "length" | "indexOf" | "byteLength" | "charLength" => {
                Some(Ty::Primitive(Primitive::Int))
            }
            // String → bool
            "contains" | "startsWith" | "endsWith" | "isEmpty" => {
                Some(Ty::Primitive(Primitive::Bool))
            }
            // String → char
            "charAt" => Some(Ty::Primitive(Primitive::Char)),
            // String → List<String>
            "split" => Some(Ty::Array {
                element: Box::new(Ty::String),
                kind: crate::ty::ArrayKind::Dynamic,
            }),
            _ => None,
        },
        // §K.11 numeric / char intrinsics on primitive receivers.
        // Checked forms produce the Jux `Result<T, ArithmeticException>`
        // enum so `switch`/`?`-propagation see the real shape.
        Ty::Primitive(prim) => {
            let prim = *prim;
            let is_float = matches!(
                prim,
                Primitive::Float | Primitive::Double | Primitive::F32 | Primitive::F64
            );
            let is_char = matches!(prim, Primitive::Char);
            let is_int = !is_float && !is_char && !matches!(prim, Primitive::Bool);
            let checked_result = |ok: Ty| Ty::User {
                name: "jux.std.result.Result".to_string(),
                generic_args: vec![
                    ok,
                    Ty::User {
                        name: "jux.std.exceptions.ArithmeticException".to_string(),
                        generic_args: Vec::new(),
                    },
                ],
            };
            if is_char {
                return match method_name {
                    "isDigit" | "isAlphabetic" | "isWhitespace" | "isUppercase" | "isLowercase" => {
                        Some(Ty::Primitive(Primitive::Bool))
                    }
                    "toUppercase" | "toLowercase" => Some(Ty::Primitive(Primitive::Char)),
                    "codePoint" => Some(Ty::Primitive(Primitive::Uint)),
                    _ => primitive_rust_method(prim, method_name, symbols),
                };
            }
            if is_float {
                return match method_name {
                    "sqrt" | "floor" | "ceil" | "round" | "abs" => Some(Ty::Primitive(prim)),
                    "isNaN" | "isInfinite" | "isFinite" | "bitsEqual" => {
                        Some(Ty::Primitive(Primitive::Bool))
                    }
                    "bits" => Some(Ty::Primitive(Primitive::Uint)),
                    "totalOrder" => Some(Ty::Primitive(Primitive::Int)),
                    "toFixed" => Some(Ty::String),
                    _ => primitive_rust_method(prim, method_name, symbols),
                };
            }
            if is_int {
                return match method_name {
                    "abs" | "saturatingAbs" | "saturatingAdd" | "saturatingSub"
                    | "saturatingMul" | "wrappingAdd" | "wrappingSub" | "wrappingMul"
                    | "rotateLeft" | "rotateRight" => Some(Ty::Primitive(prim)),
                    "countOnes" | "leadingZeros" | "trailingZeros" | "saturatingToInt" => {
                        Some(Ty::Primitive(Primitive::Int))
                    }
                    "checkedAdd" | "checkedSub" | "checkedMul" | "checkedDiv" => {
                        Some(checked_result(Ty::Primitive(prim)))
                    }
                    "toInt" => Some(checked_result(Ty::Primitive(Primitive::Int))),
                    "toHex" | "toBinary" | "toOctal" => Some(Ty::String),
                    _ => primitive_rust_method(prim, method_name, symbols),
                };
            }
            primitive_rust_method(prim, method_name, symbols)
        }
        Ty::Array { element, kind } => match method_name {
            // List<T> → int
            "length" | "len" | "size" | "indexOf" => Some(Ty::Primitive(Primitive::Int)),
            // List<T> → bool
            "isEmpty" | "contains" => Some(Ty::Primitive(Primitive::Bool)),
            // List<T> → T (element type)
            "get" | "first" | "last" | "pop" | "remove" | "set" => Some((**element).clone()),
            //  may find nothing, so it is the element or null.
            "nth" => Some(Ty::Nullable(Box::new((**element).clone()))),
            // List<T> → void (mutating ops, no useful return). Phase-1
            // doesn't have a Void Ty, so we use Unknown which the
            // surrounding stmt-level emit treats fine.
            "add" | "push" | "insert" | "clear" | "reverse" | "sort" | "forEach" => {
                Some(Ty::Unknown)
            }
            // List<T> → String
            "join" => Some(Ty::String),
            // List<T> → List<U> — preserves the wrapper; element is
            // a fresh unknown because we don't infer the closure's
            // result type.
            "map" => Some(Ty::Array {
                element: Box::new(Ty::Unknown),
                kind: *kind,
            }),
            "filter" => Some(Ty::Array {
                element: (*element).clone(),
                kind: *kind,
            }),
            "clone" => Some(Ty::Array {
                element: (*element).clone(),
                kind: *kind,
            }),
            _ => None,
        },
        _ => None,
    }
}

/// Apply method-level generic inference (spec §T.4) to a return type
/// that has already had the receiver's class-level generics
/// substituted. The method's own generic params come from
/// `method.generic_params`; we only fire on the bare-param-name shape
/// in [`infer_generic_args`].
fn method_infer_return(
    after_class: &Ty,
    method: &MethodSig,
    _declaring_owner: &str,
    args: &[Expr],
    explicit_generic_args: &[TypeRef],
    env: &TypeEnv,
    symbols: &SymbolTable,
) -> Ty {
    if method.generic_params.is_empty() {
        return after_class.clone();
    }
    // Explicit call-site type args (`obj.pick<String>(x)`) bind the
    // method's params directly; otherwise infer from the arg types.
    let inferred = if !explicit_generic_args.is_empty() {
        explicit_generic_arg_map(&method.generic_params, explicit_generic_args, env, symbols)
    } else {
        let param_tys: Vec<&TypeRef> = method.params.iter().map(|p| &p.ty).collect();
        let arg_tys: Vec<Ty> = args.iter().map(|a| infer_expr(a, env, symbols)).collect();
        infer_generic_args(&method.generic_params, &param_tys, &crate::generic_dispatch::args_as_param_types(symbols, &param_tys, &arg_tys))
    };
    substitute_via_inference(after_class, &method.generic_params, &inferred)
}

/// Lower a [`ReturnType`] into a [`Ty`]. `void` → [`Ty::Void`]; the
/// `async T` form unwraps to `T` for now (we don't have a `Future<T>`
/// wrapper type yet).
fn return_type_to_ty(rt: &ReturnType, env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    match rt {
        ReturnType::Void => Ty::Void,
        ReturnType::Type(t) | ReturnType::AsyncType(t) => ty_from_ref(t, env, symbols),
    }
}

/// Like [`return_type_to_ty`] but extends the caller's env with the
/// callee function's generic params before lowering. Without this, a
/// bare `T` return type on `T identity<T>(T x)` lowers to
/// [`Ty::Unknown`] in the caller's env — there's no class to lower
/// against, so we have to seed the scratch env explicitly.
fn return_type_to_ty_in_fn_scope(
    rt: &ReturnType,
    fn_generics: &[juxc_ast::TypeParam],
    _caller_env: &TypeEnv,
    symbols: &SymbolTable,
) -> Ty {
    let mut scratch = TypeEnv::new();
    for tp in fn_generics {
        scratch.add_generic_param(&tp.name.text);
    }
    match rt {
        ReturnType::Void => Ty::Void,
        ReturnType::Type(t) | ReturnType::AsyncType(t) => ty_from_ref(t, &scratch, symbols),
    }
}

/// Same as [`return_type_to_ty`] but lowers in the **declaring** type's
/// generic-param scope, via [`lower_member_type`]. Used when the
/// caller's `env` doesn't carry the declaring class's params — e.g.
/// when inferring `box.get()` from outside Box's body.
fn return_type_in_class(rt: &ReturnType, declaring_class: &str, symbols: &SymbolTable) -> Ty {
    match rt {
        ReturnType::Void => Ty::Void,
        ReturnType::Type(t) | ReturnType::AsyncType(t) => {
            lower_member_type(t, declaring_class, symbols)
        }
    }
}

/// Like [`return_type_in_class`] but also brings the **method's** own generic
/// params into scope, so a generic-method return (`<U> U pick()`) lowers to a
/// [`Ty::Param`] the call-site inference can substitute (see
/// [`crate::ty::lower_member_type_in_method`]).
fn return_type_in_method(
    rt: &ReturnType,
    declaring_class: &str,
    method_generics: &[juxc_ast::TypeParam],
    symbols: &SymbolTable,
) -> Ty {
    match rt {
        ReturnType::Void => Ty::Void,
        ReturnType::Type(t) | ReturnType::AsyncType(t) => {
            crate::ty::lower_member_type_in_method(t, declaring_class, method_generics, symbols)
        }
    }
}

/// `new Foo(args)` / `new Box<int>(arg)` → [`Ty::User`] with the
/// class's name and each explicit generic arg resolved via
/// [`ty_from_ref`]. We don't infer generic args from the call's
/// argument list yet — `new Box(42)` produces `Box<>` (empty args
/// list) and Phase D / Rust will pick that up.
fn infer_new_object(n: &NewObjectExpr, env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    // Resolve the class name to its FQN. Single-segment names go
    // through `env.unqualified` (the same map `ty_from_ref` uses
    // for type-position resolution). Multi-segment names are taken
    // verbatim as a dot-joined FQN. Falls back to the bare name
    // when neither resolves.
    let mut name = resolve_class_name(&n.class_name, env, symbols);
    // A qualified name that is not itself a declaration may be a nested type
    // written through a qualified owner (`new app.model.Circle.Builder()`):
    // the type position's reading of it names the lifted class, so the value
    // and a slot declared with the same spelling agree.
    if n.class_name.segments.len() > 1 && !symbols.is_type_name(&name) {
        let written = juxc_ast::TypeRef {
            name: n.class_name.clone(),
            generic_args: Vec::new(),
            nullable: false,
            array_shape: None,
            fn_shape: None,
            ptr_depth: 0,
            span: n.class_name.span,
        };
        if let Ty::User { name: lifted, .. } = ty_from_ref(&written, env, symbols) {
            name = lifted;
        }
    }
    // Explicit `<...>` on the `new` site wins: `new Box<int>(42)`
    // skips inference entirely.
    if !n.generic_args.is_empty() {
        let generic_args = n
            .generic_args
            .iter()
            .map(|g| ty_from_ref(g, env, symbols))
            .collect();
        return Ty::User { name, generic_args };
    }
    // Bare-form inference (spec §T.4): when the class/record has
    // generic params but the user didn't write them, infer from the
    // constructor arg types.
    let generic_args = infer_ctor_generic_args(&name, &n.args, env, symbols);
    Ty::User { name, generic_args }
}

/// [`inherited_interface_method`] returning an OWNED signature, for the
/// checker -- which holds `self` mutably while it walks a body and so cannot
/// keep a borrow of the symbol table across the call.
pub(crate) fn inherited_interface_method_sig(
    symbols: &SymbolTable,
    iface: &crate::symbol_table::InterfaceSig,
    method_name: &str,
) -> Option<crate::symbol_table::MethodSig> {
    inherited_interface_method(symbols, iface, method_name).cloned()
}

/// A method declared on an interface that `iface` EXTENDS, transitively.
///
/// Breadth-first with a visited set and a step cap, so a cyclic or deeply
/// nested `extends` chain terminates rather than looping. Returns the first
/// match, which is the nearest one -- the same order a class's chain walk
/// uses, and the same answer Java's rules give.
fn inherited_interface_method<'a>(
    symbols: &'a SymbolTable,
    iface: &crate::symbol_table::InterfaceSig,
    method_name: &str,
) -> Option<&'a crate::symbol_table::MethodSig> {
    let mut queue: std::collections::VecDeque<String> = iface
        .extends
        .iter()
        .filter_map(|t| t.name.segments.last().map(|s| s.text.clone()))
        .collect();
    let mut seen: std::collections::HashSet<String> = queue.iter().cloned().collect();
    let mut steps = 0usize;
    while let Some(name) = queue.pop_front() {
        steps += 1;
        if steps > 256 {
            return None;
        }
        let Some(parent) = crate::symbol_table::resolve_interface(symbols, &name) else {
            continue;
        };
        if let Some(m) = parent.methods.get(method_name) {
            return Some(m);
        }
        for grand in &parent.extends {
            if let Some(seg) = grand.name.segments.last() {
                if seen.insert(seg.text.clone()) {
                    queue.push_back(seg.text.clone());
                }
            }
        }
    }
    None
}

/// Resolve a `new X(...)` or similar class-name reference to an FQN.
/// Single-segment names consult `env.unqualified` (same-package
/// siblings + imports). Multi-segment names are joined with `.` and
/// taken as already-qualified. Falls back to the literal name when
/// no entry resolves, matching the pre-FQN behavior for top-level
/// no-package builds.
/// True if `qn` names a known class (returning its FQN). Used by
/// `infer_field` / `infer_call` to recognize `ClassName.member` as
/// a static-member access rather than an instance field/method on
/// some value of type `ClassName`. Single-segment names route
/// through the unit's bare→FQN map; multi-segment names are
/// joined verbatim.
/// The class declaring the static field `name` that `class_fqn` inherits,
/// when `class_fqn` itself declares no field of that name: `Sub.count`
/// reads `Base`'s, as in Java. `None` when the nearest declaration on the
/// chain is an instance field, or there is none.
pub fn inherited_static_field_owner(symbols: &SymbolTable, class_fqn: &str, name: &str) -> Option<String> {
    if symbols.classes.get(class_fqn)?.fields.contains_key(name) {
        return None;
    }
    let mut cursor = symbols.classes.get(class_fqn)?.extends_fqn.clone();
    for _ in 0..64 {
        let fqn = cursor?;
        let class = symbols.classes.get(&fqn)?;
        if let Some(field) = class.fields.get(name) {
            return field.is_static.then_some(fqn);
        }
        cursor = class.extends_fqn.clone();
    }
    None
}

pub(crate) fn path_resolves_to_class(
    qn: &juxc_ast::QualifiedName,
    env: &TypeEnv,
    symbols: &SymbolTable,
) -> Option<String> {
    if qn.segments.is_empty() {
        return None;
    }
    if qn.segments.len() == 1 {
        let bare = &qn.segments[0].text;
        // Locals shadow type names (e.g. a local `Foo` would beat
        // the class `Foo` in expression scope) — Java rules don't
        // really cover this since type names start with uppercase
        // by convention, but be safe.
        if env.lookup(bare).is_some() {
            return None;
        }
        if let Some(fqn) = env.unqualified.get(bare) {
            if symbols.classes.contains_key(fqn) {
                return Some(fqn.clone());
            }
            // An imported ALIAS of a class (`import rust.rand_pcg.Pcg64Dxsm;`)
            // names that class, statics included (B20).
            if let Some(class) = symbols.alias_class(fqn) {
                return Some(class);
            }
            // The unit binds the name to a type that is not a class (an
            // imported enum such as `jux.std.option.Option`): that binding
            // wins over a same-named class elsewhere, here a user
            // `class Option` in the root package.
            if symbols.is_type_name(fqn) {
                return None;
            }
        }
        if symbols.classes.contains_key(bare) {
            return Some(bare.clone());
        }
        // A `rust.std` type written bare without an import (`Duration`): the
        // same name the type positions resolve (`find_visible_fqn_by_bare_in`,
        // Bindgen G.6.5). Without this `Duration.ofMillis(5)` named no class,
        // its member went unchecked, and rustc reported the missing function
        // (sweep C2).
        if let Some(fqn) = symbols
            .find_visible_fqn_by_bare_in(bare, &env.current_package.join("."))
            .and_then(|fqn| if symbols.classes.contains_key(&fqn) { Some(fqn) } else { symbols.alias_class(&fqn) })
            .filter(|fqn| symbols.classes.get(fqn).is_some_and(|c| c.is_external))
        {
            return Some(fqn);
        }
        return None;
    }
    let joined: String = qn
        .segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(".");
    if symbols.classes.contains_key(&joined) {
        return Some(joined);
    }
    // A qualified ALIAS of a class, a crate family's nested package's
    // (`rust.eframe.egui.Ui` for `rust.eframe.Ui`, ERRATA E132): the class,
    // statics included, as the imported alias already is (sweep C2).
    symbols.alias_class(&joined)
}

/// `I.super` (Type system §T.8.3): the receiver of `I.super.m()`. Returns the
/// interface's FQN and its type as the enclosing class implements it, with the
/// class's type arguments (`implements Holder<int>` gives `Holder<int>`), or
/// `None` when `f` is not `I.super` for an interface `I`.
///
/// This only recognizes the shape. Whether it is legal where it appears (a
/// direct superinterface, an instance context, a call receiver) is the
/// checker's question.
pub(crate) fn interface_super_receiver(
    f: &FieldExpr,
    env: &TypeEnv,
    symbols: &SymbolTable,
) -> Option<(String, Ty)> {
    if f.field.text != "super" {
        return None;
    }
    let Expr::Path(qn) = f.object.as_ref() else {
        return None;
    };
    let iface = path_resolves_to_interface(qn, env, symbols)?;
    let written = direct_superinterface(env, symbols, &iface);
    let ty = written
        .map(|(class, t)| lower_member_type(&t, &class, symbols))
        .unwrap_or_else(|| Ty::User { name: iface.clone(), generic_args: Vec::new() });
    Some((iface, ty))
}

/// The enclosing class's own `implements` entry that names `iface`, with the
/// class FQN, or `None` when the class does not list it directly (§T.8.3: a
/// superclass's or a superinterface's interfaces do not count).
pub(crate) fn direct_superinterface(
    env: &TypeEnv,
    symbols: &SymbolTable,
    iface: &str,
) -> Option<(String, TypeRef)> {
    let class = env.current_class.as_deref()?;
    let sig = symbols.classes.get(class)?;
    sig.implements
        .iter()
        .find(|t| path_resolves_to_interface(&t.name, env, symbols).as_deref() == Some(iface))
        .map(|t| (class.to_string(), t.clone()))
}

/// The free-function operator (LANG-V1 §7.14) that `left op right` calls, as
/// (function key, overload index, signature), or `None`.
///
/// Only consulted when the left operand has no member operator of its own
/// (§7.14: "looking first at the left operand's member operators, then at
/// free-function operators in scope"), and only when a user type is involved:
/// two primitives keep their built-in meaning. Candidates are the functions
/// declared under the operator's name that the call site can see (its own
/// package, or imported); among them the one whose two parameters accept the
/// operands wins, an exact match over a merely assignable one.
pub(crate) fn free_operator_for(
    symbols: &SymbolTable,
    kind: OperatorKind,
    left: &Ty,
    right: &Ty,
    env: &TypeEnv,
) -> Option<(String, usize, FunctionSig)> {
    let name = kind.free_function_name()?;
    let user = |t: &Ty| matches!(t, Ty::User { .. });
    if !user(left) && !user(right) {
        return None;
    }
    if lookup_user_operator_return_type(left, kind, env, symbols).is_some() {
        return None;
    }
    let package = env.current_package.join(".");
    let visible = |key: &str| -> bool {
        let (pkg, bare) = key.rsplit_once('.').unwrap_or(("", key));
        bare == name
            && (pkg == package || env.unqualified.get(name).is_some_and(|k| k == key))
    };
    let mut best: Option<(i32, String, usize, FunctionSig)> = None;
    for key in symbols.functions.keys().filter(|k| visible(k)) {
        let group: Vec<FunctionSig> = symbols
            .function_overload_group(key)
            .map(|g| g.to_vec())
            .or_else(|| symbols.functions.get(key).map(|f| vec![f.clone()]))
            .unwrap_or_default();
        for (k, sig) in group.into_iter().enumerate() {
            let [lp, rp] = sig.params.as_slice() else { continue };
            let lt = ty_from_ref(&lp.ty, env, symbols);
            let rt = ty_from_ref(&rp.ty, env, symbols);
            let score = |want: &Ty, got: &Ty| -> Option<i32> {
                if want == got {
                    Some(2)
                } else if crate::check::compatible(want, got, symbols) {
                    Some(1)
                } else {
                    None
                }
            };
            let (Some(a), Some(b)) = (score(&lt, left), score(&rt, right)) else { continue };
            if best.as_ref().map_or(true, |(s, ..)| a + b > *s) {
                best = Some((a + b, key.clone(), k, sig));
            }
        }
    }
    best.map(|(_, key, k, sig)| (key, k, sig))
}

/// Mirror of [`path_resolves_to_class`] for interfaces. Recognizes
/// `IfaceName.member` as an interface-static-member access so the
/// call/field dispatch in `check.rs` can branch on it before
/// inferring a (non-existent) value type for `IfaceName`.
pub(crate) fn path_resolves_to_interface(
    qn: &juxc_ast::QualifiedName,
    env: &TypeEnv,
    symbols: &SymbolTable,
) -> Option<String> {
    if qn.segments.is_empty() {
        return None;
    }
    if qn.segments.len() == 1 {
        let bare = &qn.segments[0].text;
        if env.lookup(bare).is_some() {
            return None;
        }
        if let Some(fqn) = env.unqualified.get(bare) {
            if symbols.interfaces.contains_key(fqn) {
                return Some(fqn.clone());
            }
        }
        if symbols.interfaces.contains_key(bare) {
            return Some(bare.clone());
        }
        return None;
    }
    let joined: String = qn
        .segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(".");
    if symbols.interfaces.contains_key(&joined) {
        return Some(joined);
    }
    None
}

pub(crate) fn resolve_class_name(
    qn: &juxc_ast::QualifiedName,
    env: &TypeEnv,
    symbols: &SymbolTable,
) -> String {
    if qn.segments.is_empty() {
        return String::new();
    }
    let fqn = if qn.segments.len() == 1 {
        let bare = &qn.segments[0].text;
        if let Some(fqn) = env.unqualified.get(bare) {
            if symbols.is_type_name(fqn) {
                fqn.clone()
            } else {
                bare.clone()
            }
        } else if symbols.is_type_name(bare) {
            // Direct hit: the bare name is itself a registered FQN
            // (no-package class, or same-unit declaration).
            bare.clone()
        } else if let Some(nested) = crate::ty::enclosing_nested_type(bare, env, symbols) {
            // §M.9 enclosing-class fallback, in the same position the TYPE
            // path applies it: `new Inner()` written inside `Outer` names
            // `Outer__Inner`. Without this, `Inner i = new Inner();` resolved
            // its declared type but not its constructor, so a nested class
            // could not be built from inside the class that owns it.
            nested
        } else if let Some(fqn) = symbols.find_visible_fqn_by_bare_in(bare, &env.current_package.join("."))
        {
            // Implicit auto-import: bare name matches the last segment of a
            // known FQN. Mirrors Java's `java.lang.*` rule applied across the
            // whole stdlib tree, preferring a same-package type on a collision.
            fqn
        } else {
            bare.clone()
        }
    } else {
        let joined = qn
            .segments
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join(".");
        // §M.9 nested-type access: `HttpServer.Config` names a
        // NESTED type, lifted+registered as `HttpServer__Config`.
        // Resolution order: the joined dotted name verbatim (a true
        // package FQN), then the FIRST segment resolved as a class
        // (unqualified map / direct / suffix scan) with the rest
        // appended in the lifted `__` form.
        if symbols.is_type_name(&joined) {
            joined
        } else {
            let first = &qn.segments[0].text;
            let rest = qn.segments[1..]
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join("__");
            let owner_fqn = env
                .unqualified
                .get(first)
                .cloned()
                .filter(|f| symbols.is_type_name(f))
                .or_else(|| {
                    if symbols.is_type_name(first) {
                        Some(first.clone())
                    } else {
                        symbols.find_fqn_by_bare_in(first, &env.current_package.join("."))
                    }
                });
            let via_owner = owner_fqn.map(|o| format!("{o}__{rest}"));
            match via_owner.filter(|c| symbols.is_type_name(c)) {
                Some(hit) => hit,
                None => joined,
            }
        }
    };
    // Follow type aliases — `new Alias(args)` should land on the
    // underlying class. Walks at most a small chain (capped at 16)
    // to avoid runaway expansion on malformed aliases. Bare-name
    // resolution inside the alias's target uses the **declaring
    // unit's** context — important when the alias lives in a
    // different package than the call site (the call site never
    // imported the target name, only the alias).
    let mut cursor = fqn;
    for _ in 0..16 {
        let Some(alias) = symbols.aliases.get(&cursor) else {
            return cursor;
        };
        let alias_ctx = alias.unit_index.and_then(|idx| symbols.units.get(idx));
        let target_fqn = if alias.target.name.segments.len() == 1 {
            let bare = &alias.target.name.segments[0].text;
            // Prefer the alias's declaring unit's resolver, fall
            // back to the caller's (legacy single-file path).
            alias_ctx
                .and_then(|ctx| ctx.unqualified.get(bare))
                .or_else(|| env.unqualified.get(bare))
                .cloned()
                .unwrap_or_else(|| bare.clone())
        } else {
            alias
                .target
                .name
                .segments
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join(".")
        };
        if !symbols.is_type_name(&target_fqn) {
            return cursor;
        }
        cursor = target_fqn;
    }
    cursor
}

/// Infer a class or record's generic-arg list from the constructor
/// call's actual arg types. Returns an empty vec when the named type
/// isn't generic (or isn't known), so callers can still build a
/// `Ty::User` with the raw shape Phase 1 already accepts.
pub(crate) fn infer_ctor_generic_args(
    name: &str,
    args: &[Expr],
    env: &TypeEnv,
    symbols: &SymbolTable,
) -> Vec<Ty> {
    // Classes: use the first constructor's params as the "shape" to
    // infer against. Phase 1 doesn't support constructor overloads,
    // so this is unambiguous when it resolves.
    if let Some(class) = symbols.classes.get(name) {
        if class.generic_params.is_empty() {
            return Vec::new();
        }
        let Some(ctor) = class.constructors.first() else {
            // No constructor at all — synthesized default takes zero
            // args, so there's nothing to unify on. Leave generics
            // unbound; downstream the wildcard rule in `compatible`
            // keeps things quiet.
            return Vec::new();
        };
        let param_tys: Vec<&TypeRef> = ctor.params.iter().map(|p| &p.ty).collect();
        let arg_tys: Vec<Ty> = args.iter().map(|a| infer_expr(a, env, symbols)).collect();
        let inferred = infer_generic_args(&class.generic_params, &param_tys, &arg_tys);
        return class
            .generic_params
            .iter()
            .map(|p| inferred.get(&p.name.text).cloned().unwrap_or(Ty::Unknown))
            .collect();
    }
    // Records: header components ARE the canonical constructor.
    if let Some(record) = symbols.records.get(name) {
        if record.generic_params.is_empty() {
            return Vec::new();
        }
        let param_tys: Vec<&TypeRef> = record.components.iter().map(|c| &c.ty).collect();
        let arg_tys: Vec<Ty> = args.iter().map(|a| infer_expr(a, env, symbols)).collect();
        let inferred = infer_generic_args(&record.generic_params, &param_tys, &arg_tys);
        return record
            .generic_params
            .iter()
            .map(|p| inferred.get(&p.name.text).cloned().unwrap_or(Ty::Unknown))
            .collect();
    }
    Vec::new()
}

/// `new T[size]` → fixed-size array of `T`.
fn infer_new_array(n: &NewArrayExpr, env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    // Build a nested `Ty::Array` one level per dimension (outer `size`
    // plus each `inner_sizes` entry), so `new int[3][4]` infers as
    // `int[][]` (`Array { element: Array { element: Int } }`). The
    // concrete fixed/dynamic kind is reconciled with the LHS slot during
    // assignment compatibility; here every dimension is reported `Fixed`
    // (the construction's natural shape) and unifies with a dynamic slot
    // via the fixed→dynamic rule (§5.6).
    let mut ty = ty_from_ref(&n.element_type, env, symbols);
    // One wrap per dimension. `+ 1` accounts for the outer `size`.
    for _ in 0..(n.inner_sizes.len() + 1) {
        ty = Ty::Array {
            element: Box::new(ty),
            kind: ArrayKind::Fixed,
        };
    }
    ty
}

/// `new T[]{…}` or `T[]{…}`. Picks Fixed vs Dynamic per the AST node's
/// `fixed` flag — the parser stamps that based on the LHS context.
fn infer_new_array_lit(n: &NewArrayLitExpr, env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    let kind = if n.fixed {
        ArrayKind::Fixed
    } else {
        ArrayKind::Dynamic
    };
    Ty::Array {
        element: Box::new(ty_from_ref(&n.element_type, env, symbols)),
        kind,
    }
}

/// `value as T` always evaluates to `T` regardless of `value`'s type
/// — cast-validity is Phase D's job.
fn infer_cast(c: &CastExpr, env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    ty_from_ref(&c.ty, env, symbols)
}

/// Unary operators:
/// - `!x` → bool (Jux's `!` is logical-NOT only on booleans).
/// - `-x`, `~x` → same type as operand.
fn infer_unary(u: &UnaryExpr, env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    // Operator-dispatch first — if the operand is a user type whose
    // matching operator is defined (and not deleted), the operator's
    // declared return type wins over the built-in bucket rule.
    let operand_ty = infer_expr(&u.operand, env, symbols);
    if let Some(kind) = unary_op_to_kind(u.op) {
        if let Some(ret) = lookup_user_operator_return_type(&operand_ty, kind, env, symbols) {
            return ret;
        }
    }
    match u.op {
        UnaryOp::Not => Ty::Primitive(Primitive::Bool),
        // Raw pointers erase to their pointee's `Ty` (the `ptr_depth` on
        // `TypeRef` isn't carried into `Ty`), so `*p` (deref) and `&x`
        // (address-of) both flow the operand's nominal type through. The
        // real `*mut T` / `T` distinction is enforced by rustc on the
        // emitted code.
        UnaryOp::Neg | UnaryOp::BitNot | UnaryOp::Deref | UnaryOp::AddrOf => operand_ty,
    }
}

/// Map a [`UnaryOp`] to its overloadable [`OperatorKind`], if any.
/// `!x` isn't overridable per spec §O.2.5.
fn unary_op_to_kind(op: UnaryOp) -> Option<OperatorKind> {
    Some(match op {
        UnaryOp::Neg => OperatorKind::Neg,
        UnaryOp::BitNot => OperatorKind::BitNot,
        UnaryOp::Not | UnaryOp::Deref | UnaryOp::AddrOf => return None,
    })
}

/// Binary operators bucket into three result-type groups:
/// - Comparison (`<`, `<=`, `>`, `>=`, `==`, `!=`) → `bool`.
/// - Logical (`&&`, `||`) → `bool`.
/// - Arithmetic / bitwise / shift → the **left** operand's type.
///
/// The arithmetic rule is intentionally simple; a proper common-type
/// rule (promoting `int + long` to `long`, etc.) lands in Phase D.
/// Whether a type reference names a pointer to `void` (`void*`, `void**`).
pub fn type_ref_is_void_pointer(t: &juxc_ast::TypeRef) -> bool {
    t.ptr_depth > 0
        && t.fn_shape.is_none()
        && t.name.segments.len() == 1
        && t.name.segments[0].text == "void"
}

/// Whether the pointer `e` evaluates to has `void` at its base: a `void*`
/// local, parameter, field or return value, a cast to `void*`, or a step or
/// dereference of a deeper `void` pointer that is still a pointer. Tracked
/// beside [`pointer_depth`] because `Ty` lowers `void` to `Unknown`.
pub(crate) fn pointer_base_is_void(e: &Expr, env: &TypeEnv, symbols: &SymbolTable) -> bool {
    let class_of = |object: &Expr| match infer_expr(object, env, symbols) {
        Ty::User { name, .. } => Some(name),
        _ => None,
    };
    let returns_void = |rt: &ReturnType| match rt {
        ReturnType::Type(t) | ReturnType::AsyncType(t) => type_ref_is_void_pointer(t),
        ReturnType::Void => false,
    };
    match e {
        Expr::Cast(c) => type_ref_is_void_pointer(&c.ty),
        Expr::Unary(u) if u.op == UnaryOp::Deref => {
            pointer_depth(&u.operand, env, symbols) >= 2 && pointer_base_is_void(&u.operand, env, symbols)
        }
        Expr::Index(i) => pointer_depth(&i.array, env, symbols) >= 2 && pointer_base_is_void(&i.array, env, symbols),
        Expr::Binary(b) if matches!(b.op, BinaryOp::Add | BinaryOp::Sub) => {
            (pointer_depth(&b.left, env, symbols) > 0 && pointer_base_is_void(&b.left, env, symbols))
                || (pointer_depth(&b.right, env, symbols) > 0 && pointer_base_is_void(&b.right, env, symbols))
        }
        Expr::Ternary(t) => {
            pointer_base_is_void(&t.then_branch, env, symbols) || pointer_base_is_void(&t.else_branch, env, symbols)
        }
        Expr::IncDec(i) => pointer_base_is_void(&i.target, env, symbols),
        Expr::Path(qn) if qn.segments.len() == 1 => {
            let name = qn.segments[0].text.as_str();
            if env.lookup(name).is_some() {
                return env.is_void_base(name);
            }
            env.current_class
                .as_deref()
                .and_then(|c| symbols.lookup_field(c, name))
                .is_some_and(|(f, _)| type_ref_is_void_pointer(&f.ty))
        }
        Expr::Field(f) => class_of(&f.object)
            .and_then(|c| symbols.lookup_field(&c, &f.field.text))
            .is_some_and(|(fs, _)| type_ref_is_void_pointer(&fs.ty)),
        Expr::Call(c) if matches!(infer_expr(&c.callee, env, symbols), Ty::FnPtr { .. }) => {
            matches!(
                infer_expr(&c.callee, env, symbols),
                Ty::FnPtr { return_ptr_depth, ref return_type, .. } if return_ptr_depth > 0 && matches!(**return_type, Ty::Void)
            )
        }
        Expr::Call(c) => match c.callee.as_ref() {
            Expr::Path(qn) if qn.segments.len() == 1 => {
                let name = qn.segments[0].text.as_str();
                if env.lookup(name).is_some() {
                    return false;
                }
                env.unqualified
                    .get(name)
                    .and_then(|fqn| symbols.functions.get(fqn))
                    .or_else(|| {
                        symbols
                            .lookup_function_in(name, &env.current_package.join("."))
                            .map(|(_, f)| f)
                    })
                    .is_some_and(|f| returns_void(&f.return_type))
            }
            Expr::Field(f) => class_of(&f.object)
                .and_then(|c| symbols.lookup_method(&c, &f.field.text).map(|(m, _)| returns_void(&m.return_type)))
                .unwrap_or(false),
            _ => false,
        },
        _ => false,
    }
}

/// How many raw-pointer levels `e` has (`int*` is 1), or 0 for a value that is
/// not a pointer.
///
/// `Ty` erases `ptr_depth` (an `int*` is typed as its pointee), so the depth is
/// recovered from declarations -- locals and parameters, fields, casts,
/// function and method returns -- and carried through the operators: `&x` adds
/// a level, `*p` and `p[i]` remove one, `p ± n` keeps it, and `q - p` is a
/// count, not a pointer. The `unsafe` gate on pointer operations and the type
/// of a pointer difference both ask this question (§L.6.2).
pub(crate) fn pointer_depth(e: &Expr, env: &TypeEnv, symbols: &SymbolTable) -> u8 {
    let depth_of = |rt: &ReturnType| match rt {
        ReturnType::Type(t) | ReturnType::AsyncType(t) => t.ptr_depth,
        ReturnType::Void => 0,
    };
    let class_of = |object: &Expr| match infer_expr(object, env, symbols) {
        Ty::User { name, .. } => Some(name),
        _ => None,
    };
    match e {
        Expr::Unary(u) => match u.op {
            UnaryOp::AddrOf => pointer_depth(&u.operand, env, symbols).saturating_add(1),
            UnaryOp::Deref => pointer_depth(&u.operand, env, symbols).saturating_sub(1),
            _ => 0,
        },
        Expr::Index(i) => pointer_depth(&i.array, env, symbols).saturating_sub(1),
        Expr::Cast(c) => c.ty.ptr_depth,
        Expr::Binary(b) => {
            let (l, r) = (pointer_depth(&b.left, env, symbols), pointer_depth(&b.right, env, symbols));
            match b.op {
                BinaryOp::Add if (l > 0) != (r > 0) => l.max(r),
                BinaryOp::Sub if l > 0 && r == 0 => l,
                _ => 0,
            }
        }
        Expr::Ternary(t) => {
            pointer_depth(&t.then_branch, env, symbols).max(pointer_depth(&t.else_branch, env, symbols))
        }
        // `end++` / `--p` on a pointer is still that pointer.
        Expr::IncDec(i) => pointer_depth(&i.target, env, symbols),
        Expr::Path(qn) if qn.segments.len() == 1 => {
            let name = qn.segments[0].text.as_str();
            if env.lookup(name).is_some() {
                return env.pointer_depth(name);
            }
            // An implicit-`this` pointer field.
            env.current_class
                .as_deref()
                .and_then(|c| symbols.lookup_field(c, name))
                .map(|(f, _)| f.ty.ptr_depth)
                .unwrap_or(0)
        }
        Expr::Field(f) => class_of(&f.object)
            .and_then(|c| symbols.lookup_field(&c, &f.field.text))
            .map(|(fs, _)| fs.ty.ptr_depth)
            .unwrap_or(0),
        // A call through a function pointer (a local, parameter or field of
        // type `fn(...) -> void*`) yields its declared result depth.
        Expr::Call(c) if matches!(infer_expr(&c.callee, env, symbols), Ty::FnPtr { .. }) => {
            match infer_expr(&c.callee, env, symbols) {
                Ty::FnPtr { return_ptr_depth, .. } => return_ptr_depth,
                _ => 0,
            }
        }
        Expr::Call(c) => match c.callee.as_ref() {
            Expr::Path(qn) if qn.segments.len() == 1 => {
                let name = qn.segments[0].text.as_str();
                if env.lookup(name).is_some() {
                    return 0;
                }
                env.unqualified
                    .get(name)
                    .and_then(|fqn| symbols.functions.get(fqn))
                    .or_else(|| {
                        symbols
                            .lookup_function_in(name, &env.current_package.join("."))
                            .map(|(_, f)| f)
                    })
                    .map(|f| depth_of(&f.return_type))
                    .unwrap_or(0)
            }
            Expr::Field(f) => {
                let class = match f.object.as_ref() {
                    Expr::Path(qn) => path_resolves_to_class(qn, env, symbols).or_else(|| class_of(&f.object)),
                    other => class_of(other),
                };
                class
                    .and_then(|c| symbols.lookup_method(&c, &f.field.text).map(|(m, _)| depth_of(&m.return_type)))
                    .unwrap_or(0)
            }
            _ => 0,
        },
        _ => 0,
    }
}

fn infer_binary(b: &BinaryExpr, env: &TypeEnv, symbols: &SymbolTable) -> Ty {
    // Operator-dispatch first — if the LHS is a user type whose
    // matching operator is defined, the operator's declared return
    // type takes precedence over the built-in bucket rule. Comparison
    // ops (`==`, `<`, etc.) almost always return bool either way, so
    // this mostly matters for arithmetic/bitwise/shift where a class
    // could declare a return type different from its LHS type.
    let left_ty = infer_expr(&b.left, env, symbols);
    if let Some(kind) = binary_op_to_kind(b.op) {
        // Several operators of this symbol, one per operand type (§O.2.3):
        // the right operand picks, and each member has its own return type.
        // An operator contract reached through an interface (§7.14.6): a
        // value typed by the interface, or a `T` bounded by it.
        if let Some(ret) = interface_operator_return_type(&left_ty, kind, env, symbols) {
            return ret;
        }
        // The right side is inferred only when there is a group to pick from
        // (a right-nested chain would otherwise pay for it twice a level).
        if has_operator_overloads(&left_ty, kind, symbols) {
            match pick_member_operator(&left_ty, kind, &infer_expr(&b.right, env, symbols), symbols) {
                OperatorPick::Member(_, ret) => return ret,
                OperatorPick::NoMatch(_) | OperatorPick::Ambiguous(..) => return Ty::Unknown,
                OperatorPick::Single => {}
            }
        }
        if let Some(ret) = lookup_user_operator_return_type(&left_ty, kind, env, symbols) {
            return ret;
        }
        // Then a free-function operator that takes the pair (§7.14).
        let right_ty = infer_expr(&b.right, env, symbols);
        if let Some((_, _, sig)) = free_operator_for(symbols, kind, &left_ty, &right_ty, env) {
            return match &sig.return_type {
                juxc_ast::ReturnType::Type(t) | juxc_ast::ReturnType::AsyncType(t) => ty_from_ref(t, env, symbols),
                juxc_ast::ReturnType::Void => Ty::Void,
            };
        }
    }
    // `q - p` over two pointers is the signed element count between them, a
    // `long` whatever the pointee (§L.6.2). The erased pointer types would
    // otherwise promote to the pointee: `int` for two `int*`, `Pt` for two
    // `Pt*`.
    if matches!(b.op, BinaryOp::Sub)
        && pointer_depth(&b.left, env, symbols) > 0
        && pointer_depth(&b.right, env, symbols) > 0
    {
        return Ty::Primitive(Primitive::Long);
    }
    // String concatenation is symmetric (`"v" + n` AND `n + "v"` are
    // both String, like Java) — the left-type rule below would call
    // `int + String` an int.
    if matches!(b.op, BinaryOp::Add)
        && (matches!(left_ty, Ty::String)
            || matches!(infer_expr(&b.right, env, symbols), Ty::String))
    {
        return Ty::String;
    }
    match b.op {
        // `<=>` (§A.4 level 11) always yields int: -1 / 0 / +1.
        // (A user `operator<=>` was already consulted above via the
        // operator-dispatch return lookup.)
        BinaryOp::Cmp => Ty::Primitive(Primitive::Int),
        BinaryOp::Eq
        | BinaryOp::NotEq
        | BinaryOp::RefEq
        | BinaryOp::RefNeq
        | BinaryOp::Lt
        | BinaryOp::Le
        | BinaryOp::Gt
        | BinaryOp::Ge
        | BinaryOp::In
        | BinaryOp::And
        | BinaryOp::Or => Ty::Primitive(Primitive::Bool),
        // Arithmetic / bitwise — Java-style numeric promotion of the two
        // operand types (a float operand wins; otherwise the wider integer,
        // with a same-width signed/unsigned tie going unsigned). This must
        // match the backend's operand coercion (`numeric_promote_target`) so a
        // `long / double` is `double` (not `long` → silent integer division),
        // and `int + long` is `long` (not `int` → a leaked `isize + i64`).
        BinaryOp::Add
        | BinaryOp::Sub
        | BinaryOp::Mul
        | BinaryOp::Div
        | BinaryOp::Rem
        | BinaryOp::BitOr
        | BinaryOp::BitXor
        | BinaryOp::BitAnd => {
            // An operator works on VALUES: a `T?` operand is E0418 (§7.10,
            // reported by the checker), and the result is what the operator
            // produces, never nullable. Keeping the `?` reported the same
            // mistake twice, as E0418 and again as a mismatch at the use.
            let left_ty = strip_nullable(left_ty);
            let right_ty = strip_nullable(infer_expr(&b.right, env, symbols));
            // A signed/unsigned pair with no common type is reported once, at
            // this operator (E0410); its result is unknown, so an enclosing
            // `a - b - c` does not report the same mistake again.
            if let (Ty::Primitive(l), Ty::Primitive(r)) = (&left_ty, &right_ty) {
                if !untyped_int_literal(&b.left)
                    && !untyped_int_literal(&b.right)
                    && crate::ty::promote_numeric(*l, *r) == crate::ty::NumericPromotion::NoCommonType
                {
                    return Ty::Unknown;
                }
            }
            numeric_operands_type(&b.left, &left_ty, &b.right, &right_ty)
                .map(Ty::Primitive)
                .unwrap_or(left_ty)
        }
        // Shift and the wrapping family (§S.2.1) preserve the LEFT operand's
        // type by construction (the right operand is only a shift/step count).
        BinaryOp::Shl
        | BinaryOp::Shr
        | BinaryOp::WrapAdd
        | BinaryOp::WrapSub
        | BinaryOp::WrapMul
        | BinaryOp::WrapShl
        | BinaryOp::WrapShr => strip_nullable(left_ty),
    }
}

/// `T` for a `T?`, anything else unchanged.
fn strip_nullable(ty: Ty) -> Ty {
    match ty {
        Ty::Nullable(inner) => *inner,
        other => other,
    }
}

/// The type two numeric operands produce (§S.2.6), or `None` when either is not
/// a numeric primitive or the two have no common type (the checker reports the
/// latter), so the caller keeps its left-type fallback.
///
/// An untyped literal takes the other operand's type (`x + 1` with `i32 x` is an
/// `i32`), which is also what Rust infers for the unsuffixed literal the backend
/// emits; everything else goes through [`crate::ty::promote_numeric`], the rule
/// the backend's operand casts follow.
/// How the value arms of a `? :` or a `switch` expression meet (§S.2.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArmsNumeric {
    /// Every arm is numeric and they meet in this type.
    Meet(Primitive),
    /// Two arms, a signed and an unsigned integer, that no one type holds:
    /// `E0410`, and a cast says which meaning is wanted.
    NoCommonType(Primitive, Primitive),
    /// An arm is not a number (or there is none): promotion does not apply.
    NotNumeric,
}

/// The type the numeric arms of a `? :` or a `switch` expression meet in, by
/// the binary numeric promotion of §S.2.6, applied arm by arm. An arm typed
/// `Unknown` (a `throw`, a value the checker could not type) takes no part.
/// An untyped literal arm adopts the others' type, as a literal operand does.
pub fn unify_numeric_arms(arms: &[(&Expr, Ty)]) -> ArmsNumeric {
    let mut acc: Option<(Primitive, bool)> = None;
    for (expr, ty) in arms {
        let p = match ty {
            Ty::Unknown => continue,
            Ty::Primitive(p) if !matches!(p, Primitive::Bool) => *p,
            _ => return ArmsNumeric::NotNumeric,
        };
        let literal = untyped_int_literal(expr) || untyped_float_literal(expr);
        acc = Some(match acc {
            None => (p, literal),
            // A literal so far adopts the typed arm's type.
            Some((_, true)) if !literal => (p, false),
            Some((a, al)) if literal || a == p => (a, al),
            Some((a, _)) => match crate::ty::promote_numeric(a, p) {
                crate::ty::NumericPromotion::To(t) => (t, false),
                crate::ty::NumericPromotion::NoCommonType => return ArmsNumeric::NoCommonType(a, p),
                crate::ty::NumericPromotion::NotNumeric => return ArmsNumeric::NotNumeric,
            },
        });
    }
    match acc {
        Some((p, _)) => ArmsNumeric::Meet(p),
        None => ArmsNumeric::NotNumeric,
    }
}

pub(crate) fn numeric_operands_type(left: &Expr, l: &Ty, right: &Expr, r: &Ty) -> Option<Primitive> {
    let (Ty::Primitive(lp), Ty::Primitive(rp)) = (l, r) else {
        return None;
    };
    let (lp, rp) = (*lp, *rp);
    let int_like = |p: Primitive| crate::ty::integer_bits(p).is_some();
    if untyped_int_literal(left) && int_like(rp) {
        return Some(rp);
    }
    if untyped_int_literal(right) && int_like(lp) {
        return Some(lp);
    }
    if untyped_float_literal(left) && crate::ty::is_float_primitive(rp) {
        return Some(rp);
    }
    if untyped_float_literal(right) && crate::ty::is_float_primitive(lp) {
        return Some(lp);
    }
    match crate::ty::promote_numeric(lp, rp) {
        crate::ty::NumericPromotion::To(p) => Some(p),
        _ => None,
    }
}

/// An integer literal written with no suffix (`1`, `-1`, `0xFF`), whose type is
/// the context's (§S.2.6).
pub fn untyped_int_literal(e: &Expr) -> bool {
    match e {
        Expr::Literal(Literal::Int(lit)) => lit.kind.is_none(),
        Expr::Unary(u) if u.op == UnaryOp::Neg => untyped_int_literal(&u.operand),
        _ => false,
    }
}

/// A floating-point literal written with no `f` suffix, which adopts either
/// float type.
pub fn untyped_float_literal(e: &Expr) -> bool {
    match e {
        Expr::Literal(Literal::Float(lit)) => lit.kind.is_none(),
        Expr::Unary(u) if u.op == UnaryOp::Neg => untyped_float_literal(&u.operand),
        _ => false,
    }
}

/// Map a [`BinaryOp`] to the [`OperatorKind`] that would override it,
/// if any. Returns `None` for ops that aren't user-overridable
/// (`&&`/`||`) or that auto-derive from another op (`!=` from `==`,
/// the four orderings from `<=>`). Phase-1 simplification: only the
/// primary form is dispatched — a user with only `<=>` declared
/// won't see operator-dispatch on `<`/`<=`/`>`/`>=` at the tycheck
/// level (the Rust trait layer covers that via PartialOrd's default
/// methods).
fn binary_op_to_kind(op: BinaryOp) -> Option<OperatorKind> {
    Some(match op {
        BinaryOp::Eq => OperatorKind::Eq,
        BinaryOp::Cmp => OperatorKind::Cmp,
        BinaryOp::Add => OperatorKind::Plus,
        BinaryOp::Sub => OperatorKind::Minus,
        BinaryOp::Mul => OperatorKind::Mul,
        BinaryOp::Div => OperatorKind::Div,
        BinaryOp::Rem => OperatorKind::Rem,
        BinaryOp::BitAnd => OperatorKind::BitAnd,
        BinaryOp::BitOr => OperatorKind::BitOr,
        BinaryOp::BitXor => OperatorKind::BitXor,
        BinaryOp::Shl => OperatorKind::Shl,
        BinaryOp::Shr => OperatorKind::Shr,
        _ => return None,
    })
}

/// If `receiver_ty` is a user class/record/enum AND has a non-deleted
/// declaration of `kind`, return its lowered declared return type.
/// Consults all three host kinds.
///
/// Substitution-aware: a class's `operator+(...) -> T` lowered against
/// `receiver_ty = Ty::User { generic_args: [Int] }` returns `Int`
/// rather than `Ty::Param("T")`. Mirrors the substitution Phase E
/// already does for method calls.
/// What picking among a type's member operators of one symbol by the right
/// operand found (JUX-OPERATORS-ADDENDUM §O.2.3).
pub(crate) enum OperatorPick {
    /// The type declares no operator of the symbol taking one operand (or
    /// only a deleted one): nothing to pick, the other paths decide.
    Single,
    /// Member `K` of the group takes the operand; its signature carries the
    /// return type, read through the receiver's type arguments.
    Member(usize, Ty),
    /// No member takes the operand. Carries each member's operand type, for
    /// the diagnostic.
    NoMatch(Vec<Ty>),
    /// Two members take it equally well: their operand types.
    Ambiguous(Ty, Ty),
}

/// The type of `left OP right` when `left` reaches `operator OP` through an
/// interface's operator contract (LANG-V1 §7.14.6): `left` is typed by an
/// interface that declares it (or extends one that does), or by a type
/// parameter one of whose bounds is such an interface. The parser added the
/// contract to the interface's methods under the operator's function name
/// (`__op_add`), so its return type is read from there, through the
/// interface's type arguments: `Addable<T>`'s `T operator+(T other)` is `T`
/// for a `T extends Addable<T>`.
pub(crate) fn interface_operator_return_type(
    left: &Ty,
    kind: OperatorKind,
    env: &TypeEnv,
    symbols: &SymbolTable,
) -> Option<Ty> {
    interface_operator_return_type_at(left, kind, env, symbols, 0)
}

/// [`interface_operator_return_type`], `depth` levels up an `extends`
/// chain. The bound keeps a cyclic chain (already an error) from recursing
/// without end.
fn interface_operator_return_type_at(
    left: &Ty,
    kind: OperatorKind,
    env: &TypeEnv,
    symbols: &SymbolTable,
    depth: usize,
) -> Option<Ty> {
    let method = kind.free_function_name()?;
    if depth > 32 {
        return None;
    }
    match left {
        Ty::Param(p) => env.generic_bounds.get(p)?.iter().find_map(|bound| {
            let bound_ty = ty_from_ref(bound, env, symbols);
            // A bound is a class or interface, never another parameter, but
            // `T extends U` must not loop either.
            (!matches!(bound_ty, Ty::Param(_)))
                .then(|| interface_operator_return_type_at(&bound_ty, kind, env, symbols, depth + 1))
                .flatten()
        }),
        Ty::User { name, generic_args } => {
            let iface = symbols.interfaces.get(name)?;
            if let Some(sig) = iface.methods.get(method) {
                let raw = return_type_in_class(&sig.return_type, name, symbols);
                return Some(substitute(&raw, &iface.generic_params, generic_args));
            }
            // An interface it extends, read through the `extends` arguments.
            iface.extends.iter().find_map(|parent| {
                let parent_ty = substitute(
                    &crate::ty::lower_member_type(parent, name, symbols),
                    &iface.generic_params,
                    generic_args,
                );
                interface_operator_return_type_at(&parent_ty, kind, env, symbols, depth + 1)
            })
        }
        _ => None,
    }
}

/// True when `receiver`'s type declares several operators of `kind`, one per
/// operand type (§O.2.3), so the right operand has a choice to make.
pub(crate) fn has_operator_overloads(receiver: &Ty, kind: OperatorKind, symbols: &SymbolTable) -> bool {
    let Ty::User { name, .. } = receiver else { return false };
    symbols.classes.get(name).is_some_and(|c| c.operator_overloads.contains_key(&kind))
        || symbols.records.get(name).is_some_and(|r| r.operator_overloads.contains_key(&kind))
        || symbols.enums.get(name).is_some_and(|e| e.operator_overloads.contains_key(&kind))
}

/// Pick the member operator `receiver OP right` calls when `receiver`'s type
/// declares several operators of `kind`, one per operand type (§O.2.3).
///
/// Scored the way a method overload is (§T.3): 2 when the operand's type IS
/// the parameter's, 1 when it is merely assignable, out when neither. The best
/// score wins, and a tie at the top is ambiguous. A lone declaration is a
/// group of one, so its operand is checked the same way.
pub(crate) fn pick_member_operator(receiver: &Ty, kind: OperatorKind, right: &Ty, symbols: &SymbolTable) -> OperatorPick {
    let Ty::User { name, generic_args } = receiver else {
        return OperatorPick::Single;
    };
    // The group, or a lone declaration read as a group of one: its operand
    // has to fit just the same, and the answer is member 0.
    let as_group = |groups: &std::collections::HashMap<OperatorKind, Vec<crate::symbol_table::OperatorSig>>,
                    ops: &std::collections::HashMap<OperatorKind, crate::symbol_table::OperatorSig>| {
        groups
            .get(&kind)
            .cloned()
            .or_else(|| ops.get(&kind).filter(|o| !o.is_deleted && o.params.len() == 1).map(|o| vec![o.clone()]))
    };
    let (group, generic_params): (Vec<crate::symbol_table::OperatorSig>, &[juxc_ast::TypeParam]) =
        if let Some(c) = symbols.classes.get(name) {
            match as_group(&c.operator_overloads, &c.operators) {
                Some(g) => (g, &c.generic_params),
                None => return OperatorPick::Single,
            }
        } else if let Some(r) = symbols.records.get(name) {
            match as_group(&r.operator_overloads, &r.operators) {
                Some(g) => (g, &r.generic_params),
                None => return OperatorPick::Single,
            }
        } else if let Some(e) = symbols.enums.get(name) {
            match as_group(&e.operator_overloads, &e.operators) {
                Some(g) => (g, &[]),
                None => return OperatorPick::Single,
            }
        } else {
            return OperatorPick::Single;
        };
    let operand = |sig: &crate::symbol_table::OperatorSig| -> Ty {
        sig.params
            .first()
            .map(|p| substitute(&crate::ty::lower_member_type(&p.ty, name, symbols), generic_params, generic_args))
            .unwrap_or(Ty::Unknown)
    };
    let mut best: Option<(i32, usize)> = None;
    let mut tied: Option<usize> = None;
    for (k, sig) in group.iter().enumerate() {
        let want = operand(sig);
        let score = if &want == right {
            2
        } else if crate::check::compatible(&want, right, symbols) {
            1
        } else {
            continue;
        };
        match best {
            Some((s, _)) if score < s => {}
            Some((s, _)) if score == s => tied = tied.or(Some(k)),
            _ => {
                best = Some((score, k));
                tied = None;
            }
        }
    }
    match (best, tied) {
        (Some((_, k)), None) => {
            let raw = return_type_in_class(&group[k].return_type, name, symbols);
            OperatorPick::Member(k, substitute(&raw, generic_params, generic_args))
        }
        (Some((_, a)), Some(b)) => OperatorPick::Ambiguous(operand(&group[a]), operand(&group[b])),
        (None, _) => OperatorPick::NoMatch(group.iter().map(operand).collect()),
    }
}

fn lookup_user_operator_return_type(
    receiver_ty: &Ty,
    kind: OperatorKind,
    _env: &TypeEnv,
    symbols: &SymbolTable,
) -> Option<Ty> {
    let Ty::User { name, generic_args } = receiver_ty else {
        return None;
    };

    // Class lookup first; then records; then enums.
    if let Some(class) = symbols.classes.get(name) {
        if let Some(op) = class.operators.get(&kind) {
            if !op.is_deleted {
                let raw = return_type_in_class(&op.return_type, name, symbols);
                return Some(substitute(&raw, &class.generic_params, generic_args));
            }
        }
    }
    if let Some(record) = symbols.records.get(name) {
        if let Some(op) = record.operators.get(&kind) {
            if !op.is_deleted {
                let raw = return_type_in_class(&op.return_type, name, symbols);
                return Some(substitute(&raw, &record.generic_params, generic_args));
            }
        }
    }
    if let Some(enum_sig) = symbols.enums.get(name) {
        if let Some(op) = enum_sig.operators.get(&kind) {
            if !op.is_deleted {
                // Enums don't carry generic params in the AST yet, so
                // no substitution applies.
                return Some(return_type_in_class(&op.return_type, name, symbols));
            }
        }
    }
    None
}

// ============================================================================
// Block / statement walker
// ============================================================================

/// Walk `block`'s statements and **declare any locals they introduce
/// into `env`**.
///
/// This is the side-effecting pass that lets Phase C infer expressions
/// containing variable references — without it, every name lookup
/// would miss.
///
/// The walker doesn't return a type. It calls [`infer_expr`] on
/// embedded expressions purely for the **walk** (so future side-
/// effecting variants of inference can hook in here without changing
/// the public API). The returned `Ty` is discarded.
pub fn infer_block(block: &Block, env: &mut TypeEnv, symbols: &SymbolTable) {
    for stmt in &block.statements {
        infer_stmt(stmt, env, symbols);
    }
}

/// Per-statement walker. Pushes/pops scopes around nested blocks so
/// loop-vars and pattern-bindings don't leak.
fn infer_stmt(stmt: &Stmt, env: &mut TypeEnv, symbols: &SymbolTable) {
    match stmt {
        // Resolved to its branch by the driver's cfg pass before this runs.
        Stmt::IfCfg(_) => {}
        Stmt::VarDecl(v) => {
            // Prefer the declared type when present; otherwise infer
            // from the initializer.
            let ty = if let Some(declared) = &v.ty {
                ty_from_ref(declared, env, symbols)
            } else if let Some(init) = &v.init {
                infer_expr(init, env, symbols)
            } else {
                Ty::Unknown
            };
            env.declare(&v.name.text, ty);
        }
        Stmt::ForEach(f) => {
            // The loop variable's type comes from the explicit
            // annotation if present, else from the iter's element
            // type. Then push a new scope (so the binding is
            // loop-local) and walk the body.
            let iter_ty = infer_expr(&f.iter, env, symbols);
            let var_ty = if let Some(declared) = &f.var_type {
                ty_from_ref(declared, env, symbols)
            } else {
                match iter_ty {
                    Ty::Array { element, .. } => *element,
                    // Range / non-array iter: stay Unknown until we
                    // have a real iterator protocol.
                    _ => Ty::Unknown,
                }
            };
            env.push_scope();
            env.declare(&f.var_name.text, var_ty);
            infer_block(&f.body, env, symbols);
            env.pop_scope();
        }
        Stmt::ForC(f) => {
            env.push_scope();
            if let Some(init) = f.init.as_deref() {
                infer_stmt(init, env, symbols);
            }
            if let Some(cond) = &f.cond {
                let _ = infer_expr(cond, env, symbols);
            }
            if let Some(upd) = f.update.as_deref() {
                infer_stmt(upd, env, symbols);
            }
            env.push_scope();
            infer_block(&f.body, env, symbols);
            env.pop_scope();
            env.pop_scope();
        }
        Stmt::If(if_stmt) => {
            // Evaluate the condition for its side effects (declares
            // nothing today, but keeps the walker total).
            let _ = infer_expr(&if_stmt.condition, env, symbols);
            env.push_scope();
            infer_block(&if_stmt.then_block, env, symbols);
            env.pop_scope();
            if let Some(else_branch) = &if_stmt.else_branch {
                infer_else_branch(else_branch, env, symbols);
            }
        }
        Stmt::While(w) => {
            let _ = infer_expr(&w.condition, env, symbols);
            env.push_scope();
            infer_block(&w.body, env, symbols);
            env.pop_scope();
        }
        Stmt::DoWhile(d) => {
            env.push_scope();
            infer_block(&d.body, env, symbols);
            env.pop_scope();
            let _ = infer_expr(&d.condition, env, symbols);
        }
        Stmt::Expr(e) => {
            let _ = infer_expr(e, env, symbols);
        }
        Stmt::Assign(a) => {
            let _ = infer_expr(&a.target, env, symbols);
            let _ = infer_expr(&a.value, env, symbols);
        }
        Stmt::Return(opt, _) => {
            if let Some(e) = opt {
                let _ = infer_expr(e, env, symbols);
            }
        }
        Stmt::SuperCall(args, _) => {
            for arg in args {
                let _ = infer_expr(arg, env, symbols);
            }
        }
        Stmt::Throw(e, _) | Stmt::Yield(e, _) => {
            let _ = infer_expr(e, env, symbols);
        }
        Stmt::Try(t) => {
            env.push_scope();
            infer_block(&t.body, env, symbols);
            env.pop_scope();
            for c in &t.catches {
                env.push_scope();
                let ty = ty_from_ref(&c.ty, env, symbols);
                env.declare(&c.name.text, ty);
                infer_block(&c.body, env, symbols);
                env.pop_scope();
            }
            if let Some(fin) = &t.finally {
                env.push_scope();
                infer_block(fin, env, symbols);
                env.pop_scope();
            }
        }
        Stmt::Block(b) | Stmt::Unsafe(b) => {
            env.push_scope();
            infer_block(b, env, symbols);
            env.pop_scope();
        }
        Stmt::Break(..) | Stmt::Continue(..) => {}
        Stmt::Labeled { stmt, .. } => infer_stmt(stmt, env, symbols),
    }
}

/// Recursive helper for `else if` chains. The terminal `else { … }`
/// pushes its own scope; an `else if` recurses through [`infer_stmt`]
/// machinery by handling the inline `IfStmt` directly.
fn infer_else_branch(branch: &ElseBranch, env: &mut TypeEnv, symbols: &SymbolTable) {
    match branch {
        ElseBranch::If(if_stmt) => {
            let _ = infer_expr(&if_stmt.condition, env, symbols);
            env.push_scope();
            infer_block(&if_stmt.then_block, env, symbols);
            env.pop_scope();
            if let Some(nested) = &if_stmt.else_branch {
                infer_else_branch(nested, env, symbols);
            }
        }
        ElseBranch::Block(block) => {
            env.push_scope();
            infer_block(block, env, symbols);
            env.pop_scope();
        }
    }
}

// ============================================================================
// Tests
// ============================================================================

/// The built-in range type a range expression is (MISSING-DEFS M.6.1).
pub fn range_type_name(inclusive: bool, stepped: bool) -> &'static str {
    match (stepped, inclusive) {
        (true, _) => "SteppedRange",
        (false, true) => "InclusiveRange",
        (false, false) => "ExclusiveRange",
    }
}

/// The type of a component read from a built-in range value (M.6.1):
/// `start` and `end` of an `ExclusiveRange<T>`, `start` and `endInclusive`
/// of an `InclusiveRange<T>`, `start`, `end` and `step` of a
/// `SteppedRange<T>` (`step` is an `int`, M.6.3). `None` for any other.
pub fn range_component_type(range: &str, element: &Ty, field: &str) -> Option<Ty> {
    match (range, field) {
        ("ExclusiveRange", "start" | "end")
        | ("InclusiveRange", "start" | "endInclusive")
        | ("SteppedRange", "start" | "end") => Some(element.clone()),
        ("SteppedRange", "step") => Some(Ty::Primitive(Primitive::Int)),
        _ => None,
    }
}

/// The result type of a §K.11 static built-in called on a primitive type name,
/// or `None` when `c` is not one.
/// A static call on a primitive type NAME that is not one of the §K.11
/// built-ins (`u32.from_str("12")`, `u32.from_str_radix("ff", 16)`,
/// `u32.from(b)`), rewritten as the same call on the class the scanned
/// `rust.std` stub declares the primitive's Rust surface on
/// (`rust.std.u32_methods`, `@RustPrimitive("u32")`), so the checker, the
/// type inference and the backend treat it as the static call of a foreign
/// class it is (sweep C3). `None` when the call is not of that shape, the
/// name is shadowed by a local (`shadowed`), or no stub declares the
/// primitive. The class may still not have the method: that is the caller's
/// question.
pub fn primitive_static_as_class_call(c: &CallExpr, symbols: &SymbolTable, shadowed: bool) -> Option<(CallExpr, &'static str)> {
    let Expr::Field(f) = c.callee.as_ref() else { return None };
    let Expr::Path(qn) = f.object.as_ref() else { return None };
    if qn.segments.len() != 1 || shadowed || primitive_static_call_type(c).is_some() {
        return None;
    }
    let prim = primitive_from_name(&qn.segments[0].text)?;
    let class = symbols.primitive_methods_class(prim.rust_name())?;
    let span = qn.span;
    let segments = class
        .split('.')
        .map(|s| juxc_ast::Ident { text: s.to_string(), span })
        .collect();
    let mut callee = f.clone();
    callee.object = Box::new(Expr::Path(juxc_ast::QualifiedName { segments, span }));
    Some((CallExpr { callee: Box::new(Expr::Field(callee)), ..c.clone() }, prim.rust_name()))
}

pub fn primitive_static_call_type(c: &CallExpr) -> Option<Ty> {
    let Expr::Field(f) = &*c.callee else { return None };
    let Expr::Path(qn) = &*f.object else { return None };
    if qn.segments.len() != 1 {
        return None;
    }
    let prim = primitive_from_name(&qn.segments[0].text)?;
    match (prim, f.field.text.as_str()) {
        (Primitive::Double | Primitive::F64 | Primitive::Float | Primitive::F32, "fromBits") => Some(Ty::Primitive(prim)),
        (Primitive::Char, "fromCodePoint") => Some(Ty::Primitive(Primitive::Char)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbol_table::build;
    use juxc_ast::{CompilationUnit, FnDecl, TopLevelDecl};
    use juxc_lex::lex;
    use juxc_parse::parse;
    use juxc_source::SourceFile;

    /// Drive lex → parse → symbol-table build for the given source.
    /// Returns the symbol table plus the parsed unit so tests can
    /// reach into the AST for expressions.
    fn build_table(src: &str) -> (SymbolTable, CompilationUnit) {
        let sf = SourceFile::new("test.jux", src);
        let lex_result = lex(&sf);
        assert!(
            lex_result.diagnostics.is_empty(),
            "lex: {:?}",
            lex_result.diagnostics
        );
        let parse_result = parse(&lex_result.tokens);
        assert!(
            parse_result.diagnostics.is_empty(),
            "parse: {:?}",
            parse_result.diagnostics,
        );
        let mut diags = Vec::new();
        let table = build(&parse_result.ast, &mut diags);
        assert!(diags.is_empty(), "symtab: {:?}", diags);
        (table, parse_result.ast)
    }

    /// Helper: pull the first top-level function's body out of a unit.
    fn first_fn_body(unit: &CompilationUnit) -> &Block {
        for item in &unit.items {
            if let TopLevelDecl::Function(FnDecl { body: Some(b), .. }) = item {
                return b;
            }
        }
        panic!("no top-level function with body");
    }

    /// Helper: pull a named top-level function's body out of a unit.
    fn fn_body_by_name<'a>(unit: &'a CompilationUnit, name: &str) -> &'a Block {
        for item in &unit.items {
            if let TopLevelDecl::Function(fn_decl) = item {
                if fn_decl.name.text == name {
                    return fn_decl.body.as_ref().expect("fn has body");
                }
            }
        }
        panic!("no top-level function named `{name}`");
    }

    /// Helper: return the initializer expression of the first VarDecl
    /// found in `block`.
    fn first_var_init(block: &Block) -> &Expr {
        for stmt in &block.statements {
            if let Stmt::VarDecl(v) = stmt {
                if let Some(init) = &v.init {
                    return init;
                }
            }
        }
        panic!("no var-decl with initializer in block");
    }

    /// `42` → `Primitive::Int`.
    #[test]
    fn int_literal_is_int() {
        let (table, unit) = build_table("public void main() { var x = 42; }");
        let init = first_var_init(first_fn_body(&unit));
        let env = TypeEnv::new();
        assert_eq!(
            infer_expr(init, &env, &table),
            Ty::Primitive(Primitive::Int)
        );
    }

    /// `1.5` → `Primitive::Double`.
    #[test]
    fn float_literal_is_double() {
        let (table, unit) = build_table("public void main() { var x = 1.5; }");
        let init = first_var_init(first_fn_body(&unit));
        let env = TypeEnv::new();
        assert_eq!(
            infer_expr(init, &env, &table),
            Ty::Primitive(Primitive::Double),
        );
    }

    /// `"hi"` → `Ty::String`.
    #[test]
    fn string_literal_is_string() {
        let (table, unit) = build_table(r#"public void main() { var x = "hi"; }"#);
        let init = first_var_init(first_fn_body(&unit));
        let env = TypeEnv::new();
        assert_eq!(infer_expr(init, &env, &table), Ty::String);
    }

    /// `true` → `Primitive::Bool`.
    #[test]
    fn bool_literal_is_bool() {
        let (table, unit) = build_table("public void main() { var x = true; }");
        let init = first_var_init(first_fn_body(&unit));
        let env = TypeEnv::new();
        assert_eq!(
            infer_expr(init, &env, &table),
            Ty::Primitive(Primitive::Bool),
        );
    }

    /// A var declared via the walker is resolvable by name.
    #[test]
    fn var_lookup_after_declaration() {
        let (table, unit) = build_table(
            r#"
            public void main() {
                var x = 42;
                var y = x;
            }
            "#,
        );
        let block = first_fn_body(&unit);
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        assert_eq!(env.lookup("x"), Some(&Ty::Primitive(Primitive::Int)));
        assert_eq!(env.lookup("y"), Some(&Ty::Primitive(Primitive::Int)));
    }

    /// A name that was never declared → Unknown.
    #[test]
    fn unknown_var_is_unknown() {
        use juxc_ast::QualifiedName;
        let table = SymbolTable::default();
        let env = TypeEnv::new();
        // Build a synthetic Path expression by hand.
        let qn = QualifiedName {
            segments: vec![juxc_ast::Ident {
                text: "nope".to_string(),
                span: juxc_source::Span::DUMMY,
            }],
            span: juxc_source::Span::DUMMY,
        };
        assert!(infer_expr(&Expr::Path(qn), &env, &table).is_unknown());
    }

    /// `new MyClass()` → `Ty::User { name: "MyClass" }`.
    #[test]
    fn new_object_is_user_type() {
        let (table, unit) = build_table(
            r#"
            public class MyClass {}
            public void main() {
                var x = new MyClass();
            }
            "#,
        );
        let block = first_fn_body(&unit);
        let init = first_var_init(block);
        let env = TypeEnv::new();
        let ty = infer_expr(init, &env, &table);
        match ty {
            Ty::User { name, generic_args } => {
                assert_eq!(name, "MyClass");
                assert!(generic_args.is_empty());
            }
            other => panic!("expected User type, got {other:?}"),
        }
    }

    /// `obj.x` where `x` is an `int` field → `Primitive::Int`.
    #[test]
    fn field_access_returns_field_type() {
        let (table, unit) = build_table(
            r#"
            public class Point {
                public int x;
                public int y;
            }
            public void main() {
                var p = new Point();
                var v = p.x;
            }
            "#,
        );
        let block = first_fn_body(&unit);
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        assert_eq!(env.lookup("v"), Some(&Ty::Primitive(Primitive::Int)));
    }

    /// `new int[]{1, 2, 3}` → `Array { element: Int, kind: Dynamic }`.
    #[test]
    fn array_literal_is_dynamic_array() {
        let (table, unit) = build_table(
            r#"
            public void main() {
                var xs = new int[]{1, 2, 3};
            }
            "#,
        );
        let init = first_var_init(first_fn_body(&unit));
        let env = TypeEnv::new();
        match infer_expr(init, &env, &table) {
            Ty::Array { element, kind } => {
                assert_eq!(*element, Ty::Primitive(Primitive::Int));
                assert_eq!(kind, ArrayKind::Dynamic);
            }
            other => panic!("expected Array, got {other:?}"),
        }
    }

    /// `arr[0]` → element type.
    #[test]
    fn index_into_array_returns_element() {
        let (table, unit) = build_table(
            r#"
            public void main() {
                var xs = new int[]{1, 2, 3};
                var e = xs[0];
            }
            "#,
        );
        let block = first_fn_body(&unit);
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        assert_eq!(env.lookup("e"), Some(&Ty::Primitive(Primitive::Int)));
    }

    /// `int[][] m` lowers to a nested `Array { element: Array { element: Int } }`,
    /// and indexing peels exactly one dimension per `[…]`:
    /// `m[i]` is `int[]`, `m[i][j]` is `int`.
    #[test]
    fn multi_dim_array_index_peels_one_dimension() {
        let (table, unit) = build_table(
            r#"
            public void main() {
                int[][] m;
                var row = m[0];
                var cell = m[0][1];
            }
            "#,
        );
        let block = first_fn_body(&unit);
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        // `m` itself: a 2-D nested array of int.
        let inner_int = Ty::Array {
            element: Box::new(Ty::Primitive(Primitive::Int)),
            kind: ArrayKind::Dynamic,
        };
        assert_eq!(
            env.lookup("m"),
            Some(&Ty::Array {
                element: Box::new(inner_int.clone()),
                kind: ArrayKind::Dynamic,
            }),
            "int[][] is a nested Array of Array of Int",
        );
        // `m[0]` peels one dim → `int[]`.
        assert_eq!(env.lookup("row"), Some(&inner_int), "m[0] is int[]");
        // `m[0][1]` peels both → scalar `int`.
        assert_eq!(
            env.lookup("cell"),
            Some(&Ty::Primitive(Primitive::Int)),
            "m[0][1] is int",
        );
    }

    /// `new int[3][4]` infers a 2-D nested array, one `Array` wrap per
    /// dimension (outer size + one inner size).
    #[test]
    fn new_multi_dim_array_infers_nested_array() {
        let (table, unit) = build_table(
            r#"
            public void main() {
                var g = new int[3][4];
            }
            "#,
        );
        let init = first_var_init(first_fn_body(&unit));
        let env = TypeEnv::new();
        match infer_expr(init, &env, &table) {
            Ty::Array { element, .. } => match *element {
                Ty::Array { element: inner, .. } => {
                    assert_eq!(*inner, Ty::Primitive(Primitive::Int));
                }
                other => panic!("expected inner Array, got {other:?}"),
            },
            other => panic!("expected outer Array, got {other:?}"),
        }
    }

    /// `sizeof(int)` → `Primitive::Uint` (LANG-V1 5.9.1).
    #[test]
    fn sizeof_is_uint() {
        let (table, unit) = build_table(
            r#"
            public void main() {
                var s = sizeof(int);
            }
            "#,
        );
        let init = first_var_init(first_fn_body(&unit));
        let env = TypeEnv::new();
        assert_eq!(
            infer_expr(init, &env, &table),
            Ty::Primitive(Primitive::Uint)
        );
    }

    /// `$"hi"` → `Ty::String`.
    #[test]
    fn interp_string_is_string() {
        let (table, unit) = build_table(
            r#"
            public void main() {
                var s = $"hi";
            }
            "#,
        );
        let init = first_var_init(first_fn_body(&unit));
        let env = TypeEnv::new();
        assert_eq!(infer_expr(init, &env, &table), Ty::String);
    }

    /// `this` inside a class context → `Ty::User { name: "Foo" }`.
    #[test]
    fn this_in_class_context() {
        let table = SymbolTable::default();
        let mut env = TypeEnv::new();
        env.set_class("Foo");
        let ty = infer_expr(&Expr::This(juxc_source::Span::DUMMY), &env, &table);
        match ty {
            Ty::User { name, .. } => assert_eq!(name, "Foo"),
            other => panic!("expected User, got {other:?}"),
        }
    }

    /// `1 < 2` → `Primitive::Bool`.
    #[test]
    fn binary_lt_is_bool() {
        let (table, unit) = build_table(
            r#"
            public void main() {
                var b = 1 < 2;
            }
            "#,
        );
        let init = first_var_init(first_fn_body(&unit));
        let env = TypeEnv::new();
        assert_eq!(
            infer_expr(init, &env, &table),
            Ty::Primitive(Primitive::Bool),
        );
    }

    /// `1 + 2` → `Primitive::Int` (left's type).
    #[test]
    fn binary_add_returns_left_type() {
        let (table, unit) = build_table(
            r#"
            public void main() {
                var n = 1 + 2;
            }
            "#,
        );
        let init = first_var_init(first_fn_body(&unit));
        let env = TypeEnv::new();
        assert_eq!(
            infer_expr(init, &env, &table),
            Ty::Primitive(Primitive::Int),
        );
    }

    /// `!true` → `Primitive::Bool`.
    #[test]
    fn unary_not_is_bool() {
        let (table, unit) = build_table(
            r#"
            public void main() {
                var b = !true;
            }
            "#,
        );
        let init = first_var_init(first_fn_body(&unit));
        let env = TypeEnv::new();
        assert_eq!(
            infer_expr(init, &env, &table),
            Ty::Primitive(Primitive::Bool),
        );
    }

    /// A top-level function call returns the declared return type.
    #[test]
    fn call_returns_function_return_type() {
        let (table, unit) = build_table(
            r#"
            public int helper() { return 1; }
            public void main() {
                var x = helper();
            }
            "#,
        );
        // Two top-level fns: pick `main`'s body directly so the var
        // we want to test lives inside it.
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        assert_eq!(env.lookup("x"), Some(&Ty::Primitive(Primitive::Int)));
    }

    /// Cast `value as long` → `Primitive::Long`.
    #[test]
    fn cast_returns_target_type() {
        let (table, unit) = build_table(
            r#"
            public void main() {
                var n = 1 as long;
            }
            "#,
        );
        let init = first_var_init(first_fn_body(&unit));
        let env = TypeEnv::new();
        assert_eq!(
            infer_expr(init, &env, &table),
            Ty::Primitive(Primitive::Long),
        );
    }

    /// Phase E.1 — a method declared on a superclass is reachable from
    /// the child receiver. `(new Dog()).getAge()` returns Animal's
    /// declared return type, not Unknown.
    #[test]
    fn inherited_method_resolves_in_infer() {
        let (table, unit) = build_table(
            r#"
            public class Animal {
                public int getAge() { return 0; }
            }
            public class Dog extends Animal {}
            public void main() {
                var d = new Dog();
                var n = d.getAge();
            }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        assert_eq!(env.lookup("n"), Some(&Ty::Primitive(Primitive::Int)));
    }

    /// Phase E.1 — a field declared on a superclass is reachable from
    /// the child receiver.
    #[test]
    fn inherited_field_resolves_in_infer() {
        let (table, unit) = build_table(
            r#"
            public class Animal { public int age; }
            public class Dog extends Animal {}
            public void main() {
                var d = new Dog();
                var n = d.age;
            }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        assert_eq!(env.lookup("n"), Some(&Ty::Primitive(Primitive::Int)));
    }

    /// Phase E.2 — field access on an instantiated generic class
    /// substitutes the type parameter for the receiver's argument.
    #[test]
    fn generic_field_substitutes_through_receiver() {
        let (table, unit) = build_table(
            r#"
            public class Box<T> { public T value; }
            public void main() {
                var b = new Box<int>();
                var v = b.value;
            }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        assert_eq!(env.lookup("v"), Some(&Ty::Primitive(Primitive::Int)));
    }

    /// Phase E.2 — method-return substitution through the receiver's
    /// generic args. `Box<int>::get() -> T` returns int.
    #[test]
    fn generic_method_return_substitutes_through_receiver() {
        let (table, unit) = build_table(
            r#"
            public class Box<T> {
                public T value;
                public T get() { return this.value; }
            }
            public void main() {
                var b = new Box<int>();
                var v = b.get();
            }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        assert_eq!(env.lookup("v"), Some(&Ty::Primitive(Primitive::Int)));
    }

    /// Operator-dispatch: `a + b` on a class whose `operator+` returns
    /// the class type produces that user type, not a primitive
    /// fallback. Substitution-aware: the user-declared `T` return
    /// gets substituted through the receiver's generic args.
    #[test]
    fn binary_plus_uses_operator_return_type() {
        let (table, unit) = build_table(
            r#"
            public class Money {
                public int cents;
                public Money(int cents) { this.cents = cents; }
                public Money operator+(Money other) { return new Money(0); }
            }
            public void main() {
                var a = new Money(10);
                var b = new Money(20);
                var c = a + b;
            }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        match env.lookup("c") {
            Some(Ty::User { name, .. }) => assert_eq!(name, "Money"),
            other => panic!("expected User(\"Money\"), got {other:?}"),
        }
    }

    /// Operator-dispatch with a custom return type: `operator+(Foo)
    /// -> Bar` returns `Bar`, not `Foo` (the LHS type the built-in
    /// fallback would pick).
    #[test]
    fn binary_plus_returns_user_declared_type() {
        let (table, unit) = build_table(
            r#"
            public class Bar {
                public Bar() {}
            }
            public class Foo {
                public Foo() {}
                public Bar operator+(Foo other) { return new Bar(); }
            }
            public void main() {
                var a = new Foo();
                var b = new Foo();
                var c = a + b;
            }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        match env.lookup("c") {
            Some(Ty::User { name, .. }) => assert_eq!(name, "Bar"),
            other => panic!("expected User(\"Bar\"), got {other:?}"),
        }
    }

    /// Deleted operator falls through to the built-in path — for a
    /// deleted `operator+`, `infer_binary` returns the LHS type the
    /// built-in rule would give. (At the use-site this gets flagged
    /// by E0935 in check_expr — see `check::tests`.)
    #[test]
    fn deleted_operator_falls_through_to_built_in() {
        let (table, unit) = build_table(
            r#"
            public class M {
                public int x;
                public M(int x) { this.x = x; }
                public M operator+(M other) = delete;
            }
            public void main() {
                var a = new M(1);
                var b = new M(2);
                var c = a + b;
            }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        // Built-in fallback for `+` is the LHS type.
        match env.lookup("c") {
            Some(Ty::User { name, .. }) => assert_eq!(name, "M"),
            other => panic!("expected User(\"M\"), got {other:?}"),
        }
    }

    /// Primitive `+` still goes through the built-in path — no
    /// operator dispatch when the LHS isn't a user type.
    #[test]
    fn primitive_plus_unchanged() {
        let (table, unit) = build_table(
            r#"
            public void main() {
                var x = 1 + 2;
            }
            "#,
        );
        let init = first_var_init(first_fn_body(&unit));
        let env = TypeEnv::new();
        assert_eq!(
            infer_expr(init, &env, &table),
            Ty::Primitive(Primitive::Int)
        );
    }

    /// Phase E.2 — a raw-type receiver (`new Box(...)` with no
    /// turbofish) leaves substitution off, so the field type stays as
    /// `Ty::Param("T")`. The wildcard rule in `compatible` then keeps
    /// downstream checks quiet.
    #[test]
    fn raw_generic_receiver_leaves_param_in_place() {
        let (table, unit) = build_table(
            r#"
            public class Box<T> { public T value; }
            public void main() {
                var b = new Box();
                var v = b.value;
            }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        match env.lookup("v") {
            Some(Ty::Param(name)) => assert_eq!(name, "T"),
            other => panic!("expected Ty::Param(\"T\"), got {other:?}"),
        }
    }

    // ============================================================================
    // Generic inference at call sites — spec §T.4
    // ============================================================================

    /// `identity(42)` should infer `T = int` and report the call's
    /// type as `int` rather than `Ty::Param("T")`.
    #[test]
    fn generic_fn_inferred_from_single_arg() {
        let (table, unit) = build_table(
            r#"
            public T identity<T>(T x) { return x; }
            public void main() { var v = identity(42); }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        assert_eq!(env.lookup("v"), Some(&Ty::Primitive(Primitive::Int)));
    }

    /// `pair_eq(1, "x")` — int vs String conflict on the same T.
    /// Phase 1 inference gives up cleanly: the return type stays
    /// `Ty::Param("T")`, which the `compatible` wildcard rule then
    /// keeps quiet at downstream use-sites. Phase D will refine
    /// this into an E04xx diagnostic at the call site once we have
    /// a join-lattice over Ty.
    #[test]
    fn generic_fn_conflicting_args_falls_back() {
        let (table, unit) = build_table(
            r#"
            public T pair_eq<T>(T a, T b) { return a; }
            public void main() { var v = pair_eq(1, "x"); }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        match env.lookup("v") {
            Some(Ty::Param(name)) => assert_eq!(name, "T"),
            other => panic!("expected Ty::Param(\"T\") on conflict, got {other:?}"),
        }
    }

    /// Non-generic functions are unaffected: the inference fast-path
    /// returns the raw lowered type.
    #[test]
    fn non_generic_fn_unaffected_by_inference() {
        let (table, unit) = build_table(
            r#"
            public int square(int x) { return x * x; }
            public void main() { var v = square(7); }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        assert_eq!(env.lookup("v"), Some(&Ty::Primitive(Primitive::Int)));
    }

    // Method-level generic inference (e.g. `class P { U pick<U>(U u) }`)
    // is wired in `append_method_generic_inference` in check.rs and in
    // `method_infer_return` here, but the class-member parser lookahead
    // doesn't yet recognize `name<T>(` as a method shape, so we can't
    // construct a syntactic test for it without first extending the
    // parser. That extension is queued behind the `class A<T>` work.

    /// `new Box(42)` should infer `Box<int>` from the constructor arg.
    #[test]
    fn generic_class_inferred_from_ctor_arg() {
        let (table, unit) = build_table(
            r#"
            public class Box<T> {
                public T value;
                public Box(T v) { this.value = v; }
            }
            public void main() { var b = new Box(42); }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        match env.lookup("b") {
            Some(Ty::User { name, generic_args }) => {
                assert_eq!(name, "Box");
                assert_eq!(generic_args, &vec![Ty::Primitive(Primitive::Int)]);
            }
            other => panic!("expected Ty::User Box<int>, got {other:?}"),
        }
    }

    /// Explicit turbofish overrides inference: `new Box<String>(42)`
    /// keeps the `String` arg (any rustc mismatch is caught downstream).
    #[test]
    fn explicit_turbofish_overrides_inference() {
        let (table, unit) = build_table(
            r#"
            public class Box<T> {
                public T value;
                public Box(T v) { this.value = v; }
            }
            public void main() { var b = new Box<String>(42); }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        match env.lookup("b") {
            Some(Ty::User { name, generic_args }) => {
                assert_eq!(name, "Box");
                assert_eq!(generic_args, &vec![Ty::String]);
            }
            other => panic!("expected Ty::User Box<String>, got {other:?}"),
        }
    }

    /// Records: `new Pair(1, "a")` against `record Pair<A, B>(A a, B b)`
    /// should infer `Pair<int, String>`.
    #[test]
    fn generic_record_inferred_from_components() {
        let (table, unit) = build_table(
            r#"
            public record Pair<A, B>(A a, B b) {}
            public void main() { var p = new Pair(1, "a"); }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        match env.lookup("p") {
            Some(Ty::User { name, generic_args }) => {
                assert_eq!(name, "Pair");
                assert_eq!(
                    generic_args,
                    &vec![Ty::Primitive(Primitive::Int), Ty::String],
                );
            }
            other => panic!("expected Ty::User Pair<int, String>, got {other:?}"),
        }
    }

    // ============================================================================
    // Cross-extends generic substitution
    // ============================================================================

    /// `class Dog extends Animal<int>` — a field `T value;` declared
    /// on `Animal<T>` should read as `int` when accessed through a
    /// `Dog` receiver.
    #[test]
    fn cross_extends_concrete_field_substitutes() {
        let (table, unit) = build_table(
            r#"
            public class Animal<T> {
                public T tag;
            }
            public class Dog extends Animal<int> {}
            public void main() {
                var d = new Dog();
                var t = d.tag;
            }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        assert_eq!(env.lookup("t"), Some(&Ty::Primitive(Primitive::Int)));
    }

    /// `class Dog extends Animal<int>` — calling an inherited
    /// `T speak()` should return `int` from the `Dog` receiver.
    #[test]
    fn cross_extends_concrete_method_return_substitutes() {
        let (table, unit) = build_table(
            r#"
            public class Animal<T> {
                public T tag;
                public T speak() { return this.tag; }
            }
            public class Dog extends Animal<int> {}
            public void main() {
                var d = new Dog();
                var t = d.speak();
            }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        assert_eq!(env.lookup("t"), Some(&Ty::Primitive(Primitive::Int)));
    }

    /// `class Sub<U> extends Sup<U>` — the chain forwards the
    /// receiver's `U` binding into the parent's `T` slot.
    #[test]
    fn cross_extends_forwarded_param_substitutes() {
        let (table, unit) = build_table(
            r#"
            public class Sup<T> {
                public T value;
            }
            public class Sub<U> extends Sup<U> {}
            public void main() {
                var s = new Sub<String>();
                var v = s.value;
            }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        assert_eq!(env.lookup("v"), Some(&Ty::String));
    }

    /// Two-hop chain: `C extends B<int>`, `B<T> extends A<T>`,
    /// `A<U> { U tag; }`. A `C` receiver's `tag` should be `int`.
    #[test]
    fn cross_extends_two_hop_substitutes() {
        let (table, unit) = build_table(
            r#"
            public class A<U> { public U tag; }
            public class B<T> extends A<T> {}
            public class C extends B<int> {}
            public void main() {
                var c = new C();
                var t = c.tag;
            }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        assert_eq!(env.lookup("t"), Some(&Ty::Primitive(Primitive::Int)));
    }

    /// Raw extends (`extends Animal`, no `<...>`) leaves the
    /// inherited field as `Ty::Param` — there's nothing to bind T to.
    #[test]
    fn cross_extends_raw_parent_leaves_param() {
        let (table, unit) = build_table(
            r#"
            public class Animal<T> { public T tag; }
            public class Dog extends Animal {}
            public void main() {
                var d = new Dog();
                var t = d.tag;
            }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        match env.lookup("t") {
            Some(Ty::Param(name)) => assert_eq!(name, "T"),
            other => panic!("expected Ty::Param(\"T\"), got {other:?}"),
        }
    }

    /// Non-generic classes are unaffected — `new Plain()` still yields
    /// a zero-arg `Ty::User`.
    #[test]
    fn non_generic_class_ctor_unaffected() {
        let (table, unit) = build_table(
            r#"
            public class Plain { public int x = 0; }
            public void main() { var p = new Plain(); }
            "#,
        );
        let block = fn_body_by_name(&unit, "main");
        let mut env = TypeEnv::new();
        infer_block(block, &mut env, &table);
        match env.lookup("p") {
            Some(Ty::User { name, generic_args }) => {
                assert_eq!(name, "Plain");
                assert!(generic_args.is_empty());
            }
            other => panic!("expected Ty::User Plain<>, got {other:?}"),
        }
    }
}

