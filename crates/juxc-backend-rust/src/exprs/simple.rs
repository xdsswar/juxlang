//! Small leaf-expression emitters — cast, range, prefix-unary.
//! Each is short enough on its own that grouping them keeps related
//! "operator-shaped but not arithmetic" lowerings near each other.

use juxc_lex::to_rust_ident;
use juxc_ast::{CastExpr, Expr, RangeExpr, UnaryExpr};

use crate::exprs::UNARY_PREC;
use crate::RustEmitter;

/// True when emitting `expr.as_ptr()` for a class `&obj` (§L.6.5) would need
/// `expr` wrapped in parens. Atoms and postfix shapes (a bare path, `this`, a
/// field access, a call, an index) bind tightly enough to take `.as_ptr()`
/// directly; composite shapes (a cast, a binary, etc.) need wrapping. Same
/// shape as `binary::receiver_needs_parens`, kept local per the established
/// per-module-copy convention for this tiny helper.
fn addr_receiver_needs_parens(e: &Expr) -> bool {
    !matches!(
        e,
        Expr::Path(_)
            | Expr::This(_)
            | Expr::Field(_)
            | Expr::Call(_)
            | Expr::Index(_)
    )
}

impl RustEmitter {
    /// Lower `value as Type` to Rust `value as type`.
    ///
    /// **Paren rules.** Rust's `as` binds tighter than every binary
    /// operator and looser than unary. So a binary operand of `as` must
    /// be parenthesized — `(a + b) as i64` not `a + b as i64`, since
    /// the latter would parse in Rust as `a + (b as i64)`. A range
    /// operand needs parens too (range is the loosest expression form
    /// in Rust). Everything else — unary, postfix, path, literal,
    /// another cast — emits naked.
    /// The bare class / interface name a downcast or type-test **source**
    /// expression evaluates to, robust to two failure modes the raw span-keyed
    /// `expr_types` lookup has: a `T?` nullable wrapper (peeled here) and a
    /// span collision from interpolated `${…}` re-parsing (falls back to the
    /// name-keyed `receiver_class_bare` / `local_types` path). Returns `None`
    /// when the source isn't a user type.
    pub(crate) fn cast_source_bare(&self, expr: &Expr) -> Option<String> {
        // For a bare place (`Path`/`this`/field/index), the NAME-keyed lookup
        // is immune to the span collisions that interpolated `${…}` re-parsing
        // causes — prefer it so `${d => …} ${a => …}` doesn't alias `d`'s type
        // to `a`'s.
        if matches!(
            expr,
            Expr::Path(_) | Expr::This(_) | Expr::Field(_) | Expr::Index(_)
        ) {
            if let Some(b) = self.receiver_class_bare(expr) {
                return Some(b);
            }
        }
        // Otherwise the span-keyed inferred type, peeling any `T?` wrapper.
        if let Some(ty) = self.expr_types.get(&crate::exprs::expr_span_of(expr)) {
            let mut t = ty;
            while let juxc_tycheck::Ty::Nullable(inner) = t {
                t = inner;
            }
            if let juxc_tycheck::Ty::User { name, .. } = t {
                return Some(name.rsplit('.').next().unwrap_or(name).to_string());
            }
        }
        self.receiver_class_bare(expr)
    }

    /// True when a value statically typed `bare` is a **trait object**
    /// (a polymorphic base or an interface) — i.e. it carries the
    /// `__jux_as_<T>` runtime-type hooks. Concrete classes don't.
    pub(crate) fn source_is_dyn(&self, bare: &str) -> bool {
        self.is_poly_base_class(bare)
            || self.lookup_interface_by_bare_or_fqn(bare).is_some()
    }

    pub(crate) fn emit_cast(&mut self, c: &CastExpr) {
        // `p as fn(A) -> R` and `f as void*` (Layout-ABI §L.6.4) reinterpret a
        // code address. `Option<unsafe extern "C" fn(..)>` has exactly the
        // layout of a nullable pointer, so the reinterpretation is a
        // `transmute` between two pointer-sized values, `null` to `None` and
        // back. Tycheck has already required `unsafe`.
        let from_fn_pointer = matches!(
            self.expr_types.get(&crate::exprs::expr_span_of(&c.value)),
            Some(juxc_tycheck::Ty::FnPtr { .. })
        );
        if c.ty.fn_pointer_shape().is_some() || from_fn_pointer {
            self.w.push_str("std::mem::transmute::<_, ");
            self.emit_type_as_rust(&c.ty);
            self.w.push_str(">(");
            self.emit_expr(&c.value);
            self.w.push(')');
            return;
        }
        // **`array as T*`** (Layout-ABI §L.6.3): the address of the first
        // element. A Jux array is a shared handle around its storage, so the
        // pointer comes from the storage itself; the guard is released at once
        // and the pointer stays valid while the array is alive (tycheck has
        // required a named array, E0521). A different element type is a plain
        // pointer reinterpretation, as in C.
        if c.ty.ptr_depth == 1 {
            if let Some(juxc_tycheck::Ty::Array { element, .. }) =
                self.expr_types.get(&crate::exprs::expr_span_of(&c.value)).cloned()
            {
                let pointee = c.ty.name.segments.last().map(|s| s.text.as_str()).unwrap_or("");
                let reinterpret = element.to_string() != pointee;
                if reinterpret {
                    self.w.push('(');
                }
                self.emit_expr(&c.value);
                self.w.push_str(".borrow_mut().as_mut_ptr()");
                if reinterpret {
                    self.w.push_str(" as ");
                    self.emit_type_as_rust(&c.ty);
                    self.w.push(')');
                }
                return;
            }
        }
        // **Reference cast between user types** (class / interface): an upcast
        // coerces into the target trait object, a downcast goes through the
        // runtime-type `__jux_as_<T>` hook (panicking `ClassCastException` on
        // failure), and a same-type cast is the identity. Only the numeric
        // `value as Type` path falls through to the bottom.
        let target_plain = c.ty.array_shape.is_none()
            && !c.ty.nullable
            && c.ty.ptr_depth == 0
            && c.ty.fn_shape.is_none();
        let target_bare = c.ty.name.segments.last().map(|s| s.text.clone());
        let target_is_user = target_plain
            && target_bare.as_deref().is_some_and(|t| {
                self.lookup_class_by_bare_or_fqn(t).is_some()
                    || self.lookup_interface_by_bare_or_fqn(t).is_some()
                    // A RECORD is a cast target too: it implements interfaces,
                    // and a sealed hierarchy of records is the ordinary way to
                    // write one. Without this, `value as JsonString` fell
                    // through to the numeric path and emitted a Rust `as`
                    // between an `Rc<dyn Value>` and a struct (E0605).
                    || self
                        .resolve_bare_type_fqn(t)
                        .is_some_and(|fqn| self.symbols.records.contains_key(&fqn))
            });
        if target_is_user {
            let t = target_bare.unwrap();
            let src_bare = self.cast_source_bare(&c.value);
            if let Some(s) = src_bare {
                if s == t {
                    // Identity cast — emit the value (share-clone a place).
                    self.emit_expr(&c.value);
                    if self.wrapper_value_needs_clone(&c.value) {
                        self.w.push_str(".clone()");
                    }
                    return;
                }
                if self.class_is_a(&s, &t) {
                    // Upcast (S IS-A T) — coerce into T's trait-object slot.
                    self.emit_expr_coerced_to_iface(&c.ty, &c.value);
                    return;
                }
                if self.source_is_dyn(&s) {
                    // Downcast (T IS-A S) or interface sidecast (a common
                    // subtype exists) — runtime-type hook; panics
                    // `ClassCastException` on a miss. The call names the trait
                    // declaring the hook (`hook_call`).
                    let mark = self.w.len();
                    self.emit_expr(&c.value);
                    let text = self.w.split_off_from(mark);
                    let call = self.hook_call(&s, &t, &Self::hook_recv(&c.value, &text));
                    self.w.push('(');
                    self.w.push_str(&call);
                    self.w.push_str(&crate::CLASS_CAST_RAISE_OPEN[2..]);
                    self.w.push_str(&t);
                    self.w.push_str(crate::CLASS_CAST_RAISE_CLOSE);
                    return;
                }
                // Concrete source that's neither identity nor an upcast — a
                // leaf can't narrow further, and tycheck (E0442) rejected
                // unrelated casts, so this is unreachable for valid programs.
                // Emit the value defensively rather than a broken hook call.
                self.emit_expr(&c.value);
                return;
            }
        }
        // `(char) intVal` — Rust only permits `u8 as char`, so a wider integer
        // (`int` is `isize`) would hit E0604. Route it through `char::from_u32`,
        // lossily mapping an out-of-range code unit to U+FFFD (a tolerant
        // narrowing). A `char`-typed source needs no conversion and falls
        // through to the identity-ish `as` path below.
        if target_plain
            && c.ty.name.segments.last().map(|s| s.text.as_str()) == Some("char")
        {
            let src_is_char = matches!(
                self.expr_types.get(&crate::exprs::expr_span_of(&c.value)),
                Some(juxc_tycheck::Ty::Primitive(juxc_tycheck::Primitive::Char))
            );
            if !src_is_char {
                self.w.push_str("char::from_u32((");
                self.emit_expr(&c.value);
                self.w.push_str(") as u32).unwrap_or('\u{FFFD}')");
                return;
            }
        }
        // Numeric / primitive cast — Rust `value as type`. The operand must be
        // parenthesized when it isn't a simple atom: a binary/range expression,
        // or a method call that hoists into a `{ … }` block (a bare block before
        // `as` is a parse error — see `call_emits_block`).
        let needs_paren = match &*c.value {
            Expr::Binary(_) | Expr::Range(_) => true,
            Expr::Call(call) => self.call_emits_block(call),
            _ => false,
        };
        if needs_paren {
            self.w.push('(');
        }
        self.emit_expr(&c.value);
        // **A literal that does not fit the target names its source type.**
        // Rust types `70000 as i16` by the TARGET and then refuses the literal
        // as out of range, so `(short) 70000` -- a truncation Java performs
        // happily -- did not compile. Spelling the literal `70000isize` makes
        // it an `int` being narrowed, which is what the Jux source says.
        // A NEGATED literal is the same case: `-1 as u32` (the spelled-out bit
        // reinterpretation §S.2.4 describes, e.g. Win32's `(DWORD)-1`) was
        // typed `u32` by Rust, which then refused to negate it.
        if !needs_paren {
            let literal = match &*c.value {
                Expr::Literal(juxc_ast::Literal::Int(lit)) => Some((lit, lit.value)),
                Expr::Unary(u) if u.op == juxc_ast::UnaryOp::Neg => match &*u.operand {
                    Expr::Literal(juxc_ast::Literal::Int(lit)) => Some((lit, lit.value.wrapping_neg())),
                    _ => None,
                },
                _ => None,
            };
            if let Some((lit, value)) = literal {
                if lit.kind.is_none() && self.cast_literal_needs_source_type(value, &c.ty) {
                    self.w.push_str("isize");
                }
            }
        }
        if needs_paren {
            self.w.push(')');
        }
        self.w.push_str(" as ");
        self.emit_type_as_rust(&c.ty);
    }

    /// True when `value` does not fit the integer type `ty` names, so the
    /// literal has to carry its own (wider) type into the cast.
    ///
    /// A literal that fits needs nothing -- `(long) 5` stays `5 as i64` --
    /// which keeps the annotation off the overwhelming majority of casts.
    fn cast_literal_needs_source_type(&self, value: i64, ty: &juxc_ast::TypeRef) -> bool {
        if ty.array_shape.is_some() || ty.nullable || ty.ptr_depth > 0 {
            return false;
        }
        let Some(seg) = ty.name.segments.last() else { return false };
        let (lo, hi): (i64, i64) = match seg.text.as_str() {
            "byte" | "i8" => (i8::MIN as i64, i8::MAX as i64),
            "ubyte" | "u8" => (0, u8::MAX as i64),
            "short" | "i16" => (i16::MIN as i64, i16::MAX as i64),
            "ushort" | "u16" => (0, u16::MAX as i64),
            "i32" => (i32::MIN as i64, i32::MAX as i64),
            "u32" => (0, u32::MAX as i64),
            // `int`/`long` and their unsigned twins are pointer- or 64-bit
            // wide, and an `i64` literal always fits; a negative one into an
            // unsigned type is a deliberate wrap, which `as` performs.
            "uint" | "ulong" | "u64" | "usize" => return value < 0,
            _ => return false,
        };
        value < lo || value > hi
    }

    /// Lower the **bare boolean** type-test `x => T` (the binder form in an
    /// `if` condition is handled in `emit_if`). For a value statically typed as
    /// a trait object (a polymorphic base or interface) the test is the runtime
    /// hook `x.__jux_as_T().is_some()`. For a concrete value the runtime type
    /// is known at compile time, so the result is a constant `true`/`false` —
    /// emitted inside a block that still evaluates the operand for its side
    /// effects.
    pub(crate) fn emit_type_test(&mut self, t: &juxc_ast::TypeTestExpr) {
        if self.expr_is_any(&t.value) {
            self.emit_any_type_test(t);
            return;
        }
        let target = t
            .ty
            .name
            .segments
            .last()
            .map(|s| s.text.clone())
            .unwrap_or_default();
        let src = self.cast_source_bare(&t.value);
        // An identity test (`z => Animal` where `z` is already `Animal`) is
        // always true — there is no `__jux_as_<Self>` hook (subtypes only), so
        // it must NOT take the dyn-hook path; the concrete branch below folds it
        // to a constant `true` via `class_is_a`.
        // An upcast (`r => Named` where `r` is a `Rect` that implements it)
        // is settled statically too: the hooks cover subtypes only.
        let src_is_dyn = src.as_deref().is_some_and(|s| self.source_is_dyn(s) && !self.class_is_a(s, &target));
        // **`null` is an instance of nothing** (JUX-LANG-V1 §7.12). A nullable
        // value is an `Option`: `None` answers false, and `Some` answers the
        // test of the value inside it.
        if self.expression_is_already_nullable(&t.value) {
            self.w.push_str("(match &(");
            self.emit_expr(&t.value);
            self.w.push_str(") { Some(__jux_tt) => ");
            if src_is_dyn {
                let call = self.hook_call(src.as_deref().unwrap_or_default(), &target, "&**__jux_tt");
                self.w.push_str(&call);
                self.w.push_str(".is_some()");
            } else {
                let result = src.as_deref().is_some_and(|s| self.class_is_a(s, &target));
                self.w.push_str(if result { "{ let _ = __jux_tt; true }" } else { "{ let _ = __jux_tt; false }" });
            }
            self.w.push_str(", None => false })");
            return;
        }
        if src_is_dyn {
            let mark = self.w.len();
            self.emit_expr(&t.value);
            let text = self.w.split_off_from(mark);
            let call = self.hook_call(src.as_deref().unwrap_or_default(), &target, &Self::hook_recv(&t.value, &text));
            self.w.push('(');
            self.w.push_str(&call);
            self.w.push_str(".is_some())");
        } else {
            // Concrete (or unknown) source — runtime type is statically known.
            // The block is **parenthesized** so it's an expression in every
            // position (binary operand, `return`, …), not a statement.
            let result = src
                .as_deref()
                .map(|s| self.class_is_a(s, &target))
                .unwrap_or(false);
            self.w.push_str("({ let _ = &(");
            self.emit_expr(&t.value);
            self.w.push_str("); ");
            self.w.push_str(if result { "true" } else { "false" });
            self.w.push_str(" })");
        }
    }

    /// Lower a range expression. Jux and Rust use the same tokens with
    /// the same meanings: `a..b` is half-open, `a..=b` is inclusive.
    /// No parens around operands — they're already at additive
    /// precedence (tighter than range), so they emit naked.
    pub(crate) fn emit_range(&mut self, r: &RangeExpr) {
        // `a..b` on a user type calls its `operator..` (§O.2.4).
        if let Some(kind) = self.user_range_operator(r) {
            self.emit_operator_call(&r.start, crate::decls::synthetic_op_method_name(kind), kind, 0, &r.end);
            return;
        }
        // `a..b step s` outside a for-each head is a `SteppedRange` value
        // (M.6.1): the prelude's iterator, which checks the step itself.
        if let Some(step) = &r.step {
            self.w.push_str("crate::JuxStepped::new(");
            self.emit_expr(&r.start);
            self.w.push_str(", ");
            self.emit_expr(&r.end);
            self.w.push_str(", (");
            self.emit_expr(step);
            self.w.push_str(") as i64, ");
            self.w.push_str(if r.inclusive { "true" } else { "false" });
            self.w.push(')');
            return;
        }
        self.emit_expr(&r.start);
        if r.inclusive {
            self.w.push_str("..=");
        } else {
            self.w.push_str("..");
        }
        self.emit_expr(&r.end);
    }

    /// The operator `r` dispatches to, when its start is a user type that
    /// declares `operator..` (or `operator..=` for an inclusive range).
    pub(crate) fn user_range_operator(&self, r: &RangeExpr) -> Option<juxc_ast::OperatorKind> {
        let kind = if r.inclusive {
            juxc_ast::OperatorKind::RangeInclusive
        } else {
            juxc_ast::OperatorKind::Range
        };
        self.expr_declares_operator(&r.start, kind).then_some(kind)
    }

    /// Lower a prefix unary expression. The operator text comes from
    /// [`UnaryOp::as_rust_str`]; the operand is wrapped in parens only
    /// if its precedence would otherwise change the grouping.
    ///
    /// Concretely, since every binary operator we model binds **looser**
    /// than unary (§A.4 levels 6–11 vs level 18), any `Binary` operand
    /// needs parens (`-(x + y)` rather than `-x + y`). Atomic and postfix
    /// operands don't.
    pub(crate) fn emit_unary(&mut self, u: &UnaryExpr) {
        if matches!(u.op, juxc_ast::UnaryOp::AddrOf) {
            // `&obj` on a CLASS object (§L.6.5). A class lowers to
            // `Rc<RefCell<C>>`, so the address we want is the INNER value's,
            // not the handle's. `RefCell::as_ptr` (reached through `Rc`'s
            // `Deref`) returns that `*mut C` without taking a runtime borrow
            // or touching the refcount — a borrowing, non-owning pointer,
            // which is exactly the spec semantics. A value-typed `&local`
            // falls through to the place-pointer macro below.
            if self.expr_is_class_instance(&u.operand) {
                // The class newtype is `C(Rc<RefCell<C_Inner>>)`, so the
                // handle's `Rc` is field `.0`; `.as_ptr()` on the `RefCell`
                // it derefs to yields `*mut C_Inner` — a pointer to the inner
                // data, matching the `C*` → `*mut C_Inner` type lowering.
                let needs_parens = addr_receiver_needs_parens(&u.operand);
                if needs_parens {
                    self.w.push('(');
                }
                self.emit_expr(&u.operand);
                if needs_parens {
                    self.w.push(')');
                }
                self.w.push_str(".0.as_ptr()");
                return;
            }
            // `&xs[i]` into an array or collection handle: the address of the
            // element inside the shared buffer, reached through the cell's own
            // pointer (`RefCell::as_ptr`) and so without a borrow guard at all,
            // the same way `&obj` reaches an object (§L.6.5). A guard was the
            // bug twice over: `addr_of_mut!(xs.borrow_mut()[i])` in a `let`
            // lived to the end of the BLOCK, and `xs.borrow_mut()...` in an
            // argument lived to the end of the STATEMENT, so
            // `qsort(&xs[0], xs.length, …)` panicked with "already mutably
            // borrowed" while reading the length it was passing.
            if let Expr::Index(ix) = &*u.operand {
                if self.expr_is_collection_handle(&ix.array) && !self.expr_is_raw_pointer(&ix.array) {
                    let prev_lvalue = std::mem::take(&mut self.emitting_lvalue);
                    self.w.push_str("(*");
                    self.emit_pointer_receiver(&ix.array);
                    self.emitting_lvalue = prev_lvalue;
                    self.w.push_str(".as_ptr()).as_mut_ptr().offset(");
                    self.emit_pointer_step(&ix.index);
                    self.w.push(')');
                    return;
                }
            }
            // `&x` (address-of) on a value place lowers to a raw-pointer
            // macro, not a prefix token: `core::ptr::addr_of_mut!(x)` yields
            // a `*mut T` (a Rust reference `&x` is a different type). The
            // operand is a place, so it's emitted verbatim inside the macro.
            self.w.push_str("core::ptr::addr_of_mut!(");
            // The operand is a PLACE being addressed mutably, not a value
            // being read. That distinction matters for a collection or array
            // element: reading `xs[0]` goes through `xs.borrow()`, and taking
            // a `*mut` into an immutable guard does not compile (rustc
            // E0596). The lvalue flag is what tells the index emitter to take
            // `borrow_mut()` instead -- the same flag an assignment target
            // sets, for the same reason.
            //
            // The guard is a temporary of the ENCLOSING STATEMENT, so it
            // outlives the call the pointer is passed to and drops after it
            // returns. That is exactly the window a C function may use the
            // pointer in.
            let prev_lvalue = self.emitting_lvalue;
            self.emitting_lvalue = true;
            let prev_raw = std::mem::replace(&mut self.emitting_raw_place, true);
            self.emit_expr(&u.operand);
            self.emitting_raw_place = prev_raw;
            self.emitting_lvalue = prev_lvalue;
            self.w.push(')');
            return;
        }
        // Unary `-` overload (§O.2.4): `-obj` on a type declaring
        // `operator-()` dispatches to its `__op_neg` method.
        if matches!(u.op, juxc_ast::UnaryOp::Neg)
            && self.expr_declares_operator(&u.operand, juxc_ast::OperatorKind::Neg)
        {
            self.emit_expr_with_parent_prec(&u.operand, u8::MAX, false);
            self.w.push_str(".__op_neg()");
            return;
        }
        // `~obj` the same way: Rust's `Not` takes its operand by value, so
        // `!b` moved the object and the next read of `b` did not compile.
        if matches!(u.op, juxc_ast::UnaryOp::BitNot)
            && self.expr_declares_operator(&u.operand, juxc_ast::OperatorKind::BitNot)
        {
            self.emit_expr_with_parent_prec(&u.operand, u8::MAX, false);
            self.w.push_str(".__op_not()");
            return;
        }
        self.w.push_str(u.op.as_rust_str());
        // Unary precedence is higher than any binary; reusing
        // emit_expr_with_parent_prec at UNARY_PREC gives the right
        // wrapping for free.
        self.emit_expr_with_parent_prec(&u.operand, UNARY_PREC, /*right=*/ false);
    }

    /// Lower an expression-position `++place` / `place++` (§A `incdec`,
    /// value form) to a value-returning Rust block.
    ///
    /// Rust has no `++`/`--`, so we synthesize a block that:
    ///   1. hoists any **side-effecting** sub-part of the place (an
    ///      index expression, or a non-trivial index/field receiver)
    ///      into a `let` temp so the place is evaluated EXACTLY ONCE
    ///      (`arr[next()]++` runs `next()` a single time);
    ///   2. performs the `+= 1` / `-= 1` mutation by REUSING the full
    ///      statement-level assignment machinery ([`Self::emit_assign`])
    ///      against the rewritten (already-hoisted) place — so wrapper-
    ///      class `.0.borrow_mut()`, `ref` cells, mutable statics, and
    ///      `operator[]=` places all stay correct without re-deriving
    ///      that logic here;
    ///   3. yields the right value: the **postfix** form caches the OLD
    ///      value in `let __jux_t` before the mutation and returns it;
    ///      the **prefix** form mutates first, then re-reads the place
    ///      (the NEW value).
    ///
    /// Shapes produced (decrement is identical with `- 1`):
    /// ```text
    /// x++       -> { let __jux_t = x; x += 1; __jux_t }
    /// ++x       -> { x += 1; x }
    /// a[i]++    -> { let __jux_i = i; let __jux_t = a[__jux_i]; a[__jux_i] += 1; __jux_t }
    /// ++a[i]    -> { let __jux_i = i; a[__jux_i] += 1; a[__jux_i] }
    /// o.f++     -> { let __jux_t = o.f; o.f += 1; __jux_t }   (o hoisted if non-trivial)
    /// ```
    ///
    /// The whole thing is a single Rust block expression — already a
    /// primary, so it needs no extra parens even in a format argument
    /// (`$"${x++}"`) or as a call argument.
    pub(crate) fn emit_incdec_value(&mut self, i: &juxc_ast::IncDecExpr) {
        // Build the rewritten place (with side-effecting parts replaced
        // by references to hoisted temps) and the list of `let` bindings
        // those temps need. `hoists` is emitted first inside the block.
        let mut hoists: Vec<(String, juxc_ast::Expr)> = Vec::new();
        let target = self.hoist_incdec_place(&i.target, &mut hoists);

        // The step operator + amount: `+= 1` / `-= 1`. We reuse
        // `emit_assign` with a compound op so every place shape is
        // handled by the existing, battle-tested store path.
        let one = juxc_ast::Expr::Literal(juxc_ast::Literal::Int(juxc_ast::IntLit {
            value: 1,
            kind: None,
            radix: juxc_ast::IntRadix::Decimal,
            digit_width: 1,
        }));
        let step = juxc_ast::AssignStmt {
            target: target.clone(),
            op: Some(if i.is_inc {
                juxc_ast::BinaryOp::Add
            } else {
                juxc_ast::BinaryOp::Sub
            }),
            value: one,
            span: i.span,
        };

        // The block reads a place value verbatim — never as a format
        // argument (`&` / borrow context would be wrong for the numeric
        // copy we want), so clear the flag while emitting the body and
        // restore it after.
        let prev_fmt = self.emitting_format_arg;
        self.emitting_format_arg = false;

        self.w.push_str("{ ");
        // 1. Hoist side-effecting sub-parts into temps (single-eval).
        for (name, expr) in &hoists {
            self.w.push_str("let ");
            self.w.push_str(&to_rust_ident(name));
            self.w.push_str(" = ");
            self.emit_expr(expr);
            self.w.push_str("; ");
        }
        if i.is_prefix {
            // Prefix: mutate first, then yield the NEW value.
            self.emit_assign(&step); // emits `<place> += 1;\n`
            self.w.push(' ');
            self.emit_expr(&target);
        } else {
            // Postfix: cache the OLD value, mutate, then yield the cache.
            self.w.push_str("let __jux_t = ");
            self.emit_expr(&target);
            self.w.push_str("; ");
            self.emit_assign(&step);
            self.w.push_str(" __jux_t");
        }
        self.w.push_str(" }");

        self.emitting_format_arg = prev_fmt;
    }

    /// Rewrite an inc/dec place so it can be evaluated more than once
    /// (read THEN write) without re-running any side effects, by hoisting
    /// the side-effecting sub-parts into `let` temps.
    ///
    /// - **Name** (`x`) — no sub-parts, returned unchanged.
    /// - **Index** (`a[idx]`) — the index `idx` is ALWAYS hoisted to
    ///   `__jux_i` (it's read on both the load and the store), and a
    ///   non-trivial array receiver is hoisted too.
    /// - **Field** (`o.f`) — a non-trivial receiver `o` is hoisted.
    ///
    /// "Trivial" = a bare name or a `this`/`super` receiver: re-emitting
    /// it is free and side-effect-free, so it stays inline for readable
    /// output. Each hoisted sub-part is pushed onto `hoists` as
    /// `(temp_name, original_expr)` for the caller to emit as a `let`.
    fn hoist_incdec_place(
        &self,
        place: &juxc_ast::Expr,
        hoists: &mut Vec<(String, juxc_ast::Expr)>,
    ) -> juxc_ast::Expr {
        match place {
            // Index place: hoist the index (read+written), plus a
            // non-trivial receiver. `__jux_i` shadows safely inside this
            // block; nested inc/dec each get their own block scope.
            juxc_ast::Expr::Index(ix) => {
                let array = if Self::incdec_trivial_receiver(&ix.array) {
                    (*ix.array).clone()
                } else {
                    let name = "__jux_recv".to_string();
                    hoists.push((name.clone(), (*ix.array).clone()));
                    Self::incdec_temp_path(&name, ix.span)
                };
                let idx_name = "__jux_i".to_string();
                hoists.push((idx_name.clone(), (*ix.index).clone()));
                let index = Self::incdec_temp_path(&idx_name, ix.span);
                juxc_ast::Expr::Index(juxc_ast::IndexExpr {
                    array: Box::new(array),
                    index: Box::new(index),
                    span: ix.span,
                })
            }
            // Field place: hoist a non-trivial receiver.
            juxc_ast::Expr::Field(f) => {
                if Self::incdec_trivial_receiver(&f.object) {
                    place.clone()
                } else {
                    let name = "__jux_recv".to_string();
                    hoists.push((name.clone(), (*f.object).clone()));
                    juxc_ast::Expr::Field(juxc_ast::FieldExpr {
                        object: Box::new(Self::incdec_temp_path(&name, f.span)),
                        field: f.field.clone(),
                        safe: f.safe,
                        span: f.span,
                    })
                }
            }
            // Bare name (or any other place the parser admitted) — no
            // sub-parts to hoist; emit it in place.
            other => other.clone(),
        }
    }

    /// True when a place receiver is side-effect-free AND free to
    /// re-emit: a single-segment name, `this`, or `super`. Anything else
    /// (a call, an index, a chained field) gets hoisted.
    fn incdec_trivial_receiver(e: &juxc_ast::Expr) -> bool {
        matches!(e, juxc_ast::Expr::Path(_) | juxc_ast::Expr::This(_) | juxc_ast::Expr::Super(_))
    }

    /// Build a synthetic single-segment [`juxc_ast::Expr::Path`] naming a
    /// hoist temp (e.g. `__jux_i`). The span is cosmetic — these nodes
    /// never reach a diagnostic.
    fn incdec_temp_path(name: &str, span: juxc_source::Span) -> juxc_ast::Expr {
        juxc_ast::Expr::Path(juxc_ast::QualifiedName {
            segments: vec![juxc_ast::Ident {
                text: name.to_string(),
                span,
            }],
            span,
        })
    }
}
