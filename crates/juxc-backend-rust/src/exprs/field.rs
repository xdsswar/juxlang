//! Field-access emission — `obj.field` reads, with the auto-`.clone()`
//! and `.length` special cases, plus the supporting type-lookup that
//! decides when a clone is needed.

use juxc_ast::{Expr, FieldExpr};
use juxc_tycheck::Ty;

use crate::exprs::{expr_span_of, ty_kind_from_ref_with_params};

/// One side of an identity comparison; see [`RustEmitter::identity_operand`].
pub(crate) struct IdentityOperand {
    /// The class or interface name, bare.
    pub(crate) name: String,
    /// The value is a `Rc<dyn …>` rather than the class's own handle.
    pub(crate) is_dyn: bool,
    /// The class or an ancestor declares `==`, `<=>` or `hash`.
    pub(crate) declares_equality: bool,
}
use crate::RustEmitter;
use juxc_lex::to_rust_ident;

impl RustEmitter {
    /// `Type.x` where `Type` is a class that inherits the static field `x`
    /// rather than declaring it, rewritten to name the declaring class:
    /// `Sub.count` is `Base.count` (statics are inherited the Java way).
    /// `None` for every other field expression.
    pub(crate) fn rehome_inherited_static(&self, f: &FieldExpr) -> Option<FieldExpr> {
        let Expr::Path(qn) = &*f.object else { return None };
        let class_fqn = self.path_resolves_to_class_in_emit(qn)?;
        let owner = self.inherited_static_owner(&class_fqn, &f.field.text, true)?;
        let segments = owner
            .split('.')
            .map(|seg| juxc_ast::Ident { text: seg.to_string(), span: qn.span })
            .collect();
        Some(FieldExpr {
            object: Box::new(Expr::Path(juxc_ast::QualifiedName { segments, span: qn.span })),
            ..f.clone()
        })
    }

    pub(crate) fn emit_field(&mut self, f: &FieldExpr) {
        // `Sub.count` naming the static `Base` declares is `Base.count`.
        if let Some(rehomed) = self.rehome_inherited_static(f) {
            self.emit_field(&rehomed);
            return;
        }
        // A range value's components (MISSING-DEFS §M.6.1). An exclusive
        // range and a stepped one carry public fields; Rust's inclusive range
        // reaches its bounds through accessors.
        if let Some(juxc_tycheck::Ty::User { name, .. }) = self.receiver_ty_of(&f.object) {
            let access = match (name.as_str(), f.field.text.as_str()) {
                ("ExclusiveRange", "start" | "end") | ("SteppedRange", "start" | "end" | "step") => {
                    Some((false, f.field.text.clone()))
                }
                ("InclusiveRange", "start") => Some((true, "start".to_string())),
                ("InclusiveRange", "endInclusive") => Some((true, "end".to_string())),
                _ => None,
            };
            if let Some((through_method, rust)) = access {
                self.w.push('(');
                if through_method {
                    self.w.push('*');
                }
                self.emit_expr_with_parent_prec(&f.object, u8::MAX, false);
                self.w.push('.');
                self.w.push_str(&rust);
                if through_method {
                    self.w.push_str("()");
                }
                if name == "SteppedRange" && rust == "step" {
                    self.w.push_str(" as isize");
                }
                self.w.push(')');
                return;
            }
        }
        // A foreign TUPLE struct's `_N` is Rust's positional `.N` (Bindgen
        // G.3.7), on every path a field is read or written through.
        if !f.safe && !self.emitting_call_callee {
            if let Some(index) = self.foreign_tuple_field(&f.object, &f.field.text) {
                let place = self.emitting_lvalue || self.emitting_out_place;
                self.w.push('(');
                self.emit_expr_with_parent_prec(&f.object, u8::MAX, false);
                self.w.push_str(").");
                self.w.push_str(&index);
                let copy = matches!(
                    self.expr_types.get(&f.span),
                    Some(juxc_tycheck::Ty::Primitive(_))
                );
                if !place && !copy {
                    self.w.push_str(".clone()");
                }
                return;
            }
        }
        // A Java-style enum's per-variant field (JUX-LANG-V1 §7.7.4): the
        // values live in the enum's table, one row per variant, reached
        // through its `__field` accessor. `Planet.Earth.mass` and `this.mass`
        // alike read `...__field(|f| f.mass)`.
        if !f.safe && !self.emitting_call_callee {
            if let Some(ty) = self.enum_field_type(&f.object, &f.field.text) {
                self.emit_expr(&f.object);
                self.w.push_str(".__field(|f| f.");
                self.w.push_str(&to_rust_ident(&f.field.text));
                if !crate::analysis::field_supports_copy(&ty) {
                    self.w.push_str(".clone()");
                }
                self.w.push(')');
                return;
            }
        }
        // `this.field` inside a constructor's `__self` builder, for a field an
        // ancestor declares: the builder holds the class's `_Inner` struct,
        // and an inherited field lives in its `__parent` slot (one level per
        // `extends`). `__self.code` named a field `Kid_Inner` does not have.
        if matches!(&*f.object, Expr::This(_)) && self.this_alias.as_deref() == Some("__self") {
            if let Some(hops) = self.inherited_field_hops(&f.field.text) {
                let prev = self.this_alias.replace(format!("__self{}", ".__parent".repeat(hops)));
                self.emit_field(f);
                self.this_alias = prev;
                return;
            }
        }
        // A nested type or a class named in full (`Order.Status.Shipped`,
        // `demo.pkg.Crate.LIMIT`) arrives as a chain of field reads. Re-shape
        // the receiver into the path it names, as `emit_call` does for calls.
        if !f.safe && !matches!(&*f.object, Expr::Path(_)) {
            if let Some(qn) = self.field_chain_class_path(&f.object) {
                let mut reshaped = f.clone();
                *reshaped.object = Expr::Path(qn);
                return self.emit_field(&reshaped);
            }
        }
        // Take-and-clear the method-call-callee marker on entry so
        // ONLY this (outermost) field of a `recv.method(args)` callee
        // sees it. Cleared before any nested `emit_expr(&f.object)`, so
        // a field receiver in `obj.field.method()` still borrow-wraps.
        // When set, the `.0.borrow()` wrapper rewrite below is
        // suppressed — the `.field` here names a method on the newtype.
        let is_call_callee = std::mem::take(&mut self.emitting_call_callee);
        // Take-and-clear the method-RECEIVER marker (S7): set when this
        // field read is the receiver place of a method call
        // (`h.item` in `h.item.set(x)`). Suppresses the plain-read
        // auto-`.clone()` below so the call borrows the place in-place
        // instead of mutating a discarded copy.
        let is_method_receiver = std::mem::take(&mut self.emitting_method_receiver);
        // Overload suffix for a METHOD-position member name — taken
        // here (only when this field IS the call callee) so a nested
        // receiver's own field emissions can't consume it.
        let method_suffix: Option<String> = if is_call_callee {
            self.take_method_suffix()
        } else {
            None
        };
        // Safe-navigation field access (`obj?.field`) lowers via
        // `Option::map`: the closure runs only when the receiver
        // is `Some`, and the result is `Option<FieldType>`. We
        // emit through `as_ref()` so the original `Option<T>` isn't
        // moved — the user is free to keep reading `obj` after.
        // A `?.field` access on a method-call result (`f()?.field`)
        // works the same way: the inner expression's value goes
        // through `.as_ref()` then `.map(...)`.
        //
        // Field clones inside the closure use `.clone()` for
        // ownership; the closure receives a `&T`, so we clone the
        // field out. Every Jux user type derives `Clone`, so this
        // is always valid (primitives are `Copy` and ignore the
        // call). The `length` short-circuit below stays
        // safe-aware: `obj?.length` on a nullable array produces
        // an `Option<isize>` length.
        if f.safe {
            self.emit_safe_field(f);
            return;
        }
        // §P.3.2: `<prop>.observers.clear` / `<prop>.observers.size` —
        // parenthesis-free command accessors on a property's observer
        // namespace. Routed before the generic field logic (the chain
        // would otherwise read like fields on the property's VALUE).
        if matches!(f.field.text.as_str(), "clear" | "size") {
            if let Expr::Field(obsf) = &*f.object {
                if obsf.field.text == "observers" {
                    if let Some((recv, prop, _)) = self.resolve_observable_prop(&obsf.object) {
                        let op = f.field.text.clone();
                        self.emit_observers_command(recv, &prop, &op);
                        return;
                    }
                    // P7: `Config.Level.observers.size` / `.clear` —
                    // class-scoped static observer storage.
                    if let Some((class, prop)) = self.resolve_static_observable_prop(&obsf.object) {
                        let op = f.field.text.clone();
                        self.emit_static_observers_command(&class, &prop, &op);
                        return;
                    }
                }
            }
        }
        // §K.11 primitive-type constants: `int.MAX_VALUE` → `isize::MAX`,
        // `double.NAN` → `f64::NAN`, … The receiver is the TYPE NAME
        // itself (primitive names are keywords, so no local can shadow).
        if let Expr::Path(qn) = &*f.object {
            if qn.segments.len() == 1 {
                if let Some(rust) = numeric_constant(&qn.segments[0].text, &f.field.text) {
                    self.w.push_str(&rust);
                    return;
                }
            }
        }
        // AsyncMutex guard (§18.3): `guard.value` derefs the guard.
        // Lvalue writes never reach here (emit_assign intercepts);
        // non-Copy protected values clone out on read.
        if f.field.text == "value" {
            let recv_ty = self
                .expr_types
                .get(&crate::exprs::expr_span_of(&f.object))
                .cloned()
                .or_else(|| {
                    if let Expr::Path(qn) = &*f.object {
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
            if let Some(juxc_tycheck::Ty::User { name, generic_args }) = recv_ty {
                if name == "__AsyncMutexGuard" {
                    self.w.push_str("(*");
                    self.emit_expr(&f.object);
                    self.w.push(')');
                    let copy = matches!(generic_args.first(), Some(juxc_tycheck::Ty::Primitive(_)));
                    if !copy && !self.emitting_lvalue {
                        self.w.push_str(".clone()");
                    }
                    return;
                }
            }
        }
        // **Field READ through a polymorphic-base reference** → accessor call.
        // A base-typed value is a `Rc<dyn …Kind>` trait object that can't
        // expose struct fields, so `baseRef.f` reads via the generated
        // `__get_f()` (reachable up the `Kind` supertrait chain). `this`,
        // concrete receivers, method callees, and lvalue (write) targets keep
        // direct field access — writes go through `__set_f` in `emit_assign`.
        if !is_call_callee && !self.emitting_lvalue && !matches!(&*f.object, Expr::This(_)) {
            if let Some(bare) = self.receiver_class_bare(&f.object) {
                if self.is_poly_base_class(&bare) {
                    let accessor_ok = self.lookup_field_by_bare_or_fqn(&bare, &f.field.text)
                        .map(|(fsig, _)| {
                            // Non-private fields get a `__get_`/`__set_` accessor
                            // on the `Kind` trait (see the field-hook gate in
                            // classes.rs); private fields stay struct-local.
                            !matches!(fsig.visibility, juxc_ast::Visibility::Private)
                        })
                        .unwrap_or(false);
                    if accessor_ok {
                        self.emit_expr(&f.object);
                        self.w.push_str(".__get_");
                        self.w.push_str(&to_rust_ident(&f.field.text));
                        if let Some(sfx) = &method_suffix {
                            self.w.push_str(sfx);
                        }
                        self.w.push_str("()");
                        return;
                    }
                }
            }
        }
        // **Field READ through a WILDCARD or a BOUNDED type parameter** →
        // accessor call (§T.4.8, ERRATA E100).
        //
        // `void f(Vec<? extends Animal> xs)` lifts to
        // `fn f<__W0: AnimalKind + …>(xs: JuxArr<Vec<__W0>>)`, so the element is
        // a TYPE PARAMETER. A type parameter has no struct fields at all, and
        // the block above cannot see that: `receiver_class_bare` answers from a
        // `Ty::User` and a wildcard element is a `Ty::Wildcard`. So `it.nm`
        // emitted as a plain `it.nm` and rustc answered
        // `E0609: no field 'nm' on type '__W0'` — even where the accessor it
        // needed was already sitting on `AnimalKind`. The same applies to a
        // declared `<T extends Animal>`, whose values are a `Ty::Param`.
        if !is_call_callee
            && !self.emitting_lvalue
            && !matches!(&*f.object, Expr::This(_))
            && self.receiver_class_bare(&f.object).is_none()
        {
            if let Some(bare) = self.receiver_bound_class_bare(&f.object) {
                if self.bound_field_accessor_ok(&bare, &f.field.text) {
                    self.emit_expr(&f.object);
                    self.w.push_str(".__get_");
                    self.w.push_str(&to_rust_ident(&f.field.text));
                    if let Some(sfx) = &method_suffix {
                        self.w.push_str(sfx);
                    }
                    self.w.push_str("()");
                    return;
                }
            }
        }
        // §G.9.2: a member access on an **external** (`rust.std` / crate)
        // receiver uses the foreign symbol's REAL Rust name. Bindgen surfaces
        // Rust names verbatim (§G.4), so the Jux spelling already IS the Rust
        // spelling — the only transform needed is `r#`-escaping a name that is a
        // Rust keyword (`p.r#match()`). The call path appends `(args)` after this
        // returns; a plain field access is complete here. External types are
        // plain Rust values (not the Rc/RefCell wrapper representation), so none
        // of the `.0.borrow()` rewrites apply.
        if let Some(Ty::User { name, .. }) = self
            .expr_types
            .get(&expr_span_of(&f.object))
            .cloned()
            .map(strip_nullable)
        {
            // **`this` is never external.** A `this`-rooted read is always the
            // enclosing user class instance — never a bare `rust.std` value —
            // so it takes the wrapper-class path below, not this one. The guard
            // matters because a desugared accessor body (`this.__prop_X`)
            // carries the PROPERTY's span on its `this`, and tycheck recorded
            // that span with the property's (possibly external, e.g. `Vec`)
            // type; without the guard the span collision misroutes
            // `this.__prop_X` here and emits a raw `self.__prop_X`, skipping the
            // `.0.borrow()` the `Rc<RefCell>` rep needs (rustc E0609).
            let external = if matches!(&*f.object, Expr::This(_)) {
                false
            } else if self.symbols.classes.contains_key(&name) {
                self.symbols
                    .classes
                    .get(&name)
                    .map(|c| c.is_external)
                    .unwrap_or(false)
            } else {
                self.lookup_class_by_bare_or_fqn(name.rsplit('.').next().unwrap_or(&name))
                    .map(|c| c.is_external)
                    .unwrap_or(false)
            };
            if external {
                // When this Field is a method-call CALLEE, its object
                // is the method's RECEIVER — a place, not a value:
                //  - suppress the collection-field auto-`.clone()`
                //    (cloning the receiver would mutate a throwaway
                //    copy — `this.slots.push(10)` silently lost the
                //    push);
                //  - for MUTATING methods (discovered from the stub's
                //    `@MutSelf` marker — the real Rust `&mut self`
                //    signature), read a wrapper field through
                //    `borrow_mut()` so the mutation lands in the real
                //    cell (rustc E0596 otherwise).
                let mutates =
                    is_call_callee && self.external_method_mutates_receiver(&name, &f.field.text);
                // A collection is a reference type (§6.5.1) and so is held as
                // `Rc<RefCell<…>>`. Its own cell carries the mutation, so the
                // enclosing wrapper only needs a SHARED `.0.borrow()` — taking
                // the exclusive one here would make two mutating calls on
                // sibling fields of the same object panic for no reason.
                // ...unless it is a foreign value's own field (`doc.pages`),
                // which the crate holds as a plain container.
                let handle = self.collection_name_is_handle(&name) && !self.is_foreign_struct_field(&f.object);
                let prev_recv = self.emitting_method_receiver;
                let prev_out = self.emitting_out_place;
                let prev_lv = self.emitting_lvalue;
                if is_call_callee {
                    self.emitting_method_receiver = true;
                    if mutates && !handle {
                        self.emitting_out_place = true;
                        self.emitting_lvalue = true;
                    }
                }
                self.emit_expr(&f.object);
                self.emitting_method_receiver = prev_recv;
                self.emitting_out_place = prev_out;
                self.emitting_lvalue = prev_lv;
                // The methods live on the INTERIOR of the handle, so reach
                // through the cell before naming one.
                if is_call_callee && handle {
                    self.w.push_str(if mutates {
                        ".borrow_mut()"
                    } else {
                        ".borrow()"
                    });
                }
                self.w.push('.');
                self.w
                    .push_str(&crate::backend_fqn::to_rust_ident(&f.field.text));
                return;
            }
        }
        // **Expression-bodied property rewrite.** When `f.field`
        // names a method declared with the property shape
        // (`T name => expr;`), emit `obj.name()` instead of the
        // raw `obj.name`. Detection uses the receiver's inferred
        // type (looked up in `expr_types`) → class → method
        // signature. Falls through to the regular field path
        // when the receiver isn't a class or the name isn't a
        // property.
        // Only a user-class receiver can name a property; anything else falls
        // straight through to the ordinary field path below.
        let recv_class = self
            .expr_types
            .get(&crate::exprs::expr_span_of(&f.object))
            .and_then(|t| match t {
                juxc_tycheck::Ty::User { name, .. } => Some(name.clone()),
                _ => None,
            });
        if let Some(name) = &recv_class {
            {
                let bare = name.rsplit('.').next().unwrap_or(name);
                // Walk the `extends` chain (`symbols.lookup_method`),
                // not just the receiver's own class — `this.Score`
                // inside a SUBCLASS override must still route to the
                // getter when `Score` is a property of a base class.
                // `lookup_method` wants the symbol-table key, which may
                // be the FQN; resolve the bare name first.
                let class_key = if self.symbols.classes.contains_key(bare) {
                    Some(bare.to_string())
                } else {
                    self.resolve_bare_type_fqn(bare)
                };
                let is_property = class_key
                    .and_then(|k| {
                        self.symbols
                            .lookup_method(&k, f.field.text.as_str())
                            .map(|(m, _)| m.is_property)
                    })
                    .unwrap_or(false)
                    || self.interface_property_on_receiver(&f.object, &f.field.text).is_some();
                if is_property {
                    self.emit_expr(&f.object);
                    self.w.push('.');
                    self.w.push_str(&to_rust_ident(&f.field.text));
                    if let Some(sfx) = &method_suffix {
                        self.w.push_str(sfx);
                    }
                    self.w.push_str("()");
                    return;
                }
            }
        }
        // A user type's own `length` member is not an array length: `length`
        // is an ordinary field name. Rewriting it made `box.length` (and a bare
        // `length` read inside the class) a call to a `len()` it does not have.
        // §S.3.2 property forms: `s.byteLength` is the UTF-8 byte count,
        // `s.charLength` the number of characters. Same lowering as the method
        // spellings, which stay available.
        if matches!(f.field.text.as_str(), "byteLength" | "charLength")
            && matches!(self.receiver_ty_of(&f.object), Some(juxc_tycheck::Ty::String))
        {
            let needs_parens = receiver_needs_parens(&f.object);
            if needs_parens {
                self.w.push('(');
            }
            let prev = std::mem::replace(&mut self.emitting_method_receiver, true);
            self.emit_expr(&f.object);
            self.emitting_method_receiver = prev;
            if needs_parens {
                self.w.push(')');
            }
            self.w.push_str(if f.field.text == "byteLength" {
                ".len() as isize"
            } else {
                ".chars().count() as isize"
            });
            return;
        }
        // The intrinsic belongs to arrays. A class or record that declares
        // its own `length()` method is called like any other method; the
        // intrinsic used to take it over and emit `w.len() as isize()`.
        //
        // `length` is a FIELD on an array or collection (`xs.length`), so the
        // intrinsic never fires in CALLEE position. `s.length()` on a String is
        // a method and `emit_string_stdlib_method` owns it; a `length()` on any
        // other receiver is an ordinary call. Without the callee guard the
        // intrinsic claimed `a.nm2().length()` whenever the receiver's type was
        // unresolved, wrote `.len() as isize`, and the enclosing call then
        // appended `()` — `a.nm2().len() as isize()`, which is rustc E0214 and
        // not Rust anyone would write (ERRATA E100).
        if f.field.text == "length"
            && !is_call_callee
            && !self.receiver_declares_member(&f.object, "length")
            && !self.receiver_declares_method(&f.object, "length")
        {
            // `xs.length` → `xs.len() as isize`. Wrap the receiver
            // in parens only when its shape might otherwise bind
            // looser than `.` (e.g. binary or range expression);
            // atoms like idents, field-chains, method calls, and
            // indexes don't need them and the output reads as
            // handwritten Rust without the parens. The `as isize`
            // cast is required because Rust's `.len()` returns
            // `usize` but Jux's `int` is platform-signed.
            let needs_parens = receiver_needs_parens(&f.object);
            if needs_parens {
                self.w.push('(');
            }
            let handle = self.expr_is_collection_handle(&f.object);
            let prev = std::mem::replace(&mut self.emitting_method_receiver, true);
            self.emit_expr(&f.object);
            self.emitting_method_receiver = prev;
            if needs_parens {
                self.w.push(')');
            }
            // §6.5.2: the length lives on the sequence inside the cell.
            if handle {
                self.w.push_str(".borrow()");
            }
            self.w.push_str(".len() as isize");
            return;
        }
        // Enum variant access: `Color.Red` (a Field whose object is a
        // single-segment Path naming a known enum type) lowers to
        // Rust's path syntax `Color::Red`. Tuple-payload variant
        // construction (`Color.Red(args)`) reuses this path through
        // the enclosing `emit_call`, which appends the arg list.
        // A variant reached through a QUALIFIED enum path -- what a fully
        // qualified or nested enum (`shop.orders.Order.Status.Shipped`) is once
        // its chain has been re-shaped. Spelled from the current package.
        if let Expr::Path(qn) = &*f.object {
            if qn.segments.len() > 1 {
                let fqn = qn
                    .segments
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                if self.symbols.enums.contains_key(&fqn) {
                    let path = self.rust_path_for_type_fqn(&fqn);
                    self.w.push_str(&path);
                    self.w.push_str("::");
                    self.w.push_str(&to_rust_ident(&f.field.text));
                    if let Some(sfx) = &method_suffix {
                        self.w.push_str(sfx);
                    }
                    return;
                }
            }
        }
        if let Expr::Path(qn) = &*f.object {
            if qn.segments.len() == 1 {
                let bare = &qn.segments[0].text;
                // A NESTED enum named bare from inside its owner (`Status.Pending`
                // within `Order`) is the lifted `Order__Status` (M.9). The
                // enclosing scope shadows a top-level enum of the same name, as
                // it does for a nested class.
                if let Some(lifted) = self
                    .enclosing_nested_type(bare)
                    .filter(|l| self.symbols.enums.keys().any(|k| k == l || k.rsplit('.').next() == Some(l.as_str())))
                {
                    self.w.push_str(&lifted);
                    self.w.push_str("::");
                    self.w.push_str(&to_rust_ident(&f.field.text));
                    if let Some(sfx) = &method_suffix {
                        self.w.push_str(sfx);
                    }
                    return;
                }
                // Direct FQN match (single-package programs and
                // explicitly-FQN'd uses).
                if self.symbols.enums.contains_key(bare) {
                    self.w.push_str(bare);
                    self.w.push_str("::");
                    self.w.push_str(&to_rust_ident(&f.field.text));
                    if let Some(sfx) = &method_suffix {
                        self.w.push_str(sfx);
                    }
                    return;
                }
                // Import-alias-aware: the current unit's
                // `unqualified` map carries `alias → FQN` for both
                // bare imports and grouped `{ X as Y }` aliases. A
                // hit there resolves enum-variant constructions
                // through the user's chosen alias name. Emit the
                // alias name on the LHS (Rust scope has it via the
                // emitted `use X as Y;`) while the FQN match
                // confirms the enum is real.
                if let Some(idx) = self.current_unit_idx {
                    if let Some(ctx) = self.symbols.units.get(idx) {
                        if let Some(fqn) = ctx.unqualified.get(bare.as_str()) {
                            if self.enum_fqn_behind(fqn).is_some() {
                                self.w.push_str(bare);
                                self.w.push_str("::");
                                self.w.push_str(&to_rust_ident(&f.field.text));
                                if let Some(sfx) = &method_suffix {
                                    self.w.push_str(sfx);
                                }
                                return;
                            }
                        }
                    }
                }
                // Bare-name reference to an enum imported from
                // another package: scan all enum FQNs and pick one
                // whose last segment matches. Same shape the
                // class- and interface-FQN walks use elsewhere.
                //
                // Not when the name means one of the program's own classes,
                // records or interfaces here: that declaration wins over a
                // library enum of the same last segment (LEAKS L25).
                let enum_hit = if self.bare_names_own_non_enum_type(bare) {
                    None
                } else {
                    self.symbols
                        .enums
                        .keys()
                        .find(|fqn| fqn.rsplit('.').next().unwrap_or(fqn.as_str()) == bare.as_str())
                        .cloned()
                };
                if let Some(enum_fqn) = enum_hit {
                    // A FOREIGN (`rust.<crate>`) enum variant lowers through
                    // the enum's REAL Rust path (`minifb::MouseButton::Left`),
                    // not its Jux FQN: the `crate::rust::minifb::…` spelling
                    // below names no real module (rustc E0433). Mirror
                    // `external_class_real_path` — the crate RE-EXPORT path for
                    // a non-std crate (its `@rust("…")` annotation may point
                    // through a private module, E0603), else the annotation
                    // path verbatim (std keeps its flattened form).
                    if let Some(sig) = self.symbols.enums.get(&enum_fqn) {
                        if sig.is_external {
                            let real = self.external_enum_real_path(&enum_fqn);
                            if let Some(real) = real {
                                self.w.push_str(&real);
                                self.w.push_str("::");
                                self.w.push_str(&to_rust_ident(&f.field.text));
                                if let Some(sfx) = &method_suffix {
                                    self.w.push_str(sfx);
                                }
                                return;
                            }
                        }
                    }
                    // Cross-package auto-import: crate-root the path.
                    // A bare `Option::Some` / `Result::Ok` would
                    // otherwise resolve to Rust's PRELUDE types in
                    // the emitted module — silently the wrong enum.
                    let cur_pkg = self.current_package_path();
                    let fqn_pkg = enum_fqn
                        .rsplit_once('.')
                        .map(|(p, _)| p.to_string())
                        .unwrap_or_default();
                    if enum_fqn.contains('.') && fqn_pkg != cur_pkg {
                        self.w.push_str("crate::");
                        self.w
                            .push_str(&juxc_lex::to_rust_path(&enum_fqn));
                    } else {
                        self.w.push_str(bare);
                    }
                    self.w.push_str("::");
                    self.w.push_str(&to_rust_ident(&f.field.text));
                    if let Some(sfx) = &method_suffix {
                        self.w.push_str(sfx);
                    }
                    return;
                }
            }
        }
        // Static-field access: `ClassName.X` (or `pkg.Cls.X`) where
        // the path resolves to a known class. Two emission shapes:
        //
        //   - `final` static  → Rust associated const inside the
        //     inherent impl, accessed as `Path::X`. Cross-package
        //     paths get the same `crate::`-rooting `new` uses.
        //   - Plain `static`  → module-scope `LazyLock<Mutex<T>>`
        //     named `Class_X` (see `emit_mutable_static_field`).
        //     Lvalue context emits `*Class_X.lock().unwrap()` so
        //     the surrounding `=` produces a valid place
        //     expression; rvalue context emits
        //     `Class_X.lock().unwrap().clone()` to materialize an
        //     owned value before the guard drops.
        if let Expr::Path(qn) = &*f.object {
            // **Static property read (§M.7.9).** `Class.Prop` where
            // `Prop` is a static property → call the static getter
            // `Class::Prop()`. Suppressed in lvalue position so a
            // `Class.Prop = v` write still reaches the setter-routing
            // path in `emit_assign` (which handles the static case).
            if !self.emitting_lvalue && !is_call_callee {
                if let Some(class_fqn) = self.path_resolves_to_class_in_emit(qn) {
                    let is_static_prop = self
                        .lookup_class_ast_by_bare_or_fqn(crate::backend_fqn::fqn_bare(&class_fqn))
                        .map(|c| {
                            c.properties
                                .iter()
                                .any(|p| p.name.text == f.field.text && p.is_static)
                        })
                        .unwrap_or(false);
                    if is_static_prop {
                        self.emit_fqn_path_in_rust(&class_fqn, qn.segments.len() > 1);
                        self.w.push_str("::");
                        self.w.push_str(&to_rust_ident(&f.field.text));
                        if let Some(sfx) = &method_suffix {
                            self.w.push_str(sfx);
                        }
                        self.w.push_str("()");
                        return;
                    }
                }
            }
            // **A RECORD's static field**: `Room.KIND`. A record keeps no
            // field map in the symbol table, so the class branch below never
            // matched it and the access emitted as `Room.KIND` -- a field of
            // a type name, which is not a Rust expression. It is an
            // associated const on the record's own impl, exactly like a
            // class's `final static`.
            if !is_call_callee && self.path_resolves_to_class_in_emit(qn).is_none() {
                let record_fqn = qn
                    .segments
                    .last()
                    .and_then(|l| self.resolve_bare_type_fqn(&l.text))
                    .filter(|fqn| self.symbols.records.contains_key(fqn));
                if let Some(record_fqn) = record_fqn {
                    self.emit_fqn_path_in_rust(&record_fqn, qn.segments.len() > 1);
                    self.w.push_str("::");
                    self.w.push_str(&to_rust_ident(&f.field.text));
                    // A `const String` is stored as `&'static str`; a read of
                    // one is an owned Jux `String` (as for a class).
                    let owns = !self.emitting_const_context
                        && !self.emitting_format_arg
                        && matches!(self.expr_types.get(&f.span), Some(juxc_tycheck::Ty::String));
                    if owns {
                        self.w.push_str(".to_string()");
                    }
                    return;
                }
            }
            if let Some(class_fqn) = self.path_resolves_to_class_in_emit(qn) {
                let cls = self.symbols.classes.get(&class_fqn);
                if let Some(field) = cls.and_then(|c| c.fields.get(f.field.text.as_str())) {
                    // A FOREIGN type's static is its associated constant
                    // (`Color32.RED` is `Color32::RED`), reached through the
                    // type's real Rust path. It has no Jux storage to guard.
                    if field.is_static {
                        if let Some(real) = cls.filter(|c| c.is_external).and_then(|c| c.rust_path.clone()) {
                            // One a trait impl gives the type is read
                            // through the trait (sweep C3).
                            match self.static_field_trait_impl(&class_fqn, &f.field.text) {
                                Some(tr) => {
                                    let args = self.foreign_self_type_args(&class_fqn);
                                    self.w.push_str(&format!("<{real}{args} as {tr}>"))
                                }
                                None => self.w.push_str(&real),
                            }
                            self.w.push_str("::");
                            self.w.push_str(&to_rust_ident(&f.field.text));
                            if let Some(sfx) = &method_suffix {
                                self.w.push_str(sfx);
                            }
                            return;
                        }
                    }
                    if field.is_static {
                        // A `final` static normally reads as the assoc
                        // const `Class::field` — EXCEPT when the payload
                        // is `!Send` (a wrapper object): those are stored
                        // thread_local (Rust `const` can't run the
                        // wrapper ctor), so they fall through to the
                        // thread_local read below.
                        if field.is_final && !self.final_static_needs_runtime_init(&field.ty, field.default.as_ref()) {
                            // A `const String` is stored as `&'static str`: a
                            // Rust `const` cannot allocate, and link-time data
                            // should not. A READ of one is an ordinary Jux
                            // `String` though, so it owns up here -- passing
                            // `K.NAME` to anything taking a `String` was a
                            // mismatch the program had no way to write around.
                            //
                            // Not in a const context (the storage itself), and
                            // not in a format slot, where `&str` already
                            // displays and the allocation would be pure waste.
                            let owns = !self.emitting_const_context
                                && !self.emitting_format_arg
                                && field.ty.array_shape.is_none()
                                && field.ty.name.segments.last()
                                    .is_some_and(|x| x.text == "String");
                            self.emit_fqn_path_in_rust(&class_fqn, qn.segments.len() > 1);
                            self.w.push_str("::");
                            self.w.push_str(&to_rust_ident(&f.field.text));
                            if let Some(sfx) = &method_suffix {
                                self.w.push_str(sfx);
                            }
                            if owns && method_suffix.is_none() && !is_call_callee {
                                self.w.push_str(".to_string()");
                            }
                            return;
                        }
                        // Mutable static — guarded `LazyLock<Mutex<T>>`.
                        // Reading a static field is an observable use (§S.4.1),
                        // so an rvalue read of a field whose class has
                        // `static { }` blocks runs the once-guarded initializer
                        // first, wrapped in a block expression. (`__static_init`
                        // is re-entrancy-safe, so this is harmless even when the
                        // read happens inside the static block itself.)
                        let has_si = self
                            .symbols
                            .classes
                            .get(&class_fqn)
                            .map(|c| c.has_static_init)
                            .unwrap_or(false);
                        // **`!Send` static → `thread_local!` slot.** Reads
                        // hand out a shared handle (`Rc` bump) via
                        // `.with(|__s| __s.borrow().clone())`. The direct
                        // slot WRITE (`Registry.global = …`) never reaches
                        // this lvalue path — `emit_assign` intercepts it
                        // with the `.with(|__s| *__s.borrow_mut() = …)`
                        // form; a chained write (`Registry.global.n = 5`)
                        // mutates through the read-out handle's own
                        // `RefCell`, so the rvalue shape is correct there.
                        let field_is_ref = field.is_ref;
                        let late = self.static_is_late(field.is_ref, &field.ty, field.default.is_some());
                        if self.static_field_is_thread_local(field.is_ref, &field.ty) {
                            if has_si {
                                self.w.push_str("({ ");
                                self.emit_fqn_path_in_rust(&class_fqn, qn.segments.len() > 1);
                                self.w.push_str("::__static_init(); ");
                            }
                            self.emit_fqn_path_in_rust(&class_fqn, qn.segments.len() > 1);
                            self.w.push('_');
                            self.w.push_str(&to_rust_ident(&f.field.text));
                            if let Some(sfx) = &method_suffix {
                                self.w.push_str(sfx);
                            }
                            // A `static ref` read into a `ref` slot hands out
                            // the cell itself (§M.13 aliasing); any other read
                            // clones the value out.
                            if field_is_ref && self.emitting_ref_handle {
                                self.w.push_str(".with(|__s| __s.clone())");
                            } else if late {
                                let class = crate::backend_fqn::fqn_bare(&class_fqn).to_string();
                                self.w.push_str(&Self::late_static_read(&class, &f.field.text));
                            } else {
                                self.w.push_str(".with(|__s| __s.borrow().clone())");
                            }
                            if has_si {
                                self.w.push_str(" })");
                            }
                            return;
                        }
                        if self.emitting_lvalue {
                            self.w.push('*');
                            self.emit_fqn_path_in_rust(&class_fqn, qn.segments.len() > 1);
                            self.w.push('_');
                            self.w.push_str(&to_rust_ident(&f.field.text));
                            if let Some(sfx) = &method_suffix {
                                self.w.push_str(sfx);
                            }
                            self.w.push_str(".lock().unwrap()");
                        } else {
                            // Parenthesize the block expression so it stays an
                            // EXPRESSION in operand position (`x.base * 5`): a
                            // bare leading `{` would parse as a block statement.
                            //
                            // The value is copied out in a `let`, so the lock
                            // guard is gone before the rest of the statement
                            // runs. As a temporary it lived to the end of the
                            // statement, and a lambda in the same statement
                            // that read the same static (`Panel.left(..)
                            // .frame(.. Palette.NAV_BG ..).show(ui, (nav) ->
                            // .. Palette.NAV_BG ..)`) waited on it forever.
                            self.w.push_str("({ ");
                            if has_si {
                                self.emit_fqn_path_in_rust(&class_fqn, qn.segments.len() > 1);
                                self.w.push_str("::__static_init(); ");
                            }
                            self.w.push_str("let __jux_static = ");
                            self.emit_fqn_path_in_rust(&class_fqn, qn.segments.len() > 1);
                            self.w.push('_');
                            self.w.push_str(&to_rust_ident(&f.field.text));
                            if let Some(sfx) = &method_suffix {
                                self.w.push_str(sfx);
                            }
                            self.w.push_str(".lock().unwrap().clone(); __jux_static })");
                        }
                        return;
                    }
                }
            }
            // Interface static field: `IfaceName.FIELD` lowers to
            // `Iface_FIELD`. The free-`pub const` definition is
            // emitted by `emit_interface_decl` alongside the trait.
            if let Some(iface_fqn) = self.path_resolves_to_interface_in_emit(qn) {
                let iface = self.symbols.interfaces.get(&iface_fqn);
                if iface
                    .and_then(|i| i.fields.get(f.field.text.as_str()))
                    .is_some()
                {
                    self.emit_fqn_path_in_rust(&iface_fqn, qn.segments.len() > 1);
                    self.w.push('_');
                    self.w.push_str(&to_rust_ident(&f.field.text));
                    if let Some(sfx) = &method_suffix {
                        self.w.push_str(sfx);
                    }
                    return;
                }
            }
        }
        // Generic member access — emit verbatim and rely on Rust to
        // resolve.
        //
        // **Wrapper-class interior-mutability read (§CR.4.1).** When
        // the receiver is a value of a wrapper-shape class, the field
        // lives inside `Rc<RefCell<C_Inner>>` — read it through a
        // statement-scoped `.0.borrow()`: `obj.f` → `obj.0.borrow().f`.
        // The borrow is dropped at the end of the enclosing
        // expression statement, so we never hold it across a call.
        // The existing auto-`.clone()` tail still fires for
        // String / generic / class fields, which is exactly what
        // makes the borrow statement-scoped (the cloned value
        // outlives the temporary `Ref`).
        //
        // **Method-call callee guard.** `obj.method(args)` parses as a
        // `Call` whose callee is this same `Field` node, so `emit_field`
        // runs for it too. Methods live on the wrapper newtype `C`
        // (called as `obj.method()`), NOT inside `C_Inner`, so the
        // borrow must only fire when `f.field` names an actual
        // instance FIELD of the wrapper class — not a method.
        // `wrapper_depth` is `Some(n)` when the receiver is a wrapper
        // class AND `f.field` names an instance field declared `n`
        // ancestors up the `extends` chain (`0` = on the receiver's own
        // class). The read then walks `n` `__parent` hops after the
        // `.0.borrow()`: e.g. a field declared two ancestors up emits
        // `recv.0.borrow().__parent.__parent.field`. `None` means
        // either a non-wrapper receiver or a method-call callee (methods
        // live on the wrapper newtype, never inside `C_Inner`), so no
        // borrow rewrite fires.
        let wrapper_depth = if !is_call_callee && self.receiver_is_wrapper_class(&f.object) {
            self.wrapper_field_parent_depth(&f.object, &f.field.text)
        } else {
            None
        };
        // Receiver-place propagation (S7): when this field is the
        // method name of a call (`is_call_callee`), its object is the
        // RECEIVER — mark it so its read skips the auto-`.clone()`.
        // A plain receiver field in a longer chain (`h.a.b.set()`)
        // propagates the marker down so the whole place stays
        // clone-free; a wrapper-borrowed link does not (its clone-out
        // of the `Ref` guard is required, and for wrapper-class
        // fields the clone is an `Rc` share anyway).
        self.emitting_method_receiver =
            is_call_callee || (is_method_receiver && wrapper_depth.is_none());
        // A composite receiver (notably a raw-pointer deref `*q`) must be
        // parenthesized before `.field`, or `(*q).x` would emit as `*q.x`
        // (= `*(q.x)`). Atoms (path, `this`, field/call/index chains) don't.
        let recv_parens = receiver_needs_parens(&f.object);
        if recv_parens {
            self.w.push('(');
        }
        // A mutating method on an ELEMENT that is a value (`cs[0].inc()` on a
        // `@layout(c)` struct array) runs on the element in place: the index
        // is a place, borrowed mutably, not a copy read out of the array. As a
        // read it became `cs.borrow()[0].clone().inc()`, and the increment
        // went to a copy that was dropped. A class element is a handle whose
        // clone is the same object, so it keeps the read.
        let element_in_place = is_call_callee
            && matches!(&*f.object, Expr::Index(_))
            && self.user_mut_methods.contains(&f.field.text)
            && !self.receiver_is_wrapper_class(&f.object);
        let prev_lvalue = if element_in_place {
            Some(std::mem::replace(&mut self.emitting_lvalue, true))
        } else {
            None
        };
        self.emit_expr(&f.object);
        if let Some(prev) = prev_lvalue {
            self.emitting_lvalue = prev;
        }
        if recv_parens {
            self.w.push(')');
        }
        self.emitting_method_receiver = false;
        if let Some(depth) = wrapper_depth {
            // `RcRefCell` rep: reach the interior through a statement-scoped
            // borrow. The bare-`Rc` rep (read-only shared, never mutated) has no
            // cell — `Rc<C_Inner>` derefs straight to the fields, so emit `.0`
            // with no borrow.
            // An `out` field place needs an exclusive `&mut` into the
            // interior, so take the mutable borrow; the `RefMut` temporary
            // lives to the end of the call statement (§M.4).
            // So does a write THROUGH this field: `h.spot.x = 5.0` changes
            // a value struct stored inside the object, in place (E20).
            self.w.push_str(".0");
            if self.emitting_out_place || self.emitting_lvalue {
                self.w.push_str(self.recv_write(&f.object));
            } else {
                self.w.push_str(self.recv_read(&f.object));
            }
            for _ in 0..depth {
                self.w.push_str(".__parent");
            }
        }
        // **A method on an ARRAY handle (§6.5.2).** A Jux array exposes
        // Rust's `Vec` surface, so any of those methods can land here, and
        // they live on the sequence inside the cell rather than on the handle.
        // The named ones (`add`, `size`, ...) are rewritten earlier; anything
        // else - `push`, `pop`, `sort_unstable` - passes through and needs the
        // borrow just the same.
        if is_call_callee && self.expr_is_collection_handle(&f.object) {
            // Which borrow is DISCOVERED from the `Vec` stub, not assumed from
            // the surrounding emission flags: this path is reached by methods
            // the named rewrites never saw, so the caller has not decided
            // anything about mutability on their behalf.
            let mutates = self
                .receiver_ty_of(&f.object)
                .is_some_and(|t| self.collection_method_mutates(&t, &f.field.text));
            self.w.push_str(if mutates || self.emitting_out_place {
                ".borrow_mut()"
            } else {
                ".borrow()"
            });
        }
        self.w.push('.');
        // A foreign TUPLE struct's field `_0` is Rust's positional `.0`
        // (Bindgen G.3.7: a Jux field name cannot be a number).
        match (!is_call_callee).then(|| self.foreign_tuple_field(&f.object, &f.field.text)).flatten() {
            Some(index) => self.w.push_str(&index),
            None => self.w.push_str(&to_rust_ident(&f.field.text)),
        }
        if let Some(sfx) = &method_suffix {
            self.w.push_str(sfx);
        }
        // `ref` field READ (§M.13): the slot is a shared cell — a
        // value-position read clones the VALUE out (statement-scoped
        // borrow). Writes never reach here (`emit_assign`'s
        // store-through arm intercepts the whole statement).
        if !is_call_callee
            && !self.emitting_lvalue
            && self.field_decl_is_ref(&f.object, &f.field.text)
        {
            if self.emitting_ref_handle {
                // Aliasing pass into a `ref` parameter — share the
                // HANDLE, not the value.
                self.w.push_str(".clone()");
            } else {
                self.w.push_str(".borrow().clone()");
            }
            return;
        }
        // Auto-`.clone()` on field reads in two cases:
        //   1. String-field reads — so `return this.name;` and similar
        //      don't move out of `&self`.
        //   2. Generic-field reads — `class Box<T> { T value; … }`'s
        //      `return this.value;` faces the same move-out-of-&self
        //      problem; we clone the same way. The Phase-1 `T: Clone`
        //      bound emitted on the impl makes this always valid.
        // Both paths share the lvalue-suppression — we never want
        // `self.x.clone() = ...` on an assignment target.
        //
        // Phase H: the decision used to consult two name-keyed
        // `HashSet`s (`string_field_names` / `generic_field_names`)
        // computed by a pre-pass over class field decls. That worked
        // but mis-fired when a same-named field on a different class
        // had a different type. Now we consult tycheck's per-expression
        // type map directly: the field expression `obj.name` was
        // recorded with its precise `Ty`. A missing entry falls back
        // to the conservative "do the .clone()" path, matching the
        // old heuristic for the (rare) cases tycheck didn't visit.
        // Auto-`.clone()` is suppressed in any **borrow context** —
        // a position where the surrounding code only needs to *read*
        // the field, not own it. Today three such positions:
        //
        // - **lvalue context**: `self.x = ...` must never become
        //   `self.x.clone() = ...`.
        // - **format-arg context**: `println!`/`format!` borrow via
        //   `Display`; a `&String` is as good as `String` and we
        //   save the alloc.
        // - **comparison operand**: `==`, `!=`, `<`, `<=`, `>`, `>=`
        //   on Strings borrow both sides through `PartialEq`/
        //   `PartialOrd`, so the clone is redundant.
        let in_borrow_context = self.emitting_format_arg || self.emitting_comparison_operand;
        // **Wrapper-borrow clone (statement-scoped borrow discipline).**
        // When the read went through a `.0.borrow()` guard, the field
        // value lives inside a temporary `Ref` that drops at the end of
        // the statement. A non-`Copy` field used as a method-call
        // *receiver* (`a.f.g()`) — or any owning position — must be
        // cloned OUT of the guard so the `.g()` call (which may need
        // `&mut`) operates on an owned value, not through the immutable
        // `Ref`. The span-keyed `field_read_needs_clone` can miss the
        // type when the receiver is `this` (no `expr_types` entry), so
        // we additionally resolve the field's declared type through the
        // owning class chain here. This is exactly the `a.f.g()` →
        // "clone `f`, drop the guard, then `.g()`" rule from §CR.4.1.
        // **Method-call callee guard (field-vs-method name collision).**
        // When this `Field` is the callee of a method call
        // (`obj.method(args)`) AND `f.field` also names a non-static
        // method on the receiver's class chain, the `.field` here is the
        // METHOD, not an instance field — even if a same-named field
        // exists up the chain (e.g. `private String label;` plus
        // `public String label()`). In that case we must NOT auto-clone:
        // `obj.label.clone()` followed by the call's `()` would emit the
        // nonsensical `obj.label.clone()()`. Suppress the clone so the
        // callee reads `obj.label` and `emit_call` appends `(...)`.
        let callee_is_method =
            is_call_callee && self.field_names_method_on_receiver(&f.object, &f.field.text);
        // A foreign receiver with no `Clone` (`c.file.metadata()`, gap 2) is
        // used in place: it cannot be copied out of the guard, and the
        // foreign method it receives runs no Jux code that could find the
        // object borrowed.
        let uncloneable_receiver = is_method_receiver && self.span_is_uncloneable_foreign(f.span);
        let wrapper_borrow_clone = wrapper_depth.is_some()
            && !self.emitting_lvalue
            && !in_borrow_context
            && !uncloneable_receiver
            && self.wrapper_field_read_needs_clone(&f.object, &f.field.text);
        // S7: a plain (non-wrapper-borrow) field read serving as a
        // method-call receiver place must stay clone-free — the call
        // borrows the place directly (`h.item.set(x)`), and a clone
        // would silently discard `&mut self` mutations. The
        // wrapper-borrow clone is NOT suppressed: cloning out of the
        // statement-scoped `Ref` guard is mandatory there.
        let receiver_place_read = (is_method_receiver && wrapper_depth.is_none()) || uncloneable_receiver;
        if !callee_is_method
            && (wrapper_borrow_clone
                || (!self.emitting_lvalue
                    && !in_borrow_context
                    && !receiver_place_read
                    && self.field_read_needs_clone(f)))
        {
            self.w.push_str(".clone()");
        }
    }

    /// True iff `field_name` resolves to a non-static **method** on the
    /// receiver expression's class type (walking the `extends` chain).
    /// Used by [`Self::emit_field`] to disambiguate a method-call callee
    /// (`obj.method(args)`) from a same-named field read when both a
    /// field and a method share the name — the method always wins as a
    /// call callee, and must not pick up the field auto-`.clone()`.
    fn field_names_method_on_receiver(&self, receiver: &juxc_ast::Expr, field_name: &str) -> bool {
        let Some(Ty::User { name, .. }) = self.expr_types.get(&expr_span_of(receiver)) else {
            return false;
        };
        // Resolve the receiver's class (FQN or bare), then walk its
        // `extends` chain looking for a non-static method by name.
        let bare = name.rsplit('.').next().unwrap_or(name.as_str());
        let mut cursor: Option<String> = Some(bare.to_string());
        let mut depth = 0usize;
        while let Some(cname) = cursor {
            if depth > 64 {
                break;
            }
            let Some(class) = self.lookup_class_by_bare_or_fqn(&cname) else {
                break;
            };
            if let Some(m) = class.methods.get(field_name) {
                return !m.is_static;
            }
            // The resolved parent first: the written name is looked up again in
            // the unit being emitted, where it can mean a different class.
            cursor = class.extends_fqn.clone().or_else(|| {
                class.extends.as_ref().and_then(|t| t.name.segments.last().map(|s| s.text.clone()))
            });
            depth += 1;
        }
        false
    }

    /// Lower `obj?.field` to a closure that runs only when the
    /// receiver is `Some`. Two shapes depending on whether the
    /// field itself is nullable:
    ///
    /// - **Non-nullable field** →
    ///   `obj.as_ref().map(|__t| __t.field.clone())`. The closure
    ///   returns the field's value; the whole expression is
    ///   `Option<FieldType>`.
    /// - **Nullable field** →
    ///   `obj.as_ref().and_then(|__t| __t.field.clone())`. The
    ///   field already returns `Option<T>`; `and_then` flattens
    ///   the two layers so the result stays `Option<T>` instead
    ///   of the wrong `Option<Option<T>>` `.map` would produce.
    ///
    /// The receiver is borrowed (via `as_ref`) so the original
    /// `Option<T>` stays usable. Inside the closure the field is
    /// cloned so the result is owned.
    ///
    /// Method-call variant `obj?.method(args)` is handled at the
    /// `emit_call` level (`emit_safe_method_call`).
    /// Emit a bare reference to a static field of the enclosing
    /// class. Mirrors the explicit-`Class.field` branch in
    /// §M.9 enclosing-class fallback: the lifted name of a nested type
    /// referred to by its BARE name from inside the type that owns it.
    ///
    /// `class Inner` inside `Outer` is lifted by the parser to a top-level
    /// `Outer__Inner`, so a bare `new Inner()` has to be re-mangled here or it
    /// emits `Inner::new()` against a type Rust has never heard of. The owner
    /// chain is walked outward, innermost first, mirroring tycheck's
    /// `enclosing_nested_type` so both halves agree on which type is named.
    pub(crate) fn enclosing_nested_type(&self, bare: &str) -> Option<String> {
        let mut scope: Option<&str> = self.enclosing_class.as_deref();
        while let Some(s) = scope {
            // The owner, then its superclasses (an inherited member type).
            let mut owner = Some(s.to_string());
            for _ in 0..64 {
                let Some(o) = owner else { break };
                let o_bare = o.rsplit('.').next().unwrap_or(&o).to_string();
                let candidate = format!("{o_bare}__{bare}");
                if self.lookup_class_by_bare_or_fqn(&candidate).is_some()
                    || self.symbols.records.keys().any(|k| k == &candidate || k.rsplit('.').next() == Some(candidate.as_str()))
                    || self.symbols.enums.keys().any(|k| k == &candidate || k.rsplit('.').next() == Some(candidate.as_str()))
                    || self.symbols.interfaces.keys().any(|k| k == &candidate || k.rsplit('.').next() == Some(candidate.as_str()))
                {
                    return Some(candidate);
                }
                owner = self.lookup_class_by_bare_or_fqn(&o).and_then(|c| {
                    c.extends_fqn
                        .clone()
                        .or_else(|| c.extends.as_ref()?.name.segments.last().map(|seg| seg.text.clone()))
                });
            }
            scope = s.rsplit_once("__").map(|(outer, _)| outer);
        }
        None
    }

    /// [`Self::emit_field`] but takes the class name and field
    /// metadata directly because the caller (in `Expr::Path`
    /// emission) has already resolved both.
    ///
    /// `is_final` picks the lowering shape:
    /// - `true`  → `pub const`-style access, `Class::field`.
    /// - `false` → `LazyLock<Mutex<T>>`-style at module scope,
    ///   `Class_field`. Lvalue/rvalue context drives the lock
    ///   shape, identical to the qualified-form rule.
    pub(crate) fn emit_enclosing_class_static_ref(
        &mut self,
        class_name: &str,
        field_name: &str,
        is_final: bool,
    ) {
        // Two storage predicates, matched against the DECL routing in
        // `emit_class_decl` / `emit_mutable_static_field`:
        // - `is_thread_local` (`!Send` payload) → `thread_local!` slot,
        //   reads hand out a shared handle. Applies to finals too.
        // - `final_runtime` (class/record payload, `Send` or not) — a
        //   final that can't be a `pub const` (non-const ctor); stored
        //   module-scope like a mutable static, so its read takes the
        //   lock shape below instead of the assoc-const path.
        let field_sig = self
            .lookup_class_by_bare_or_fqn(class_name)
            .and_then(|c| c.fields.get(field_name))
            .map(|fs| (fs.ty.clone(), fs.default.clone()));
        let field_ty = field_sig.as_ref().map(|(ty, _)| ty.clone());
        let is_ref = self
            .lookup_class_by_bare_or_fqn(class_name)
            .and_then(|c| c.fields.get(field_name))
            .is_some_and(|fs| fs.is_ref);
        let is_thread_local = field_ty
            .as_ref()
            .map(|ty| self.static_field_is_thread_local(is_ref, ty))
            .unwrap_or(false);
        let final_runtime = is_final
            && field_sig
                .as_ref()
                .map(|(ty, init)| self.final_static_needs_runtime_init(ty, init.as_ref()))
                .unwrap_or(false);
        if is_final && !final_runtime && !is_thread_local {
            // Same ownership rule as the qualified `Class.NAME` form: a
            // `const String` is stored as `&'static str`, but READING one
            // yields a Jux `String`. Bare and qualified reads of the same
            // constant must agree, or `NAME` and `K.NAME` type differently.
            let owns = !self.emitting_const_context
                && !self.emitting_format_arg
                && !self.emitting_method_receiver
                && field_ty.as_ref().is_some_and(|ty| {
                    ty.array_shape.is_none()
                        && ty.name.segments.last().is_some_and(|x| x.text == "String")
                });
            self.w.push_str(class_name);
            self.w.push_str("::");
            self.w.push_str(&to_rust_ident(field_name));
            if owns {
                self.w.push_str(".to_string()");
            }
            return;
        }
        if is_thread_local {
            self.w.push_str(class_name);
            self.w.push('_');
            self.w.push_str(&to_rust_ident(field_name));
            // A `static ref` into a `ref` slot hands out the cell (§M.13).
            let late = field_sig
                .as_ref()
                .is_some_and(|(ty, init)| self.static_is_late(is_ref, ty, init.is_some()));
            if is_ref && self.emitting_ref_handle {
                self.w.push_str(".with(|__s| __s.clone())");
            } else if late {
                let class = crate::backend_fqn::fqn_bare(class_name).to_string();
                self.w.push_str(&Self::late_static_read(&class, field_name));
            } else {
                self.w.push_str(".with(|__s| __s.borrow().clone())");
            }
            return;
        }
        if self.emitting_lvalue {
            self.w.push('*');
            self.w.push_str(class_name);
            self.w.push('_');
            self.w.push_str(&to_rust_ident(field_name));
            self.w.push_str(".lock().unwrap()");
        } else {
            // Copied out in a `let`, so the guard does not outlive the read
            // (see the qualified read above).
            self.w.push_str("({ let __jux_static = ");
            self.w.push_str(class_name);
            self.w.push('_');
            self.w.push_str(&to_rust_ident(field_name));
            self.w.push_str(".lock().unwrap().clone(); __jux_static })");
        }
    }

    /// True when `recv` evaluates to a value whose type is a
    /// **wrapper-shape** class (one registered in
    /// [`RustEmitter::wrapper_classes`]). Drives the `.0.borrow()` /
    /// `.0.borrow_mut()` interior-mutability rewrites for field
    /// access (§CR.4.1).
    ///
    /// Two recognition paths:
    /// - **`this` / `self`** inside a wrapper class's own method or
    ///   operator body — recognized via `enclosing_class` while the
    ///   wrapper flag is set. (Constructor bodies clear the wrapper
    ///   flag, so `this.f` there stays a direct `__self.f` write on
    ///   the plain `C_Inner`.)
    /// - **Any other receiver** — its inferred type (resolved by
    ///   [`Self::receiver_class_bare`]) is a class whose bare name is a
    ///   wrapper class.
    pub(crate) fn receiver_is_wrapper_class(&self, recv: &Expr) -> bool {
        if matches!(recv, Expr::This(_)) {
            return self.emitting_wrapper_class
                && self
                    .enclosing_class
                    .as_deref()
                    .map(|c| self.is_wrapper_class(c))
                    .unwrap_or(false);
        }
        self.receiver_class_key(recv)
            .map(|bare| self.is_wrapper_class(&bare))
            .unwrap_or(false)
    }

    /// The class name [`Self::cell_read`] / [`Self::cell_write`] take for a
    /// receiver: the class being emitted for `this`, the receiver's own class
    /// otherwise.
    pub(crate) fn receiver_rep_class(&self, recv: &Expr) -> Option<String> {
        if matches!(recv, Expr::This(_)) {
            return if self.emitting_wrapper_class { self.enclosing_class.clone() } else { None };
        }
        self.receiver_class_key(recv)
    }

    /// What follows `recv.0` to read one of its fields (see
    /// [`Self::cell_read`]). A receiver whose class cannot be named keeps the
    /// cell's borrow, which every class had before the selector.
    pub(crate) fn recv_read(&self, recv: &Expr) -> &'static str {
        match self.receiver_rep_class(recv) {
            Some(c) => self.cell_read(&c),
            None => ".borrow()",
        }
    }

    /// What follows `recv.0` to write one of its fields (see
    /// [`Self::cell_write`]).
    pub(crate) fn recv_write(&self, recv: &Expr) -> &'static str {
        match self.receiver_rep_class(recv) {
            Some(c) => self.cell_write(&c),
            None => ".borrow_mut()",
        }
    }

    /// True when `recv`'s class is the `Box` rep (unique owner, `C(Box<C_Inner>)`).
    /// Such a receiver's `.0` is a `Box`, not an `Rc`, so identity (`===`) must
    /// use `std::ptr::eq` rather than `Rc::ptr_eq`.
    /// True when `recv`'s static class carries the ATOMIC handle (§18.2) — its
    /// instances cross a worker boundary, so `.0` is a `JuxSync` rather than an
    /// `Rc<RefCell<…>>`. Only the identity operations need to know: both handles
    /// answer `borrow` / `borrow_mut` identically.
    pub(crate) fn receiver_is_sync_class(&self, recv: &Expr) -> bool {
        if matches!(recv, Expr::This(_)) {
            return self
                .enclosing_class
                .as_deref()
                .map(|c| self.sync_classes.contains(c))
                .unwrap_or(false);
        }
        self.receiver_class_bare(recv)
            .map(|bare| self.sync_classes.contains(&bare))
            .unwrap_or(false)
    }

    /// True when `e` is positively known to be a VALUE type, for which
    /// `===` means `==` (§7.14.3: "for value types -- struct, record,
    /// primitive -- it is identical to `==`").
    ///
    /// Deliberately one-sided: `false` means "not sure", and the caller keeps
    /// the reference-identity lowering it would have used anyway. Only a
    /// primitive, a `String`, or a user type that is a record / struct / enum
    /// answers `true`.
    pub(crate) fn refeq_operand_is_value(&self, e: &Expr) -> bool {
        use juxc_tycheck::Ty;
        let ty = self
            .expr_types
            .get(&crate::exprs::expr_span_of(e))
            .cloned()
            .or_else(|| match e {
                Expr::Path(qn) if qn.segments.len() == 1 => {
                    let n = qn.segments[0].text.clone();
                    self.local_types.iter().rev().find_map(|s| s.get(&n)).cloned()
                }
                _ => None,
            });
        let same = |k: &String, name: &str, bare: &str| {
            k == name || k.rsplit('.').next().unwrap_or(k.as_str()) == bare
        };
        match ty {
            Some(Ty::Primitive(_)) | Some(Ty::String) => true,
            Some(Ty::User { ref name, .. }) => {
                let bare = name.rsplit('.').next().unwrap_or(name);
                // A record or an enum is a value. A class is a reference and
                // an interface is a `dyn` handle -- both keep pointer identity.
                self.symbols.records.keys().any(|k| same(k, name, bare))
                    || self.symbols.enums.keys().any(|k| same(k, name, bare))
                    || self.lookup_class_by_bare_or_fqn(name).is_some_and(|c| c.is_struct)
            }
            _ => false,
        }
    }

    /// How an identity comparison sees `e`: the user class or interface it is
    /// typed as, whether the value is a `dyn` handle (a polymorphic base or an
    /// interface), and whether the type declares its own equality.
    ///
    /// `None` for anything else (a value type, a nullable, an unknown), which
    /// keeps the comparison on the path it had.
    pub(crate) fn identity_operand(&self, e: &Expr) -> Option<IdentityOperand> {
        let ty = match e {
            Expr::This(_) => self.enclosing_class.clone().map(|name| Ty::User { name, generic_args: Vec::new() }),
            _ => self.expr_types.get(&expr_span_of(e)).cloned().or_else(|| match e {
                Expr::Path(qn) if qn.segments.len() == 1 => {
                    let n = qn.segments[0].text.clone();
                    self.local_types.iter().rev().find_map(|s| s.get(&n)).cloned()
                }
                _ => None,
            }),
        }?;
        let Ty::User { name, .. } = ty else { return None };
        if let Some(class) = self.class_ast_named(&name) {
            return Some(IdentityOperand {
                name: class.name.text.clone(),
                is_dyn: self.is_poly_base_class(&name),
                declares_equality: self.class_chain_declares_equality(&class),
            });
        }
        let (_, iface) = self.lookup_interface_by_bare_or_fqn(&name)?;
        if iface.is_external {
            return None;
        }
        Some(IdentityOperand {
            name: name.rsplit('.').next().unwrap_or(&name).to_string(),
            is_dyn: true,
            declares_equality: false,
        })
    }

    /// `std::ptr::eq(crate::JuxIdentity::__jux_identity(&l), …(&r))`: whether
    /// two class or interface handles point at one object, whatever shape
    /// each handle has.
    pub(crate) fn emit_identity_compare(&mut self, left: &Expr, right: &Expr, is_eq: bool) {
        if !is_eq {
            self.w.push('!');
        }
        self.w.push_str("std::ptr::eq(");
        for (i, side) in [left, right].into_iter().enumerate() {
            if i > 0 {
                self.w.push_str(", ");
            }
            self.w.push_str("crate::JuxIdentity::__jux_identity(&");
            let parens = receiver_needs_parens(side);
            if parens {
                self.w.push('(');
            }
            self.emit_expr(side);
            if parens {
                self.w.push(')');
            }
            self.w.push(')');
        }
        self.w.push(')');
    }

    pub(crate) fn receiver_is_box_class(&self, recv: &Expr) -> bool {
        if matches!(recv, Expr::This(_)) {
            return self.emitting_wrapper_class
                && self
                    .enclosing_class
                    .as_deref()
                    .map(|c| self.is_box_class(c))
                    .unwrap_or(false);
        }
        self.receiver_class_key(recv)
            .map(|bare| self.is_box_class(&bare))
            .unwrap_or(false)
    }

    /// Whether `recv` is an object of a user class or record that declares a
    /// field, property or component called `name` (inherited ones included).
    /// Whether the receiver's own class or record declares a METHOD `name`,
    /// inherited ones included. Built-in member spellings (`length` on an
    /// array) must yield to it.
    pub(crate) fn receiver_declares_method(&self, recv: &Expr, name: &str) -> bool {
        let class = match recv {
            Expr::This(_) => self
                .enclosing_class
                .clone()
                .or_else(|| self.enclosing_record.as_ref().map(|r| r.name.text.clone())),
            _ => self.receiver_class_key(recv),
        };
        let Some(class) = class else { return false };
        if self.symbols.lookup_method(&class, name).is_some() {
            return true;
        }
        // The enclosing class is held by its BARE name, and a class in a
        // package is keyed by its qualified one: `this.length()` inside
        // `linalg.Vec3` found no `length` and was rewritten to the array
        // intrinsic, `self.len() as isize()`.
        if let Some(fqn) = self.resolve_bare_class_fqn(crate::backend_fqn::fqn_bare(&class)) {
            if self.symbols.lookup_method(&fqn, name).is_some() {
                return true;
            }
        }
        let bare = crate::backend_fqn::fqn_bare(&class);
        self.symbols
            .records
            .iter()
            .filter(|(k, _)| k.as_str() == class || crate::backend_fqn::fqn_bare(k) == bare)
            .any(|(_, r)| r.methods.contains_key(name))
    }

    pub(crate) fn receiver_declares_member(&self, recv: &Expr, name: &str) -> bool {
        let class = match recv {
            Expr::This(_) => self.enclosing_class.clone(),
            // `Registry.length`: the receiver is the class itself, and the
            // member is one of its statics. A local of that name wins, the
            // way it does for every other read of the name.
            Expr::Path(qn)
                if !(qn.segments.len() == 1
                    && self.local_types.iter().any(|scope| scope.contains_key(qn.segments[0].text.as_str()))) =>
            {
                self.receiver_class_key(recv).or_else(|| self.path_resolves_to_class_in_emit(qn))
            }
            _ => self.receiver_class_key(recv),
        };
        let Some(class) = class else { return false };
        if self.lookup_class_field_owner_in_chain(&class, name).is_some()
            || self.bare_name_is_property_in_chain(&class, name)
        {
            return true;
        }
        let bare = crate::backend_fqn::fqn_bare(&class);
        self.symbols
            .records
            .iter()
            .filter(|(k, _)| k.as_str() == class || crate::backend_fqn::fqn_bare(k) == bare)
            .any(|(_, r)| r.components.iter().any(|c| c.name == name))
    }

    /// Resolve the bare class name a non-`this` receiver evaluates to.
    ///
    /// **Span-collision robustness.** For a bare-`Path` receiver (a
    /// local variable) we consult the emitter's `local_types` map
    /// FIRST — it's keyed by name, so it's immune to the
    /// interpolated-string span collisions that plague `expr_types`
    /// (inner `${expr}` exprs reparse against the segment substring and
    /// carry spans local to it, so several interpolation sites can
    /// alias one key). Only when the name isn't a tracked local do we
    /// fall back to the span-keyed `expr_types`. This mirrors the same
    /// precedence the stdlib-method dispatcher uses (`try_emit_stdlib_method`).
    /// [`Self::receiver_class_bare`], keeping the class FQN when the receiver's
    /// type names one. For the representation questions (`is_wrapper_class`
    /// and friends), which resolve a bare name in the unit being emitted: a
    /// qualified type cut down to its simple name found the unit's own class of
    /// that name, so `other.gate` on a `garage.Pen` was read as a `zoo.Pen`
    /// because the file imports that one. The bare form stays for callers that
    /// write the name into Rust.
    pub(crate) fn receiver_class_key(&self, recv: &Expr) -> Option<String> {
        // `(*p)` for a class pointer `p` is the object's PAYLOAD, the `C_Inner`
        // struct `&obj` points at (§L.6.5), not a handle: its fields are plain
        // struct fields with no `.0.borrow()` to reach through.
        if matches!(recv, Expr::Unary(u) if u.op == juxc_ast::UnaryOp::Deref) {
            return None;
        }
        let qualified = |ty: &juxc_tycheck::Ty| match ty {
            juxc_tycheck::Ty::User { name, .. }
                if name.contains('.') && self.symbols.classes.contains_key(name) =>
            {
                Some(name.clone())
            }
            _ => None,
        };
        if let Expr::Path(qn) = recv {
            if qn.segments.len() == 1 {
                if let Some(ty) = self
                    .local_types
                    .iter()
                    .rev()
                    .find_map(|scope| scope.get(qn.segments[0].text.as_str()))
                {
                    if let Some(fqn) = qualified(ty) {
                        return Some(fqn);
                    }
                }
            }
        }
        if let Some(fqn) = self.expr_types.get(&expr_span_of(recv)).and_then(qualified) {
            return Some(fqn);
        }
        self.receiver_class_bare(recv)
    }

    pub(crate) fn receiver_class_bare(&self, recv: &Expr) -> Option<String> {
        // Local-variable fast path (collision-immune).
        if let Expr::Path(qn) = recv {
            if qn.segments.len() == 1 {
                let bare = qn.segments[0].text.as_str();
                if let Some(juxc_tycheck::Ty::User { name, .. }) = self
                    .local_types
                    .iter()
                    .rev()
                    .find_map(|scope| scope.get(bare))
                {
                    return Some(self.lift_nested_class_name(name));
                }
            }
        }
        match self.expr_types.get(&expr_span_of(recv)) {
            Some(juxc_tycheck::Ty::User { name, .. }) => Some(self.lift_nested_class_name(name)),
            _ => None,
        }
    }

    /// The class a receiver is BOUNDED by, when the receiver's own type is not
    /// a class at all: a producer wildcard (`? extends Animal`) or a type
    /// parameter with a class bound (`<T extends Animal>`).
    ///
    /// This is the receiver shape a member read has to reach through the marker
    /// trait for (§T.4.8, ERRATA E100). A consumer wildcard (`? super B`) is
    /// deliberately NOT included: PECS says a consumer may be written and not
    /// read, so there is no member surface to reach through it.
    pub(crate) fn receiver_bound_class_bare(&self, recv: &Expr) -> Option<String> {
        // The class a bound's head names, or `None` when the head is an
        // interface, a type param or a foreign type.
        let class_of_bound =
            |head: &str| -> Option<String> { self.lookup_class_by_bare_or_fqn(head).map(|_| head.to_string()) };
        match self.expr_types.get(&expr_span_of(recv))? {
            Ty::Wildcard(juxc_tycheck::ty::Wildcard::Extends(bound)) => match bound.as_ref() {
                Ty::User { name, .. } => class_of_bound(name.rsplit('.').next().unwrap_or(name)),
                _ => None,
            },
            // A declared `<T extends Animal>`: the bound is in scope from the
            // enclosing declaration, which is where `type_param_bounds` comes
            // from. The FIRST class among the bounds wins -- an intersection
            // bound names at most one class (§T.4.6).
            Ty::Param(p) => self.type_param_bounds.get(p).and_then(|bounds| {
                bounds.iter().find_map(|t| {
                    if t.array_shape.is_some() {
                        return None;
                    }
                    class_of_bound(&t.name.segments.last()?.text)
                })
            }),
            _ => None,
        }
    }

    /// True when a `__get_<field>` accessor resolves on a value bounded by
    /// `<bare>Kind` (ERRATA E100).
    ///
    /// Two shapes put one there, and this has to agree with both gates in
    /// `decls/classes.rs` or the emitted call names a method that does not
    /// exist:
    ///
    /// - a **bound-position class outside any polymorphic hierarchy**, generic
    ///   or not, declares the accessors for its whole `extends` chain on its
    ///   own trait, when it uses the shared-handle representation the accessor
    ///   bodies read through (see `carries_bound_position_accessors`);
    /// - a **polymorphic base** declares the accessors for the fields IT
    ///   declares, and a subclass's `<Sub>Kind` reaches them as a supertrait;
    /// - a **leaf** of such a hierarchy in bound position declares its own
    ///   fields' accessors (see `leaf_bound_accessor_fields`).
    ///
    /// Anything else keeps direct field access, which is what the non-`dyn`
    /// representation wants anyway.
    pub(crate) fn bound_field_accessor_ok(&self, bare: &str, field: &str) -> bool {
        let Some(owner) = self.accessor_field_owner(bare, field) else {
            return false;
        };
        if self.carries_bound_position_accessors(bare) {
            return true;
        }
        if self.leaf_bound_accessor_fields(bare).iter().any(|(n, ..)| n == field) {
            return true;
        }
        self.is_poly_base_class(&owner)
    }

    /// The nearest class at or above `bare` that declares `field` as a
    /// non-private instance field -- the one whose `Kind` trait would carry its
    /// accessor. `None` when no such field exists on the chain (a private
    /// field, a static, or a method name).
    fn accessor_field_owner(&self, bare: &str, field: &str) -> Option<String> {
        let mut cursor = Some(bare.to_string());
        let mut depth = 0usize;
        while let Some(c) = cursor {
            if depth > 64 {
                return None;
            }
            let declares = self
                .lookup_class_ast_by_bare_or_fqn(&c)
                .map(|cd| {
                    cd.fields.iter().any(|fd| {
                        fd.name.text == field
                            && !fd.is_static
                            && !matches!(fd.visibility, juxc_ast::Visibility::Private)
                            && fd.ty.is_some()
                    })
                })
                .unwrap_or(false);
            if declares {
                return Some(c);
            }
            cursor = self.direct_parent_bare(&c);
            depth += 1;
        }
        None
    }

    /// The bare class name of a resolved type, with a BARE nested-type name
    /// lifted to the `Owner__Name` form the emitter registers under.
    ///
    /// Some type sources have no enclosing-class context — a parameter's type
    /// goes through `ty_from_ref_in_env`, which cannot know it is being read
    /// inside `Registry` — so they hand back the unlifted `Entry`. That name
    /// matches no registered class, so every receiver decision keyed off it
    /// answered "not a wrapper class" and a field read emitted as a plain
    /// `e.weight` against a newtype. Lifting here covers every caller at once,
    /// rather than at each place a type name is produced.
    fn lift_nested_class_name(&self, name: &str) -> String {
        let bare = name.rsplit('.').next().unwrap_or(name);
        if self.lookup_class_by_bare_or_fqn(bare).is_some() {
            return bare.to_string();
        }
        self.enclosing_nested_type(bare)
            .unwrap_or_else(|| bare.to_string())
    }

    /// Return how many `__parent` hops separate the wrapper class that
    /// `recv` evaluates to from the class that declares the instance
    /// field `field_name`. `Some(0)` = the field is on the receiver's
    /// own class; `Some(1)` = its direct parent; and so on. `None` when
    /// no instance field of that name exists anywhere up the chain —
    /// which is exactly the method-call-callee case (`obj.method(...)`,
    /// where the method lives on the wrapper newtype, not inside any
    /// `C_Inner`), so the caller skips the `.0.borrow()` rewrite.
    ///
    /// The owning class is resolved the same way
    /// [`Self::receiver_is_wrapper_class`] resolves it: `this` / `self`
    /// map to `enclosing_class`; everything else consults `expr_types`.
    /// The `__parent`-embedding scheme flattens the whole chain into a
    /// single `C_Inner`, so the depth directly indexes the nested slot.
    pub(crate) fn wrapper_field_parent_depth(
        &self,
        recv: &Expr,
        field_name: &str,
    ) -> Option<usize> {
        let class_bare: Option<String> = if matches!(recv, Expr::This(_)) {
            self.enclosing_class.clone()
        } else {
            // Use the collision-immune resolver so interpolated-string
            // receivers (`${i.field}`) still walk the chain correctly. Keyed,
            // so another package's class of the same name is not walked.
            self.receiver_class_key(recv)
        };
        let mut cursor: Option<String> = class_bare;
        let mut depth = 0usize;
        while let Some(name) = cursor {
            if depth > 64 {
                return None;
            }
            let sig = self.lookup_class_by_bare_or_fqn(&name)?;
            if let Some(field) = sig.fields.get(field_name) {
                if !field.is_static {
                    return Some(depth);
                }
                // A static field of that name lives on the class, not
                // the instance — not a `.0.borrow()` target.
                return None;
            }
            // Climb to the parent's bare name and try again.
            // The resolved parent first: the written name is looked up again in
            // the unit being emitted, where it can mean a different class.
            cursor = sig.extends_fqn.clone().or_else(|| {
                sig.extends.as_ref().and_then(|t| t.name.segments.last().map(|s| s.text.clone()))
            });
            depth += 1;
        }
        None
    }

    /// For a wrapper-field place `recv.field_name`, return the **target
    /// class's bare name** when that field is a `weak` field (§6.5), else
    /// `None`. Resolves the owning class exactly like
    /// [`Self::wrapper_field_parent_depth`] (`this`/`self` → `enclosing_class`,
    /// everything else via the receiver's recorded type) and walks the
    /// `extends` chain. The returned bare name is the weak field's target
    /// class — used to re-wrap the upgraded `Rc<RefCell<Target_Inner>>` back
    /// into its `Target` newtype on `.get()`, and (presence alone) to switch
    /// a store to the `Rc::downgrade` form.
    pub(crate) fn wrapper_weak_field_target(
        &self,
        recv: &Expr,
        field_name: &str,
    ) -> Option<String> {
        let class_bare: Option<String> = if matches!(recv, Expr::This(_)) {
            self.enclosing_class.clone()
        } else {
            self.receiver_class_key(recv)
        };
        let mut cursor: Option<String> = class_bare;
        let mut depth = 0usize;
        while let Some(name) = cursor {
            if depth > 64 {
                return None;
            }
            let sig = self.lookup_class_by_bare_or_fqn(&name)?;
            if let Some(field) = sig.fields.get(field_name) {
                if field.is_weak {
                    return field.ty.name.segments.last().map(|s| s.text.clone());
                }
                return None;
            }
            // The resolved parent first: the written name is looked up again in
            // the unit being emitted, where it can mean a different class.
            cursor = sig.extends_fqn.clone().or_else(|| {
                sig.extends.as_ref().and_then(|t| t.name.segments.last().map(|s| s.text.clone()))
            });
            depth += 1;
        }
        None
    }

    /// True when an instance field named `field_name` on the wrapper
    /// class that `recv` evaluates to is non-`Copy` (so a read through a
    /// `.0.borrow()` guard must be cloned out — §CR.4.1 statement-scoped
    /// borrow discipline). Resolves the owning class the same way
    /// [`Self::wrapper_field_parent_depth`] does — `this`/`self` map to
    /// `enclosing_class`, everything else to the receiver's recorded
    /// type — then walks the `extends` chain to find the field's declared
    /// [`Ty`] (generic-params-aware, so a `T`-typed field lands as
    /// [`Ty::Param`]). This complements the span-keyed
    /// [`Self::field_read_needs_clone`], which can miss when the receiver
    /// is `this` (no `expr_types` entry for the `This` node).
    pub(crate) fn wrapper_field_read_needs_clone(&self, recv: &Expr, field_name: &str) -> bool {
        let class_bare: Option<String> = if matches!(recv, Expr::This(_)) {
            self.enclosing_class.clone()
        } else {
            self.receiver_class_key(recv)
        };
        let Some(start) = class_bare else {
            return false;
        };
        // Walk `start`'s extends chain for the field, mapping a
        // type-parameter field to `Ty::Param` via the owning class's
        // generic-params list.
        let mut cursor: Option<String> = Some(start);
        let mut depth = 0usize;
        while let Some(name) = cursor {
            if depth > 64 {
                return false;
            }
            let Some(sig) = self.lookup_class_by_bare_or_fqn(&name) else {
                return false;
            };
            if let Some(field) = sig.fields.get(field_name) {
                if field.is_static {
                    return false;
                }
                let params: std::collections::HashSet<&str> = sig
                    .generic_params
                    .iter()
                    .map(|p| p.name.text.as_str())
                    .collect();
                let ty = crate::exprs::ty_kind_from_ref_with_params(&field.ty, &params);
                // A generic-INSTANTIATED TypeRef (`Vec<int>`, `HashMap<K,V>`,
                // `Vec<int>`, a user `Box<T>`, …) converts to
                // `Ty::Unknown` (see `ty_kind_from_ref_with_params`: any name
                // carrying `generic_args` short-circuits to Unknown). A bare
                // NESTED-type name (`HttpServer.Config`) also lands here. Every
                // such type — collection, generic wrapper, OR wrapper class — is
                // Clone, never Copy, so a value-position read out of the
                // statement-scoped `.0.borrow()` guard MUST clone, or it moves
                // out of the `Ref` (rustc E0507). For a wrapper class the clone
                // is a cheap `Rc` refcount bump (same identity, mutation still
                // hits the real object); for a collection it is the value copy.
                // (A wrapper-class base used to be EXEMPTED on the theory its own
                // `Rc` machinery shared it, but a receiver read through a borrow
                // guard — e.g. the receiver-hoist `let __jux_recv =
                // self.0.borrow().config;` — has no other clone site, so the
                // exemption moved the field out of the guard and failed to
                // compile once every class became `Rc<RefCell>`.)
                if matches!(ty, Ty::Unknown) && field.ty.array_shape.is_none() {
                    return true;
                }
                return self.ty_needs_clone_on_field_read(&ty);
            }
            // The resolved parent first: the written name is looked up again in
            // the unit being emitted, where it can mean a different class.
            cursor = sig.extends_fqn.clone().or_else(|| {
                sig.extends.as_ref().and_then(|t| t.name.segments.last().map(|s| s.text.clone()))
            });
            depth += 1;
        }
        false
    }

    /// **Wrapper-class share-on-read (§CR.4.1, generalized).** True when
    /// `expr` is a **place of wrapped-class type** that, when emitted in
    /// a value/move position (array element, call argument, `return`,
    /// assignment RHS, …), must get a trailing `.clone()` so the move
    /// becomes a cheap `Rc` refcount bump (a SHARED reference to the same
    /// `RefCell`) instead of a destructive move out of the place.
    ///
    /// Recognized places — each must resolve (via `expr_types` / the
    /// symbol-table class chain, bare-last-segment keyed) to a class in
    /// the emitter's [`wrapper set`](RustEmitter::wrapper_classes):
    ///
    /// - **`Path`** naming a wrapped-class local/param (`x` in
    ///   `vec![x]`).
    /// - **`This`** inside a wrapped-class body (`vec![this]`).
    /// - **`Index`** read whose array's element type is a wrapped class
    ///   (`xs[0]` in `var r = xs[0]`). Resolved through the array
    ///   expression's recorded [`Ty::Array`] element.
    ///
    /// **Excluded by construction.** A `Field` access of a wrapped class
    /// already gets its `.clone()` from [`Self::emit_field`]'s class-field
    /// auto-clone, so it is NOT reported here (a value-position caller
    /// must not double-clone). Method-call *receivers* and lvalues never
    /// flow through the value-position callers that consult this helper,
    /// so they're excluded too — only owning positions ask.
    ///
    /// The callers append the `.clone()` AFTER emitting `expr`; this
    /// helper makes no decision about borrow-context flags (those callers
    /// are already in a move position by definition).
    /// True when `expr` is a **place** (variable / field / index) whose static
    /// type is a user **record** — a value type that copies on pass (§7.6). A
    /// record place handed to a by-value parameter must `.clone()` so the caller
    /// keeps its copy (value semantics) and a self-referential call like
    /// `r.plus(r)` doesn't MOVE the receiver out from under its own `&self`
    /// borrow (rustc E0505 / E0382). Records derive `Clone`, so this is sound.
    pub(crate) fn record_place_needs_clone(&self, expr: &Expr) -> bool {
        if !matches!(expr, Expr::Path(_) | Expr::Field(_) | Expr::Index(_)) {
            return false;
        }
        if let Some(juxc_tycheck::Ty::User { name, .. }) = self.expr_types.get(&expr_span_of(expr))
        {
            let bare = name.rsplit('.').next().unwrap_or(name);
            return self.symbols.records.contains_key(name)
                || self.symbols.records.contains_key(bare)
                || self
                    .resolve_bare_type_fqn(bare)
                    .is_some_and(|fqn| self.symbols.records.contains_key(&fqn));
        }
        false
    }

    /// True when `expr` is a **local read** of a non-`Copy` VALUE — a `String`,
    /// an array, or a `rust.std` collection — that still has a later reader, so
    /// a by-value slot must copy it instead of moving out of the binding.
    ///
    /// Jux keeps Java/C# semantics: `take(w); print(w);` is ordinary code. Rust
    /// moves a non-`Copy` value on a by-value pass, which makes the second read
    /// a rustc `E0382`. Rather than clone at every argument (a heap allocation
    /// the source never asked for), the emitter moves on the binding's LAST read
    /// and copies only where [`crate::lastuse`] found a later one.
    ///
    /// Deliberately narrow on both axes:
    ///
    /// - only a bare single-segment `Path` — a field or index read can't be
    ///   moved out of in the first place, and already gets its own clone from
    ///   [`Self::emit_field`];
    /// - only the types whose Rust lowering is known to be `Clone`. A foreign
    ///   handle (`rust.minifb.Window`) may not be, and cloning one would be a
    ///   rustc error rather than a slow program.
    pub(crate) fn value_place_needs_clone(&self, expr: &Expr) -> bool {
        // Look through a `!!`. After a smart cast the assertion is a no-op and
        // emits the operand bare, so `f(s!!, s!!)` is two reads of one place --
        // but the shape here was `NotNullAssert(Path)`, not `Path`, so the
        // reuse went unnoticed and the first read MOVED the value out.
        let expr = match expr {
            Expr::NotNullAssert(inner, _) => inner.as_ref(),
            other => other,
        };
        let Expr::Path(qn) = expr else { return false };
        // An `observer<T>` binding (§P.2.4) shares on EVERY read, last one
        // included. The property it is attached to holds only a weak
        // reference (§P.2.3), so this binding is the observer's one strong
        // owner: moving it out at its last read is what made `wire(m, o)`
        // attach an observer that was already dead by the time the property
        // fired. See `crate::analysis::collect_observer_locals`.
        if qn.segments.len() == 1 && self.observer_locals.contains(qn.segments[0].text.as_str()) {
            return true;
        }
        // A record's own component read by its bare name is `self.items`,
        // behind `&self`: every read of a non-`Copy` one copies, the last
        // included, since the value stays in the record. Its type is the
        // component's, recorded by the checker, and decides below.
        let record_component = qn.segments.len() == 1
            && self.this_alias.is_some()
            && !self.current_fn_params.iter().any(|p| *p == qn.segments[0].text)
            && !self.local_types.iter().any(|s| s.contains_key(qn.segments[0].text.as_str()))
            && self
                .enclosing_record
                .as_ref()
                .is_some_and(|r| r.components.iter().any(|c| c.name.text == qn.segments[0].text));
        if !record_component && (qn.segments.len() != 1 || !self.non_final_uses.contains(&qn.span)) {
            return false;
        }
        let ty = self.expr_types.get(&expr_span_of(expr)).or_else(|| {
            self.local_types
                .iter()
                .rev()
                .find_map(|scope| scope.get(qn.segments[0].text.as_str()))
        });
        // A nullable slot is an `Option<T>`, which is no more `Copy` than its
        // payload -- and after a smart cast the place is read as the payload
        // anyway. Either way, reading it twice must copy.
        let ty = match ty {
            Some(juxc_tycheck::Ty::Nullable(inner)) => Some(inner.as_ref()),
            other => other,
        };
        match ty {
            // Jux's own owned representations: `String` is a Rust `String`, an
            // array is a `Vec`/`[T; N]`. Both are `Clone` whenever their element
            // is, which every Jux value type is.
            Some(juxc_tycheck::Ty::String) | Some(juxc_tycheck::Ty::Array { .. }) => true,
            // An `any` is a shared handle: re-reading it copies the handle.
            Some(juxc_tycheck::Ty::Any) => true,
            // A range value (M.6.1) is a small `Clone` struct; handing one on
            // while it is read again copies it.
            Some(juxc_tycheck::Ty::User { name, .. })
                if matches!(name.as_str(), "ExclusiveRange" | "InclusiveRange" | "SteppedRange") =>
            {
                true
            }
            // So is a function value (`Rc<dyn Fn>`): a lambda that hands its
            // captured `f` on runs any number of times, and moving `f` out of
            // it was rustc E0507.
            Some(juxc_tycheck::Ty::Fn { .. }) => true,
            // A scanned type answers for itself: bindgen records `@RustClone`
            // from the type's real `Clone` impl, so a newly bound crate's
            // collection shares by clone without being named here. The list
            // this replaces covered exactly the six `rust.std` containers and
            // nothing else.
            // A record lowers to a struct that derives `Clone`, and it is a
            // value: passing one on while the caller still reads it copies it,
            // as Java's reference would have left the caller's copy intact.
            Some(juxc_tycheck::Ty::User { name, .. }) => {
                self.class_is_rust_clone(name) || self.type_name_is_value_type(name)
            }
            _ => false,
        }
    }

    /// Whether `name` (bare or fully qualified) names a Jux VALUE type that is
    /// `Clone` but not `Copy`: a record, or an enum a variant of which carries a
    /// non-`Copy` payload. Such a value is copied wherever the source reads it
    /// again (JUX-LANG-V1 §7.6, §7.7.2), so `var b = ok; print(ok);` works.
    pub(crate) fn type_name_is_value_type(&self, name: &str) -> bool {
        let bare = name.rsplit('.').next().unwrap_or(name);
        let is_record = self.symbols.records.contains_key(name)
            || self.symbols.records.keys().any(|k| k.rsplit('.').next() == Some(bare));
        let is_enum = self.symbols.enums.contains_key(name)
            || self.symbols.enums.keys().any(|k| k.rsplit('.').next() == Some(bare));
        is_record || (is_enum && !self.enum_is_copy(name)) || self.struct_is_clone_only(name)
    }

    /// Whether `name` is a value `struct` (ERRATA E20) that is `Clone` but not
    /// `Copy`: some field (a `String`, another struct, a collection) cannot be
    /// copied bit for bit, so every re-read of a place clones it.
    pub(crate) fn struct_is_clone_only(&self, name: &str) -> bool {
        self.class_ast_named(name.rsplit('.').next().unwrap_or(name))
            .is_some_and(|c| c.is_struct && !self.struct_is_copy(&c))
    }

    /// Whether every instance field of a struct is `Copy`, which lets the
    /// struct derive `Copy` and be passed around without `.clone()`. A field
    /// that is itself a struct counts when that struct is `Copy` in turn.
    pub(crate) fn struct_is_copy(&self, class_decl: &juxc_ast::ClassDecl) -> bool {
        self.struct_is_copy_within(class_decl, 0)
    }

    fn struct_is_copy_within(&self, class_decl: &juxc_ast::ClassDecl, depth: usize) -> bool {
        if depth > 16 {
            return false;
        }
        class_decl.fields.iter().filter(|f| !f.is_static).all(|f| {
            let Some(ty) = f.ty.as_ref() else { return false };
            if crate::analysis::field_supports_copy(ty) {
                return true;
            }
            let nested = ty.generic_args.is_empty() && !ty.nullable && ty.array_shape.is_none();
            nested
                && ty.name.segments.last().is_some_and(|s| {
                    self.class_ast_named(&s.text)
                        .is_some_and(|inner| inner.is_struct && self.struct_is_copy_within(&inner, depth + 1))
                })
        })
    }

    /// The declared type of `field` when `object` is a value of a Java-style
    /// enum that has such a per-variant field (§7.7.4), `None` otherwise.
    /// `this` inside the enum's own methods counts, as does any expression
    /// the checker typed as the enum.
    pub(crate) fn enum_field_type(&self, object: &Expr, field: &str) -> Option<juxc_ast::TypeRef> {
        if matches!(object, Expr::This(_)) && self.in_enum_method {
            return self.enclosing_enum_fields.get(field).cloned();
        }
        let recorded = self.expr_types.get(&crate::exprs::expr_span_of(object))?;
        let juxc_tycheck::Ty::User { name, .. } = recorded else { return None };
        let en = self.symbols.enums.get(name)?;
        en.fields.get(field).map(|f| f.ty.clone())
    }

    pub(crate) fn wrapper_value_needs_clone(&self, expr: &Expr) -> bool {
        // Same reason as `value_place_needs_clone`: a `!!` over a place is
        // still a read of that place.
        let expr = match expr {
            Expr::NotNullAssert(inner, _) if !self.expression_is_already_nullable(inner) => {
                inner.as_ref()
            }
            other => other,
        };
        match expr {
            // Bare local/param reference of wrapped-class type.
            Expr::Path(_) | Expr::This(_) => {
                if matches!(expr, Expr::This(_)) {
                    // `this` is a wrapped place only inside a wrapped
                    // class's own (non-constructor) body — reuse the
                    // same gate `receiver_is_wrapper_class` uses.
                    return self.receiver_is_wrapper_class(expr);
                }
                if let Some(ty) = self.expr_types.get(&expr_span_of(expr)) {
                    // A **generic type-parameter**-typed place (`T x`) carries a
                    // `Clone` bound in the emitted Rust, and at instantiation `T`
                    // may be a non-`Copy` wrapper/struct — so a reused place must
                    // `.clone()` rather than move (using it twice would be Rust
                    // `E0382 use of moved value`). `.clone()` is always sound:
                    // every emitted generic param is `T: Clone`.
                    if matches!(ty, juxc_tycheck::Ty::Param(_)) {
                        return true;
                    }
                    if let juxc_tycheck::Ty::User { name, .. } = ty {
                        let bare = name.rsplit('.').next().unwrap_or(name);
                        // Async-runtime handles are Arc/Rc-backed —
                        // passing one shares it (refcount bump), the
                        // same rule wrapper places follow. Atomic
                        // counters share the same way (§S.6.2);
                        // streams (§18.6) are Rc-backed handles too.
                        if matches!(
                            bare,
                            "Channel" | "AsyncMutex" | "AtomicInt" | "AtomicLong" | "Stream"
                        ) || name == "jux.std.concurrent.Mutex"
                        {
                            return true;
                        }
                        // A record or struct is a VALUE: wrapping a place of
                        // one (`Rc::new(lamp) as Rc<dyn Item>`) must copy it,
                        // not move it, or a later read of the local fails
                        // (rustc E0382). The copy is exactly value semantics.
                        let is_value_type = self.symbols.records.contains_key(name.as_str())
                            || self.symbols.records.keys().any(|k| k.rsplit('.').next() == Some(bare))
                            || self
                                .symbols
                                .classes
                                .get(name.as_str())
                                .is_some_and(|c| c.is_struct);
                        if is_value_type {
                            return true;
                        }
                        return self.is_wrapper_class(bare);
                    }
                }
                // Span-collision fallback: a bare `Path` local that the
                // span-keyed `expr_types` missed (interp-string reparse)
                // still resolves through the name-keyed `local_types`
                // that `receiver_class_bare` consults first.
                if let Some(bare) = self.receiver_class_bare(expr) {
                    return self.is_wrapper_class(&bare);
                }
                // Generic-param local that the span-keyed `expr_types` lacks
                // (e.g. an argument inside a generic-receiver method call,
                // where the callee's param type can't be inferred) — consult
                // the name-keyed `local_types` for a `Ty::Param`.
                if let Expr::Path(qn) = expr {
                    if qn.segments.len() == 1 {
                        if let Some(juxc_tycheck::Ty::Param(_)) = self
                            .local_types
                            .iter()
                            .rev()
                            .find_map(|scope| scope.get(qn.segments[0].text.as_str()))
                        {
                            return true;
                        }
                    }
                }
                false
            }
            // Index read whose element type is a wrapped class.
            Expr::Index(i) => self.index_element_is_wrapper_class(&i.array),
            _ => false,
        }
    }

    /// True iff `array_expr` has a recorded array type whose element is a
    /// wrapped-shape class. Drives the index-read `.clone()` decision in
    /// [`Self::wrapper_value_needs_clone`]: `xs[i]` reads a SHARED handle
    /// out of `Vec<C>` / `[C; N]`, so a value-position use must clone it
    /// (a move would be `E0507 cannot move out of index`).
    fn index_element_is_wrapper_class(&self, array_expr: &Expr) -> bool {
        let Some(container) = self.expr_types.get(&expr_span_of(array_expr)) else {
            return false;
        };
        match indexed_element_ty(container) {
            Some(juxc_tycheck::Ty::User { name, .. }) => {
                let bare = name.rsplit('.').next().unwrap_or(&name);
                self.is_wrapper_class(bare)
            }
            _ => false,
        }
    }

    /// Resolve the [`juxc_ast::ClassDecl`] (from `class_asts`) a
    /// receiver expression evaluates to, by bare or FQN name. `this`
    /// maps to the `enclosing_class`. Used by the property-write path
    /// to find a property's accessor metadata.
    pub(crate) fn receiver_class_ast(&self, recv: &Expr) -> Option<&juxc_ast::ClassDecl> {
        let bare = if matches!(recv, Expr::This(_)) {
            self.enclosing_class.clone()?
        } else {
            self.receiver_class_bare(recv)?
        };
        self.lookup_class_ast_by_bare_or_fqn(&bare)
    }

    /// Bare-or-FQN lookup into `class_asts` (the AST `ClassDecl`s the
    /// backend cached up front). Direct key hit first, then a
    /// last-segment scan — mirroring `lookup_class_by_bare_or_fqn`.
    pub(crate) fn lookup_class_ast_by_bare_or_fqn(
        &self,
        name: &str,
    ) -> Option<&juxc_ast::ClassDecl> {
        // The name as this unit means it first: a scan by bare name picks
        // whichever same-named class the map yields first.
        if let Some(c) = self.resolve_bare_class_fqn(name).and_then(|fqn| self.class_asts.get(&fqn)) {
            return Some(c);
        }
        if let Some(c) = self.class_asts.get(name) {
            return Some(c);
        }
        self.class_asts
            .iter()
            .find(|(k, _)| k.rsplit('.').next().unwrap_or(k.as_str()) == name)
            .map(|(_, c)| c)
    }

    /// Find a property named `prop_name` declared on the class that
    /// `recv` evaluates to. Returns the `PropertyDecl` so callers can
    /// consult its accessor shape (read-only / settable / init-only).
    /// Does not walk the `extends` chain today — properties on a base
    /// class are accessed through the subclass's flattened inner, but
    /// the property-write rewrite only needs the declaring class's own
    /// list (Phase-1 scope, matching the field-write path).
    pub(crate) fn property_on_receiver(
        &self,
        recv: &Expr,
        prop_name: &str,
    ) -> Option<&juxc_ast::PropertyDecl> {
        // Static receiver: `Class.Prop` where `Class` is a path
        // resolving to a known class. The property's accessors are
        // static methods on that class.
        if let Expr::Path(qn) = recv {
            if let Some(class_fqn) = self.path_resolves_to_class_in_emit(qn) {
                if let Some(class) =
                    self.lookup_class_ast_by_bare_or_fqn(crate::backend_fqn::fqn_bare(&class_fqn))
                {
                    return class
                        .properties
                        .iter()
                        .find(|p| p.name.text == prop_name && p.is_static);
                }
            }
        }
        // Walk the `extends` chain (Java semantics): a property of an
        // ancestor is a property of the receiver — its setter/getter
        // copies live on the receiver's wrapper via inherited-method
        // inlining, so the write/read routing works identically.
        if let Some(mut class) = self.receiver_class_ast(recv) {
            for _ in 0..64 {
                if let Some(p) = class.properties.iter().find(|p| p.name.text == prop_name) {
                    return Some(p);
                }
                let Some(parent_bare) = class
                    .extends
                    .as_ref()
                    .and_then(|t| t.name.segments.first().map(|s| s.text.clone()))
                else {
                    break;
                };
                let Some(parent) = self.class_ast_by_bare(&parent_bare) else { break };
                class = parent;
            }
        }
        self.interface_property_on_receiver(recv, prop_name)
    }

    /// A property an interface declares (JUX-MISSING-DEFS §M.7.10) that `recv`
    /// reaches: a contract read or written through an interface-typed value, a
    /// default property a class inherits, or `this.P` inside a default body.
    /// Its getter is `P()` and its setter `__set_P(v)`, on the trait, so the
    /// read and write paths route exactly as they do for a class property.
    pub(crate) fn interface_property_on_receiver(
        &self,
        recv: &Expr,
        prop_name: &str,
    ) -> Option<&juxc_ast::PropertyDecl> {
        let written = if matches!(recv, Expr::This(_)) {
            self.enclosing_class.clone().or_else(|| self.enclosing_interface.clone())?
        } else {
            match self.expr_types.get(&crate::exprs::expr_span_of(recv))? {
                juxc_tycheck::Ty::User { name, .. } => name.clone(),
                juxc_tycheck::Ty::Nullable(inner) => match inner.as_ref() {
                    juxc_tycheck::Ty::User { name, .. } => name.clone(),
                    _ => return None,
                },
                _ => return None,
            }
        };
        let key = if self.symbols.classes.contains_key(&written)
            || self.symbols.interfaces.contains_key(&written)
        {
            written
        } else {
            self.resolve_bare_type_fqn(&written).unwrap_or(written)
        };
        let (_, iface) = self.symbols.lookup_interface_property(&key, prop_name)?;
        self.interface_asts.get(iface)?.properties.iter().find(|p| p.name.text == prop_name)
    }

    pub(crate) fn emit_safe_field(&mut self, f: &FieldExpr) {
        // **`?.` on a receiver that cannot be null is an ordinary access.**
        // The Option machinery below needs an `Option` to work on; applied to
        // a plain value it emitted `.as_ref()` on a type that has none. Kotlin
        // permits the redundant `?.` too, and there is nothing to warn about
        // that the reader cannot already see.
        if !self.expression_is_already_nullable(&f.object) {
            let plain = FieldExpr {
                object: f.object.clone(),
                field: f.field.clone(),
                safe: false,
                span: f.span,
            };
            self.emit_field(&plain);
            return;
        }
        let needs_parens = receiver_needs_parens(&f.object);
        if needs_parens {
            self.w.push('(');
        }
        self.emit_expr(&f.object);
        if needs_parens {
            self.w.push(')');
        }
        // `.and_then` flattens when the projected field is itself `T?`; `.map`
        // otherwise. (`__t` is `&Underlying` from `as_ref()`.)
        let combinator = if self.safe_field_is_nullable(f) {
            ".as_ref().and_then(|__t| "
        } else {
            ".as_ref().map(|__t| "
        };
        self.w.push_str(combinator);
        // Reach the field by rep (§CR.4.1): the interior-mutable `RcRefCell` rep
        // reads through a `.0.borrow()` guard; the bare-`Rc` / `Box` reps keep
        // the `.0` newtype but deref straight to the fields (no borrow); Inline
        // classes and records access the field directly. (A bare `__t.field` on
        // a newtype would hit the tuple wrapper — `available field is: 0`.)
        let bare = self.safe_nav_member_class_bare(&f.object);
        let is_newtype = bare
            .as_deref()
            .map(|b| self.is_wrapper_class(b))
            .unwrap_or(false);
        let is_refcell = bare
            .as_deref()
            .map(|b| self.is_refcell_class(b))
            .unwrap_or(false);
        if is_refcell {
            self.w.push_str("__t.0.borrow().");
        } else if is_newtype {
            self.w.push_str("__t.0.");
        } else {
            self.w.push_str("__t.");
        }
        self.w.push_str(&to_rust_ident(&f.field.text));
        self.w.push_str(".clone())");
    }

    /// Resolve the bare class name that an expression used as a `?.` receiver
    /// evaluates to (nullability peeled). Falls back to structural resolution
    /// through field/method chains when `expr_types` has no entry for an
    /// intermediate safe-nav sub-expression — tycheck doesn't record those
    /// spans, so a bare `expr_types` lookup misses on `a.b?.c?.…`.
    pub(crate) fn safe_nav_member_class_bare(&self, obj: &Expr) -> Option<String> {
        // Recorded-type / tracked-local fast path.
        if let Some(bare) = self.receiver_class_bare(obj) {
            return Some(bare);
        }
        // A `?.` receiver is USUALLY nullable - that is the whole point of the
        // operator - and a nullable type wraps the class rather than being one.
        // Without looking through it the class never resolved, so the lowering
        // could not tell whether the method returns `T?` and always chose
        // `.map`: `a?.next()` on a `Node? next()` produced
        // `Option<Option<Node>>`, and the next link in the chain saw the wrong
        // type.
        if let Some(juxc_tycheck::Ty::Nullable(inner)) = self.receiver_ty_of(obj) {
            if let juxc_tycheck::Ty::User { name, .. } = &*inner {
                return Some(self.lift_nested_class_name(name));
            }
        }
        match obj {
            // `recv.field` (plain or `?.`): the field's declared type's class.
            Expr::Field(f2) => {
                let owner = self.safe_nav_member_class_bare(&f2.object)?;
                let mut cur = self.lookup_class_by_bare_or_fqn(&owner);
                while let Some(s) = cur {
                    if let Some(fs) = s.fields.get(&f2.field.text) {
                        let n = fs.ty.name.segments.last()?.text.as_str();
                        return Some(n.rsplit('.').next().unwrap_or(n).to_string());
                    }
                    cur = s
                        .extends_fqn
                        .as_deref()
                        .and_then(|p| self.symbols.classes.get(p));
                }
                None
            }
            // `recv.method(...)` (plain or `?.`): the method's return type's class.
            Expr::Call(c) => {
                let Expr::Field(m) = c.callee.as_ref() else {
                    return None;
                };
                let recvc = self.safe_nav_member_class_bare(&m.object)?;
                let mut cur = self.lookup_class_by_bare_or_fqn(&recvc);
                while let Some(s) = cur {
                    if let Some(ms) = s.methods.get(&m.field.text) {
                        let (juxc_ast::ReturnType::Type(t) | juxc_ast::ReturnType::AsyncType(t)) =
                            &ms.return_type
                        else {
                            return None;
                        };
                        let n = t.name.segments.last()?.text.as_str();
                        return Some(n.rsplit('.').next().unwrap_or(n).to_string());
                    }
                    cur = s
                        .extends_fqn
                        .as_deref()
                        .and_then(|p| self.symbols.classes.get(p));
                }
                None
            }
            _ => None,
        }
    }

    /// True iff the field named by `f` is declared `T?` on the
    /// receiver's class/record. Used by `emit_safe_field` to
    /// pick between `.map` (non-nullable field) and
    /// `.and_then` (nullable field; flattens
    /// `Option<Option<T>>`).
    ///
    /// Resolution: tycheck records the receiver's full type in
    /// `expr_types`. For `obj.inner?.note`, the receiver of
    /// `?.note` is `obj.inner` which infers to
    /// `Ty::Nullable(Inner)`; we peel the nullable wrap before
    /// looking up the field. Missing info (unrecognized class,
    /// unknown field) returns false — `.map` is the safer default
    /// when in doubt; Rust surfaces real shape mismatches.
    fn safe_field_is_nullable(&self, f: &FieldExpr) -> bool {
        // Resolve the receiver's class structurally so nested safe-nav chains
        // (`a.b?.c?.field`) — whose intermediate spans tycheck doesn't record —
        // still pick `.and_then` when the projected field is itself `T?`.
        let Some(recv_bare) = self.safe_nav_member_class_bare(&f.object) else {
            return false;
        };
        let mut cur = self.lookup_class_by_bare_or_fqn(&recv_bare);
        while let Some(class) = cur {
            if let Some(field) = class.fields.get(&f.field.text) {
                return field.ty.nullable;
            }
            cur = class
                .extends_fqn
                .as_deref()
                .and_then(|p| self.symbols.classes.get(p));
        }
        // Record fallback: records are FQN-keyed; match on the bare last segment.
        if let Some(record) = self
            .symbols
            .records
            .iter()
            .find_map(|(k, v)| (k.rsplit('.').next().unwrap_or(k) == recv_bare).then_some(v))
        {
            if let Some(c) = record.components.iter().find(|c| c.name == f.field.text) {
                return c.ty.nullable;
            }
        }
        false
    }

    /// Decide whether a `.clone()` should follow a field read.
    ///
    /// Looks up the field expression's recorded `Ty` in `expr_types`:
    /// `Ty::String` or `Ty::Param(_)` require the clone (matching the
    /// two cases the old name-based pre-pass tagged). Everything else
    /// — primitives, user types, arrays — gets no clone, since their
    /// Rust counterparts are `Copy` or already passed by value.
    ///
    /// **Fallback.** When the field's type isn't in `expr_types` (the
    /// expression wasn't visited, or carries a dummy span), we fall
    /// back to looking the field up directly in `symbols.classes` /
    /// `symbols.records` via [`Self::lookup_field_type`]. If that also
    /// misses, we return `false` — the safer default in the absence of
    /// type info, since unnecessary clones on non-`Clone` types would
    /// fail to compile, while a missing clone on a `Clone` type usually
    /// just shifts a move-error around but keeps emitted Rust valid.
    pub(crate) fn field_read_needs_clone(&self, f: &FieldExpr) -> bool {
        // Resolve the field's declared type through the symbol table
        // by way of the receiver's recorded type. This is more
        // reliable than a direct `expr_types.get(&f.span)` lookup
        // because the latter is keyed by an absolute source span, and
        // interpolated-string segments (`$"… ${expr} …"`) reparse
        // their inner expressions against the segment substring —
        // those inner expressions carry spans local to the substring,
        // so several distinct interpolation sites can collide on the
        // same key in `expr_types`. Verifying via the field-name
        // lookup on the receiver's class/record signature side-steps
        // the collision: a stale receiver type just means the field
        // lookup fails and we fall back to "no clone."
        if let Some(ty) = self.lookup_field_type(f) {
            return self.ty_needs_clone_on_field_read(&ty);
        }
        // Fallback (S15): a `this`-rooted receiver often has no
        // `expr_types` entry, so the span-keyed lookup above fails —
        // resolve through the enclosing class's field table instead
        // (the same extends-chain walk the wrapper path uses).
        if matches!(&*f.object, Expr::This(_)) {
            // A RECORD's own component, read by its bare name inside one of
            // its methods. `this` carries no `expr_types` entry and a record
            // has no class field table, so both lookups above missed it and
            // `return a;` moved the `String` out of `&self` (rustc E0507).
            if let Some(record) = self.enclosing_record.as_ref() {
                if let Some(comp) =
                    record.components.iter().find(|c| c.name.text == f.field.text)
                {
                    let ty = juxc_tycheck::ty::ty_from_ref_in_env(&comp.ty, &self.symbols);
                    return self.ty_needs_clone_on_field_read(&ty);
                }
            }
            return self.wrapper_field_read_needs_clone(&f.object, &f.field.text);
        }
        false
    }

    /// True iff a field of type `ty` should auto-`.clone()` on read.
    /// Catches the standard non-`Copy` cases: `String`, generic
    /// parameters (always conservatively cloned), records (records
    /// derive `Clone` but not `Copy` unless every component is
    /// primitive — returning by value would otherwise move out of
    /// `&self`), and class references (classes always derive
    /// `Clone`, never `Copy`).
    pub(crate) fn ty_needs_clone_on_field_read(&self, ty: &Ty) -> bool {
        match ty {
            Ty::String | Ty::Param(_) | Ty::Any => true,
            // Collection / array fields are non-Copy `Vec`s etc. — a
            // VALUE-position read (`return this.items;`, S15) must
            // clone or it moves out of `&self`. Receiver positions
            // (`this.items.add(x)`, `this.items[0]`) are exempted by
            // the `emitting_method_receiver` marker, so in-place
            // mutation keeps working.
            Ty::Array { .. } => true,
            // A nullable slot is an `Option` of its payload, as `Clone` and
            // as non-`Copy` as the payload is: `h.maybe!!.push(x)` on a
            // `Vec<int>?` field reads the handle out of the object's cell,
            // and moving it out of the guard was rustc E0507.
            Ty::Nullable(inner) => self.ty_needs_clone_on_field_read(inner),
            Ty::User { name, .. } => {
                // The `Ty::User { name }` here can be either an FQN
                // (multi-package programs) or a bare class name
                // (`ty_kind_from_ref_with_params` doesn't resolve
                // FQNs from a TypeRef). Try direct lookup, then
                // fall back to a suffix scan on each kind of
                // user-type slot in the symbol table.
                // Match on the SIMPLE name (last component after both the
                // package separator `.` AND the nested-type separator `__`) of
                // BOTH the key and the queried name. A nested type's name
                // arrives mangled — `HttpServer__Config`, possibly under a
                // package (`nested.HttpServer__Config`) — which is neither a
                // bare name nor a plain dotted FQN, so the old last-`.`-segment
                // compare missed it and a wrapper-class field of a nested type
                // read out of a `.0.borrow()` guard moved instead of cloning
                // (rustc E0507). This predicate only asks "is this a (non-Copy)
                // class/enum/interface/record"; a simple-name match is
                // sufficient (a same-named type in another scope is still a
                // reference type that needs the clone).
                // Local `fn` (not a closure) so each call gets fresh borrow
                // lifetimes — a `|&str| -> &str` closure would unify the
                // input/output lifetimes and reject the cross-lifetime compares
                // below.
                fn simple(k: &str) -> &str {
                    let after_pkg = k.rsplit('.').next().unwrap_or(k);
                    after_pkg.rsplit("__").next().unwrap_or(after_pkg)
                }
                let want = simple(name.as_str());
                let resolve_record = || -> Option<&juxc_tycheck::symbol_table::RecordSig> {
                    self.symbols.records.get(name.as_str()).or_else(|| {
                        self.symbols
                            .records
                            .iter()
                            .find(|(k, _)| simple(k) == want)
                            .map(|(_, v)| v)
                    })
                };
                if let Some(record) = resolve_record() {
                    let all_copy = record
                        .components
                        .iter()
                        .all(|c| crate::analysis::field_supports_copy(&c.ty));
                    return !all_copy;
                }
                // Class / enum / interface / nested user type — clone. Classes
                // and enums derive Clone (never Copy); an interface slot is an
                // `Rc<dyn …>` (Clone = handle share). Reading any of them in a
                // value position out of the borrow guard must clone.
                let class_hit = self.symbols.classes.keys().any(|k| simple(k) == want);
                let enum_hit = self.symbols.enums.keys().any(|k| simple(k) == want);
                let iface_hit = self.symbols.interfaces.keys().any(|k| simple(k) == want);
                class_hit || enum_hit || iface_hit
            }
            _ => false,
        }
    }

    /// Resolve a field access's declared type via the symbol table.
    /// Walks `f.object`'s recorded type to find the owning class /
    /// record, then looks up `f.field.text` on it. Returns `None` for
    /// anything we can't resolve (non-user-typed receiver, missing
    /// entries, etc.).
    ///
    /// Phase H: this replaces the heuristic `string_field_names` /
    /// `generic_field_names` sets that used to drive the
    /// `.clone()` / `.to_string()` decision. The new path keys on the
    /// receiver's class/record name, which means same-named fields on
    /// unrelated classes are correctly distinguished. The class's own
    /// generic-params list flows into [`ty_kind_from_ref_with_params`]
    /// so a single-segment name matching a type param (e.g. `T` in
    /// `class Box<T> { T value; }`) lands as [`Ty::Param`] rather than
    /// the misleading `Ty::User { name: "T", … }`.
    pub(crate) fn lookup_field_type(&self, f: &FieldExpr) -> Option<Ty> {
        let object_ty = self.expr_types.get(&expr_span_of(&f.object))?;
        // Strip one layer of nullable so `e.message` where `e: Exception?` (after
        // a null-check smart-cast) still resolves through the class chain.
        let object_ty = match object_ty {
            Ty::Nullable(inner) => inner.as_ref(),
            other => other,
        };
        let Ty::User { name, .. } = object_ty else {
            return None;
        };
        // Class field — walk the inheritance chain. The chain walk
        // is generic-params-aware so a class field of type `T`
        // resolves to `Ty::Param("T")` instead of `Ty::User`.
        if let Some(ty) = self.lookup_class_field_ty_in_chain(name, &f.field.text) {
            return Some(ty);
        }
        // Record component — pull the record's own generic params for
        // the same param-vs-user distinction class fields get.
        if let Some(record) = self.symbols.records.get(name) {
            if let Some(c) = record.components.iter().find(|c| c.name == f.field.text) {
                let params: std::collections::HashSet<&str> = record
                    .generic_params
                    .iter()
                    .map(|p| p.name.text.as_str())
                    .collect();
                return Some(ty_kind_from_ref_with_params(&c.ty, &params));
            }
        }
        None
    }

    /// Walk the `extends` chain of `class_name` to find a field by
    /// name, returning its declared [`Ty`]. Mirrors the lookup tycheck
    /// name, returning its declared [`Ty`]. Mirrors the lookup tycheck
    /// does in `check::Checker::lookup_field_in_chain`. The class's
    /// own generic-params list flows through
    /// [`ty_kind_from_ref_with_params`] so single-segment names
    /// matching a type parameter resolve to [`Ty::Param`]; everything
    /// else falls through to the primitive / String / user-type
    /// branches.
    pub(crate) fn lookup_class_field_ty_in_chain(
        &self,
        class_name: &str,
        field_name: &str,
    ) -> Option<Ty> {
        // Use owned String so the cursor isn't tied to a specific ClassSig borrow — the
        // extends chain may cross package boundaries where the bare name stored in
        // `extends` (e.g. "Throwable") differs from the FQN key in `symbols.classes`
        // (e.g. "jux.std.exceptions.Throwable"). `lookup_class_by_bare_or_fqn` resolves
        // both bare and FQN spellings, so the walk succeeds across stdlib hierarchy.
        let mut cursor: Option<String> = Some(class_name.to_string());
        let mut depth = 0usize;
        while let Some(name) = cursor {
            if depth > 64 {
                return None;
            }
            let Some(class) = self.lookup_class_by_bare_or_fqn(&name) else {
                break;
            };
            if let Some(field) = class.fields.get(field_name) {
                let params: std::collections::HashSet<&str> = class
                    .generic_params
                    .iter()
                    .map(|p| p.name.text.as_str())
                    .collect();
                let ty = ty_kind_from_ref_with_params(&field.ty, &params);
                // A generic-instantiated TypeRef (`Vec<int>`)
                // converts to `Ty::Unknown` — recover the base name
                // when it resolves to a known class so downstream
                // decisions (notably the value-position auto-clone,
                // S15) see a real user type instead of a blind spot.
                if matches!(ty, Ty::Unknown) && field.ty.array_shape.is_none() {
                    if let Some(base) = field.ty.name.segments.last() {
                        if self.lookup_class_by_bare_or_fqn(&base.text).is_some() {
                            return Some(Ty::User {
                                name: base.text.clone(),
                                generic_args: Vec::new(),
                            });
                        }
                    }
                }
                return Some(ty);
            }
            // The resolved parent first: the written name is looked up again in
            // the unit being emitted, where it can mean a different class.
            cursor = class.extends_fqn.clone().or_else(|| {
                class.extends.as_ref().and_then(|t| t.name.segments.last().map(|s| s.text.clone()))
            });
            depth += 1;
        }
        None
    }

    /// Walk the `extends` chain of `class_name` to find a field, returning the
    /// bare name of the class that DECLARES it plus its `(is_static, is_final)`
    /// storage flags. Mirrors [`Self::lookup_class_field_ty_in_chain`] but hands
    /// back what the bare implicit-`this` rewrite needs. Crucially, an INHERITED
    /// field (declared in an ancestor) is found too — so a bare reference to a
    /// base-class field inside a subclass method (whether the subclass's own
    /// method or a copied inherited body, §CR.5) resolves to `this.field`, which
    /// the field emitter then routes through the `__parent` hops. The declaring
    /// class flows back so a bare reference to an inherited STATIC names the
    /// class that actually holds the storage, not the using subclass.
    /// How many `extends` levels above the class being emitted an instance
    /// field `name` is declared, when that is at least one; `None` for a field
    /// of the class itself, a static, or a name no ancestor declares.
    fn inherited_field_hops(&self, name: &str) -> Option<usize> {
        let mut cursor = self.enclosing_class.clone();
        let mut hops = 0usize;
        while let Some(class_name) = cursor {
            if hops > 64 {
                return None;
            }
            let class = self.lookup_class_by_bare_or_fqn(&class_name)?;
            if let Some(field) = class.fields.get(name) {
                return (hops > 0 && !field.is_static).then_some(hops);
            }
            cursor = class.extends_fqn.clone().or_else(|| {
                class.extends.as_ref().and_then(|t| t.name.segments.last().map(|s| s.text.clone()))
            });
            hops += 1;
        }
        None
    }

    pub(crate) fn lookup_class_field_owner_in_chain(
        &self,
        class_name: &str,
        field_name: &str,
    ) -> Option<(String, bool, bool)> {
        let mut cursor: Option<String> = Some(class_name.to_string());
        let mut depth = 0usize;
        while let Some(name) = cursor {
            if depth > 64 {
                return None;
            }
            let Some(class) = self.lookup_class_by_bare_or_fqn(&name) else {
                break;
            };
            if let Some(field) = class.fields.get(field_name) {
                // Callers write the owner into Rust as a type name, so it goes
                // back to its simple form; the walk itself followed FQNs.
                return Some((crate::backend_fqn::fqn_bare(&name).to_string(), field.is_static, field.is_final));
            }
            // The resolved parent first: the written name is looked up again in
            // the unit being emitted, where it can mean a different class.
            cursor = class.extends_fqn.clone().or_else(|| {
                class.extends.as_ref().and_then(|t| t.name.segments.last().map(|s| s.text.clone()))
            });
            depth += 1;
        }
        None
    }

    /// True when the field `field_name` of `class_name` or any ancestor is
    /// declared nullable (`T?`). Reads the field's `TypeRef.nullable` flag
    /// directly (not the erased `Ty`, which can drop nullability), so it drives
    /// the assign-time `Some(...)` coercion for both own and inherited fields.
    pub(crate) fn class_field_is_nullable_in_chain(
        &self,
        class_name: &str,
        field_name: &str,
    ) -> bool {
        let mut cursor: Option<String> = Some(class_name.to_string());
        let mut depth = 0usize;
        while let Some(cn) = cursor {
            if depth > 64 {
                return false;
            }
            let Some(class) = self.lookup_class_by_bare_or_fqn(&cn) else {
                return false;
            };
            if let Some(field) = class.fields.get(field_name) {
                return field.ty.nullable;
            }
            // The resolved parent first: the written name is looked up again in
            // the unit being emitted, where it can mean a different class.
            cursor = class.extends_fqn.clone().or_else(|| {
                class.extends.as_ref().and_then(|t| t.name.segments.last().map(|s| s.text.clone()))
            });
            depth += 1;
        }
        false
    }

    /// True when `name` is a PROPERTY of `class_name` or any ancestor (walking
    /// the `extends` chain over the class ASTs). Drives the bare implicit-`this`
    /// rewrite for a property READ: `Title` ≡ `this.Title`, which the field
    /// emitter then routes to the synthesized getter. A property and a field
    /// never share a name (the backing slot is `__prop_<Name>`), so this is
    /// consulted only after the field lookup misses.
    pub(crate) fn bare_name_is_property_in_chain(&self, class_name: &str, name: &str) -> bool {
        let mut cursor: Option<String> = Some(class_name.to_string());
        let mut depth = 0usize;
        while let Some(cn) = cursor {
            if depth > 64 {
                return false;
            }
            let Some(cd) = self.lookup_class_ast_by_bare_or_fqn(&cn) else {
                return false;
            };
            if cd.properties.iter().any(|p| p.name.text == name) {
                return true;
            }
            // The resolved parent (from the class's signature) first: the
            // written name is looked up again in the unit being emitted, where
            // it can mean a different class.
            cursor = self
                .lookup_class_by_bare_or_fqn(&cn)
                .and_then(|sig| sig.extends_fqn.clone())
                .or_else(|| cd.extends.as_ref().and_then(|t| t.name.segments.last().map(|s| s.text.clone())));
            depth += 1;
        }
        false
    }
}

/// True when emitting `expr` as the receiver of a method call (e.g.
/// `expr.len()`) requires wrapping it in parentheses to keep the
/// `.` binding correct. Atoms — identifiers, `this`, field-chains,
/// method calls, indexes — bind tighter than `.` already, so
/// they're paren-free. Composite shapes (binary ops, ranges,
/// switch-as-expression, lambdas) bind looser and need the
/// wrapping.
fn receiver_needs_parens(e: &Expr) -> bool {
    !matches!(
        e,
        Expr::Path(_)
            | Expr::This(_)
            | Expr::Field(_)
            | Expr::Call(_)
            | Expr::Index(_)
            | Expr::Literal(_)
            | Expr::InterpString(_)
            | Expr::NewObject(_)
            | Expr::NewArray(_)
            | Expr::NewArrayLit(_)
    )
}

/// Unwrap one layer of `T?` so a nullable receiver (`PathBuf?`) resolves to its
/// underlying user type for the §G.9.2 external-member check.
pub(crate) fn strip_nullable(ty: Ty) -> Ty {
    match ty {
        Ty::Nullable(inner) => *inner,
        other => other,
    }
}

impl RustEmitter {
    /// Is `field_name` of the class `object_expr` evaluates to a `ref`
    /// field (§M.13 — an `Rc<RefCell<T>>` shared-reference cell)?
    /// Walks the `extends` chain; `this`/ctor-inner receivers resolve
    /// through the enclosing class.
    pub(crate) fn field_decl_is_ref(&self, object_expr: &Expr, field_name: &str) -> bool {
        // `Counter.hits`: a STATIC field read through its class. The class
        // name is not a value, so the receiver-type route below never sees
        // it; ask the class's own table.
        if let Expr::Path(qn) = object_expr {
            if let Some(class_fqn) = self.path_resolves_to_class_in_emit(qn) {
                return self
                    .symbols
                    .classes
                    .get(&class_fqn)
                    .and_then(|c| c.fields.get(field_name))
                    .is_some_and(|fs| fs.is_static && fs.is_ref);
            }
        }
        let bare = if matches!(object_expr, Expr::This(_)) {
            self.enclosing_class.clone()
        } else {
            self.receiver_class_bare(object_expr)
                .or_else(|| self.enclosing_class.clone())
        };
        let Some(mut bare) = bare else { return false };
        for _ in 0..64 {
            let Some(cd) = self.class_ast_by_bare(&bare) else {
                return false;
            };
            if let Some(f) = cd.fields.iter().find(|f| f.name.text == field_name) {
                return f.is_ref;
            }
            match cd
                .extends
                .as_ref()
                .and_then(|t| t.name.segments.first().map(|s| s.text.clone()))
            {
                Some(parent) => bare = parent,
                None => return false,
            }
        }
        false
    }

    /// Does calling `method` on a value of the external class
    /// `type_name` MUTATE the receiver? DISCOVERED from the stub's
    /// `@MutSelf` annotation — bindgen records the real Rust
    /// `&mut self` receiver on every generated `.jux.d` method, so
    /// this stays correct when the library surface changes. The
    /// hardcoded name list below is only the fallback for stub caches
    /// generated before the marker existed.
    pub(crate) fn external_method_mutates_receiver(&self, type_name: &str, method: &str) -> bool {
        // `type_name` may already be an FQN, and when it is, the FQN is what
        // has to be resolved: `resolve_bare_class_fqn` understands both, while
        // its last segment alone found a user class of the same bare name --
        // `rust.std.Vec` measured as `Vec` beside a program's own `class Vec`,
        // which has no `push` and so no `@MutSelf` (ERRATA E102).
        let class = self
            .symbols
            .classes
            .get(type_name)
            .or_else(|| self.lookup_class_by_bare_or_fqn(type_name));
        // The method may come from a trait the type implements or is reached
        // by (Bindgen G.6.4.3), whose marker says the same thing.
        let via_trait = self
            .resolve_bare_class_fqn(type_name)
            .and_then(|fqn| self.external_type_method(&fqn, method));
        if let Some(m) = class.and_then(|c| c.methods.get(method)).or(via_trait) {
            if m.annotations.iter().any(annotation_is_mut_self) {
                return true;
            }
            // The signature exists but carries no marker — either a
            // genuinely read-only method or a pre-marker stub cache;
            // the name fallback covers the latter.
        }
        rust_std_container_method_mutates(method)
    }

    /// Whether the scanned `type_name::method` hands back a BORROW of its
    /// receiver, per the `@RustRefOut` marker bindgen derives from the real
    /// rustdoc signature (`Option<&T>` for `first` / `get`, `&mut T` for the
    /// `_mut` twins). The Jux return type drops the `&`, so this marker is the
    /// only thing that distinguishes `T? first()` from `T? pop()`.
    ///
    /// It matters because a collection is a reference type (§6.5.1): every
    /// call on one reaches through a `RefCell` guard, and a result that
    /// borrows from that guard cannot outlive it.
    /// The enum `fqn` names, following type aliases.
    ///
    /// A crate's public name for a type is often an alias for it: skia-safe
    /// publishes `EncodedImageFormat` for `skia_bindings::SkEncodedImageFormat`.
    /// `Alias.Variant` has to reach the enum the alias stands for, or the
    /// variant is emitted as a field read on a type name.
    pub(crate) fn enum_fqn_behind(&self, fqn: &str) -> Option<String> {
        if self.symbols.enums.contains_key(fqn) {
            return Some(fqn.to_string());
        }
        let mut cursor = fqn.to_string();
        for _ in 0..4 {
            let alias = self.symbols.aliases.get(&cursor)?;
            let target = alias.target.name.segments.last()?.text.clone();
            let resolved = if self.symbols.enums.contains_key(&target) {
                target.clone()
            } else {
                self.resolve_bare_type_fqn(&target)?
            };
            if self.symbols.enums.contains_key(&resolved) {
                return Some(resolved);
            }
            cursor = resolved;
        }
        None
    }

    /// Does `type_name::method` return a value that borrows its receiver
    /// without being a reference (`@RustBorrowsSelf`, e.g. `Pixmap<'_>`)?
    pub(crate) fn external_method_carries_borrow(&self, type_name: &str, method: &str) -> bool {
        self.foreign_method_sig(type_name, method).is_some_and(|m| {
            m.annotations.iter().any(|a| {
                a.name.segments.len() == 1
                    && a.name.segments[0].text.eq_ignore_ascii_case("rustborrowsself")
            })
        })
    }

    pub(crate) fn external_method_returns_borrow(&self, type_name: &str, method: &str) -> bool {
        self.foreign_method_sig(type_name, method)
            .is_some_and(|m| m.annotations.iter().any(annotation_is_rust_ref_out))
    }
}

/// Whether the stub declares parameter `idx` of `type_name::method` as a Rust
/// reference (`&Q key`).
///
/// bindgen carries the `&` through from rustdoc into `ParamSig::is_ref`, so a
/// call site can borrow exactly the arguments the real signature borrows —
/// discovered from the library, never a hand-written list of borrowing methods.
impl super::super::RustEmitter {
    /// The scanned signature of `type_name::method`, when the stub declares
    /// one.
    ///
    /// A `Some` answer means bindgen read this method out of rustdoc, so its
    /// declared return and parameter types ARE the truth and the backend must
    /// not second-guess them.
    /// Whether the scanned type `name` implements Rust `Clone`.
    pub(crate) fn class_is_rust_clone(&self, name: &str) -> bool {
        let bare = name.rsplit('.').next().unwrap_or(name);
        if self
            .lookup_class_by_bare_or_fqn(bare)
            .is_some_and(|sig| sig.annotations.iter().any(annotation_is_rust_clone))
        {
            return true;
        }
        // A foreign ENUM answers the same question: serde_json's `Value` is
        // `@RustClone`, and reading one out of a place has to copy it.
        self.symbols
            .lookup_enum(name)
            .or_else(|| self.symbols.lookup_enum(bare))
            .is_some_and(|(_, e)| e.annotations.iter().any(annotation_is_rust_clone))
    }

    /// Which `#[derive]`-able standard traits the foreign types in `tys` all
    /// have (ERRATA E97). `tys` is every type the aggregate HOLDS: a class's
    /// instance fields, a record's components.
    ///
    /// This is the question `#[derive(Clone, Debug)]` on the emitted struct
    /// really asks. It used to be approximated by "is the field's type from a
    /// crate other than `std`", which assumed every `rust.std` type is
    /// `Clone` - and `std::fs::File`, `std::net::TcpStream` and most of
    /// `std::io` are not, so a class could not hold a file at all.
    pub(crate) fn foreign_derives_of<'a>(
        &self,
        tys: impl Iterator<Item = &'a juxc_ast::TypeRef>,
    ) -> crate::analysis::ForeignDerives {
        let mut acc = crate::analysis::ForeignDerives::ALL;
        for ty in tys {
            acc.and(self.foreign_derives_of_type(ty));
        }
        acc
    }

    /// [`Self::foreign_derives_of`] for a single written type.
    pub(crate) fn foreign_derives_of_type(
        &self,
        ty: &juxc_ast::TypeRef,
    ) -> crate::analysis::ForeignDerives {
        // A raw pointer is a machine address (§L.7): it is `Copy` whatever it
        // points at, and the pointee's traits never reach the aggregate.
        if ty.ptr_depth > 0 {
            return crate::analysis::ForeignDerives::ALL;
        }
        let head = ty.name.segments.last().map(|s| s.text.as_str()).unwrap_or("");
        let mut derives = self.foreign_marker_derives(head);
        // A generic argument is part of the stored type: `Vec<File>` is only as
        // `Clone` as `File` is, which is how a foreign value reaches an
        // aggregate without ever being named as a field type of its own.
        //
        // Deliberately conservative: a container whose own `Clone` impl is
        // UNCONDITIONAL (`impl<T> Clone for Rc<T>`) is treated like one whose
        // impl is bounded (`impl<T: Clone> Clone for Vec<T>`), because the
        // marker records that the impl exists and not what it requires. The
        // cost is a derive we could have kept; the opposite error would be a
        // rustc failure the program cannot avoid, so the bias is deliberate.
        for arg in &ty.generic_args {
            if let Some(inner) = arg.as_type() {
                derives.and(self.foreign_derives_of_type(inner));
            }
        }
        // A Jux array (§6.5.2) and a §6.5.1 collection are held behind a shared
        // handle. Cloning one bumps a refcount and defaulting one makes an empty
        // one, so neither question reaches the element; `Debug` and `PartialEq`
        // still read through the cell and do.
        if ty.array_shape.is_some() || self.collection_name_is_handle(head) {
            derives.clone = true;
            derives.default = true;
        }
        // `T?` is an `Option<T>`, whose default is `None` for every `T`.
        if ty.nullable {
            derives.default = true;
        }
        derives
    }

    /// The four markers the generated stub carries for the foreign type named
    /// `bare`, or [`crate::analysis::ForeignDerives::ALL`] when the name is not
    /// a foreign type at all (a Jux class, a record, a primitive, a type
    /// parameter) or names a type no stub described.
    fn foreign_marker_derives(&self, bare: &str) -> crate::analysis::ForeignDerives {
        // A type the PROGRAM declares shadows a foreign one of the same name
        // (JLS 6.4.1), and answers for itself.
        if self.bare_name_is_user_type(bare) {
            return crate::analysis::ForeignDerives::ALL;
        }
        let annotations = match self.lookup_class_by_bare_or_fqn(bare).filter(|c| c.is_external) {
            Some(sig) => &sig.annotations,
            None => match self.symbols.lookup_enum(bare).filter(|(_, e)| e.is_external) {
                Some((_, e)) => &e.annotations,
                // Not foreign, or foreign and never described: say nothing
                // rather than guess, which is what the old crate-name test did.
                None => return crate::analysis::ForeignDerives::ALL,
            },
        };
        let declares = |marker: &str| {
            annotations.iter().any(|a| {
                a.name.segments.len() == 1 && a.name.segments[0].text.eq_ignore_ascii_case(marker)
            })
        };
        crate::analysis::ForeignDerives {
            clone: declares("rustclone"),
            debug: declares("rustdebug"),
            partial_eq: declares("rustpartialeq"),
            default: declares("rustdefault"),
        }
    }

    pub(crate) fn external_method_sig(
        &self,
        type_name: &str,
        method: &str,
    ) -> Option<&juxc_tycheck::symbol_table::MethodSig> {
        self.foreign_method_sig(type_name, method)
    }

    /// By-NAME twin of [`Self::callee_param_is_foreign_slice`]: parameter
    /// `idx` of `type_name::method` is a Jux array (`T[]`), which bindgen
    /// produces for a Rust slice. The real signature takes it by reference, so
    /// the call site has to borrow it - and unlike a scalar `&T` slot, a slice
    /// carries no `&` marker to notice (§G.3.4).
    ///
    /// Without this, `emit_foreign_call_args` passed an owned value into a
    /// `&[T]` slot: `v.extend_from_slice(other)` failed rustc E0308 for a plain
    /// Jux array as well as for a collection handle.
    /// Parameter `idx` of the foreign method `type_name.method`, whether the
    /// type declares the method or a trait gives it to the type (Bindgen
    /// G.6.4.3: `shuffle` on a `Vec` is `SliceRandom`'s).
    fn external_param(
        &self,
        type_name: &str,
        method: &str,
        idx: usize,
    ) -> Option<&juxc_tycheck::symbol_table::ParamSig> {
        self.foreign_method_sig(type_name, method).and_then(|m| m.params.get(idx))
    }

    /// The stub signature of the foreign method `type_name.method`: the type's
    /// own, or one reached through a foreign trait.
    ///
    /// The type may be a foreign ENUM as readily as a foreign class, so the
    /// name resolves as a TYPE rather than only as a class; see
    /// [`Self::external_type_method`], which reads the members of either.
    pub(crate) fn foreign_method_sig(
        &self,
        type_name: &str,
        method: &str,
    ) -> Option<&juxc_tycheck::symbol_table::MethodSig> {
        let bare = type_name.rsplit('.').next().unwrap_or(type_name);
        let fqn = if self.symbols.classes.contains_key(type_name)
            || self.symbols.enums.contains_key(type_name)
        {
            Some(type_name.to_string())
        } else {
            self.resolve_bare_class_fqn(bare).or_else(|| self.resolve_bare_type_fqn(bare))
        };
        if let Some(m) = fqn.as_deref().and_then(|f| self.external_type_method(f, method)) {
            return Some(m);
        }
        // Resolved from the written name, with the last segment only as the
        // retry: a bare `Vec` beside a program's own `class Vec` found THAT
        // class and reported the foreign method missing (ERRATA E102).
        self.lookup_class_by_bare_or_fqn(type_name)
            .or_else(|| self.lookup_class_by_bare_or_fqn(bare))
            .and_then(|c| c.methods.get(method))
    }

    /// Whether foreign parameter `idx` is typed by one of the METHOD's own type
    /// parameters (`join<Separator>(Separator sep)`), rather than by a concrete
    /// type or the class's parameters. A Jux `String` goes into such a slot as
    /// `&str` (Bindgen G.6.4.4).
    pub(crate) fn external_param_is_method_generic(
        &self,
        type_name: &str,
        method: &str,
        idx: usize,
    ) -> bool {
        // Foreign methods only: a Jux generic method takes its argument as
        // the Jux type says, `String` and all.
        let bare = type_name.rsplit('.').next().unwrap_or(type_name);
        if !self
            .symbols
            .classes
            .get(type_name)
            .or_else(|| self.lookup_class_by_bare_or_fqn(bare))
            .is_some_and(|c| c.is_external)
        {
            return false;
        }
        let Some(m) = self.foreign_method_sig(type_name, method) else {
            return false;
        };
        let Some(p) = m.params.get(idx) else {
            return false;
        };
        // A slot the signature already borrows (`contains_key(&Q key)`) is
        // lent by the borrow path: passing `&str` there would make it `&&str`.
        p.ty.array_shape.is_none()
            && p.ty.generic_args.is_empty()
            && !p.is_ref
            && !p.is_mut_ref
            && p.ty.name.segments.len() == 1
            && m.generic_params.iter().any(|g| g.name.text == p.ty.name.segments[0].text)
    }

    pub(crate) fn external_param_is_slice(
        &self,
        type_name: &str,
        method: &str,
        idx: usize,
    ) -> bool {
        self.external_param(type_name, method, idx)
            .is_some_and(|p| p.ty.array_shape.is_some() && !p.is_ref)
    }

    /// The position `N` of a foreign tuple struct's field `_N`, when `object`
    /// is a value of a foreign type marked `@RustTuple` (`Mm(pub f32)`), else
    /// `None`.
    pub(crate) fn foreign_tuple_field(&self, object: &Expr, name: &str) -> Option<String> {
        let index = name.strip_prefix('_')?;
        if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let ty = self.receiver_ty_of(object)?;
        let juxc_tycheck::Ty::User { name: class, .. } = strip_nullable(ty) else {
            return None;
        };
        let sig = self
            .symbols
            .classes
            .get(class.as_str())
            .or_else(|| self.lookup_class_by_bare_or_fqn(class.rsplit('.').next().unwrap_or(&class)))?;
        let tuple = sig.is_external
            && sig
                .annotations
                .iter()
                .any(|a| a.name.segments.len() == 1 && a.name.segments[0].text.eq_ignore_ascii_case("rusttuple"));
        tuple.then(|| index.to_string())
    }

    pub(crate) fn external_param_is_by_ref(
        &self,
        type_name: &str,
        method: &str,
        idx: usize,
    ) -> bool {
        self.external_param(type_name, method, idx).is_some_and(|p| p.is_ref)
    }

    /// Whether the foreign parameter is an exclusive borrow (`&mut R`): the
    /// callee writes through it, so the call lends the caller's own place.
    pub(crate) fn external_param_is_mut_ref(
        &self,
        type_name: &str,
        method: &str,
        idx: usize,
    ) -> bool {
        self.external_param(type_name, method, idx).is_some_and(|p| p.is_mut_ref)
    }
}

/// True when an annotation names the bindgen `@RustClone` marker — the Rust
/// type implements `Clone`, read from its real trait impls.
pub(crate) fn annotation_is_rust_clone(a: &juxc_ast::Annotation) -> bool {
    a.name.segments.len() == 1 && a.name.segments[0].text.eq_ignore_ascii_case("rustclone")
}

/// True when an annotation names the bindgen `@RustCollection` marker -- the
/// type implements `Extend` or `FromIterator`, so a value of it is a §6.5.1
/// collection and takes the shared handle.
pub(crate) fn annotation_is_rust_collection(a: &juxc_ast::Annotation) -> bool {
    a.name.segments.len() == 1 && a.name.segments[0].text.eq_ignore_ascii_case("rustcollection")
}

/// The trait path a stub's `@RustTrait("std::convert::From<_>")` names: the
/// member is the type's only through that trait impl, and is reached as
/// `<Type as Trait>::member` (sweep C3).
pub(crate) fn rust_trait_annotation(annotations: &[juxc_ast::Annotation]) -> Option<String> {
    annotations.iter().find_map(|a| {
        let named = a.name.segments.len() == 1 && a.name.segments[0].text.eq_ignore_ascii_case("rusttrait");
        match a.args.first() {
            Some(juxc_ast::AnnotationArg::Positional(juxc_ast::Expr::Literal(juxc_ast::Literal::String(s)))) if named => {
                Some(s.clone())
            }
            _ => None,
        }
    })
}

/// True when an annotation names the bindgen `@MutSelf` marker
/// (annotations are case-insensitive per the Jux rules).
pub(crate) fn annotation_is_rust_ref_out(a: &juxc_ast::Annotation) -> bool {
    a.name.segments.len() == 1 && a.name.segments[0].text.eq_ignore_ascii_case("rustrefout")
}

/// Whether the scanned method is marked `@MutSelf`.
pub(crate) fn annotation_is_mut_self(a: &juxc_ast::Annotation) -> bool {
    a.name.segments.len() == 1 && a.name.segments[0].text.eq_ignore_ascii_case("mutself")
}

/// FALLBACK ONLY (see [`RustEmitter::external_method_mutates_receiver`]):
/// known mutating methods of the Rust-std containers, used when a stub
/// predates the `@MutSelf` marker. New/renamed library methods are
/// covered by the marker, not this list.
fn rust_std_container_method_mutates(method: &str) -> bool {
    matches!(
        method,
        "push"
            | "pop"
            | "insert"
            | "remove"
            | "clear"
            | "truncate"
            | "retain"
            | "dedup"
            | "sort"
            | "sort_by"
            | "sort_by_key"
            | "sort_unstable"
            | "sort_unstable_by"
            | "reverse"
            | "extend"
            | "append"
            | "resize"
            | "fill"
            | "swap"
            | "swap_remove"
            | "drain"
            | "split_off"
            | "push_back"
            | "push_front"
            | "pop_back"
            | "pop_front"
            | "rotate_left"
            | "rotate_right"
            | "make_contiguous"
            | "push_str"
            | "shrink_to_fit"
            | "reserve"
    )
}

/// Maps a `<primitive-type-name>.<CONSTANT>` access (§K.11) to the Rust
/// associated constant, or `None` when the pair isn't a numeric constant.
/// Float `MIN_VALUE` is the smallest POSITIVE value per the spec (Java's
/// `Double.MIN_VALUE` convention), which is Rust's `MIN_POSITIVE`.
pub(crate) fn numeric_constant(type_name: &str, field: &str) -> Option<String> {
    let rust_ty = match type_name {
        "byte" => "i8",
        "ubyte" => "u8",
        "short" => "i16",
        "ushort" => "u16",
        "int" => "isize",
        "uint" => "usize",
        "long" => "i64",
        "ulong" => "u64",
        "float" => "f32",
        "double" => "f64",
        "i8" => "i8",
        "u8" => "u8",
        "i16" => "i16",
        "u16" => "u16",
        "i32" => "i32",
        "u32" => "u32",
        "i64" => "i64",
        "u64" => "u64",
        "f32" => "f32",
        "f64" => "f64",
        _ => return None,
    };
    let is_float = matches!(rust_ty, "f32" | "f64");
    let rust_const = match field {
        // Java's `MIN_VALUE` is the smallest POSITIVE value, subnormal
        // included (`4.9E-324`); Rust's `MIN_POSITIVE` is the smallest normal
        // one, a different number. The bit pattern `1` is the former.
        "MIN_VALUE" if is_float => return Some(format!("{rust_ty}::from_bits(1)")),
        "MIN_VALUE" => "MIN",
        "MAX_VALUE" => "MAX",
        "NAN" if is_float => "NAN",
        "POSITIVE_INFINITY" if is_float => "INFINITY",
        "NEGATIVE_INFINITY" if is_float => "NEG_INFINITY",
        "EPSILON" if is_float => "EPSILON",
        _ => return None,
    };
    Some(format!("{rust_ty}::{rust_const}"))
}

/// The element type an index read yields, for either container shape.
///
/// A Jux array is `Ty::Array`, but a `rust.std` container is a `Ty::User` whose
/// element sits in a generic argument — `Vec<T>` and `VecDeque<T>` at 0, a map
/// at 1 (indexing a map yields its VALUE). Only understanding the array shape
/// meant a `Vec<UserClass>` field indexed and returned moved out of the vector
/// (rustc E0507) because the share-clone never fired.
pub(crate) fn indexed_element_ty(container: &juxc_tycheck::Ty) -> Option<juxc_tycheck::Ty> {
    match container {
        juxc_tycheck::Ty::Array { element, .. } => Some((**element).clone()),
        juxc_tycheck::Ty::User { name, generic_args } => {
            match name.rsplit('.').next().unwrap_or(name) {
                "Vec" | "VecDeque" | "HashSet" | "BTreeSet" => generic_args.first().cloned(),
                "HashMap" | "BTreeMap" => generic_args.get(1).cloned(),
                _ => None,
            }
        }
        juxc_tycheck::Ty::Nullable(inner) => indexed_element_ty(inner),
        _ => None,
    }
}
