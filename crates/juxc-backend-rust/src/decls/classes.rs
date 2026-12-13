//! Jux class declarations → Rust `pub struct` + inherent impl + marker
//! trait + interface trait impls + per-method emission. Constructor
//! and operator emission live in sibling modules ([`super::constructors`],
//! [`super::operators`]) — those got split out because the class file
//! was getting unwieldy.

use std::collections::HashSet;

use juxc_ast::{FnDecl, OperatorKind, ReturnType};
use juxc_tycheck::symbol_table::MethodSig;

use crate::analysis::{body_writes_to_this, collect_mutated_names};
use crate::RustEmitter;
use juxc_lex::to_rust_ident;

/// `method_targets` marker for an interface property contract met by a public
/// field (JUX-MISSING-DEFS §M.7.10); no Rust path can spell it.
const FIELD_BACKED_TARGET: &str = "#field";

impl RustEmitter {
    /// Emit a Jux class declaration as a Rust `pub struct` plus an
    /// `impl` block carrying its constructor and methods.
    ///
    /// **Constructor lowering.** A Jux constructor body runs statement-
    /// by-statement, doing `this.field = …` assignments. Rust struct
    /// literals require all fields up-front, so we synthesize a builder
    /// pattern:
    ///
    /// ```text
    /// pub fn new(x: isize) -> Self {
    ///     let mut __self = Self { x: 0, y: 0 };  // defaults
    ///     __self.x = x;                          // body, with this→__self
    ///     __self
    /// }
    /// ```
    ///
    /// `this` in the constructor body rewrites to `__self`. Inside
    /// instance methods it rewrites to `self`. This rewrite is controlled
    /// by the [`Self::this_alias`] field, which we set for the duration
    /// of each constructor/method emission.
    ///
    /// **Receiver kind for methods.** Methods that assign to `self.field`
    /// need `&mut self`; otherwise `&self`. We re-run `collect_mutated_names`
    /// over the body and look for the `__this__` sentinel that
    /// `emit_assign` produces for `this.field = …` patterns. Plain locals
    /// in the body still drive `let mut` promotion as before.
    pub(crate) fn emit_class_decl(&mut self, class_decl: &juxc_ast::ClassDecl) {
        // **Stdlib intrinsic skip.** A small fixed set of stdlib class names
        // lower to Rust std host types — the Jux source files under `jux.std/*`
        // document their API but the compiler owns the actual implementation.
        // Suppress struct emission for those so we don't end up with a duplicate
        // definition next to the std container.
        if class_decl.name.text == "File"
            || class_decl.name.text == "Path"
            || class_decl.name.text == "Console"
        {
            let pkg = self.current_package_path();
            if pkg == "jux.std.io" {
                return;
            }
        }
        if class_decl.name.text == "Worker"
            || class_decl.name.text == "Task"
            || class_decl.name.text == "AtomicInt"
            || class_decl.name.text == "AtomicLong"
            || class_decl.name.text == "Mutex"
        {
            let pkg = self.current_package_path();
            if pkg == "jux.std.concurrent" {
                return;
            }
        }
        if class_decl.name.text == "Clock" || class_decl.name.text == "Instant" {
            let pkg = self.current_package_path();
            if pkg == "jux.std.time" {
                return;
            }
        }
        // **A sealed class has no lowering of its own** (ERRATA E101, §CR.5.6).
        // It is a base class, and it takes the same `Rc<dyn <Name>Kind>` shape
        // every other polymorphic base takes, so the branches below decide it
        // with no reference to `sealed` at all.
        //
        // An earlier draft turned a sealed base with no state into a Rust enum
        // of its permitted subclasses, each variant wrapping the subclass
        // struct. That made the whole hierarchy a VALUE hierarchy, which
        // contradicts the foundational commitment that a class is a shared
        // reference (§CR.4.1): two `Shape`-typed names for one object stopped
        // being one object, a subclass would not go into a `Vec<Shape>`
        // (rustc E0308) and the enum's `&self` match dispatcher could not
        // reach a `&mut self` override (rustc E0596). `sealed` still restricts
        // who may extend (E0422) and still makes a `switch` over the base
        // exhaustive without a `default` (E0440); both are front-end facts and
        // neither needs a representation of its own.
        // (Migrated to Writer indent-aware API)
        // Track the enclosing class so `Expr::Path` emission can
        // rewrite a bare reference to a static field (`a` inside
        // `class Test` → `Test.a`) to the qualified form the
        // existing static-field lowering knows how to handle. We
        // restore the previous value at the end of emission so
        // nested-class scenarios (Phase-2) compose correctly.
        let prev_enclosing = self.enclosing_class.take();
        self.enclosing_class = Some(class_decl.name.text.clone());
        let prev_has_static_init = self.emitting_class_has_static_init;
        // Blocks, or static field initializers with effects the symbol table
        // found (§S.4.1): either way the class initializes as one step.
        self.emitting_class_has_static_init = !class_decl.static_init_blocks.is_empty()
            || self
                .lookup_class_by_bare_or_fqn(&class_decl.name.text)
                .is_some_and(|c| c.has_static_init);
        // `int`-typed const-generic params (`<int N>`) are visible to
        // every body in the class; bare value reads of `N` emit
        // `(N as isize)` (see `const_int_params`). Restored at the end
        // alongside `enclosing_class`.
        let prev_const_ints = std::mem::take(&mut self.const_int_params);
        self.const_int_params = crate::collect_const_int_params(&class_decl.generic_params);
        let prev_type_params = std::mem::take(&mut self.current_type_params);
        self.current_type_params = crate::collect_type_param_names(&class_decl.generic_params);
        // Track the class params' BOUNDS too, so `<R extends K>` method generics
        // can expand `K` to its bounds when emitting (`R: Id + Named + …`).
        let prev_type_param_bounds = std::mem::take(&mut self.type_param_bounds);
        self.type_param_bounds = crate::collect_type_param_bounds(&class_decl.generic_params);
        // **Wrapper-shape branch (Phase A, §CR.4.1 / §CR.5.1 / §CR.6).**
        // Classes in `wrapper_classes` lower to the shared-mutation,
        // interior-mutable wrapper shape so Jux gets Java reference
        // semantics: every alias of an instance shares one
        // `Rc<RefCell<C_Inner>>`, and a mutation through any handle is
        // visible through all of them. The set is computed globally by
        // `compute_wrapper_classes`, which already excludes generic /
        // exception / intrinsic classes and rolls each `extends`
        // hierarchy up as a unit — so membership is the only gate
        // needed here. Both leaf simple classes AND
        // hierarchy members (incl. abstract parents) flow into
        // `emit_wrapper_class_decl`, which branches on `extends`.
        // Which representation the selector gave the class (§CR.9 Phase D),
        // for a reader of the generated Rust. Not `// JUX:`, which is the
        // source-marker prefix the driver maps lines by.
        if let Some(label) = self.class_rep_label(&class_decl.name.text) {
            self.w.line(&format!("// JUX-REP: {label}"));
        }
        if self.is_wrapper_class(&class_decl.name.text) {
            self.emit_wrapper_class_decl(class_decl);
            self.enclosing_class = prev_enclosing;
            self.emitting_class_has_static_init = prev_has_static_init;
            self.const_int_params = prev_const_ints;
            self.current_type_params = prev_type_params;
            self.type_param_bounds = prev_type_param_bounds;
            return;
        }
        // Derive `Clone` unconditionally. `Debug` is never derived: a class's
        // debug form IS its string form (§O.7.1, ERRATA E107), so the impl is
        // written out beside the `Display` it forwards to. That also settles two
        // cases the derive could not reach on its own, a function-typed field
        // (`Rc<dyn Fn()>` has no `Debug`) and a field of a foreign type with
        // none (ERRATA E97): the forwarding body never looks at a field.
        // What the FOREIGN types among the instance fields allow (ERRATA E97).
        // A field of a Rust type that is not `Clone` (`std::fs::File`) or not
        // `Debug` takes that trait off the derive list; a `Debug` the struct
        // cannot derive is written by hand below, so the type still prints.
        let foreign = self.foreign_derives_of(
            class_decl.fields.iter().filter(|f| !f.is_static).filter_map(|f| f.ty.as_ref()),
        );
        // A `@layout(c)` value struct (§L.1.2) gets a C-compatible layout and is
        // `Copy` (its fields are primitives / pointers / other `@layout(c)`
        // structs), giving Jux's "copied on assignment" value semantics.
        //
        // `PartialEq` carries the structural `operator==` a struct gets without
        // writing one (Operators §O.1); each permitted field type has one, so
        // the derive always holds. Without it a record with a struct component
        // could not have its own `==` and did not compile. A struct that
        // declares `operator==` (or deletes it) gets that instead, and so does
        // one declaring `operator<=>`, whose `PartialEq` bridge is synthesized
        // with the operator impls; a derive beside either would be a second
        // `impl PartialEq`.
        let is_value_struct = class_decl.is_struct;
        // A value struct's `Eq` / `Hash`, from the shared plan (§O.3.1): the
        // fields are its components. Used by the derive line and again after
        // the operator bridges, where a float field's `Hash` is written.
        let struct_hash_plan = is_value_struct.then(|| {
            let fields: Vec<&juxc_ast::TypeRef> =
                class_decl.fields.iter().filter(|f| !f.is_static).filter_map(|f| f.ty.as_ref()).collect();
            let legacy_eq = fields.iter().all(|t| crate::analysis::field_supports_eq(t));
            let pkg = self.current_package_path();
            let fqn = if pkg.is_empty() {
                class_decl.name.text.clone()
            } else {
                format!("{pkg}.{}", class_decl.name.text)
            };
            self.value_hash_plan(&fqn, &fields, &class_decl.operators, legacy_eq)
        });
        let declares_equality = class_decl
            .operators
            .iter()
            .any(|o| matches!(o.kind, OperatorKind::Eq | OperatorKind::Cmp));
        if is_value_struct {
            // A value struct (ERRATA E20) derives what a record would, from its
            // field types: `Copy` when every field copies, `Eq`/`Hash` when
            // every field has them (a `double` does not). `Default` comes from
            // the class path's own impl. `@layout(c)` adds the C layout.
            if crate::is_layout_c_struct(class_decl) {
                self.w.line("#[repr(C)]");
            }
            let plan = struct_hash_plan.unwrap_or_default();
            let mut derives = Vec::new();
            if foreign.clone {
                derives.push("Clone");
            }
            // `Copy: Clone` and `Eq: PartialEq`, so each of those follows the
            // trait it depends on off the list rather than leaving rustc to
            // report the pair (ERRATA E97).
            if self.struct_is_copy(class_decl) && foreign.clone {
                derives.push("Copy");
            }
            if !declares_equality && foreign.partial_eq {
                derives.push("PartialEq");
            }
            if plan.derive_eq && foreign.partial_eq {
                derives.push("Eq");
            }
            if plan.derive_hash {
                derives.push("Hash");
            }
            if !derives.is_empty() {
                self.w.line(&format!("#[derive({})]", derives.join(", ")));
            }
        } else {
            let mut derives = Vec::new();
            if foreign.clone {
                derives.push("Clone");
            }
            if !derives.is_empty() {
                self.w.line(&format!("#[derive({})]", derives.join(", ")));
            }
        }
        crate::emit_align_attribute(&mut self.w, &class_decl.annotations);
        // pub struct Name<T, U> { …fields… }
        self.w.emit_indent();
        self.emit_visibility(class_decl.visibility);
        self.w.push_str("struct ");
        self.w.push_str(&to_rust_ident(&class_decl.name.text));
        // The struct's own type params carry `Clone + Debug` (the `#[derive]`
        // above needs them, and a generic field `Box<T>` propagates Box's own
        // `T: Clone + Debug` bound) — same as the wrapper-inner struct and every
        // impl header for this class. Without it the declaration is bare `<T>`
        // while the field/derive demand the bound (rustc E0277).
        self.emit_generic_params_with_clone_bound(&class_decl.generic_params);
        self.w.push_str(" {\n");
        self.w.indent_inc();
        // Inheritance: embed the parent struct as `__parent`. Field
        // access on the child auto-dereffs through `impl Deref<Target=Parent>`
        // (emitted below), so `child.parent_field` and inherited
        // method calls Just Work. Always emit `__parent` first so the
        // struct layout is consistent across the hierarchy.
        // A sealed parent needs no special case here: it emits an ordinary
        // struct like any other base (ERRATA E101), so `__parent` embeds the
        // same way. The enum lowering used to make a subclass BE a variant and
        // skip this field, which is why a stateful sealed base once emitted
        // inherited fields that existed nowhere.
        //
        // Rust drops fields in declaration order; §S.5.2 asks for the
        // reverse, parent last. Where that is observable (see
        // `fields_drop_in_reverse`) the struct lists them the other way.
        let reverse = self.fields_drop_in_reverse(class_decl);
        let emit_parent = |this: &mut Self| {
            if let Some(parent_ty) = &class_decl.extends {
                this.w.emit_indent();
                // `pub` so cross-package consumers can reach the
                // slice — catch-clause upcasts (`(*payload).__parent`)
                // run in the CATCHING package, not the declaring one.
                this.w.push_str("pub __parent: ");
                this.emit_type_as_rust(parent_ty);
                this.w.push_str(",\n");
            }
        };
        if !reverse {
            emit_parent(self);
        }
        for field in field_drop_order(&class_decl.fields, reverse) {
            // Static fields live on the class, not the instance —
            // skip them here. They land below as `pub const` /
            // `pub static` items inside the `impl Foo { … }`.
            if field.is_static {
                continue;
            }
            self.w.emit_indent();
            self.emit_visibility(field.visibility);
            self.w.push_str(&to_rust_ident(&field.name.text));
            self.w.push_str(": ");
            let fty = juxc_tycheck::resolved_field_type(field);
            // §P.2: `observer<T>` fields — arity-aware lowering, same
            // rule as the wrapper path (shape read from the lambda
            // initializer; recorded for `.observers.attach` routing).
            if fty.name.segments.len() == 1
                && fty.name.segments[0].text == "observer"
                && fty.fn_shape.is_none()
            {
                let arity = match &field.default {
                    Some(juxc_ast::Expr::Lambda(l)) => l.params.len(),
                    _ => 2,
                };
                self.observer_shapes.insert(field.name.text.clone(), arity);
                self.emit_observer_var_type(&fty, arity);
                self.w.push_str(",\n");
                continue;
            }
            // `ref` field (§M.13): the slot is a SHARED reference cell.
            if field.is_ref {
                self.w.push_str("std::rc::Rc<crate::JuxCell<");
                self.emit_field_type_as_rust(&fty);
                self.w.push_str(">>,\n");
                continue;
            }
            // Field-position type mapping (String → owned `String`).
            self.emit_field_type_as_rust(&fty);
            self.w.push_str(",\n");
        }
        if reverse {
            emit_parent(self);
        }
        // PhantomData for type params used only in method/sub-param bounds
        // (`Registry<K, V, N>` where `K` constrains `V` but appears in no
        // field). Rust's E0392 "type parameter never used" requires every
        // declared param to appear in the struct body; a zero-sized
        // `PhantomData<K>` field satisfies that without changing layout.
        // `#[derive(Clone, Debug)]` cover `PhantomData` already.
        for phantom in crate::unused_class_type_params(class_decl) {
            self.w.emit_indent();
            self.w.push_str("pub(crate) __phantom_");
            self.w.push_str(&phantom);
            self.w.push_str(": std::marker::PhantomData<");
            self.w.push_str(&phantom);
            self.w.push_str(">,\n");
        }
        self.w.indent_dec();
        self.w.line("}");
        // A `@layout(c)` struct's default value (JUX-LANG-V1 §5.5): each field
        // at its initializer, or at its type's own default. Written out rather
        // than derived, because a raw-pointer field (`*mut T`) has no `Default`
        // and an initializer is not something a derive can see. It is what
        // `new S[n]` fills its elements with.
        if is_value_struct {
            let name = to_rust_ident(&class_decl.name.text);
            self.w.line(&format!("impl Default for {name} {{"));
            self.w.indent_inc();
            self.w.line("fn default() -> Self {");
            self.w.indent_inc();
            self.w.line("Self {");
            self.w.indent_inc();
            for field in class_decl.fields.iter().filter(|f| !f.is_static) {
                self.w.emit_indent();
                self.w.push_str(&to_rust_ident(&field.name.text));
                self.w.push_str(": ");
                match &field.default {
                    Some(default) => self.emit_ctor_field_init(field.ty.as_ref(), default),
                    None => self.emit_field_storage_default(field),
                }
                self.w.push_str(",\n");
            }
            self.w.indent_dec();
            self.w.line("}");
            self.w.indent_dec();
            self.w.line("}");
            self.w.indent_dec();
            self.w.line("}");
        }
        self.w.newline();

        // Auto-`From<Sub> for Parent` for an **open value hierarchy**. Extracts
        // the parent slice from the subclass via `__parent`, giving the user a
        // working `void greet(Animal a) { } ;  greet(new Dog(...))` shape at the
        // cost of dropping the subclass's identity at the upcast boundary.
        // Phase-1 limitation: methods overridden in the subclass DO NOT fire
        // after upcasting through this conversion — Java's virtual dispatch
        // through value types isn't expressible without dyn dispatch.
        //
        // **For full polymorphism the parent must be a polymorphic base**, which
        // it is whenever some class extends it: a `Parent`-typed slot is then
        // `Rc<dyn ParentKind>` and the upcast preserves identity. `sealed` is
        // not what buys that (ERRATA E101); being extended is.
        if let Some(parent_ty) = &class_decl.extends {
            if let Some(parent_bare) = parent_ty
                .name
                .segments
                .last()
                .map(|s| s.text.as_str())
            {
                // Skip the slicing upcast for a **polymorphic base**: a
                // `Parent`-typed slot is `Rc<dyn ParentKind>`, and the upcast
                // wraps (`Rc::new(child) as Rc<dyn ParentKind>`,
                // identity-preserving) instead of extracting `__parent`.
                if !self.is_poly_base_class(parent_bare) {
                    self.w.emit_indent();
                    // Generic classes need `impl<T: Clone + Debug>` before
                    // `From<Child<T>>` — otherwise `T` is out of scope (E0412).
                    self.w.push_str("impl");
                    self.emit_generic_params_with_clone_bound(&class_decl.generic_params);
                    self.w.push_str(" From<");
                    self.w.push_str(&to_rust_ident(&class_decl.name.text));
                    self.emit_generic_params_as_args(&class_decl.generic_params);
                    self.w.push_str("> for ");
                    // Route through the type emitter (NOT the bare
                    // name) so a cross-package parent gets its
                    // `crate::…` rooting — `extends Exception`
                    // reaches `crate::jux::std::exceptions::
                    // Exception`, same as the Deref target below.
                    self.emit_type_as_rust(parent_ty);
                    self.w.push_str(" { fn from(v: ");
                    self.w.push_str(&to_rust_ident(&class_decl.name.text));
                    self.emit_generic_params_as_args(&class_decl.generic_params);
                    self.w.push_str(") -> Self { v.__parent } }\n");
                }
            }
        }
        // Emit Deref + DerefMut impls for child classes so inherited
        // methods and field access flow through Rust's auto-deref —
        // `child.method()` finds methods on the parent transparently,
        // `child.parent_field = x` works via DerefMut, etc.
        //
        // A sealed parent takes this path too: it is a struct like any other
        // base (ERRATA E101), so there IS something to deref to.
        if let Some(parent_ty) = &class_decl.extends {
            // impl Deref for Child { type Target = Parent; … }
            // Use emit_generic_params_with_clone_bound so generic children like
            // `Child<T>` get `impl<T: Clone + Debug>` — plain `impl<T>` fails
            // to satisfy the struct's own `T: Clone + Debug` requirement (E0277).
            self.w.emit_indent();
            self.w.push_str("impl");
            self.emit_generic_params_with_clone_bound(&class_decl.generic_params);
            self.w.push_str(" std::ops::Deref for ");
            self.w.push_str(&to_rust_ident(&class_decl.name.text));
            self.emit_generic_params_as_args(&class_decl.generic_params);
            self.w.push_str(" {\n");
            self.w.indent_inc();
            self.w.emit_indent();
            self.w.push_str("type Target = ");
            self.emit_type_as_rust(parent_ty);
            self.w.push_str(";\n");
            self.w.line("fn deref(&self) -> &Self::Target { &self.__parent }");
            self.w.indent_dec();
            self.w.line("}");
            self.w.newline();
            // impl DerefMut for Child { … }
            self.w.emit_indent();
            self.w.push_str("impl");
            self.emit_generic_params_with_clone_bound(&class_decl.generic_params);
            self.w.push_str(" std::ops::DerefMut for ");
            self.w.push_str(&to_rust_ident(&class_decl.name.text));
            self.emit_generic_params_as_args(&class_decl.generic_params);
            self.w.push_str(" {\n");
            self.w.indent_inc();
            self.w.line("fn deref_mut(&mut self) -> &mut Self::Target { &mut self.__parent }");
            self.w.indent_dec();
            self.w.line("}");
            self.w.newline();
        }

        // impl[<T: Clone, U: Clone>] Name<T, U> { …members… }
        //
        // For generic classes we emit a `T: Clone` bound on every type
        // parameter (Phase-1 simplification). Reads of generic-typed
        // fields call `.clone()`, so they need the bound. Every Jux
        // primitive and emitted class/enum is `Clone`, so the
        // constraint never blocks a real Jux program. Replace with
        // proper user-declared bounds once `<T extends Animal>` lands.
        self.w.emit_indent();
        self.w.push_str("impl");
        // A generic param that's formatted in a method body
        // (interpolation / print / concat) additionally needs
        // `std::fmt::Display` on the inherent impl so the emitted
        // `format!`/`println!` type-checks. Only the formatted params
        // pick up the bound; purely-stored params keep `Clone + Debug`.
        let defaulted = Self::class_default_bound_params(class_decl);
        let declared = Self::class_declared_types(class_decl);
        self.collect_key_bound_params(&class_decl.generic_params, declared.iter());
        self.collect_equality_bound_params(class_decl);
        self.emit_generic_params_with_bounds(&class_decl.generic_params, &defaulted);
        self.w.push(' ');
        self.w.push_str(&to_rust_ident(&class_decl.name.text));
        self.emit_generic_params_as_args(&class_decl.generic_params);
        self.w.push_str(" {\n");

        // Static fields split two ways:
        //
        //   - `final` / `const` static → emitted as `pub const`
        //     inside this inherent impl, so `Foo::X` works in Rust.
        //   - Plain `static` (mutable) → lifted out and emitted at
        //     module scope as `LazyLock<Mutex<T>>` after the impl
        //     block, because Rust forbids `static` items inside
        //     `impl` blocks. See `emit_mutable_static_field` and
        //     the matching access path in `emit_field`.
        for field in &class_decl.fields {
            if !field.is_static {
                continue;
            }
            if field.is_final
                && !self.final_static_needs_runtime_init(&juxc_tycheck::resolved_field_type(field), field.default.as_ref())
            {
                self.emit_static_field(field);
            }
        }
        // Constructor → `pub fn new(args) -> Self` with the __self pattern.
        for (idx, ctor) in class_decl.constructors.iter().enumerate() {
            // Its locals live in a scope of their own, dropped after it
            // (LEAKS L26; see `emit_fn_body_at`).
            self.local_types.push(std::collections::HashMap::new());
            self.emit_constructor(class_decl, ctor, idx);
            self.local_types.pop();
        }
        // If no constructor was declared, synthesize an implicit zero-
        // arg `new()` per §7.3.1 (declaring any constructor removes it).
        if class_decl.constructors.is_empty() {
            self.local_types.push(std::collections::HashMap::new());
            self.emit_synthetic_default_constructor(class_decl);
            self.local_types.pop();
        }
        // `static { }` first-use initializer (§S.4.1), if any.
        self.emit_static_init_fn(class_decl);
        for method in &class_decl.methods {
            // Generic class: plain static methods are lifted to free functions
            // (`<Class>_<method>`) AFTER the impl — see
            // `emit_generic_class_static_fns` — so they don't require the
            // class's K/V/N to be inferred at the call site. Skip them here.
            // Property accessors / observer helpers (`__…`) stay associated.
            if Self::generic_class_lifts_static(class_decl, method) {
                continue;
            }
            // Overload identity (§T.3) comes from the MERGED group, so an
            // override of an inherited overload emits under the same
            // `__ovK` name its parent's declaration did and a base-typed
            // call reaches this body.
            if let Some(k) = self.merged_overload_suffix(&class_decl.name.text, method) {
                self.pending_decl_suffix = Some(k);
            }
            // P7: a STATIC observable property's setter gets the
            // observer fire bracket on the inline path too (instance
            // observable props force the wrapper path, but statics
            // don't reclassify the class).
            if let Some(prop_name) = method.name.text.strip_prefix("__set_") {
                if let Some(prop) = crate::decls::observers::static_observable_props(class_decl)
                    .into_iter()
                    .find(|p| p.name.text == prop_name)
                {
                    self.pending_setter_observer = Some(crate::PendingSetterObserver {
                        prop: prop_name.to_string(),
                        comparable: self.property_type_is_comparable(&prop.ty),
                        dependents: Vec::new(),
                        is_static: true,
                        parent_depth: 0,
                    });
                }
            }
            self.emit_method(method);
        }
        // P7: static-property observer helpers (associated fns over
        // the module-scope thread_local storage emitted below).
        self.emit_static_observer_helper_methods(class_decl);
        // **Method body inlining for virtual dispatch.** Walk the
        // `extends` chain and copy every concrete (non-abstract,
        // non-static) inherited method that THIS class doesn't
        // override into the class's own inherent impl. The copy
        // keeps the parent's body verbatim; `self` inside that
        // body is now `&mut Self` (where Self = the subclass),
        // so a call like `self.kind()` resolves to the subclass's
        // override via Rust's inherent-method-first method
        // resolution. Without this copy, `entity.describe()`
        // would Deref to the abstract parent's `describe`, where
        // `self.kind()` finds the parent's abstract stub instead
        // of the subclass override.
        if !class_decl.is_abstract {
            // Keyed by (name, parameter shape): with overloading, redeclaring
            // `show(int)` must not also suppress the inherited `show()`.
            let mut own_members: std::collections::HashSet<(String, String)> = class_decl
                .methods
                .iter()
                .map(|m| (m.name.text.clone(), Self::member_shape_key(m)))
                .collect();
            let mut cursor: Option<juxc_ast::TypeRef> = class_decl.extends.clone();
            while let Some(parent_ref) = cursor {
                let Some(seg) = parent_ref.name.segments.first() else { break };
                let bare = seg.text.as_str();
                // FQN-aware lookup against the class_asts map.
                let parent_decl: Option<juxc_ast::ClassDecl> = self
                    .class_asts
                    .get(bare)
                    .cloned()
                    .or_else(|| {
                        // Package-aware: resolve the parent's bare `extends`
                        // name within the current unit's package so a same-named
                        // class in another package can't be picked.
                        self.resolve_bare_class_fqn(bare)
                            .and_then(|fqn| self.class_asts.get(&fqn))
                            .cloned()
                    });
                let Some(parent) = parent_decl else { break };
                let parent_methods = parent.methods.clone();
                let parent_extends = parent.extends.clone();
                for m in &parent_methods {
                    if own_members.contains(&(m.name.text.clone(), Self::member_shape_key(m)))
                    {
                        continue; // overridden by this class (or a closer parent)
                    }
                    if m.body.is_none() {
                        // Abstract on the parent — the concrete
                        // subclass must override (rustc surfaces
                        // any miss).
                        continue;
                    }
                    if m.modifiers
                        .iter()
                        .any(|mo| matches!(mo, juxc_ast::FnModifier::Static))
                    {
                        continue;
                    }
                    own_members.insert((m.name.text.clone(), Self::member_shape_key(m)));
                    // Inherited member keeps the overload identity it had on the
                    // ancestor, so a base-typed call still names it.
                    if let Some(k) = self.merged_overload_suffix(&class_decl.name.text, m) {
                        self.pending_decl_suffix = Some(k);
                    }
                    self.emit_method(m);
                }
                cursor = parent_extends;
            }
        }
        // Operator overloads (§O.2) land as **inherent** methods with
        // synthetic names (`__op_eq`, `__op_string`, …). Trait impls
        // below delegate to these for the operators we know how to
        // map onto Rust traits.
        for op in &class_decl.operators {
            self.emit_operator_as_method(op);
        }
        // An inherited `operator string` comes along the way the methods above
        // do (§O.2.9), so `IllegalStateException` prints through
        // `Throwable`'s. The other operators stay the class's own: their
        // bridges carry trait bounds this path does not propagate.
        let inherited_to_string = self.inherited_to_string(class_decl);
        if let Some(op) = &inherited_to_string {
            self.emit_operator_as_method(op);
        }
        // **Interface-default forwarders (§7.4.3)** — same as the wrapper
        // path: emit a `pub fn` forwarding to the trait default for every
        // `default` interface method this (non-wrapper) class doesn't
        // override, so direct `obj.method()` resolves inherent-first.
        self.emit_inherited_default_methods(class_decl);
        self.w.line("}");
        self.w.newline();

        // `drop { }` destructor (§6.6 / §S.5) — inline classes get
        // `impl Drop` on the struct itself.
        let inline_name = class_decl.name.text.clone();
        self.emit_drop_impl(class_decl, &inline_name);

        // Mutable static fields — emitted at module scope as
        // `LazyLock<Mutex<T>>` because Rust forbids `static` items
        // inside `impl` blocks and unsynchronized mutable global
        // state requires `Sync`. Field access (`Foo.x` /
        // `Foo.x = …`) is routed to these in `emit_field` /
        // `emit_assign`. For generic classes, only statics whose
        // declared type doesn't reference the class's type
        // parameters can land at module scope (Java's rule:
        // a generic class's static field can't mention `T`).
        // Non-`T`-mentioning statics still emit cleanly.
        let generic_param_names: std::collections::HashSet<&str> = class_decl
            .generic_params
            .iter()
            .map(|p| p.name.text.as_str())
            .collect();
        for field in &class_decl.fields {
            // `final` statics normally emit as `pub const` associated
            // items — EXCEPT when the payload is `!Send`/non-const
            // (a wrapper-class object): those route here so the
            // thread_local form carries them (rustc E0015 otherwise).
            let final_needs_tl = field.is_final
                && self.final_static_needs_runtime_init(&juxc_tycheck::resolved_field_type(field), field.default.as_ref());
            if field.is_static && (!field.is_final || final_needs_tl) {
                if type_ref_mentions_any(&juxc_tycheck::resolved_field_type(field), &generic_param_names) {
                    continue;
                }
                self.emit_mutable_static_field(&class_decl.name.text, field);
            }
        }
        // P7: thread_local observer storage for static observable
        // properties, beside their LazyLock value backing.
        self.emit_static_observer_storage(class_decl);

        // Trait-impl block per recognized operator. Only a handful of
        // operators have a direct Rust-trait counterpart in this
        // turn — see [`Self::emit_operator_trait_impl`] for the table
        // and the bound-propagation caveats. Non-generic classes only;
        // generic-class trait impls need `T: PartialEq` (etc.) bound
        // propagation that's deferred.
        // §O.4.1 identity default: no `operator string` → the class still
        // prints, as `ClassName@<addr>`. OUTSIDE the non-generic gate below:
        // a generic class needs it just as much, and needs no bound
        // propagation to have it.
        let has_to_string = class_decl
            .operators
            .iter()
            .any(|o| o.kind == OperatorKind::ToString && !o.is_deleted)
            || inherited_to_string.is_some();
        if !has_to_string && class_decl.is_struct {
            // A struct prints its fields, the way a record does (§O.3.2).
            self.emit_struct_display(class_decl);
        } else if !has_to_string {
            self.emit_identity_display(
                &class_decl.name.text,
                false,
                &class_decl.generic_params,
            );
        }
        // The class's debug form IS that string form (§O.7.1, ERRATA E107).
        // Emitted right here so it carries exactly the bounds the `Display`
        // above does. A class with `operator string` goes through the inherent
        // `__op_string` method rather than through `Display`, because the
        // `Display` bridge is emitted only for a NON-generic class while this
        // impl has to hold for every one.
        self.emit_debug_as_string_form(
            &to_rust_ident(&class_decl.name.text),
            &class_decl.generic_params,
            if has_to_string { Self::DEBUG_VIA_OP_STRING } else { Self::DEBUG_VIA_DISPLAY },
        );
        let address = self.class_identity_address(&class_decl.name.text, false);
        self.emit_jux_identity_impl(&class_decl.name.text, &class_decl.generic_params, address);
        // A generic class gets the equality, hash and ordering bridges, with
        // its parameters bounded as its inherent impl is (§T.2.1). Arithmetic
        // bridges stay non-generic; `operator string` is bridged above.
        let generic = !class_decl.generic_params.is_empty();
        self.op_impl_class = generic.then(|| class_decl.clone());
        for op in class_decl.operators.iter().chain(inherited_to_string.iter()) {
            if generic && !Self::bridged_for_generic_class(op.kind) {
                continue;
            }
            self.emit_operator_trait_impl(&class_decl.name.text, op);
        }
        let has_eq = class_decl
            .operators
            .iter()
            .any(|o| o.kind == OperatorKind::Eq);
        let has_hash = class_decl
            .operators
            .iter()
            .any(|o| o.kind == OperatorKind::Hash);
        let has_cmp = class_decl
            .operators
            .iter()
            .any(|o| o.kind == OperatorKind::Cmp);
        // Spec §O.2.1: `<=>` auto-derives `<`, `<=`, `>`, `>=` but
        // NOT `==`. Rust's PartialOrd requires PartialEq, so when
        // the user defined `<=>` alone, we synthesize a PartialEq
        // bridging through `__op_cmp` ("a == b iff cmp(a, b) == 0").
        // When the user also defined `operator==`, their own
        // PartialEq impl is the one emitted by `emit_operator_trait_impl`
        // — we leave that path alone and skip the synthesized form.
        if has_cmp && !has_eq {
            self.emit_partial_eq_from_cmp(&class_decl.name.text, "other.clone()");
        }
        // Per spec §O.2.7 the user MUST define `operator hash` if
        // they define `operator==`. When both are present we
        // additionally emit `impl Eq for Class {}` — the marker
        // trait that signals reflexive equality and unlocks
        // `HashMap`/`HashSet` key usage on top of the Hash impl.
        // A value struct's plan may promise `Eq` on its own (a float field).
        let eq_emitted = (has_eq && has_hash) || struct_hash_plan.is_some_and(|p| p.eq_marker);
        if eq_emitted {
            self.emit_eq_marker(&class_decl.name.text);
        }
        // `<=>` totally orders the type (§7.14.4): `Ord`, and the `Eq` it
        // requires when nothing above gave it.
        if let Some(cmp) = class_decl.operators.iter().find(|o| o.kind == OperatorKind::Cmp && !o.is_deleted) {
            if !eq_emitted && !struct_hash_plan.is_some_and(|p| p.derive_eq) {
                self.emit_eq_marker(&class_decl.name.text);
            }
            let arg = self.operator_other_arg(cmp);
            self.emit_ord_from_cmp(&class_decl.name.text, arg);
        }
        self.op_impl_class = None;
        // A value struct with a float field: `Hash` by hand, by its bits.
        if struct_hash_plan.is_some_and(|p| p.manual_hash) {
            let fields: Vec<(&str, &juxc_ast::TypeRef)> = class_decl
                .fields
                .iter()
                .filter(|f| !f.is_static)
                .filter_map(|f| f.ty.as_ref().map(|t| (f.name.text.as_str(), t)))
                .collect();
            self.op_impl_class = generic.then(|| class_decl.clone());
            self.emit_value_hash_for_fields(&class_decl.name.text, &class_decl.generic_params, &fields);
            self.op_impl_class = None;
        }

        // For each `implements I`, emit a trait-impl block that
        // **delegates** to the inherent methods on this class. The
        // inherent methods own the canonical bodies; the trait impl
        // forwards every call. This keeps emitted code DRY and lets
        // trait-bound contexts (`<T: I>`) dispatch through `I` while
        // direct `c.method()` calls still hit the inherent path.
        self.emit_class_trait_impls(class_decl);

        // Marker trait — `pub trait <Name>Kind {}` — and impls for
        // this class plus every ancestor in the chain. Lets `<T
        // extends ClassName>` bounds work for type restriction (the
        // bound rewriter in `emit_generic_params_with_clone_bound`
        // routes class-name bounds through `<Name>Kind`).
        //
        // **No `Clone` supertrait.** Generic bounds add `+ Clone`
        // separately at every use site, so the marker trait stays
        // dyn-compatible — `Box<dyn AnimalKind>` would otherwise
        // hit Rust's "Self: Sized" restriction on Clone and refuse
        // to be a trait object. Storage-position wildcards
        // (`List<? extends Animal>` as a local/field/return) rely
        // on this.
        self.emit_class_marker_trait(class_decl);
        // Restore the previous enclosing-class context. See the
        // matching `take` at the top of this function for the
        // bare-static-name rewrite this powers.
        self.enclosing_class = prev_enclosing;
        self.emitting_class_has_static_init = prev_has_static_init;
        self.const_int_params = prev_const_ints;
        self.current_type_params = prev_type_params;
        self.type_param_bounds = prev_type_param_bounds;
        // Generic-class static methods → module-scope free functions
        // (`<Class>_<method>`). Emitted AFTER the class params are out of
        // scope so they don't dangle into the free fn's signature.
        self.emit_generic_class_static_fns(class_decl);
    }

    /// Emit a **simple** class in the shared-mutation wrapper shape
    /// (class-representation addendum §CR.4.1 / §CR.6).
    ///
    /// Output shape for `class C { int v; C(int v){…} void set(int v){…} }`:
    ///
    /// ```text
    /// #[derive(Clone, Debug)]
    /// pub struct C_Inner { pub v: isize }
    /// #[derive(Clone, Debug)]
    /// pub struct C(std::rc::Rc<crate::JuxCell<C_Inner>>);
    /// impl C {
    ///     pub fn new(v: isize) -> C {
    ///         C(std::rc::Rc::new(crate::JuxCell::new(C_Inner { v })))
    ///     }
    ///     pub fn set(&self, v: isize) { self.0.borrow_mut().v = v; }
    /// }
    /// ```
    ///
    /// The `C` newtype IS the user-visible class type, so every
    /// `C`-typed field / param / return / local stays spelled `C`
    /// (type emission is unchanged). `#[derive(Clone)]` on the
    /// newtype is the cheap `Rc` refcount bump that gives "assignment
    /// shares" semantics; `Debug` flows through `Rc<RefCell<T>>: Debug`
    /// when `C_Inner: Debug`.
    ///
    /// Phase A only handles simple classes — the caller
    /// ([`Self::emit_class_decl`]) gates entry on
    /// [`crate::class_decl_uses_wrapper`], so there's no `extends`,
    /// generic, or abstract handling here.
    /// What the FOREIGN types among this class's instance fields, and among
    /// those of every ancestor it embeds as `__parent`, allow the flattened
    /// `*_Inner` to `#[derive]` (ERRATA E97).
    ///
    /// A Rust type that is not `Clone` (`std::fs::File`, `minifb::Window`)
    /// takes `Clone` off the inner struct; one that is not `Debug` takes `Debug`
    /// off, and the inner gets its `Debug` written by hand instead so the
    /// wrapper newtype's own derived `Debug` still resolves through
    /// `Rc<RefCell<…>>`. The newtype stays `Clone` either way: it shares the
    /// instance BY REFERENCE through its `Rc`, which never deep-copies the
    /// inner value, and `Rc<T>` is `Clone` for every `T`.
    ///
    /// This used to ask "is the field's type from a crate other than `std`",
    /// which assumed every `rust.std` type is `Clone`. `std::fs::File` is not,
    /// so no class could hold an open file: the answer now comes from the
    /// type's own stub, uniformly for `std` and for every bound crate.
    /// Whether a class's objects can be held by value (§CR.2.1, §CR.2.2;
    /// ERRATA E121), as far as its fields go. Where a handle would be
    /// shared, a value is copied, so every field must copy, and copy without
    /// anything to tell the copies apart: a Jux value, a Jux class or
    /// interface handle, an array or a collection handle (whose copy shares).
    /// A FOREIGN value is out even when it is `Clone`: its own methods may
    /// change it through `&self` (a `Cell`, an atomic), which no analysis of
    /// the Jux program sees, and then two copies would differ.
    pub(crate) fn inner_is_clone(&self, class_decl: &juxc_ast::ClassDecl) -> bool {
        fn foreign(e: &crate::RustEmitter, t: &juxc_ast::TypeRef) -> bool {
            if t.fn_shape.is_some() || t.ptr_depth > 0 {
                return true;
            }
            let head = t.name.segments.last().map(|s| s.text.as_str()).unwrap_or("");
            let external = head != "String"
                && !e.bare_name_is_user_type(head)
                && e.lookup_class_by_bare_or_fqn(head).is_some_and(|c| c.is_external)
                && !e.collection_name_is_handle(head);
            external
                || t.generic_args.iter().any(|a| a.as_type().is_some_and(|inner| foreign(e, inner)))
        }
        let fields: Vec<&juxc_ast::TypeRef> =
            class_decl.fields.iter().filter(|f| !f.is_static).filter_map(|f| f.ty.as_ref()).collect();
        !fields.iter().any(|t| foreign(self, t)) && self.foreign_derives_of(fields.into_iter()).clone
    }

    fn wrapper_inner_derives(
        &self,
        class_decl: &juxc_ast::ClassDecl,
    ) -> crate::analysis::ForeignDerives {
        let own = |emitter: &Self, fields: &[juxc_ast::FieldDecl]| {
            emitter.foreign_derives_of(
                fields.iter().filter(|f| !f.is_static).filter_map(|f| f.ty.as_ref()),
            )
        };
        let mut derives = own(self, &class_decl.fields);
        let mut cursor = class_decl.extends.clone();
        let mut depth = 0usize;
        while let Some(p) = cursor {
            if depth > 64 {
                break;
            }
            let Some(bare) = p.name.segments.last().map(|s| s.text.clone()) else {
                break;
            };
            let Some(pd) = self.lookup_class_ast_by_bare_or_fqn(&bare) else {
                break;
            };
            // The parent's fields are flattened into the same inner struct, so
            // a `File` two levels up costs the derive just as an own field does.
            derives.and(own(self, &pd.fields));
            cursor = pd.extends.clone();
            depth += 1;
        }
        derives
    }

    pub(crate) fn emit_wrapper_class_decl(&mut self, class_decl: &juxc_ast::ClassDecl) {
        let name = &class_decl.name.text;
        let inner = format!("{name}_Inner");
        // Gap 2: the parameters whose `Clone + Debug` moves from this class's
        // headers to the members that need it (`decls::clone_bounds`). The
        // scope covers everything this class emits, so every header carries
        // `'static` alone for them and every function item states its own
        // clause.
        let class_fqn = self.resolve_bare_class_fqn(name);
        let prev_scope = self.enter_relaxed_scope(class_fqn.as_deref());
        let relaxed: Vec<String> = self.relaxed_scope.order.clone();

        // ---- C_Inner: the instance fields ----
        // Debug joins Clone so the newtype's derived Debug resolves
        // (`Rc<RefCell<C_Inner>>: Debug` requires `C_Inner: Debug`).
        // EXCEPT when a field is function-typed or an `observer<T>`
        // (§P.2) — both lower to `Rc<dyn Fn(…)>`, which has no Debug;
        // those classes get a manual name-printing impl after the
        // struct instead.
        let inner_has_fn_field = class_decl.fields.iter().any(|f| f.ty.as_ref().is_some_and(type_holds_closure));
        // `Clone` is dropped from the inner when a foreign field's own type has
        // none (`std::fs::File`, `minifb::Window`), read from that type's stub
        // rather than guessed from its crate (ERRATA E97). The wrapper newtype
        // still clones: it shares the instance by reference through its `Rc`,
        // which never deep-copies the inner, so the inner never needs `Clone`
        // for a wrapper class. `Debug` is dropped for fn/observer fields (no
        // `Debug`) and for a foreign type with no `Debug`; both get the manual
        // name-printing impl below, which is what keeps the NEWTYPE's own
        // derived `Debug` resolving through `Rc<RefCell<C_Inner>>`.
        let inner_foreign = self.wrapper_inner_derives(class_decl);
        let inner_blocks_debug = inner_has_fn_field || !inner_foreign.debug;
        let derive = match (inner_foreign.clone, inner_blocks_debug) {
            (true, false) => "#[derive(Clone, Debug)]",
            (true, true) => "#[derive(Clone)]",
            (false, false) => "#[derive(Debug)]",
            (false, true) => "",
        };
        if !derive.is_empty() {
            self.w.line(derive);
        }
        // `@align(N)` on a class (§L.1.4) aligns the object itself, which is
        // the inner struct the shared handle points at.
        crate::emit_align_attribute(&mut self.w, &class_decl.annotations);
        self.w.emit_indent();
        // The inner struct is `pub` so the wrapper (and any
        // same-crate path) can name it; the user-facing visibility
        // lives on the newtype below.
        //
        // **Generics (Phase A GENERICS pass).** A generic class
        // `class Box<T> { T value; }` lowers its inner to
        // `pub struct Box_Inner<T: Clone> { value: T }`. The `T: Clone`
        // bound mirrors the legacy generic-class path — reads of a
        // generic-typed field auto-`.clone()`, so the param has to carry
        // the bound (a `#[derive(Clone)]` on a generic struct only Clones
        // when its params do). Non-generic classes emit no `<…>` at all.
        self.w.push_str("pub struct ");
        self.w.push_str(&inner);
        self.emit_generic_params_with_clone_bound(&class_decl.generic_params);
        self.w.push_str(" {\n");
        self.w.indent_inc();
        // **Inheritance embed (§CR.3.5 / §CR.5.1).** When this wrapper
        // class extends another wrapper class, embed the parent's
        // *inner* struct as `__parent` — NOT the parent's wrapper
        // newtype. Embedding the inner means a `Child` handle's single
        // `Rc<RefCell<Child_Inner>>` owns the whole flattened state
        // (parent slice + child fields) in one cell, so a mutation
        // through any alias is visible through all of them and through
        // inherited-field access. (Embedding the wrapper would give the
        // parent slice its OWN `Rc<RefCell<...>>`, splitting identity.)
        let reverse = self.fields_drop_in_reverse(class_decl);
        let emit_parent = |this: &mut Self| {
            if let Some(parent_ty) = &class_decl.extends {
                if let Some(seg) = parent_ty.name.segments.last() {
                    this.w.emit_indent();
                    // `pub` for the same cross-package reach as the plain
                    // class shape (catch upcasts, subclass chains).
                    this.w.push_str("pub __parent: ");
                    this.emit_parent_inner_path(&seg.text);
                    // Thread the parent's generic args onto its inner type
                    // (`extends Container<int>` → `__parent: Container_Inner<isize>`).
                    // Without this, a child that binds its parent's type
                    // parameter to a concrete type (`IntBox extends
                    // Container<int>`) would reference a bare `Container_Inner`
                    // and rustc would demand the missing `<…>`.
                    this.emit_parent_inner_generic_args(parent_ty);
                    this.w.push_str(",\n");
                }
            }
        };
        if !reverse {
            emit_parent(self);
        }
        for field in field_drop_order(&class_decl.fields, reverse) {
            // Static fields live on the class, not the instance — they
            // emit as `pub const` / module-scope `LazyLock<Mutex<T>>`
            // below, same as the legacy path.
            if field.is_static {
                continue;
            }
            self.w.emit_indent();
            self.emit_visibility(field.visibility);
            self.w.push_str(&to_rust_ident(&field.name.text));
            self.w.push_str(": ");
            let fty = juxc_tycheck::resolved_field_type(field);
            // §P.2: `observer<T>` fields. The Rust shape depends on the
            // lambda's arity, read from the field initializer (0 =
            // invalidation `Fn()`, 2 = full `Fn(T, T)`, 3 = full with
            // property reference `Fn(String, T, T)`); the arity is
            // recorded so `.observers.attach(...)` call sites route to
            // the matching storage vec.
            if fty.name.segments.len() == 1
                && fty.name.segments[0].text == "observer"
                && fty.fn_shape.is_none()
            {
                let arity = match &field.default {
                    Some(juxc_ast::Expr::Lambda(l)) => l.params.len(),
                    _ => 2,
                };
                self.observer_shapes.insert(field.name.text.clone(), arity);
                self.emit_observer_var_type(&fty, arity);
                self.w.push_str(",\n");
                continue;
            }
            if field.is_weak {
                // `weak` field (§6.5): store a non-owning `Weak` at the
                // target class's inner cell, so it does NOT contribute to the
                // refcount and breaks the cycle. The strong view is recovered
                // by `.get()` (→ `upgrade().map(Target)`). The target is a
                // plain class (tycheck E0455 guarantees it), so its payload is
                // `Target_Inner`.
                let target =
                    fty.name.segments.last().map_or("", |s| s.text.as_str());
                let weak = self.weak_handle_type(target, &format!("{target}_Inner"));
                self.w.push_str(&weak);
            } else if field.is_ref {
                // `ref` field (§M.13): a SHARED reference cell.
                self.w.push_str("std::rc::Rc<crate::JuxCell<");
                self.emit_field_type_as_rust(&fty);
                self.w.push_str(">>");
            } else {
                self.emit_field_type_as_rust(&fty);
            }
            self.w.push_str(",\n");
        }
        if reverse {
            emit_parent(self);
        }
        // Observable-property storage (§P.3.3): two lazy observer vecs
        // + a binding keep-alive per writable property. `None` until
        // the first attach — a never-observed property costs nothing
        // beyond the slots.
        self.emit_observer_inner_fields(class_decl);
        // PhantomData for type params used only in method/sub-param bounds —
        // same E0392 fix as the plain (non-wrapper) struct path above. The
        // inner struct carries the params, so the phantom field lives here.
        for phantom in crate::unused_class_type_params(class_decl) {
            self.w.emit_indent();
            self.w.push_str("pub(crate) __phantom_");
            self.w.push_str(&phantom);
            self.w.push_str(": std::marker::PhantomData<");
            self.w.push_str(&phantom);
            self.w.push_str(">,\n");
        }
        self.w.indent_dec();
        self.w.line("}");
        // Manual Debug stand-in for inner structs holding `Rc<dyn Fn>`
        // (fn-typed / observer fields) — prints the class name so the
        // newtype's derived Debug and the marker trait's `Debug`
        // supertrait both resolve. An inner holding a foreign value with no
        // `Debug` of its own gets the same stand-in (ERRATA E97), which is what
        // lets `class Wrap { File f; }` exist at all.
        if inner_blocks_debug {
            self.w.emit_indent();
            self.w.push_str("impl");
            self.emit_generic_params_with_clone_bound(&class_decl.generic_params);
            self.w.push_str(" std::fmt::Debug for ");
            self.w.push_str(&inner);
            self.emit_generic_params_as_args(&class_decl.generic_params);
            self.w.push_str(" { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, \"");
            self.w.push_str(&to_rust_ident(name));
            self.w.push_str("\") } }\n");
        }
        self.w.newline();

        // ---- the newtype handle: C<T>(Rc<RefCell<C_Inner<T>>>) ----
        // The newtype declares the generic params (with the `T: Clone`
        // bound so the derived `Clone` resolves) and threads them onto
        // the inner type inside the `Rc<RefCell<…>>`. `Debug` is *not*
        // bounded here — it flows through `Rc<RefCell<C_Inner<T>>>: Debug`
        // whenever `C_Inner<T>: Debug`, which holds when `T: Debug`; the
        // derive emits the right `where` clause for us.
        // Handle shape by rep (§CR.3.3 / §CR.4.1): `RcRefCell` wraps the inner in
        // `Rc<RefCell<..>>`; bare `Rc` (read-only share) drops the cell; `Box`
        // (escapes-but-unaliased, unique owner) is `Box<..>`.
        let is_box = self.is_box_class(&class_decl.name.text);
        let refcell = self.is_refcell_class(&class_decl.name.text);
        // A class whose instances cross a worker boundary carries the ATOMIC
        // handle instead (§18.2) — the same surface, `Send + Sync`.
        let sync = self.sync_classes.contains(&class_decl.name.text);
        let (wrap_open, close): (&str, &str) = if sync {
            (self.atomic_handle(&class_decl.name.text).0, ">);
")
        } else if is_box {
            ("std::boxed::Box<", ">);\n")
        } else if refcell {
            ("std::rc::Rc<crate::JuxCell<", ">>);\n")
        } else {
            ("std::rc::Rc<", ">);\n")
        };
        // `Debug` is not derived on the handle: the class's debug form is its
        // string form (§O.7.1, ERRATA E107), written out beside its `Display`.
        // The derived one printed the machinery -- `C(RefCell { value: C_Inner
        // { v: 1 } })` -- which is what a `Vec<C>` used to show.
        // A relaxed class writes its `Clone` by hand: the derive would bound
        // it on `T: Clone`, and cloning the handle is an `Rc` bump that asks
        // nothing of `T`.
        if relaxed.is_empty() {
            self.w.line("#[derive(Clone)]");
        }
        self.w.emit_indent();
        self.emit_visibility(class_decl.visibility);
        self.w.push_str("struct ");
        self.w.push_str(&to_rust_ident(name));
        self.emit_generic_params_with_clone_bound(&class_decl.generic_params);
        // The newtype's single field carries the SAME visibility as the struct.
        // A `public` class is consumed from OTHER crates (a workspace path
        // dependency), and every lowered field/method access reaches the handle
        // through `.0`; a private tuple field would be inaccessible across the
        // crate boundary (rustc E0616). Package-private classes stay crate-local.
        self.w.push_str("(");
        self.emit_visibility(class_decl.visibility);
        self.w.push_str(wrap_open);
        self.w.push_str(&inner);
        self.emit_generic_params_as_args(&class_decl.generic_params);
        self.w.push_str(close);
        if !relaxed.is_empty() {
            self.w.emit_indent();
            self.w.push_str("impl");
            self.emit_generic_params_with_clone_bound(&class_decl.generic_params);
            self.w.push_str(" Clone for ");
            self.w.push_str(&to_rust_ident(name));
            self.emit_generic_params_as_args(&class_decl.generic_params);
            self.w.push_str(" { fn clone(&self) -> Self { Self(self.0.clone()) } }\n");
        }
        self.w.newline();

        // ---- impl[<T: Clone>] C<T> { … } ----
        self.w.emit_indent();
        self.w.push_str("impl");
        // Generic params formatted in a method body (interpolation /
        // print / concat) additionally get a `std::fmt::Display` bound
        // so the emitted `format!`/`println!` type-checks — Jux
        // toString/interpolation semantics require a printed generic
        // field's instantiated type to be `Display`. Purely-stored
        // params keep only `Clone + Debug`.
        let defaulted = Self::class_default_bound_params(class_decl);
        let declared = Self::class_declared_types(class_decl);
        self.collect_key_bound_params(&class_decl.generic_params, declared.iter());
        self.collect_equality_bound_params(class_decl);
        self.emit_generic_params_with_bounds(&class_decl.generic_params, &defaulted);
        self.w.push(' ');
        self.w.push_str(&to_rust_ident(name));
        self.emit_generic_params_as_args(&class_decl.generic_params);
        self.w.push_str(" {\n");

        // Static `final` fields → `pub const` associated items, same
        // as the legacy path.
        for field in &class_decl.fields {
            if field.is_static
                && field.is_final
                && !self.final_static_needs_runtime_init(&juxc_tycheck::resolved_field_type(field), field.default.as_ref())
            {
                self.emit_static_field(field);
            }
        }

        // Constructors / methods / operators run with the wrapper flag
        // set so their bodies adopt the interior-mutability lowering.
        let prev_wrapper = self.emitting_wrapper_class;
        self.emitting_wrapper_class = true;
        for (idx, ctor) in class_decl.constructors.iter().enumerate() {
            // Its locals live in a scope of their own, dropped after it
            // (LEAKS L26; see `emit_fn_body_at`).
            self.local_types.push(std::collections::HashMap::new());
            self.emit_wrapper_constructor(class_decl, ctor, idx);
            self.local_types.pop();
        }
        if class_decl.constructors.is_empty() {
            self.local_types.push(std::collections::HashMap::new());
            self.emit_wrapper_synthetic_default_constructor(class_decl);
            self.local_types.pop();
        }
        // `static { }` first-use initializer (§S.4.1), if any.
        self.emit_static_init_fn(class_decl);
        for method in &class_decl.methods {
            // Generic class: plain static methods lift to free functions after
            // the impl (see `emit_generic_class_static_fns`). Skip here.
            if Self::generic_class_lifts_static(class_decl, method) {
                continue;
            }
            // Overload identity (§T.3) comes from the MERGED group, so an
            // override of an inherited overload emits under the same
            // `__ovK` name its parent's declaration did and a base-typed
            // call reaches this body.
            if let Some(k) = self.merged_overload_suffix(&class_decl.name.text, method) {
                self.pending_decl_suffix = Some(k);
            }
            // §P setter firing: a synthesized property setter
            // (`__set_<X>` for an observable property `X`) gets an
            // old/new capture around its body and a post-body observer
            // fire. `emit_method` consumes the pending marker.
            if let Some(prop_name) = method.name.text.strip_prefix("__set_") {
                if let Some(prop) = crate::decls::observers::observable_props(class_decl)
                    .into_iter()
                    .find(|p| p.name.text == prop_name)
                {
                    // §P.1.5: computed properties whose getter reads
                    // THIS property re-fire from this setter too.
                    let dependents: Vec<(String, bool)> =
                        crate::decls::observers::computed_observable_props(class_decl)
                            .into_iter()
                            .filter(|c| {
                                crate::decls::observers::computed_prop_deps(class_decl, c)
                                    .iter()
                                    .any(|d| d == prop_name)
                            })
                            .map(|c| {
                                (
                                    c.name.text.clone(),
                                    self.property_type_is_comparable(&c.ty),
                                )
                            })
                            .collect();
                    self.pending_setter_observer = Some(crate::PendingSetterObserver {
                        prop: prop_name.to_string(),
                        comparable: self.property_type_is_comparable(&prop.ty),
                        dependents,
                        is_static: false,
                        parent_depth: 0,
                    });
                } else if let Some(prop) =
                    crate::decls::observers::static_observable_props(class_decl)
                        .into_iter()
                        .find(|p| p.name.text == prop_name)
                {
                    // P7: static setter — class-scoped observer fire,
                    // no computed-dep tracking (static computed props
                    // are out of Phase-1 scope).
                    self.pending_setter_observer = Some(crate::PendingSetterObserver {
                        prop: prop_name.to_string(),
                        comparable: self.property_type_is_comparable(&prop.ty),
                        dependents: Vec::new(),
                        is_static: true,
                        parent_depth: 0,
                    });
                }
            }
            self.emit_method(method);
        }
        // §P observer plumbing: attach/detach/clear/size/fire helpers,
        // one set per observable property.
        self.emit_observer_helper_methods(class_decl);
        // P7: static-property observer helpers (associated fns).
        self.emit_static_observer_helper_methods(class_decl);
        // **Inherited-method inlining (§CR.5.1).** Same pass the legacy
        // path runs: walk the `extends` chain and copy every concrete
        // (non-abstract, non-static) inherited method this class
        // doesn't override into its own inherent impl. Because the
        // wrapper hierarchy has NO `Deref` (the `__parent` slot is the
        // parent's inner struct, not a wrapper to deref *to*), this
        // copy is what makes `child.inheritedMethod()` resolve at all.
        // The copied body's `this`/`self` field accesses walk the
        // `__parent` chain via the depth logic in `emit_field` /
        // `emit_assign` (keyed on the current `enclosing_class`).
        if !class_decl.is_abstract {
            self.emit_inherited_wrapper_methods(class_decl);
        }
        // **Interface-default forwarders (§7.4.3).** For every `default`
        // interface method this class doesn't override, emit a `pub fn`
        // that fully-qualifies the trait — so `obj.label()` resolves
        // inherent-first instead of failing E0599 ("trait not in scope").
        // Runs for the WRAPPER class path; the legacy path has its own
        // call beside its inherent-impl close.
        self.emit_inherited_default_methods(class_decl);
        // `super.method()` shims (§6.9.4): for each method this class
        // overrides, emit the nearest concrete ancestor's body under
        // `__jux_super_<m>` so a `super.m()` call dispatches statically to it.
        self.emit_super_shims(class_decl);
        for op in &class_decl.operators {
            self.emit_operator_as_method(op);
        }
        if !class_decl.is_abstract {
            self.emit_inherited_operator_methods(class_decl);
        }
        self.emitting_wrapper_class = prev_wrapper;
        self.w.line("}");
        self.w.newline();

        // **Upcast `From<Child> for Parent` (§CR.3.5).** Clone the
        // parent slice out of the child's inner and wrap it in a fresh
        // `Parent(Rc::new(RefCell::new(child.0.borrow().__parent.clone())))`.
        // This makes `greet(new Dog(...))` work where `greet` takes the
        // parent type — at the cost of LOSING subclass identity at the
        // upcast boundary (the new parent handle is a distinct cell, so
        // later mutations through the child don't reflect into the
        // upcast copy and vice-versa). That's the same Phase-1
        // limitation the legacy path documents; the identity-preserving
        // route is a POLYMORPHIC base, which the guard below defers to.
        // We only emit this when the parent is itself a wrapper class
        // (the only shape `__parent` embeds).
        if let Some(parent_ty) = &class_decl.extends {
            if let Some(parent_bare) = parent_ty.name.segments.last().map(|s| s.text.as_str()) {
                // A polymorphic base uses `Rc<dyn ParentKind>` dispatch — the
                // identity-preserving wrap coercion replaces this slicing
                // `From`, so don't emit it (it would be dead, confusing code).
                if self.is_wrapper_class(parent_bare)
                    && !self.is_poly_base_class(parent_bare)
                {
                    // `impl[<T: Clone>] From<Child<T>> for Parent<pargs> { … }`.
                    // The child's own generic params (with the Clone bound)
                    // travel onto the impl header and onto `Child<T>`; the
                    // PARENT's type args come from the `extends` clause
                    // (`extends Container<int>` → `for Container<isize>`),
                    // so a child that binds its parent's `T` to a concrete
                    // type upcasts into the right monomorphization.
                    self.w.emit_indent();
                    self.w.push_str("impl");
                    self.emit_generic_params_with_clone_bound(&class_decl.generic_params);
                    self.w.push_str(" From<");
                    self.w.push_str(&to_rust_ident(name));
                    self.emit_generic_params_as_args(&class_decl.generic_params);
                    self.w.push_str("> for ");
                    self.w.push_str(parent_bare);
                    self.emit_parent_newtype_generic_args(parent_ty);
                    // The slice is copied out of the child (gap 2): the
                    // conversion holds where the parent's state can be.
                    let all = self.relaxed_where_all();
                    self.w.push_str(&all);
                    self.w.push_str(" { fn from(v: ");
                    self.w.push_str(&to_rust_ident(name));
                    self.emit_generic_params_as_args(&class_decl.generic_params);
                    self.w.push_str(") -> Self { ");
                    self.w.push_str(parent_bare);
                    // The parent slice takes the PARENT class's handle shape, and
                    // is read out of the child the way the child's fields are
                    // (ERRATA E121: a hierarchy nothing writes has no cell).
                    let (open, close) = if self.sync_classes.contains(parent_bare) {
                        (self.atomic_handle(parent_bare).1, ")")
                    } else if self.is_refcell_class(parent_bare) {
                        ("std::rc::Rc::new(crate::JuxCell::new(", "))")
                    } else {
                        ("std::rc::Rc::new(", ")")
                    };
                    let read = self.cell_read(name);
                    self.w.push_str(&format!("({open}v.0{read}.__parent.clone(){close}) }} }}\n"));
                    self.w.newline();
                }
            }
        }

        // `drop { }` destructor (§6.6 / §S.5) — wrapper classes get
        // `impl Drop` on the INNER struct, so the body runs exactly
        // once, when the LAST strong reference releases (the Rc's
        // payload drop), never per-handle.
        let inner_name = format!("{name}_Inner");
        self.emit_drop_impl(class_decl, &inner_name);

        // Mutable static fields — module-scope `LazyLock<Mutex<T>>`,
        // identical to the legacy path (statics live on the class,
        // not the instance, so the wrapper shape doesn't touch them).
        for field in &class_decl.fields {
            // `final`+`!Send` payloads route here too (thread_local form);
            // see the inline-class site for the rationale.
            let final_needs_tl = field.is_final
                && self.final_static_needs_runtime_init(&juxc_tycheck::resolved_field_type(field), field.default.as_ref());
            if field.is_static && (!field.is_final || final_needs_tl) {
                self.emit_mutable_static_field(name, field);
            }
        }
        // P7: thread_local observer storage for static observable
        // properties, beside their LazyLock value backing.
        self.emit_static_observer_storage(class_decl);

        // Operator trait impls + interface trait impls + marker trait
        // reuse the existing emitters unchanged — they delegate to the
        // inherent methods we just emitted on the newtype, and the
        // newtype is the only `C` Rust knows about.
        //
        // **Non-generic gate on operator trait impls.** Same as the
        // legacy path (`emit_class_decl`): `emit_operator_trait_impl` /
        // `emit_partial_eq_from_cmp` / `emit_eq_marker` don't yet
        // propagate the `T: PartialEq` / `T: Hash` bounds a generic
        // operator overload would need, so they're emitted only for
        // non-generic classes. A generic class with operators keeps its
        // inherent `__op_*` methods (emitted above) but no trait bridge —
        // matching the deferral the legacy path documents.
        // §O.4.1 identity default — wrapper shape: the address is the shared
        // Rc cell, stable across aliases. Emitted for generic classes too;
        // see the note on the legacy path.
        // Inherited operators count (§O.2.9): a `Coin` whose base declares
        // `operator string` prints through it. An abstract class copies no
        // inherited members, so only its own operators have a body to call.
        let effective_ops = if class_decl.is_abstract {
            class_decl.operators.clone()
        } else {
            self.class_effective_operators(class_decl)
        };
        let has_to_string = effective_ops
            .iter()
            .any(|o| o.kind == OperatorKind::ToString && !o.is_deleted);
        // The identity impls print and compare the handle's address, so they
        // hold for every type argument (the relaxed scope is still set).
        if !has_to_string {
            self.emit_identity_display(name, true, &class_decl.generic_params);
        } else if !class_decl.generic_params.is_empty() {
            // The operator trait bridges below are non-generic only, but a
            // class's `Kind` trait needs `Display` either way: a generic class
            // that declares or inherits `operator string` prints through it.
            self.w.emit_indent();
            self.w.push_str("impl");
            self.emit_kind_generic_params(class_decl);
            self.w.push_str(" std::fmt::Display for ");
            self.w.push_str(name);
            self.emit_generic_params_as_args(&class_decl.generic_params);
            self.w.push_str(" {\n");
            self.w.indent_inc();
            self.w.line("fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {");
            self.w.indent_inc();
            self.w.line("f.write_str(&self.__op_string())");
            self.w.indent_dec();
            self.w.line("}");
            self.w.indent_dec();
            self.w.line("}");
            self.w.newline();
        }
        // The handle's debug form is the same string form (§O.7.1, ERRATA
        // E107): a `Vec<C>` printed the machinery under the derive.
        self.emit_debug_as_string_form(
            &to_rust_ident(name),
            &class_decl.generic_params,
            if has_to_string { Self::DEBUG_VIA_OP_STRING } else { Self::DEBUG_VIA_DISPLAY },
        );
        let address = self.class_identity_address(name, true);
        self.emit_jux_identity_impl(name, &class_decl.generic_params, address);
        // §O.2.6 / §O.4.1: a class that declares no `operator==` compares by
        // identity, and hashes by identity, so `a == b` works and the object
        // can be a set element or a map key. A class (or an ancestor) with
        // its own `==`, `<=>` or `hash` keeps those.
        if !self.class_chain_declares_equality(class_decl) {
            self.emit_identity_eq_hash(name, &class_decl.generic_params);
        }
        let generic = !class_decl.generic_params.is_empty();
        self.op_impl_class = generic.then(|| class_decl.clone());
        for op in &effective_ops {
            if generic && !Self::bridged_for_generic_class(op.kind) {
                continue;
            }
            self.emit_operator_trait_impl(name, op);
        }
        let has_eq = effective_ops.iter().any(|o| o.kind == OperatorKind::Eq);
        let has_hash = effective_ops.iter().any(|o| o.kind == OperatorKind::Hash);
        let cmp = effective_ops.iter().find(|o| o.kind == OperatorKind::Cmp);
        if let (Some(cmp), false) = (cmp, has_eq) {
            let arg = self.operator_other_arg(cmp);
            self.emit_partial_eq_from_cmp(name, arg);
        }
        if has_eq && has_hash {
            self.emit_eq_marker(name);
        }
        // `<=>` totally orders the type (§7.14.4): `Ord`, and the `Eq` it
        // requires when `==` and `hash` did not already give it.
        if let Some(cmp) = cmp.filter(|c| !c.is_deleted) {
            if !(has_eq && has_hash) {
                self.emit_eq_marker(name);
            }
            let arg = self.operator_other_arg(cmp);
            self.emit_ord_from_cmp(name, arg);
        }
        self.op_impl_class = None;
        self.emit_class_trait_impls(class_decl);
        self.emit_class_marker_trait(class_decl);
        // Generic-class static methods → module-scope free functions
        // (`<Class>_<method>`), so a `Class.method(args)` static call doesn't
        // require inferring the class's K/V/N (E0284) — see
        // `emit_generic_class_static_fns`. A static names no instance, so its
        // lifted parameters keep the full baseline.
        self.with_baseline_scope(|e| e.emit_generic_class_static_fns(class_decl));
        self.leave_relaxed_scope(prev_scope);
    }

    /// Emit the parent's generic args as a `<…>` suffix on its **inner**
    /// type — used for the `__parent: Parent_Inner<…>` embed in a wrapper
    /// child's `C_Inner`. The args come straight from the `extends`
    /// clause (`extends Container<int>` carries `generic_args = [int]`),
    /// so a child that binds its parent's type parameter to a concrete
    /// type pins the right `Parent_Inner` monomorphization. A child that
    /// passes its OWN type parameter through (`class Wrap<T> extends
    /// Container<T>`) emits `Container_Inner<T>`, which resolves because
    /// `T` is in scope on the child's inner struct. No-op when the parent
    /// has no generic args.
    ///
    /// Field-position arg mapping is used (Jux `String` → owned Rust
    /// `String`) so a stored `__parent` slot doesn't carry an elided
    /// lifetime — same rule the field-type emitter applies.
    /// Emit the parent's INNER struct name, package-qualified when the parent
    /// lives somewhere else.
    ///
    /// Each package becomes its own Rust module, and a sibling is only in
    /// scope through the `use super::*;` the emitter writes -- which reaches
    /// the same package and no further. A child extending a parent in another
    /// package emitted a bare `Animal_Inner` that resolved to nothing, so
    /// cross-package inheritance did not compile at all.
    /// `crate::<pkg>::` when the class named `bare` lives in another package,
    /// or the empty string when a bare name already resolves.
    ///
    /// Each package is its own Rust module and `use super::*;` reaches only
    /// the current one, so anything emitted ACROSS a package boundary -- a
    /// parent's inner struct, a parent's `Kind` trait, a subclass named in the
    /// base package's upcast impl -- has to say where it lives.
    pub(crate) fn cross_package_prefix(&self, bare: &str) -> String {
        self.resolve_bare_type_fqn(bare)
            .and_then(|fqn| {
                let (pkg, _) = fqn.rsplit_once('.')?;
                (pkg != self.current_package_path()).then(|| {
                    let joined = juxc_lex::to_rust_path(pkg);
                    format!("crate::{joined}::")
                })
            })
            .unwrap_or_default()
    }

    fn emit_parent_inner_path(&mut self, bare: &str) {
        let qualified = self.resolve_bare_type_fqn(bare).and_then(|fqn| {
            let (pkg, _) = fqn.rsplit_once('.')?;
            (pkg != self.current_package_path()).then(|| {
                let joined = juxc_lex::to_rust_path(pkg);
                format!("crate::{joined}::")
            })
        });
        if let Some(prefix) = qualified {
            self.w.push_str(&prefix);
        }
        self.w.push_str(&to_rust_ident(bare));
        self.w.push_str("_Inner");
    }

    fn emit_parent_inner_generic_args(&mut self, parent_ty: &juxc_ast::TypeRef) {
        if parent_ty.generic_args.is_empty() {
            return;
        }
        self.w.push('<');
        for (i, arg) in parent_ty.generic_args.iter().enumerate() {
            if i > 0 {
                self.w.push_str(", ");
            }
            self.emit_generic_arg_type_as_rust(arg);
        }
        self.w.push('>');
    }

    /// Emit the parent's generic args as a `<…>` suffix on its **newtype**
    /// — used in the `From<Child<…>> for Parent<…>` upcast header. Same
    /// args and same mapping as [`Self::emit_parent_inner_generic_args`];
    /// kept as a separate seam so the two call sites read clearly even
    /// though their bodies coincide today.
    fn emit_parent_newtype_generic_args(&mut self, parent_ty: &juxc_ast::TypeRef) {
        self.emit_parent_inner_generic_args(parent_ty);
    }

    /// Copy every concrete (non-abstract, non-static) inherited method
    /// this class doesn't override into its inherent impl, for the
    /// **wrapper-hierarchy** path. Mirrors the inlining pass baked into
    /// [`Self::emit_class_decl`], but is a standalone method so
    /// [`Self::emit_wrapper_class_decl`] can reuse it.
    ///
    /// The caller has `enclosing_class` set to THIS class and
    /// `emitting_wrapper_class` true, so each copied body's
    /// `this.field` access resolves against the child's flattened
    /// inner via the `__parent`-walk depth logic in `emit_field` /
    /// `emit_assign`. A copied parent method that reads `this.name`
    /// (declared two ancestors up) emits
    /// `self.0.borrow().__parent.__parent.name`.
    fn emit_inherited_wrapper_methods(&mut self, class_decl: &juxc_ast::ClassDecl) {
        // Keyed by (name, parameter shape), not name alone: with overloading a
        // subclass may override `show(int)` while still inheriting `show()`,
        // and only the member it actually redeclares should be skipped.
        let mut own_members: std::collections::HashSet<(String, String)> = class_decl
            .methods
            .iter()
            .map(|m| (m.name.text.clone(), Self::member_shape_key(m)))
            .collect();
        let mut cursor: Option<juxc_ast::TypeRef> = class_decl.extends.clone();
        // **Generic-substitution accumulator (§CR.5.3).** When a child
        // binds its parent's type parameter to a concrete type
        // (`IntBox extends Container<int>`) the inherited method
        // `name(&self) -> T` must lower as `-> isize`, NOT `-> T` (which
        // isn't in scope on the non-generic child's impl). We walk the
        // chain composing a `parent-param → concrete-type` map: at each
        // ancestor, zip the ancestor's declared `generic_params` with the
        // `extends`-clause `generic_args` that reach it, then apply the
        // accumulated map to every copied method's signature. A child
        // that threads its OWN param through (`class Wrap<U> extends
        // Container<U>`) maps `T → U`, which stays in scope on `Wrap`.
        let mut subst: std::collections::HashMap<String, juxc_ast::TypeRef> =
            std::collections::HashMap::new();
        // `__parent` hop distance of the ancestor being copied from —
        // 1 for the direct parent, +1 per level. Drives the §P fire
        // bracket on copied property setters.
        let mut depth = 1usize;
        while let Some(parent_ref) = cursor {
            let Some(seg) = parent_ref.name.segments.first() else { break };
            let bare = seg.text.as_str();
            let parent_decl: Option<juxc_ast::ClassDecl> = self
                .class_asts
                .get(bare)
                .cloned()
                .or_else(|| {
                    // Package-aware parent resolution (see the inherited-method
                    // walk above) — avoids picking a same-named class from
                    // another package on the `extends` chain.
                    self.resolve_bare_class_fqn(bare)
                        .and_then(|fqn| self.class_asts.get(&fqn))
                        .cloned()
                });
            let Some(parent) = parent_decl else { break };
            // Extend the substitution with this ancestor's bindings. The
            // `generic_args` from the `extends` clause are themselves
            // first run through the *current* subst so a child param
            // threaded up two levels resolves to its concrete root
            // (`A extends B<U>`, `B<X> extends C<X>` → `C`'s `X ↦ U`).
            for (param, arg) in parent
                .generic_params
                .iter()
                .zip(parent_ref.generic_args.iter())
            {
                if let juxc_ast::GenericArg::Type(arg_ty) = arg {
                    let resolved = substitute_type_ref(arg_ty, &subst);
                    subst.insert(param.name.text.clone(), resolved);
                }
            }
            let parent_methods = parent.methods.clone();
            let parent_extends = parent.extends.clone();
            for m in &parent_methods {
                if own_members.contains(&(m.name.text.clone(), Self::member_shape_key(m))) {
                    continue; // overridden by a closer class
                }
                if m.body.is_none() {
                    continue; // abstract — concrete subclass overrides
                }
                if m.modifiers
                    .iter()
                    .any(|mo| matches!(mo, juxc_ast::FnModifier::Static))
                {
                    continue; // statics aren't instance methods
                }
                own_members.insert((m.name.text.clone(), Self::member_shape_key(m)));
                // §P + inheritance (Java semantics): a copied
                // `__set_<X>` of an ANCESTOR's observable property
                // gets the same fire bracket the ancestor's own
                // emission gets — the storage lives `depth` `__parent`
                // hops up, and this class's depth-aware
                // `__obs_<X>_fire` helpers (see
                // `emit_observer_helper_methods`) reach it.
                if let Some(prop_name) = m.name.text.strip_prefix("__set_") {
                    if let Some(prop) = crate::decls::observers::observable_props(&parent)
                        .into_iter()
                        .find(|p| p.name.text == prop_name)
                    {
                        let dependents: Vec<(String, bool)> =
                            crate::decls::observers::computed_observable_props(&parent)
                                .into_iter()
                                .filter(|c| {
                                    crate::decls::observers::computed_prop_deps(&parent, c)
                                        .iter()
                                        .any(|d| d == prop_name)
                                })
                                .map(|c| {
                                    (
                                        c.name.text.clone(),
                                        self.property_type_is_comparable(
                                            &c.ty,
                                        ),
                                    )
                                })
                                .collect();
                        self.pending_setter_observer = Some(crate::PendingSetterObserver {
                            prop: prop_name.to_string(),
                            comparable: self.property_type_is_comparable(&prop.ty),
                            dependents,
                            is_static: false,
                            parent_depth: depth,
                        });
                    }
                }
                // Apply the accumulated parent-param → concrete-type
                // substitution to the copied method's signature so its
                // return / param types read in the child's scope. No-op
                // when `subst` is empty (non-generic parent).
                // The copied body emits under THIS class's overload identity —
                // the same merged index the ancestor's own declaration used, so
                // the inherited member keeps its `__ovK` name.
                if let Some(k) = self.merged_overload_suffix(&class_decl.name.text, m) {
                    self.pending_decl_suffix = Some(k);
                }
                // Its `where` clause is the ancestor's, read through the same
                // map (gap 2, `decls::clone_bounds`).
                let prev_subst = self.relaxed_member_subst.replace(subst.clone());
                if subst.is_empty() {
                    self.emit_method(m);
                } else {
                    let substituted = substitute_fn_signature(m, &subst);
                    // The body too, minus the method's own params that
                    // shadow an ancestor's.
                    let body_subst: std::collections::HashMap<String, juxc_ast::TypeRef> = subst
                        .iter()
                        .filter(|(k, _)| !m.generic_params.iter().any(|g| &g.name.text == *k))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    self.inherited_body_subst = Some(body_subst);
                    self.emit_method(&substituted);
                    self.inherited_body_subst = None;
                }
                self.relaxed_member_subst = prev_subst;
            }
            cursor = parent_extends;
            depth += 1;
        }
    }

    /// **Inherited interface-default inlining (§7.4.3).** For every
    /// `default` method on an interface this class `implements` (directly
    /// or rolled up through `extends`) that the class does **not**
    /// override, emit a *forwarding inherent method* into the class's own
    /// `impl` block, e.g.
    ///
    /// ```text
    /// pub fn label(&self) -> String {
    ///     <Self as crate::xss::it::some::Holder<crate::xss::it::some::Object>>::label(self)
    /// }
    /// ```
    ///
    /// **Why.** A Jux interface lowers to a Rust trait, and a `default`
    /// method becomes a Rust trait *default body* — emitted on the trait,
    /// not in the `impl Trait for Class`. Rust resolves `holder.label()`
    /// inherent-methods-FIRST; since the class's inherent `impl` only
    /// carries the *overridden* methods (`write`/`test`), `label` misses
    /// and rustc demands the trait be in scope at the call site (E0599 +
    /// "trait `Holder` … is implemented but not in scope"). The call site
    /// has no `use Holder`, so the program won't build. The forwarding
    /// method makes `label` resolve inherent-first — exactly like an
    /// overridden method — while reusing the trait's default body via the
    /// fully-qualified `<Self as Trait<args>>::label(self)` form (a
    /// fully-qualified call needs no `use`).
    ///
    /// This mirrors [`Self::emit_class_trait_impls`] for the interface
    /// roll-up + per-interface `type_subst` (so a `Holder<Object>`
    /// default returning `T` forwards as returning `Object`), and reuses
    /// [`Self::emit_inherited_wrapper_methods`]'s ancestor-walk to skip a
    /// default already inlined as an inherent by a concrete ancestor.
    fn emit_inherited_default_methods(&mut self, class_decl: &juxc_ast::ClassDecl) {
        // Roll up implemented interfaces: the class's own `implements`
        // clause PLUS interfaces inherited through the `extends` chain
        // (Java's "IS-A through the parent" rule). Identical to the
        // roll-up at the top of `emit_class_trait_impls`; the symbol
        // table carries each ancestor's `implements` because the AST only
        // holds the class's own list.
        let mut implements: Vec<juxc_ast::TypeRef> = class_decl.implements.clone();
        {
            let mut seen: std::collections::HashSet<String> = implements
                .iter()
                .filter_map(|t| t.name.segments.first().map(|s| s.text.clone()))
                .collect();
            let mut cursor: Option<&juxc_ast::TypeRef> = class_decl.extends.as_ref();
            // An inherited interface is spelled in the PARENT's type-param
            // vocabulary: `Node<T> implements Source<T>` reaches a
            // `Tagged extends Node<Item>` as `Source<T>`, and `T` means nothing
            // on `Tagged`. Compose each hop's substitution so the interface
            // arrives instantiated (`Source<Item>`), the same walk the inherited
            // METHOD copy-down performs on signatures.
            let mut subst: std::collections::HashMap<String, juxc_ast::TypeRef> =
                std::collections::HashMap::new();
            while let Some(parent_ref) = cursor {
                let Some(parent_name) = parent_ref.name.segments.first() else { break };
                let Some(parent_sig) = self.lookup_class_by_bare_or_fqn(parent_name.text.as_str())
                else { break };
                for (param, arg) in parent_sig
                    .generic_params
                    .iter()
                    .zip(parent_ref.generic_args.iter())
                {
                    if let Some(arg_ty) = arg.as_type() {
                        let resolved = substitute_type_ref(arg_ty, &subst);
                        subst.insert(param.name.text.clone(), resolved);
                    }
                }
                for inherited in &parent_sig.implements {
                    let Some(iface_seg) = inherited.name.segments.first() else { continue };
                    if seen.insert(iface_seg.text.clone()) {
                        implements.push(substitute_type_ref(inherited, &subst));
                    }
                }
                cursor = parent_sig.extends.as_ref();
            }
        }
        if implements.is_empty() {
            return;
        }
        // Methods this class overrides directly — a default with one of
        // these names already has an inherent body (the override), so no
        // forwarder is needed (and emitting one would be a duplicate-name
        // E0592). Also serves as the cross-interface dedup seed below.
        let mut provided: std::collections::HashSet<String> = class_decl
            .methods
            .iter()
            .map(|m| m.name.text.clone())
            .collect();
        for interface_ty in &implements {
            let Some(iface_name) = interface_ty.name.segments.first() else {
                continue;
            };
            // Build the interface-param → class-arg substitution
            // (`implements Holder<Object>` → `T ↦ Object`) so a default
            // returning `T` forwards as returning `Object`. Same shape as
            // `emit_class_trait_impls`.
            let iface_sig = self
                .lookup_interface_by_bare_or_fqn(iface_name.text.as_str())
                .map(|(_, i)| i);
            let Some(iface) = iface_sig else { continue };
            let mut type_subst: std::collections::HashMap<String, juxc_ast::TypeRef> =
                std::collections::HashMap::new();
            for (param, arg) in iface
                .generic_params
                .iter()
                .zip(interface_ty.generic_args.iter())
            {
                if let Some(arg_ty) = arg.as_type() {
                    type_subst.insert(param.name.text.clone(), arg_ty.clone());
                }
            }
            // Pull (name, MethodSig) pairs and sort for deterministic
            // emission order.
            let mut methods: Vec<(String, MethodSig)> = iface
                .methods
                .iter()
                .map(|(name, m)| (name.clone(), m.clone()))
                .collect();
            methods.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, sig) in &methods {
                // A **default** interface method = has a body on the
                // interface = `!is_static && !is_abstract`. Static methods
                // lower to free functions (never trait items), and abstract
                // methods have no body to forward to — skip both.
                if sig.is_static || sig.is_abstract {
                    continue;
                }
                // Already overridden by this class, or already emitted as a
                // forwarder for an earlier interface (first interface to
                // name a default wins; if two interfaces gave the same
                // default name the source had to override it — E0431 — so
                // it's in `provided` via the override and we skip).
                if provided.contains(name) {
                    continue;
                }
                // Skip if a concrete ancestor already provides this method
                // as an inherent — `emit_inherited_wrapper_methods` (and the
                // legacy inline-copy loop) already inlined that body onto
                // `Self`, so resolution finds it inherent-first without a
                // forwarder. Walk the `extends` chain for a non-abstract
                // method of this name (same pattern as the ancestor walk in
                // `emit_class_trait_impls`).
                let mut ancestor_has_inherent = false;
                let mut cursor: Option<&juxc_ast::TypeRef> = class_decl.extends.as_ref();
                while let Some(parent_ref) = cursor {
                    let Some(seg) = parent_ref.name.segments.first() else { break };
                    let Some((_, parent_sig)) = self
                        .symbols
                        .classes
                        .iter()
                        .find(|(k, _)| {
                            k.as_str() == seg.text.as_str()
                                || k.rsplit('.').next().unwrap_or(k.as_str()) == seg.text.as_str()
                        })
                        .map(|(k, v)| (k.clone(), v))
                    else { break };
                    if let Some(parent_method) = parent_sig.methods.get(name.as_str()) {
                        if !parent_method.is_abstract {
                            ancestor_has_inherent = true;
                            break;
                        }
                    }
                    cursor = parent_sig.extends.as_ref();
                }
                if ancestor_has_inherent {
                    continue;
                }
                // A default constrained by `where T has operator...` (§O.5)
                // forwards only where the bound can hold for this class's
                // type argument; elsewhere the trait default stays reachable
                // and the call site's own check (E0941) reports the misuse.
                let Some(forwarder_bounds) =
                    self.inherited_default_where_bounds(&iface_name.text, name, &type_subst, class_decl)
                else {
                    continue;
                };
                // Mark provided so a later interface's same-named default
                // doesn't emit a duplicate forwarder.
                provided.insert(name.clone());
                // ---- Emit the forwarding inherent method ----
                // Signature mirrors `emit_class_trait_impls`'s delegating
                // method (so wrapper/ref/nullable param + return types
                // render identically), but the body fully-qualifies the
                // trait so no `use` is required at the call site.
                self.w.emit_indent();
                // Inherent forwarders are always `pub` (matching the rest of
                // the class's inherent surface) and `&self` (interface
                // defaults take a shared receiver; mutation goes through the
                // wrapper's interior `RefCell`).
                self.w.push_str("pub ");
                if matches!(sig.return_type, ReturnType::AsyncType(_)) && !sig.is_generator {
                    self.w.push_str("async ");
                }
                self.w.push_str("fn ");
                self.w.push_str(&to_rust_ident(name));
                // A generic default (`<R> Iterable<R> map(...)`, Core lib
                // K.5) forwards with its own type parameters.
                if !sig.generic_params.is_empty() {
                    let none = std::collections::HashSet::new();
                    // `<V extends K>` over the interface's `K` is `V: Into<K>`
                    // on the trait; here `K` is what this class binds it to.
                    let outer: Vec<String> = type_subst.keys().cloned().collect();
                    let params: Vec<juxc_ast::TypeParam> =
                        bounds_into_outer_params(&sig.generic_params, &outer)
                            .into_iter()
                            .map(|mut p| {
                                p.bounds = p.bounds.iter().map(|b| substitute_type_ref(b, &type_subst)).collect();
                                p
                            })
                            .collect();
                    self.emit_generic_params_with_bounds(&params, &none);
                }
                self.w.push_str("(&self");
                for param in &sig.params {
                    self.w.push_str(", ");
                    self.w.push_str(&param.name);
                    self.w.push_str(": ");
                    let psub = substitute_type_ref(&param.ty, &type_subst);
                    self.emit_value_type_as_rust(&psub);
                }
                self.w.push(')');
                match &sig.return_type {
                    ReturnType::Void => {}
                    ReturnType::Type(t) | ReturnType::AsyncType(t) => {
                        self.w.push_str(" -> ");
                        let rsub = substitute_type_ref(t, &type_subst);
                        self.emit_return_type_as_rust(&rsub);
                    }
                }
                // Gap 2: the default's own `Clone + Debug`, as its trait states it.
                let mut forwarder_bounds = forwarder_bounds;
                forwarder_bounds.extend(self.relaxed_where_parts(sig.span, Some(&type_subst)));
                if !forwarder_bounds.is_empty() {
                    self.w.push_str(" where ");
                    self.w.push_str(&forwarder_bounds.join(", "));
                }
                self.w.push_str(" { ");
                // Body: `<Self as <FQ-trait-path><args>>::<name>(self, …)`.
                // `emit_type_as_rust(interface_ty)` spells the trait exactly
                // as the `impl Trait for Class` header does — crate-qualified
                // path + the `implements`-clause generic args
                // (`crate::xss::it::some::Holder<crate::xss::it::some::Object>`)
                // — so the fully-qualified call resolves with no `use`.
                self.w.push_str("<Self as ");
                self.emit_type_as_rust(interface_ty);
                self.w.push_str(">::");
                self.w.push_str(&to_rust_ident(name));
                self.w.push_str("(self");
                for param in &sig.params {
                    self.w.push_str(", ");
                    self.w.push_str(&param.name);
                }
                self.w.push(')');
                // `async` defaults: the trait method returns a Future, so
                // await it to yield the declared value type (the enclosing
                // forwarder was emitted `async fn`, so `.await` is legal).
                if matches!(sig.return_type, ReturnType::AsyncType(_)) {
                    self.w.push_str(".await");
                }
                self.w.push_str(" }\n");
            }
        }
    }

    /// The `where` bounds an inherited default method's forwarder carries,
    /// or `None` when its `where T has operator ...` constraints (§O.5)
    /// cannot hold for the type argument this class gives `T`.
    ///
    /// A constraint on a type parameter of the class itself moves onto the
    /// forwarder, renamed (`Box<E> implements Iterator<E>` forwards
    /// `maxOrNull` with `where E: PartialOrd`). A concrete argument must
    /// already have the operator: a primitive or `String` for the comparison
    /// and equality family, or a user type that declares it. A forwarder
    /// whose bound could not hold would not compile, so it is left out.
    fn inherited_default_where_bounds(
        &self,
        iface_bare: &str,
        method: &str,
        subst: &std::collections::HashMap<String, juxc_ast::TypeRef>,
        class_decl: &juxc_ast::ClassDecl,
    ) -> Option<Vec<String>> {
        let Some(iface) = self.interface_ast_by_bare(iface_bare) else {
            return Some(Vec::new());
        };
        let Some(decl) = iface.methods.iter().find(|m| m.name.text == method) else {
            return Some(Vec::new());
        };
        let mut out = Vec::new();
        for w in &decl.wheres {
            let arg = subst.get(&w.param.text)?;
            let bare = arg.name.segments.last().map(|s| s.text.as_str()).unwrap_or("");
            if arg.generic_args.is_empty()
                && class_decl.generic_params.iter().any(|p| p.name.text == bare)
            {
                let mut renamed = w.clone();
                renamed.param.text = bare.to_string();
                out.extend(crate::decls::functions::where_bounds(&[renamed]));
                continue;
            }
            let holds = match juxc_tycheck::ty_from_ref_in_env(arg, &self.symbols) {
                juxc_tycheck::Ty::Primitive(p) => {
                    // Floats have no total order or hash in Rust.
                    let float = matches!(p, juxc_tycheck::Primitive::Float | juxc_tycheck::Primitive::Double);
                    !(float && matches!(w.kind, juxc_ast::OperatorKind::Hash))
                }
                juxc_tycheck::Ty::String => matches!(
                    w.kind,
                    juxc_ast::OperatorKind::Eq
                        | juxc_ast::OperatorKind::Cmp
                        | juxc_ast::OperatorKind::Hash
                        | juxc_ast::OperatorKind::ToString
                        | juxc_ast::OperatorKind::Plus
                ),
                juxc_tycheck::Ty::User { name, .. } => {
                    let symbols = &self.symbols;
                    symbols.classes.get(&name).is_some_and(|c| c.operators.contains_key(&w.kind))
                        || symbols.records.get(&name).is_some_and(|r| r.operators.contains_key(&w.kind))
                        || symbols.enums.get(&name).is_some_and(|e| e.operators.contains_key(&w.kind))
                }
                _ => false,
            };
            if !holds {
                return None;
            }
        }
        Some(out)
    }

    /// Emit a `fn __jux_super_<m>(&self, …)` inherent shim for every method
    /// `m` this class **overrides** that has a concrete version in an ancestor
    /// (§6.9.4). The shim carries the *nearest* concrete ancestor's body,
    /// emitted in THIS class's context (so `this.field` walks `__parent` and
    /// virtual calls inside it still dispatch to the subclass), under the
    /// reserved `__jux_super_<m>` name. A `super.m(args)` call (see
    /// `emit_call`) lowers to `self.__jux_super_<m>(args)`, giving Java's
    /// static-`super` semantics. No-op for classes that override nothing.
    fn emit_super_shims(&mut self, class_decl: &juxc_ast::ClassDecl) {
        // Instance methods (with bodies) the class declares — each is a
        // potential `super.<m>()` target.
        // Keyed by (name, parameter shape): with overloading, overriding
        // `tag(int)` needs a shim for the ancestor's `tag(int)` only — the
        // ancestor's `tag()` is a different member with its own shim.
        let overridden: std::collections::HashSet<(String, String)> = class_decl
            .methods
            .iter()
            .filter(|m| {
                m.body.is_some()
                    && !m
                        .modifiers
                        .iter()
                        .any(|mo| matches!(mo, juxc_ast::FnModifier::Static))
            })
            .map(|m| (m.name.text.clone(), Self::member_shape_key(m)))
            .collect();
        if overridden.is_empty() {
            return;
        }
        // Walk ancestors (nearest first), composing the generic substitution
        // exactly like `emit_inherited_wrapper_methods`. Emit the ENTIRE chain
        // of concrete ancestor bodies, one shim per level: the nearest concrete
        // ancestor is `__jux_super_<m>` (level 0), the next is
        // `__jux_super_<m>__1`, and so on. A `super.<m>()` inside a level-`d`
        // shim body climbs to level `d + 1` (see `super_shim_depth`), so a 3+
        // level `super.<m>()` chain resolves grandparent→great-grandparent
        // instead of re-entering the same shim (infinite recursion).
        let mut depth_by_method: std::collections::HashMap<(String, String), usize> =
            std::collections::HashMap::new();
        let mut cursor: Option<juxc_ast::TypeRef> = class_decl.extends.clone();
        let mut subst: std::collections::HashMap<String, juxc_ast::TypeRef> =
            std::collections::HashMap::new();
        while let Some(parent_ref) = cursor {
            let Some(seg) = parent_ref.name.segments.first() else { break };
            let bare = seg.text.as_str();
            let parent_decl: Option<juxc_ast::ClassDecl> = self
                .class_asts
                .get(bare)
                .cloned()
                .or_else(|| {
                    // Package-aware parent resolution (see the inherited-method
                    // walk above) — avoids picking a same-named class from
                    // another package on the `extends` chain.
                    self.resolve_bare_class_fqn(bare)
                        .and_then(|fqn| self.class_asts.get(&fqn))
                        .cloned()
                });
            let Some(parent) = parent_decl else { break };
            for (param, arg) in parent
                .generic_params
                .iter()
                .zip(parent_ref.generic_args.iter())
            {
                if let juxc_ast::GenericArg::Type(arg_ty) = arg {
                    let resolved = substitute_type_ref(arg_ty, &subst);
                    subst.insert(param.name.text.clone(), resolved);
                }
            }
            for m in &parent.methods {
                let member = (m.name.text.clone(), Self::member_shape_key(m));
                if !overridden.contains(&member) {
                    continue;
                }
                if m.body.is_none()
                    || m.modifiers
                        .iter()
                        .any(|mo| matches!(mo, juxc_ast::FnModifier::Static))
                {
                    // Abstract / static here — not a concrete shim level; keep
                    // walking for a concrete body (the depth slot is unused).
                    continue;
                }
                let depth = *depth_by_method.get(&member).unwrap_or(&0);
                let mut renamed = if subst.is_empty() {
                    m.clone()
                } else {
                    substitute_fn_signature(m, &subst)
                };
                // Overloaded ancestors need one shim per MEMBER, so the shim
                // name carries the same `__ovK` identity the member emits under
                // — `super.tag()` and `super.tag(3)` must reach different bodies.
                let ov = self
                    .merged_overload_suffix(&class_decl.name.text, m)
                    .unwrap_or_default();
                let shim_name = if depth == 0 {
                    format!("__jux_super_{}{}", m.name.text, ov)
                } else {
                    format!("__jux_super_{}{}__{}", m.name.text, ov, depth)
                };
                renamed.name = juxc_ast::Ident { text: shim_name, span: m.name.span };
                let prev_depth = self.super_shim_depth;
                self.super_shim_depth = Some(depth);
                let prev_subst = self.relaxed_member_subst.replace(subst.clone());
                self.emit_method(&renamed);
                self.relaxed_member_subst = prev_subst;
                self.super_shim_depth = prev_depth;
                depth_by_method.insert(member, depth + 1);
            }
            cursor = parent.extends.clone();
        }
    }

    /// Type-param names that need a `+ Default` bound on this class's
    /// inherent impl: every param used as the **element of a fixed
    /// array field** (`T[N] storage;`), and every one a `new T[n]` anywhere
    /// in the class builds an array of. Each element starts at `T`'s default
    /// value (JUX-LANG-V1 §5.5), which the lowering asks `Default` for. The
    /// struct declaration itself doesn't need the bound (it merely stores
    /// `[T; N]`), so only the impl-header emission consults this.
    pub(crate) fn class_default_bound_params(
        class_decl: &juxc_ast::ClassDecl,
    ) -> HashSet<String> {
        let mut defaulted: HashSet<String> = HashSet::new();
        if class_decl.generic_params.is_empty() {
            return defaulted;
        }
        let param_names: HashSet<&str> = class_decl
            .generic_params
            .iter()
            .filter(|p| !p.is_const())
            .map(|p| p.name.text.as_str())
            .collect();
        for field in &class_decl.fields {
            if let Some(ty) = &field.ty {
                if matches!(
                    ty.array_shape.as_ref().map(|s| s.outer()),
                    Some(juxc_ast::ArrayDim::Fixed(_)),
                )
                    && ty.generic_args.is_empty()
                    && ty.fn_shape.is_none()
                    && ty.name.segments.len() == 1
                    && param_names.contains(ty.name.segments[0].text.as_str())
                {
                    defaulted.insert(ty.name.segments[0].text.clone());
                }
            }
        }
        // Every body the class owns, and every field initializer.
        let mut blocks: Vec<&juxc_ast::Block> = Vec::new();
        blocks.extend(class_decl.constructors.iter().map(|c| &c.body));
        blocks.extend(class_decl.methods.iter().filter_map(|m| m.body.as_ref()));
        blocks.extend(class_decl.operators.iter().filter_map(|o| o.body.as_ref()));
        blocks.extend(class_decl.init_blocks.iter());
        let mut exprs: Vec<&juxc_ast::Expr> = class_decl.fields.iter().filter_map(|f| f.default.as_ref()).collect();
        for prop in &class_decl.properties {
            exprs.extend(prop.initializer.as_ref());
            let bodies = prop.getter.iter().map(|g| &g.body).chain(prop.setter.iter().map(|s| &s.body));
            for body in bodies {
                match body {
                    juxc_ast::AccessorBody::Auto => {}
                    juxc_ast::AccessorBody::Expr(e) => exprs.push(e),
                    juxc_ast::AccessorBody::Block(b) => blocks.push(b),
                }
            }
        }
        defaulted.extend(crate::analysis::new_array_element_params(
            &class_decl.generic_params,
            &blocks,
            &exprs,
        ));
        defaulted
    }

    /// Record which of `params` are used as a container KEY, so the emitted
    /// impl carries the bound Rust's container methods require: `Eq + Hash` for
    /// a `HashMap`/`HashSet` key, `Ord` for a `BTreeMap`/`BTreeSet` key.
    ///
    /// `types` is every type the declaration mentions in a storage or signature
    /// position; the walk recurses into generic arguments, so a
    /// `Vec<HashMap<K, V>>` field pins `K` just as a bare `HashMap<K, V>` does.
    /// Call it before emitting an impl header and [`Self::clear_key_bound_params`]
    /// after.
    pub(crate) fn collect_key_bound_params<'a>(
        &mut self,
        params: &[juxc_ast::TypeParam],
        types: impl Iterator<Item = &'a juxc_ast::TypeRef>,
    ) {
        // Cleared on entry, so the previous declaration's sets never leak into
        // this one — every impl header collects before it emits.
        self.hash_key_params.clear();
        self.ord_key_params.clear();
        self.eq_bound_params.clear();
        self.hashed_params.clear();
        if params.is_empty() {
            return;
        }
        let names: std::collections::HashSet<&str> =
            params.iter().map(|p| p.name.text.as_str()).collect();
        fn walk(
            ty: &juxc_ast::TypeRef,
            names: &std::collections::HashSet<&str>,
            hash: &mut std::collections::HashSet<String>,
            ord: &mut std::collections::HashSet<String>,
        ) {
            let head = ty.name.segments.last().map(|s| s.text.as_str()).unwrap_or("");
            // The key is argument 0 for every keyed container Jux surfaces.
            let sink = match head {
                "HashMap" | "HashSet" => Some(false),
                "BTreeMap" | "BTreeSet" => Some(true),
                _ => None,
            };
            if let Some(is_ord) = sink {
                if let Some(key) = ty.generic_args.first().and_then(|a| a.as_type()) {
                    if key.generic_args.is_empty() && key.name.segments.len() == 1 {
                        let k = key.name.segments[0].text.as_str();
                        if names.contains(k) {
                            if is_ord {
                                ord.insert(k.to_string());
                            } else {
                                hash.insert(k.to_string());
                            }
                        }
                    }
                }
            }
            for arg in &ty.generic_args {
                if let Some(inner) = arg.as_type() {
                    walk(inner, names, hash, ord);
                }
            }
        }
        let mut hash = std::collections::HashSet::new();
        let mut ord = std::collections::HashSet::new();
        for ty in types {
            walk(ty, &names, &mut hash, &mut ord);
        }
        self.hash_key_params = hash;
        self.ord_key_params = ord;
    }

    /// A function's or method's OWN type parameters used as a container key
    /// in its signature or in a local it declares (`<T> void put(BTreeMap<T,
    /// int> m, T k)`), ADDED to the key sets the enclosing declaration
    /// collected; the names added are returned, for [`Self::drop_key_bound_params`].
    /// A generic function over a keyed container reached rustc as "the trait
    /// bound `T: Ord` is not satisfied" (ERRATA E145).
    pub(crate) fn add_fn_key_bound_params(&mut self, f: &juxc_ast::FnDecl) -> Vec<String> {
        if f.generic_params.is_empty() {
            return Vec::new();
        }
        let mut types: Vec<juxc_ast::TypeRef> = f.params.iter().map(|p| p.ty.clone()).collect();
        if let ReturnType::Type(t) | ReturnType::AsyncType(t) = &f.return_type {
            types.push(t.clone());
        }
        if let Some(body) = &f.body {
            juxc_ast::visit::for_each_node(body, &mut |n| match n {
                juxc_ast::visit::Node::Stmt(juxc_ast::Stmt::VarDecl(v)) => {
                    if let Some(t) = &v.ty {
                        types.push(t.clone());
                    }
                }
                juxc_ast::visit::Node::Expr(juxc_ast::Expr::NewObject(n)) if !n.generic_args.is_empty() => {
                    types.push(juxc_ast::TypeRef {
                        name: n.class_name.clone(),
                        generic_args: n.generic_args.iter().cloned().map(juxc_ast::GenericArg::Type).collect(),
                        nullable: false,
                        array_shape: None,
                        fn_shape: None,
                        ptr_depth: 0,
                        span: n.span,
                    });
                }
                _ => {}
            });
        }
        let (prev_hash, prev_ord) = (self.hash_key_params.clone(), self.ord_key_params.clone());
        let (prev_eq, prev_hashed) = (self.eq_bound_params.clone(), self.hashed_params.clone());
        self.collect_key_bound_params(&f.generic_params, types.iter());
        let added: Vec<String> = self
            .hash_key_params
            .iter()
            .chain(self.ord_key_params.iter())
            .filter(|p| !prev_hash.contains(*p) && !prev_ord.contains(*p))
            .cloned()
            .collect();
        self.hash_key_params.extend(prev_hash);
        self.ord_key_params.extend(prev_ord);
        self.eq_bound_params.extend(prev_eq);
        self.hashed_params.extend(prev_hashed);
        added
    }

    /// Undo [`Self::add_fn_key_bound_params`].
    pub(crate) fn drop_key_bound_params(&mut self, added: &[String]) {
        for p in added {
            self.hash_key_params.remove(p);
            self.ord_key_params.remove(p);
        }
    }

    /// The operators whose Rust trait bridge a GENERIC class gets: equality,
    /// hash and ordering. `operator string` is bridged on its own path, and
    /// the arithmetic bridges are still non-generic only.
    pub(crate) fn bridged_for_generic_class(kind: OperatorKind) -> bool {
        matches!(
            kind,
            OperatorKind::Eq
                | OperatorKind::Hash
                | OperatorKind::Cmp
                | OperatorKind::Plus
                | OperatorKind::Minus
                | OperatorKind::Mul
                | OperatorKind::Div
                | OperatorKind::Rem
                | OperatorKind::BitAnd
                | OperatorKind::BitOr
                | OperatorKind::BitXor
                | OperatorKind::Shl
                | OperatorKind::Shr
        )
    }

    /// Record which of the class's type parameters its bodies compare with
    /// `==` / `!=` (they need `PartialEq`) and hash with `.operator hash()`
    /// (they need `Hash`), per JUX-TYPE-SYSTEM-ADDENDUM §T.2.1.
    ///
    /// Every Jux type satisfies both where it matters: a class without
    /// `operator==` compares and hashes by identity, a record or enum derives
    /// them, and a primitive has them built in. The one exception is a float
    /// type argument to a HASHED parameter, which Rust gives no `Hash`; that is
    /// the E16 residual. Call after [`Self::collect_key_bound_params`], which
    /// clears both sets.
    pub(crate) fn collect_equality_bound_params(&mut self, class_decl: &juxc_ast::ClassDecl) {
        if class_decl.generic_params.is_empty() {
            return;
        }
        let params: HashSet<&str> = class_decl
            .generic_params
            .iter()
            .filter(|p| !p.is_const())
            .map(|p| p.name.text.as_str())
            .collect();
        // Fields whose type is a bare parameter: a field read carries no
        // recorded type of its own, so `item == other.item` is recognized by
        // the field's declared type.
        let param_fields: std::collections::HashMap<&str, &str> = class_decl
            .fields
            .iter()
            .filter_map(|f| {
                let ty = f.ty.as_ref()?;
                let bare = ty.array_shape.is_none()
                    && ty.generic_args.is_empty()
                    && ty.fn_shape.is_none()
                    && ty.name.segments.len() == 1;
                let name = ty.name.segments.first()?.text.as_str();
                (bare && params.contains(name)).then_some((f.name.text.as_str(), name))
            })
            .chain(class_decl.properties.iter().filter_map(|p| {
                let ty = &p.ty;
                let bare = ty.array_shape.is_none() && ty.generic_args.is_empty() && ty.name.segments.len() == 1;
                let name = ty.name.segments.first()?.text.as_str();
                (bare && params.contains(name)).then_some((p.name.text.as_str(), name))
            }))
            .collect();
        let mut blocks: Vec<&juxc_ast::Block> = Vec::new();
        blocks.extend(class_decl.constructors.iter().map(|c| &c.body));
        blocks.extend(class_decl.methods.iter().filter_map(|m| m.body.as_ref()));
        blocks.extend(class_decl.operators.iter().filter_map(|o| o.body.as_ref()));
        blocks.extend(class_decl.init_blocks.iter());
        let (eq, hashed) = self.equality_bound_params(&params, &param_fields, &blocks);
        self.eq_bound_params = eq;
        self.hashed_params = hashed;
    }

    /// [`Self::collect_equality_bound_params`] for a function or method's OWN
    /// type parameters (`<K> bool same(K a, K b) { return a == b; }`): its
    /// parameters play the part a class's fields do. Replaces the sets, so
    /// the caller clears them once the signature is written.
    pub(crate) fn collect_fn_equality_bound_params(&mut self, fn_decl: &juxc_ast::FnDecl) {
        let params: HashSet<&str> = fn_decl
            .generic_params
            .iter()
            .filter(|p| !p.is_const())
            .map(|p| p.name.text.as_str())
            .collect();
        let param_fields: std::collections::HashMap<&str, &str> = fn_decl
            .params
            .iter()
            .filter_map(|p| {
                let ty = &p.ty;
                let bare = ty.array_shape.is_none()
                    && ty.generic_args.is_empty()
                    && ty.fn_shape.is_none()
                    && ty.name.segments.len() == 1;
                let name = ty.name.segments.first()?.text.as_str();
                (bare && params.contains(name)).then_some((p.name.text.as_str(), name))
            })
            .collect();
        let blocks: Vec<&juxc_ast::Block> = fn_decl.body.iter().collect();
        let (eq, hashed) = self.equality_bound_params(&params, &param_fields, &blocks);
        self.eq_bound_params = eq;
        self.hashed_params = hashed;
    }

    /// The core of the `PartialEq` / `Hash` inference (§T.2.1): which of
    /// `params` the `blocks` compare with `==` / `!=` and hash with
    /// `.operator hash()`. `named` maps a field or parameter name to the type
    /// parameter it is declared as, for reads that carry no recorded type.
    fn equality_bound_params(
        &self,
        params: &HashSet<&str>,
        param_fields: &std::collections::HashMap<&str, &str>,
        blocks: &[&juxc_ast::Block],
    ) -> (HashSet<String>, HashSet<String>) {
        if params.is_empty() {
            return (HashSet::new(), HashSet::new());
        }
        // The parameter `e`'s value has, when it has one.
        let param_of = |e: &juxc_ast::Expr| -> Option<String> {
            let recorded = match self.expr_types.get(&crate::exprs::expr_span_of(e)) {
                Some(juxc_tycheck::Ty::Param(n)) => Some(n.clone()),
                Some(juxc_tycheck::Ty::Nullable(inner)) => match &**inner {
                    juxc_tycheck::Ty::Param(n) => Some(n.clone()),
                    _ => None,
                },
                _ => None,
            };
            if let Some(n) = recorded.filter(|n| params.contains(n.as_str())) {
                return Some(n);
            }
            let field = match e {
                juxc_ast::Expr::Path(qn) if qn.segments.len() == 1 => qn.segments[0].text.as_str(),
                juxc_ast::Expr::Field(f) => f.field.text.as_str(),
                _ => return None,
            };
            param_fields.get(field).map(|p| p.to_string())
        };
        let mut eq = HashSet::new();
        let mut hashed = HashSet::new();
        // `x == null` is a null test (it lowers to `is_none()`), not a value
        // comparison, so it asks nothing of `x`'s type.
        let is_null = |e: &juxc_ast::Expr| matches!(e, juxc_ast::Expr::Literal(juxc_ast::Literal::Null));
        for block in blocks {
            juxc_ast::visit::for_each_expr(block, &mut |e| match e {
                juxc_ast::Expr::Binary(b)
                    if matches!(b.op, juxc_ast::BinaryOp::Eq | juxc_ast::BinaryOp::NotEq)
                        && !is_null(&b.left)
                        && !is_null(&b.right) =>
                {
                    if let Some(p) = param_of(&b.left).or_else(|| param_of(&b.right)) {
                        eq.insert(p);
                    }
                }
                juxc_ast::Expr::Call(c) => {
                    if let juxc_ast::Expr::Field(f) = &*c.callee {
                        if f.field.text == "operator hash" {
                            if let Some(p) = param_of(&f.object) {
                                hashed.insert(p);
                            }
                        }
                    }
                }
                _ => {}
            });
        }
        (eq, hashed)
    }

    /// Every type a class mentions in a storage or signature position — field
    /// types, method parameter and return types, constructor parameter types.
    /// The input to [`Self::collect_key_bound_params`].
    pub(crate) fn class_declared_types(
        class_decl: &juxc_ast::ClassDecl,
    ) -> Vec<juxc_ast::TypeRef> {
        let mut out: Vec<juxc_ast::TypeRef> = Vec::new();
        out.extend(class_decl.fields.iter().filter_map(|f| f.ty.clone()));
        for m in &class_decl.methods {
            out.extend(m.params.iter().map(|p| p.ty.clone()));
            if let juxc_ast::ReturnType::Type(t) | juxc_ast::ReturnType::AsyncType(t) =
                &m.return_type
            {
                out.push(t.clone());
            }
        }
        for c in &class_decl.constructors {
            out.extend(c.params.iter().map(|p| p.ty.clone()));
        }
        out
    }


    /// Build a bare-named [`TypeRef`] for a type-parameter reference (`T`).
    /// Spans are meaningless here (nothing diagnoses generated types), so the
    /// declaration's own span is reused.
    fn param_type_ref(name: &str, span: juxc_source::Span) -> juxc_ast::TypeRef {
        juxc_ast::TypeRef {
            name: juxc_ast::QualifiedName {
                segments: vec![juxc_ast::Ident { text: name.to_string(), span }],
                span,
            },
            generic_args: Vec::new(),
            nullable: false,
            array_shape: None,
            fn_shape: None,
            ptr_depth: 0,
            span,
        }
    }

    /// Apply a type-parameter substitution to a [`TypeRef`], recursing into
    /// generic arguments (`List<T>` under `{T → String}` becomes
    /// `List<String>`). A bare name that isn't in the map is left alone.
    pub(crate) fn subst_type_ref(
        ty: &juxc_ast::TypeRef,
        map: &std::collections::HashMap<String, juxc_ast::TypeRef>,
    ) -> juxc_ast::TypeRef {
        if ty.generic_args.is_empty() && ty.name.segments.len() == 1 {
            if let Some(rep) = map.get(ty.name.segments[0].text.as_str()) {
                let mut out = rep.clone();
                out.nullable |= ty.nullable;
                out.array_shape = ty.array_shape.clone().or(out.array_shape);
                out.ptr_depth = ty.ptr_depth.max(out.ptr_depth);
                return out;
            }
            return ty.clone();
        }
        let mut out = ty.clone();
        out.generic_args = ty
            .generic_args
            .iter()
            .map(|a| match a {
                juxc_ast::GenericArg::Type(t) => {
                    juxc_ast::GenericArg::Type(Self::subst_type_ref(t, map))
                }
                other => other.clone(),
            })
            .collect();
        out
    }

    /// The type arguments `class_bare` supplies to `ancestor_bare`'s `Kind`
    /// trait, spelled in **`class_bare`'s own** type-param vocabulary.
    ///
    /// Walks the `extends` chain composing each hop's substitution, so
    /// `Box<U> extends Container<U>` yields `[U]` for `Container`, and
    /// `IntBox extends Container<int>` yields `[int]`. Returns an empty vector
    /// when the ancestor takes no params, and `None` when the chain never
    /// reaches it (or a hop's arity disagrees — a malformed `extends` that
    /// tycheck already rejected).
    pub(crate) fn ancestor_kind_type_args(
        &self,
        class_bare: &str,
        ancestor_bare: &str,
    ) -> Option<Vec<juxc_ast::TypeRef>> {
        let start = self.lookup_class_by_bare_or_fqn(class_bare)?;
        // Args instantiating the CURSOR class's params, in `class_bare`'s
        // vocabulary. At the start that's the class's own params, verbatim.
        let mut cur_args: Vec<juxc_ast::TypeRef> = start
            .generic_params
            .iter()
            .map(|p| Self::param_type_ref(&p.name.text, p.name.span))
            .collect();
        let mut cursor = class_bare.to_string();
        for _ in 0..64 {
            if cursor == ancestor_bare {
                return Some(cur_args);
            }
            let sig = self.lookup_class_by_bare_or_fqn(&cursor)?;
            let extends = sig.extends.clone()?;
            let parent = self.direct_parent_bare(&cursor)?;
            // `cursor`'s params → the args this level was instantiated with.
            let map: std::collections::HashMap<String, juxc_ast::TypeRef> = sig
                .generic_params
                .iter()
                .map(|p| p.name.text.clone())
                .zip(cur_args.iter().cloned())
                .collect();
            cur_args = extends
                .generic_args
                .iter()
                .filter_map(|a| a.as_type())
                .map(|t| Self::subst_type_ref(t, &map))
                .collect();
            cursor = parent;
        }
        None
    }

    /// The substitution to install while emitting `ancestor_bare`'s `Kind`
    /// members inside `class_bare`'s impl block: each of the ancestor's type
    /// params mapped to the type `class_bare` passes for it.
    fn kind_subst_for_ancestor(
        &self,
        class_bare: &str,
        ancestor_bare: &str,
    ) -> std::collections::HashMap<String, juxc_ast::TypeRef> {
        let Some(args) = self.ancestor_kind_type_args(class_bare, ancestor_bare) else {
            return std::collections::HashMap::new();
        };
        let Some(anc) = self.lookup_class_by_bare_or_fqn(ancestor_bare) else {
            return std::collections::HashMap::new();
        };
        anc.generic_params
            .iter()
            .map(|p| p.name.text.clone())
            .zip(args)
            .collect()
    }

    /// Emit `<A, B>` type arguments after a `Kind` trait name, when that
    /// trait is generic. Each argument goes through the normal type emitter,
    /// so an active [`RustEmitter::kind_type_subst`] applies.
    fn emit_kind_trait_args(&mut self, trait_class_bare: &str, args: &[juxc_ast::TypeRef]) {
        if args.is_empty() || !self.kind_trait_is_generic(trait_class_bare) {
            return;
        }
        self.w.push('<');
        for (i, a) in args.iter().enumerate() {
            if i > 0 {
                self.w.push_str(", ");
            }
            let a = juxc_ast::GenericArg::Type(a.clone());
            self.emit_generic_arg_type_as_rust(&a);
        }
        self.w.push('>');
    }

    /// A method declaration's parameter-shape key — the identity that
    /// distinguishes one overload from another (`show()` vs `show(int)`).
    /// Textual, matching how the symbol table keys overload groups.
    fn member_shape_key(m: &juxc_ast::FnDecl) -> String {
        m.params
            .iter()
            .map(|p| {
                let mut k = p
                    .ty
                    .name
                    .segments
                    .iter()
                    .map(|x| x.text.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                if p.ty.nullable {
                    k.push('?');
                }
                if p.ty.array_shape.is_some() {
                    k.push_str("[]");
                }
                k
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    /// The `__ovK` suffix a method declaration emits under, or `None` for the
    /// group's member 0 (which keeps the plain name).
    ///
    /// The index is the method's position in the class's MERGED overload group
    /// — see [`juxc_tycheck::SymbolTable::merged_method_overloads`]. Using the
    /// merged index rather than a per-class occurrence count is what lets a
    /// subclass override one member of an inherited group: the override lands
    /// on the same emitted name, so a call through the base reaches it.
    fn merged_overload_suffix(
        &self,
        class_bare: &str,
        method: &juxc_ast::FnDecl,
    ) -> Option<String> {
        let sig = self.lookup_class_by_bare_or_fqn(class_bare)?;
        // Cheap exit for the overwhelmingly common case: the name is declared
        // once in the whole chain, so it is member 0 under its plain name.
        if !sig.method_overloads.contains_key(&method.name.text)
            && self.symbols.merged_method_overloads(class_bare, &method.name.text).len() < 2
        {
            return None;
        }
        let param_types: Vec<juxc_ast::TypeRef> =
            method.params.iter().map(|p| p.ty.clone()).collect();
        match self
            .symbols
            .merged_overload_index(class_bare, &method.name.text, &param_types)
        {
            Some(0) | None => None,
            Some(k) => Some(format!("__ov{k}")),
        }
    }

    /// The bare name of `class_bare`'s direct `extends` parent, if any.
    /// Prefers tycheck's resolved `extends_fqn` (cross-package safe), falling
    /// back to the source `extends` clause's last segment.
    /// The FQN of the class that declares the static method (or, with
    /// `field`, the static field) `name` that class `class_fqn` reaches by
    /// inheritance, when `class_fqn` does not declare it itself. `None`
    /// when `class_fqn` declares a member of that name, or no ancestor
    /// declares a static one. Statics are inherited in the Java way:
    /// `Sub.count` and `Sub.bump()` name `Base`'s.
    pub(crate) fn inherited_static_owner(&self, class_fqn: &str, name: &str, field: bool) -> Option<String> {
        let declares = |fqn: &str| -> Option<bool> {
            let c = self.symbols.classes.get(fqn)?;
            if field {
                c.fields.get(name).map(|f| f.is_static)
            } else {
                c.methods.get(name).map(|m| m.is_static)
            }
        };
        if declares(class_fqn).is_some() {
            return None;
        }
        let mut cursor = class_fqn.to_string();
        for _ in 0..64 {
            let parent = self.symbols.classes.get(&cursor)?.extends.as_ref()?;
            let bare: Vec<&str> = parent.name.segments.iter().map(|s| s.text.as_str()).collect();
            let parent_fqn = self.resolve_bare_type_fqn(&bare.join("."))?;
            match declares(&parent_fqn) {
                Some(true) => return Some(parent_fqn),
                Some(false) => return None,
                None => cursor = parent_fqn,
            }
        }
        None
    }

    pub(crate) fn direct_parent_bare(&self, class_bare: &str) -> Option<String> {
        let s = self.lookup_class_by_bare_or_fqn(class_bare)?;
        s.extends_fqn
            .as_deref()
            .map(|f| f.rsplit('.').next().unwrap_or(f).to_string())
            .or_else(|| {
                s.extends
                    .as_ref()
                    .and_then(|t| t.name.segments.last().map(|x| x.text.clone()))
            })
    }

    /// True when `class_bare` participates in a polymorphic-base hierarchy —
    /// it is itself a polymorphic base, or one of its ancestors is. Such a
    /// class needs a **populated** `<Name>Kind` trait + delegating impls so
    /// virtual dispatch works; every other class keeps the empty marker.
    pub(crate) fn is_dispatch_relevant_class(&self, class_bare: &str) -> bool {
        if self.is_poly_base_class(class_bare) {
            return true;
        }
        let mut cursor = self.direct_parent_bare(class_bare);
        let mut depth = 0usize;
        while let Some(name) = cursor {
            if depth > 64 {
                return false;
            }
            if self.is_poly_base_class(&name) {
                return true;
            }
            cursor = self.direct_parent_bare(&name);
            depth += 1;
        }
        false
    }

    /// True when an interface this class carries as a `Kind`-trait
    /// **supertrait** already declares `method_name`.
    ///
    /// A polymorphic base's `Kind` trait lists the interfaces the class
    /// implements as supertraits (see the `c_is_poly` block in
    /// [`Self::emit_class_decl`]), so `trait NodeKind<K, V>: Source<V>`.
    /// Declaring `take` on `NodeKind` as well is legal Rust — a trait may
    /// shadow a supertrait's item — but then `handle.take()` on an
    /// `Rc<dyn NodeKind<…>>` matches BOTH slots and rustc reports E0034,
    /// "multiple applicable items in scope", with no way for the call site to
    /// know which to name.
    ///
    /// The interface's slot is the right one to keep: every concrete class in
    /// the hierarchy emits `impl Iface for C` delegating to the same inherent
    /// body the `Kind` impl would have called, so virtual dispatch through the
    /// handle lands on the subclass's override either way.
    fn kind_supertrait_interface_declares(&self, class_bare: &str, method_name: &str) -> bool {
        let Some(sig) = self.lookup_class_by_bare_or_fqn(class_bare) else {
            return false;
        };
        let implements = sig.implements.clone();
        implements.iter().any(|iface_ty| {
            // The class's own clause, plus everything those interfaces extend —
            // the supertrait chain reaches all of it.
            let mut chain = vec![iface_ty.clone()];
            chain.extend(self.transitive_interface_supers(iface_ty));
            chain.iter().any(|t| {
                t.name.segments.last().is_some_and(|seg| {
                    self.lookup_interface_by_bare_or_fqn(&seg.text)
                        // Foreign (`@rust`) interfaces are not supertraits of a
                        // `Kind` trait, so they shadow nothing.
                        .is_some_and(|(_, i)| !i.is_external && i.methods.contains_key(method_name))
                })
            })
        })
    }

    /// The **introduced virtual methods** of `class_bare` — every non-static
    /// instance method it declares that no ancestor declares. Java dispatches
    /// public, protected, internal AND package-private instance methods
    /// virtually, so all of them go on the `<Name>Kind` trait (`final` included
    /// — still callable through a base ref); only `static` and `private` are
    /// excluded (never virtual). Sorted by name for deterministic output.
    fn class_introduced_virtual_methods(&self, class_bare: &str) -> Vec<(String, MethodSig)> {
        let Some(sig) = self.lookup_class_by_bare_or_fqn(class_bare) else {
            return Vec::new();
        };
        // The symbol table's own lookup of a BARE name gives up when two
        // packages share it, which left a same-named base's trait without its
        // methods. Ask with the FQNs this unit resolves to.
        let class_key = self.resolve_bare_class_fqn(class_bare).unwrap_or_else(|| class_bare.to_string());
        let parent = sig.extends_fqn.clone().or_else(|| self.direct_parent_bare(class_bare));
        // Every method NAME this class declares. Overloaded names appear in
        // `method_overloads`; the rest only in `methods`.
        let mut names: Vec<&String> = sig
            .methods
            .keys()
            .chain(sig.method_overloads.keys())
            .collect();
        names.sort();
        names.dedup();
        let mut out: Vec<(String, MethodSig)> = Vec::new();
        for name in names {
            // The merge only ever replaces or appends, so the parent's group is
            // a PREFIX of this class's: members at or past the parent's length
            // are the ones this class introduces, and they belong on its trait.
            // Anything below that index is an override of an inherited member,
            // which already has a slot on the ancestor's trait.
            let merged = self.symbols.merged_method_overloads(&class_key, name);
            let inherited = parent
                .as_deref()
                .map(|p| self.symbols.merged_method_overloads(p, name).len())
                .unwrap_or(0);
            for (k, m) in merged.iter().enumerate().skip(inherited) {
                if m.is_static || matches!(m.visibility, juxc_ast::Visibility::Private) {
                    continue;
                }
                let emitted = if k == 0 {
                    name.clone()
                } else {
                    format!("{name}__ov{k}")
                };
                // An interface the class implements is already a SUPERTRAIT of
                // this `Kind` trait, so a method it declares has a slot there
                // and must not get a second one here — see
                // [`Self::kind_supertrait_interface_declares`].
                if self.kind_supertrait_interface_declares(class_bare, &emitted) {
                    continue;
                }
                out.push((emitted, m.clone()));
            }
        }
        // Operators are virtual members too (§O.2.9): one this class declares
        // and no ancestor does gets its slot here, so a base-typed `a == b`
        // runs the runtime class's operator.
        let parent_ops = parent
            .as_deref()
            .and_then(|p| self.lookup_class_by_bare_or_fqn(p))
            .map(|p| p.operators.clone())
            .unwrap_or_default();
        if let Some(decl) = self.class_ast_named(class_bare) {
            for op in decl.operators.iter().filter(|o| !o.is_deleted && !parent_ops.contains_key(&o.kind)) {
                // Each member of an overload group by operand type (§O.2.3)
                // is its own slot, under the name it emits as.
                let member = self.symbols.operator_overload_index.get(&op.span).copied().unwrap_or(0);
                let op_sig = match sig.operator_overloads.get(&op.kind) {
                    Some(group) => group.get(member),
                    None => sig.operators.get(&op.kind),
                };
                let Some(op_sig) = op_sig else { continue };
                out.push((
                    self.operator_method_name(op),
                    Self::operator_method_sig(op_sig.params.clone(), op_sig.return_type.clone(), op_sig.span),
                ));
            }
            if self.equality_share_owner(class_bare).as_deref() == Some(decl.name.text.as_str()) {
                let ty = Self::param_type_ref(&decl.name.text, decl.name.span);
                out.push(("__jux_share".to_string(), Self::operator_method_sig(Vec::new(), ReturnType::Type(ty), decl.name.span)));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// A public, non-static [`MethodSig`] for a member the compiler adds to a
    /// `Kind` trait (an operator slot, `__jux_share`).
    fn operator_method_sig(
        params: Vec<juxc_tycheck::symbol_table::ParamSig>,
        return_type: ReturnType,
        span: juxc_source::Span,
    ) -> MethodSig {
        MethodSig {
            visibility: juxc_ast::Visibility::Public,
            throws: Vec::new(),
            annotations: Vec::new(),
            is_abstract: false,
            is_final: false,
            is_static: false,
            is_property: false,
            is_unsafe: false,
            is_foreign_result: false,
            generic_params: Vec::new(),
            params,
            return_type,
            is_generator: false,
            span,
        }
    }

    /// `impl Display for S` printing `S(field: value, ...)`, the text a record
    /// with the same components prints (OPERATORS §O.3.2).
    fn emit_struct_display(&mut self, class_decl: &juxc_ast::ClassDecl) {
        let name = &class_decl.name.text;
        let fields: Vec<&juxc_ast::FieldDecl> = class_decl.fields.iter().filter(|f| !f.is_static).collect();
        // An anonymous struct has no name to print: `{ x: 1, y: 2 }`, its
        // shape as it is written (`juxc_ast::anon`).
        let anon = juxc_ast::anon::is_anon(name);
        let mut fmt_body = if anon { "{{ ".to_string() } else { format!("{name}(") };
        let mut args = Vec::new();
        for (i, field) in fields.iter().enumerate() {
            if i > 0 {
                fmt_body.push_str(", ");
            }
            fmt_body.push_str(&field.name.text);
            fmt_body.push_str(": {}");
            let access = format!("self.{}", to_rust_ident(&field.name.text));
            let is_float = field.ty.as_ref().is_some_and(crate::analysis::type_ref_is_float);
            // A raw pointer (`int* data`) has no `Display`; the universal
            // formatter prints its address.
            let shows = field.ty.as_ref().is_some_and(|t| {
                t.ptr_depth == 0 && crate::analysis::field_supports_display(t)
            });
            args.push(if is_float {
                format!("crate::jux_float({access})")
            } else if shows {
                access
            } else {
                format!("crate::__jux_show!(&{access})")
            });
        }
        fmt_body.push_str(if anon { " }}" } else { ")" });
        self.w.emit_indent();
        self.w.push_str("impl");
        let none: std::collections::HashSet<String> = std::collections::HashSet::new();
        if !class_decl.generic_params.is_empty() {
            self.emit_generic_params_with_bounds(&class_decl.generic_params, &none);
        }
        self.w.push_str(" std::fmt::Display for ");
        self.w.push_str(&to_rust_ident(name));
        self.emit_generic_params_as_args(&class_decl.generic_params);
        self.w.push_str(" {\n");
        self.w.indent_inc();
        self.w.line("fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {");
        self.w.indent_inc();
        if args.is_empty() {
            self.w.line(&format!("write!(f, \"{fmt_body}\")"));
        } else {
            self.w.line(&format!("write!(f, \"{fmt_body}\", {})", args.join(", ")));
        }
        self.w.indent_dec();
        self.w.line("}");
        self.w.indent_dec();
        self.w.line("}");
        self.w.newline();
    }

    /// Copy the operators `class_decl` inherits into its inherent impl (§O.2.9),
    /// as [`Self::emit_inherited_wrapper_methods`] does for methods, plus the
    /// `__jux_share` handle rebuild its hierarchy's `dyn` equality calls.
    fn emit_inherited_operator_methods(&mut self, class_decl: &juxc_ast::ClassDecl) {
        let own = class_decl.operators.len();
        let inherited: Vec<juxc_ast::OperatorDecl> =
            self.class_effective_operators(class_decl).into_iter().skip(own).collect();
        for op in &inherited {
            // The declaring ancestor's parameters, in this class's types, for
            // the copied operator's `where` clause (gap 2).
            let subst = self.ancestor_member_subst(class_decl, op.span);
            let prev_subst = std::mem::replace(&mut self.relaxed_member_subst, subst);
            self.emit_operator_as_method(op);
            self.relaxed_member_subst = prev_subst;
        }
        if let Some(owner) = self.equality_share_owner(&class_decl.name.text) {
            let ty = Self::param_type_ref(&owner, class_decl.name.span);
            self.w.indent_inc();
            self.w.emit_indent();
            self.w.push_str("pub fn __jux_share(&self) -> ");
            self.emit_return_type_as_rust(&ty);
            self.w.push_str(" {\n");
            self.w.indent_inc();
            self.w.line("std::rc::Rc::new(self.clone())");
            self.w.indent_dec();
            self.w.line("}");
            self.w.newline();
            self.w.indent_dec();
        }
    }

    /// Emit a `<Name>Kind` trait method *signature* from a [`MethodSig`]:
    /// `fn name(&self, p: T, …) -> R;` (or `async fn …`). Param / return types
    /// go through the value-position emitters so an interface or
    /// polymorphic-base type renders as `Rc<dyn …>`, matching the inherent
    /// method's signature exactly.
    fn emit_kind_trait_method_sig(&mut self, name: &str, sig: &MethodSig) {
        self.w.emit_indent();
        // An `async` virtual method lowers to a plain `fn` returning a BOXED
        // future, never Rust's `async fn` in a trait: that form is not
        // dyn-compatible, and a polymorphic base's whole purpose is to be a
        // `Rc<dyn <Name>Kind>` value. Same rule as an interface's async method.
        let is_async = matches!(sig.return_type, ReturnType::AsyncType(_));
        self.w.push_str("fn ");
        self.w.push_str(&to_rust_ident(name));
        // A method with type parameters of its own keeps them, and stays off
        // the vtable (`Self: Sized`) so the trait is still a value type; the
        // handle answers it by dispatch (ERRATA E136).
        let own_generics = self.kind_member_generics(sig);
        self.emit_method_own_generics(&own_generics);
        self.w.push_str("(&self");
        for p in &sig.params {
            self.w.push_str(", ");
            self.w.push_str(&p.name);
            self.w.push_str(": ");
            self.emit_value_type_as_rust(&p.ty);
        }
        self.w.push(')');
        match &sig.return_type {
            ReturnType::Void => {}
            ReturnType::Type(t) | ReturnType::AsyncType(t) => {
                if is_async {
                    self.w.push_str(
                        " -> std::pin::Pin<::std::boxed::Box<dyn std::future::Future<Output = ",
                    );
                    self.emit_return_type_as_rust(t);
                    self.w.push_str("> + '_>>");
                } else {
                    self.w.push_str(" -> ");
                    self.emit_return_type_as_rust(t);
                }
            }
        }
        // Gap 2: the member's `Clone + Debug`, joined over every override.
        let mut clause = self.kind_member_where(name, sig);
        if !sig.generic_params.is_empty() {
            clause = if clause.is_empty() { " where Self: Sized".to_string() } else { format!("{clause}, Self: Sized") };
        }
        self.w.push_str(&clause);
        self.w.push_str(";\n");
    }

    /// Emit a delegating `<Name>Kind` impl method that forwards to the
    /// implementing class's inherent method:
    /// `fn name(&self, …) -> R { Class::name(self, …) }`. The inherent always
    /// exists — the class either overrides the method or the inherited-method
    /// inlining pass copied the ancestor body into its inherent impl. Naming
    /// the inherent path explicitly (`Class::name`) resolves ahead of this
    /// trait method, so it never recurses.
    pub(crate) fn emit_kind_delegating_method(
        &mut self,
        recv_class_bare: &str,
        name: &str,
        sig: &MethodSig,
    ) {
        self.w.emit_indent();
        // Matches the trait's boxed-future shape (see
        // [`Self::emit_kind_trait_method_sig`]).
        let is_async = matches!(sig.return_type, ReturnType::AsyncType(_));
        self.w.push_str("fn ");
        self.w.push_str(&to_rust_ident(name));
        let own_generics = self.kind_member_generics(sig);
        self.emit_method_own_generics(&own_generics);
        self.w.push_str("(&self");
        for p in &sig.params {
            self.w.push_str(", ");
            self.w.push_str(&p.name);
            self.w.push_str(": ");
            self.emit_value_type_as_rust(&p.ty);
        }
        self.w.push(')');
        match &sig.return_type {
            ReturnType::Void => {}
            ReturnType::Type(t) | ReturnType::AsyncType(t) => {
                if is_async {
                    self.w.push_str(
                        " -> std::pin::Pin<::std::boxed::Box<dyn std::future::Future<Output = ",
                    );
                    self.emit_return_type_as_rust(t);
                    self.w.push_str("> + '_>>");
                } else {
                    self.w.push_str(" -> ");
                    self.emit_return_type_as_rust(t);
                }
            }
        }
        let clause = self.kind_member_where(name, sig);
        self.w.push_str(&clause);
        self.w.push_str(" { ");
        // An async delegate returns the boxed future the trait promises.
        if is_async {
            self.w.push_str("::std::boxed::Box::pin(async move { ");
        }
        self.w.push_str(recv_class_bare);
        self.w.push_str("::");
        self.w.push_str(&to_rust_ident(name));
        self.w.push_str("(self");
        for p in &sig.params {
            self.w.push_str(", ");
            self.w.push_str(&p.name);
        }
        self.w.push(')');
        if is_async {
            self.w.push_str(".await })");
        }
        self.w.push_str(" }\n");
    }

    /// True iff class `c` **IS-A** `t` — the same class, a transitive
    /// subclass, or an implementer of interface `t`. The relation that decides
    /// whether a `__jux_as_<t>` downcast hook on a base can return `Some`.
    pub(crate) fn class_is_a(&self, c: &str, t: &str) -> bool {
        if c == t {
            return true;
        }
        // Both sides as class FQNs where they name classes, so the walk
        // compares whole names: another package's class of the same simple
        // name is not an ancestor.
        let cf = self.resolve_bare_class_fqn(c);
        let tf = self.resolve_bare_class_fqn(t);
        if let (Some(cf), Some(tf)) = (&cf, &tf) {
            return juxc_tycheck::ty::walk_extends_reaches(cf, tf, &self.symbols);
        }
        let child = cf.as_deref().unwrap_or(c);
        juxc_tycheck::ty::walk_extends_reaches(child, t, &self.symbols)
            || juxc_tycheck::ty::class_implements_interface(child, t, &self.symbols)
    }

    /// The cast / type-test targets (from `downcast_targets`) reachable as a
    /// runtime instance of a value statically typed as base `b` — i.e. some
    /// class IS-A `b` AND IS-A the target, and the target is not `b` itself or
    /// a supertype (that's an upcast, handled by coercion). These become the
    /// `__jux_as_<T>` hooks on `<b>Kind`. Sorted for deterministic output.
    /// True iff some class is an instance of BOTH base `b` and target `t` —
    /// i.e. a value statically typed `b` could, at run time, be a `t`. The
    /// condition under which a `__jux_as_<t>` hook on `b`'s trait is meaningful.
    pub(crate) fn target_reachable_from_base(&self, b: &str, t: &str) -> bool {
        self.symbols
            .classes
            .keys()
            .any(|fqn| self.class_is_a(fqn, b) && self.class_is_a(fqn, t))
            // A record implementing interface `b` is itself the target `t`:
            // records have no subtypes, so that is the only way one can be.
            || self.symbols.records.iter().any(|(fqn, record)| {
                fqn.rsplit('.').next() == Some(t)
                    && record.implements.iter().any(|i| {
                        i.name.segments.last().is_some_and(|s| s.text == b || self.interface_extends(&s.text, b))
                    })
            })
    }

    /// Whether interface `child` extends interface `ancestor`, directly or
    /// through its own parents.
    fn interface_extends(&self, child: &str, ancestor: &str) -> bool {
        let mut seen = std::collections::HashSet::new();
        let mut stack = vec![child.to_string()];
        while let Some(name) = stack.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            let Some((_, iface)) = self.lookup_interface_by_bare_or_fqn(&name) else { continue };
            for parent in &iface.extends {
                if let Some(seg) = parent.name.segments.last() {
                    if seg.text == ancestor {
                        return true;
                    }
                    stack.push(seg.text.clone());
                }
            }
        }
        false
    }

    fn hook_targets_for_base(&self, b: &str) -> Vec<String> {
        if self.downcast_targets.is_empty() {
            return Vec::new();
        }
        // A `<Name>Kind` trait's supertrait is its poly-base parent's `Kind`.
        // To avoid the same `__jux_as_<T>` appearing on both a trait and its
        // supertrait (which makes an unqualified call on a mid-hierarchy `dyn`
        // value ambiguous — E0034), emit each hook only on the TOPMOST
        // contiguous poly-base ancestor; lower bases inherit it via the
        // supertrait chain.
        let parent_base = self
            .direct_parent_bare(b)
            .filter(|p| self.is_poly_base_class(p));
        // The interfaces `b` implements are supertraits of its `Kind` too
        // (see the `Kind` header), so a hook one of them, or an interface
        // they extend, declares is inherited from there.
        let iface_supers: Vec<String> = self
            .lookup_class_ast_by_bare_or_fqn(b)
            .map(|cd| {
                cd.implements
                    .iter()
                    .filter_map(|t| t.name.segments.last().map(|s| s.text.clone()))
                    .filter(|n| self.lookup_interface_by_bare_or_fqn(n).is_some_and(|(_, i)| !i.is_external))
                    .flat_map(|n| {
                        let mut chain = self.interface_ancestors(&n);
                        chain.push(n);
                        chain
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut out: Vec<String> = self
            .downcast_targets
            .iter()
            .filter(|t| {
                // Skip upcasts (b IS-A t ⟹ t is b or a supertype).
                !self.class_is_a(b, t)
                    && self.target_reachable_from_base(b, t)
                    // Skip if a supertrait (the poly-base parent) carries it.
                    && parent_base
                        .as_deref()
                        .map_or(true, |p| !self.target_reachable_from_base(p, t))
                    // Skip if an interface supertrait carries it.
                    && !iface_supers.iter().any(|i| self.iface_hook_applies(i, t))
                    // Skip a target whose own type params this base can't pin
                    // (`Pair<A, B> extends Box<A>` leaves `B` free).
                    && self.hook_target_args(b, t).is_some()
            })
            .cloned()
            .collect();
        out.sort();
        out
    }

    /// Emit the **value type** a `__jux_as_<t>` hook returns inside its
    /// `Option<…>` — `Rc<dyn t>` for an interface, `Rc<dyn tKind>` for a
    /// polymorphic-base class, or the bare wrapper newtype `t` for a concrete
    /// (leaf) class. Mirrors value-position emission for a bare `t`.
    pub(crate) fn emit_hook_target_type(&mut self, t: &str, base: &str) {
        // A generic target's type args, expressed in the OWNING trait's
        // vocabulary — `__jux_as_Box` on `trait ContainerKind<T>` returns
        // `Option<Box<T>>`. Empty for a non-generic target.
        let args = self.hook_target_args(base, t).unwrap_or_default();
        // Spelled from the module the hook is emitted in: the target may live
        // in another package (a root-package `class Sq` tested for on
        // `app.model.Shape`), where its bare name is not in scope.
        let path = self
            .lookup_interface_by_bare_or_fqn(t)
            .map(|(k, _)| k.to_string())
            .or_else(|| self.resolve_bare_class_fqn(t))
            .map(|fqn| self.rust_path_for_type_fqn(&fqn))
            .unwrap_or_else(|| t.to_string());
        if self.lookup_interface_by_bare_or_fqn(t).is_some() {
            self.w.push_str("std::rc::Rc<dyn ");
            self.w.push_str(&path);
            self.w.push('>');
        } else if self.is_poly_base_class(t) {
            self.w.push_str("std::rc::Rc<dyn ");
            self.w.push_str(&path);
            self.w.push_str("Kind");
            self.emit_kind_trait_args(t, &args);
            self.w.push('>');
        } else {
            self.w.push_str(&path);
            if !args.is_empty() {
                self.w.push('<');
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        self.w.push_str(", ");
                    }
                    let a = juxc_ast::GenericArg::Type(a.clone());
                    self.emit_generic_arg_type_as_rust(&a);
                }
                self.w.push('>');
            }
        }
    }

    /// The type arguments a downcast target `t` takes when its hook lives on
    /// base `b`'s `Kind` trait, spelled in **`b`'s** type-param vocabulary.
    ///
    /// `Box<U> extends Container<U>` passes `U` to `Container`, so on
    /// `trait ContainerKind<T>` the target `Box` is `Box<T>` — the inverse of
    /// the extends substitution. Returns `Some(vec![])` for a non-generic
    /// target (nothing to spell) and `None` when the target's parameters are
    /// **not determined** by the base's — `class Pair<A, B> extends Box<A>`
    /// leaves `B` free, so `Pair` has no expressible hook on `BoxKind<A>` and
    /// the caller drops it.
    fn hook_target_args(&self, b: &str, t: &str) -> Option<Vec<juxc_ast::TypeRef>> {
        // An INTERFACE target isn't a class and carries no args of its own
        // (generic interfaces are rejected at tycheck), and a non-generic class
        // target spells itself bare — both are always expressible.
        let Some(target) = self.lookup_class_by_bare_or_fqn(t) else {
            return Some(Vec::new());
        };
        if target.generic_params.is_empty() {
            return Some(Vec::new());
        }
        // Past here the target IS generic, so the base must be a class whose own
        // params can pin it; an interface base has none.
        let base = self.lookup_class_by_bare_or_fqn(b)?;
        let to_base = self.ancestor_kind_type_args(t, b)?;
        if to_base.len() != base.generic_params.len() {
            return None;
        }
        // Invert: a base param position filled with one of the target's own
        // params pins that param to the base's param at the same position.
        let mut inverse: std::collections::HashMap<&str, juxc_ast::TypeRef> =
            std::collections::HashMap::new();
        for (arg, bp) in to_base.iter().zip(&base.generic_params) {
            if arg.generic_args.is_empty() && arg.name.segments.len() == 1 {
                let name = arg.name.segments[0].text.as_str();
                if target.generic_params.iter().any(|p| p.name.text == name) {
                    inverse.insert(name, Self::param_type_ref(&bp.name.text, bp.name.span));
                }
            }
        }
        target
            .generic_params
            .iter()
            .map(|p| inverse.get(p.name.text.as_str()).cloned())
            .collect()
    }

    /// The cast / type-test targets reachable from an **interface** source —
    /// targets some implementer could also be. Unlike class `Kind` traits,
    /// interface traits carry no `Kind` supertrait chain, so there is no
    /// topmost-base skip (each interface gets its own hooks directly).
    pub(crate) fn interface_hook_targets(&self, iface_bare: &str) -> Vec<String> {
        if self.downcast_targets.is_empty() {
            return Vec::new();
        }
        // The interfaces this one extends, directly or not. A hook a parent
        // interface already declares is inherited through the supertrait;
        // declaring it again here makes the call on a `dyn` value of this
        // interface ambiguous in Rust (E0034), as on class `Kind` traits
        // (`hook_targets_for_base`).
        let ancestors = self.interface_ancestors(iface_bare);
        let mut out: Vec<String> = self
            .downcast_targets
            .iter()
            .filter(|t| {
                self.iface_hook_applies(iface_bare, t)
                    && !ancestors.iter().any(|a| self.iface_hook_applies(a, t))
            })
            .cloned()
            .collect();
        out.sort();
        out
    }

    /// The Rust call asking a value statically typed `src` (a trait object:
    /// an interface or a polymorphic base) whether it is a `t` at run time.
    /// `recv` is a reference to the value or to its `Rc` handle.
    ///
    /// The call names the trait that declares the hook. A hook is declared
    /// once along each supertrait chain, but a class implementing two
    /// interfaces gets it from both (`Named` and `Scalable` each declare
    /// `__jux_as_Square`), and a method call through the object is then
    /// ambiguous in Rust (E0034). Either declaration answers the same:
    /// every implementing class overrides the hook in each impl. A generic
    /// owner keeps the method call, since its arguments are not spelled
    /// here.
    pub(crate) fn hook_call(&self, src: &str, t: &str, recv: &str) -> String {
        match self.hook_owner(src, t) {
            Some(owner) => format!("{owner}::__jux_as_{t}({recv})"),
            None => format!("({recv}).__jux_as_{t}()"),
        }
    }

    /// The reference [`Self::hook_call`] takes for the value `expr`, whose
    /// Rust text is `text`: `this` is `self` (already a reference) or the
    /// constructor's owned `__self`; anything else is an `Rc` handle or a
    /// reference to one.
    pub(crate) fn hook_recv(expr: &juxc_ast::Expr, text: &str) -> String {
        match expr {
            juxc_ast::Expr::This(_) if text == "self" => "self".to_string(),
            juxc_ast::Expr::This(_) => format!("&{text}"),
            _ => format!("&*({text})"),
        }
    }

    /// The path of the trait declaring the `__jux_as_<t>` hook reachable
    /// from a value typed `src`, or `None` when the owner is generic or no
    /// owner is found.
    fn hook_owner(&self, src: &str, t: &str) -> Option<String> {
        let iface_owner = |this: &Self, iface: &str| -> Option<String> {
            let mut chain = vec![iface.to_string()];
            chain.extend(this.interface_ancestors(iface));
            chain.into_iter().find(|i| this.interface_hook_targets(i).iter().any(|x| x == t))
        };
        let spell = |this: &Self, bare: &str, kind: bool| -> String {
            let prefix = this.cross_package_prefix(bare);
            let suffix = if kind { "Kind" } else { "" };
            format!("{prefix}{}{suffix}", to_rust_ident(bare))
        };
        if self.lookup_interface_by_bare_or_fqn(src).is_some() {
            let owner = iface_owner(self, src)?;
            let (_, decl) = self.lookup_interface_by_bare_or_fqn(&owner)?;
            return decl.generic_params.is_empty().then(|| spell(self, &owner, false));
        }
        let mut cursor = Some(src.to_string());
        for _ in 0..64 {
            let Some(class) = cursor.take() else { break };
            let cd = self.lookup_class_ast_by_bare_or_fqn(&class)?;
            if self.is_poly_base_class(&class) && self.hook_targets_for_base(&class).iter().any(|x| x == t) {
                return cd.generic_params.is_empty().then(|| spell(self, &class, true));
            }
            for i in &cd.implements {
                let Some(seg) = i.name.segments.last() else { continue };
                if let Some(owner) = iface_owner(self, &seg.text) {
                    let (_, decl) = self.lookup_interface_by_bare_or_fqn(&owner)?;
                    return decl.generic_params.is_empty().then(|| spell(self, &owner, false));
                }
            }
            cursor = self.direct_parent_bare(&class);
        }
        None
    }

    /// Whether interface `iface` can carry a `__jux_as_<t>` hook at all.
    fn iface_hook_applies(&self, iface: &str, t: &str) -> bool {
        !self.class_is_a(iface, t)
            && self.target_reachable_from_base(iface, t)
            // A generic target has no expressible spelling on a
            // (non-generic) interface trait — see `hook_target_args`.
            && self.hook_target_args(iface, t).is_some()
    }

    /// Every interface `iface` extends, directly or through its parents.
    pub(crate) fn interface_ancestors(&self, iface: &str) -> Vec<String> {
        let mut seen: Vec<String> = Vec::new();
        let mut stack = vec![iface.to_string()];
        while let Some(name) = stack.pop() {
            let Some((_, decl)) = self.lookup_interface_by_bare_or_fqn(&name) else { continue };
            for parent in &decl.extends {
                if let Some(seg) = parent.name.segments.last() {
                    if seg.text != iface && !seen.contains(&seg.text) {
                        seen.push(seg.text.clone());
                        stack.push(seg.text.clone());
                    }
                }
            }
        }
        seen
    }

    /// Emit the `__jux_as_<t>(&self) -> Option<…> { None }` hook signature
    /// (default body) on a trait.
    pub(crate) fn emit_downcast_hook_sig(&mut self, t: &str, base: &str) {
        self.w.emit_indent();
        self.w.push_str("fn __jux_as_");
        self.w.push_str(t);
        self.w.push_str("(&self) -> Option<");
        self.emit_hook_target_type(t, base);
        self.w.push_str("> { None }\n");
    }

    /// Emit a concrete `__jux_as_<t>` hook override returning `Some(self)` —
    /// `Some(self.clone())` for a leaf target, or
    /// `Some(Rc::new(self.clone()) as <target>)` for a trait-object target
    /// (identity-preserving `Rc` bump sharing the inner cell).
    pub(crate) fn emit_downcast_hook_impl(&mut self, t: &str, base: &str) {
        self.w.emit_indent();
        self.w.push_str("fn __jux_as_");
        self.w.push_str(t);
        self.w.push_str("(&self) -> Option<");
        self.emit_hook_target_type(t, base);
        self.w.push_str("> { Some(");
        let is_dyn =
            self.lookup_interface_by_bare_or_fqn(t).is_some() || self.is_poly_base_class(t);
        if is_dyn {
            self.w.push_str("std::rc::Rc::new(self.clone()) as ");
            self.emit_hook_target_type(t, base);
        } else {
            self.w.push_str("self.clone()");
        }
        self.w.push_str(") }\n");
    }

    /// A class's **own public / protected instance fields** — the ones that
    /// get `__get_<f>` / `__set_<f>` accessor methods on its `<Name>Kind`
    /// trait so they're reachable through a base reference (a `dyn` trait
    /// object can't expose struct fields directly). Private and static fields
    /// are excluded. Returns `(field_name, field_type)` pairs, sorted.
    fn class_accessor_fields(&self, owner_bare: &str) -> Vec<(String, juxc_ast::TypeRef)> {
        let Some(cd) = self.lookup_class_ast_by_bare_or_fqn(owner_bare) else {
            return Vec::new();
        };
        let mut out: Vec<(String, juxc_ast::TypeRef)> = cd
            .fields
            .iter()
            .filter(|f| {
                // A non-private instance field is reachable through a base ref
                // (Java semantics); only `private`/`static` aren't. Must match the
                // `__get_`/`__set_` accessor gate in `emit_field` (field.rs).
                !f.is_static
                    && !matches!(f.visibility, juxc_ast::Visibility::Private)
                    && f.ty.is_some()
            })
            .map(|f| (f.name.text.clone(), f.ty.clone().unwrap()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Every non-private instance field readable on `class_bare`, its own
    /// first and then each ancestor's, paired with the number of `__parent`
    /// hops that reaches it.
    ///
    /// This is the accessor surface a **bound-position** class's marker trait
    /// declares (ERRATA E100). It spans the whole `extends` chain because that
    /// trait stands alone: `<Name>Kind` for a class outside any polymorphic
    /// hierarchy has no parent marker as a supertrait, so an inherited field
    /// read through the bound would have nowhere to resolve. A subclass field of
    /// the same name shadows the ancestor's, matching direct field access.
    ///
    /// Each type is spelled in `class_bare`'s OWN vocabulary. An inherited
    /// field is declared in its owner's type parameters (`U item` on
    /// `Holder<U>`), which mean nothing in `class_bare`'s trait or impl; the
    /// `extends` chain says what `class_bare` passed for them (`Holder<T>`,
    /// `Holder<int>`), so that is what the accessor's type is written as.
    fn class_chain_accessor_fields(
        &self,
        class_bare: &str,
    ) -> Vec<(String, juxc_ast::TypeRef, usize)> {
        let mut out: Vec<(String, juxc_ast::TypeRef, usize)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut cursor = Some(class_bare.to_string());
        let mut depth = 0usize;
        while let Some(owner) = cursor {
            if depth > 64 {
                break;
            }
            let subst = if depth == 0 {
                std::collections::HashMap::new()
            } else {
                self.kind_subst_for_ancestor(class_bare, &owner)
            };
            for (name, ty) in self.class_accessor_fields(&owner) {
                if seen.insert(name.clone()) {
                    let ty = if subst.is_empty() { ty } else { Self::subst_type_ref(&ty, &subst) };
                    out.push((name, ty, depth));
                }
            }
            cursor = self.direct_parent_bare(&owner);
            depth += 1;
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Every method a value whose bound names class `class_bare` can CALL --
    /// the surface that class's marker trait has to declare (ERRATA E100).
    ///
    /// Unlike [`Self::class_introduced_virtual_methods`] this does NOT subtract
    /// the parent's overload group. A bound-position marker is self-contained
    /// (see [`Self::class_chain_accessor_fields`]), so an inherited method has
    /// to appear here too or a call through the bound resolves against nothing.
    /// The inherited-method inlining pass leaves a body for it in this class's
    /// own inherent impl, so the delegating call still lands.
    ///
    /// Filtered to the surface a trait can carry: public, non-static,
    /// non-abstract, and with no type parameters of its own. A generic method
    /// would make the trait non-dyn-compatible, and `<Name>Kind` is also the
    /// erasure a storage-position wildcard uses (`Box<dyn AnimalKind>`), so
    /// staying dyn-compatible is not optional.
    fn class_bound_visible_methods(&self, class_bare: &str) -> Vec<(String, MethodSig)> {
        let class_key = self
            .resolve_bare_class_fqn(class_bare)
            .unwrap_or_else(|| class_bare.to_string());
        // Method NAMES from the whole chain: a `ClassSig`'s own maps hold what
        // the class declares, so an inherited name would otherwise never be
        // asked about.
        let mut names: Vec<String> = Vec::new();
        let mut cursor = Some(class_bare.to_string());
        let mut depth = 0usize;
        while let Some(c) = cursor {
            if depth > 64 {
                break;
            }
            let Some(sig) = self.lookup_class_by_bare_or_fqn(&c) else {
                break;
            };
            names.extend(sig.methods.keys().cloned());
            names.extend(sig.method_overloads.keys().cloned());
            cursor = self.direct_parent_bare(&c);
            depth += 1;
        }
        names.sort();
        names.dedup();
        let mut out: Vec<(String, MethodSig)> = Vec::new();
        for name in names {
            // The merged group is what this class effectively has, overrides
            // resolved; member `k` emits under the same `__ovK` name a call
            // site uses.
            let merged = self.symbols.merged_method_overloads(&class_key, &name);
            for (k, m) in merged.iter().enumerate() {
                if m.is_static
                    || m.is_abstract
                    || !matches!(m.visibility, juxc_ast::Visibility::Public)
                    || !m.generic_params.is_empty()
                {
                    continue;
                }
                let emitted = if k == 0 {
                    name.clone()
                } else {
                    format!("{name}__ov{k}")
                };
                out.push((emitted, m.clone()));
            }
        }
        out
    }

    /// True when class `bare` carries the **bound-position member surface** on
    /// its marker trait (§T.4.8, ERRATA E100).
    ///
    /// One predicate, consulted by the marker synthesis in this file AND by the
    /// field-read rewrite in `exprs/field.rs`: if the two ever disagreed, a read
    /// through a bound would name a `__get_<f>` nothing declared.
    ///
    /// The conditions, each with the shape it excludes:
    ///
    /// - **in bound position**, which is the whole reason to populate a marker;
    /// - **not dispatch-relevant**: a polymorphic base and its subclasses carry
    ///   the same surface by the `dyn` route, on a different trait shape;
    /// - **not abstract**: the delegating bodies call inherent methods, and an
    ///   abstract class has none to call;
    /// - **no type parameters**: a generic class in bound position takes the
    ///   element-parameterized synthesizer instead (`ContainerKind<T>`);
    /// - **nothing extends it**: a `sealed` base with subclasses is not a
    ///   polymorphic base, yet each child emits
    ///   `impl <Parent>Kind for <Child> {}` with no bodies, so a populated
    ///   parent trait there would leave required methods unimplemented.
    pub(crate) fn carries_bound_position_members(&self, bare: &str) -> bool {
        self.bound_position_classes.contains(bare)
            && !self.is_dispatch_relevant_class(bare)
            && self
                .lookup_class_ast_by_bare_or_fqn(bare)
                .is_some_and(|cd| !cd.is_abstract && cd.generic_params.is_empty())
            && !self.class_is_extended(bare)
    }

    /// True when class `bare` is a GENERIC class that takes the
    /// element-parameterized marker ([`Self::emit_generic_bound_marker_trait`],
    /// `ContainerKind<T>`): in bound position, not dispatch-relevant, not
    /// abstract. The same test [`Self::emit_class_marker_trait`] routes on.
    pub(crate) fn takes_generic_bound_marker(&self, bare: &str) -> bool {
        self.bound_position_classes.contains(bare)
            && !self.is_dispatch_relevant_class(bare)
            && self
                .lookup_class_ast_by_bare_or_fqn(bare)
                .is_some_and(|cd| !cd.is_abstract && !cd.generic_params.is_empty())
    }

    /// True when class `bare`'s marker trait declares a `__get_<f>` /
    /// `__set_<f>` pair for every non-private instance field on its `extends`
    /// chain (ERRATA E100 rule 1, and GAPS 11 for a generic class).
    ///
    /// The one predicate the field-read rewrite in `exprs/field.rs` and both
    /// marker synthesizers consult. Two shapes qualify, and both need the
    /// shared-handle representation the accessor bodies read through:
    ///
    /// - a class with no type parameters that carries the bound-position
    ///   member surface ([`Self::carries_bound_position_members`]);
    /// - a generic class on the element-parameterized marker that nothing
    ///   extends, for the same reason the plain case excludes one: a child's
    ///   `impl <Parent>Kind for <Child>` would carry no accessor bodies.
    ///   Its accessors are written in its own parameters, an inherited one
    ///   substituted through the `extends` chain
    ///   ([`Self::class_chain_accessor_fields`]), so reading through
    ///   `? extends Container<int>` gives an `int`.
    pub(crate) fn carries_bound_position_accessors(&self, bare: &str) -> bool {
        self.is_wrapper_class(bare)
            && (self.carries_bound_position_members(bare)
                || (self.takes_generic_bound_marker(bare) && !self.class_is_extended(bare)))
    }

    /// The accessors a **leaf** of a polymorphic hierarchy declares on its own
    /// marker trait when it is in bound position (GAPS 11): one per field it
    /// declares itself, read at depth 0. Empty for any other class.
    ///
    /// A leaf's `<Name>Kind` has its parent's marker as a supertrait, and every
    /// ancestor on the chain is a polymorphic base carrying accessors for the
    /// fields IT declares, so `it.item` through `? extends Container<int>`
    /// already resolved; `it.count`, declared by the leaf, had nowhere to. A
    /// field that shadows an ancestor's of the same name is left out: a second
    /// `__get_<f>` would make the call ambiguous (rustc E0034), and the read
    /// then stays a direct field access rather than silently reading the
    /// ancestor's field.
    ///
    /// Consulted by both the marker synthesis and `exprs/field.rs`, so a read
    /// is rewritten exactly when the accessor it names exists.
    pub(crate) fn leaf_bound_accessor_fields(
        &self,
        bare: &str,
    ) -> Vec<(String, juxc_ast::TypeRef, usize)> {
        if !self.is_bound_position_leaf(bare) {
            return Vec::new();
        }
        let mut inherited: HashSet<String> = HashSet::new();
        for ancestor in self.ancestor_bares(bare) {
            inherited.extend(self.class_accessor_fields(&ancestor).into_iter().map(|(n, _)| n));
        }
        self.class_accessor_fields(bare)
            .into_iter()
            .filter(|(name, _)| !inherited.contains(name))
            .map(|(name, ty)| (name, ty, 0))
            .collect()
    }

    /// The methods a bound-position leaf (see
    /// [`Self::leaf_bound_accessor_fields`]) declares on its own marker: the
    /// callable surface whose NAME no ancestor declares. An inherited or
    /// overriding method already resolves through the parent marker, and a
    /// second declaration of it here would make the call ambiguous.
    fn leaf_bound_methods(&self, bare: &str) -> Vec<(String, MethodSig)> {
        if !self.is_bound_position_leaf(bare) {
            return Vec::new();
        }
        let mut inherited: HashSet<String> = HashSet::new();
        for ancestor in self.ancestor_bares(bare) {
            if let Some(sig) = self.lookup_class_by_bare_or_fqn(&ancestor) {
                inherited.extend(sig.methods.keys().cloned());
                inherited.extend(sig.method_overloads.keys().cloned());
            }
        }
        self.class_bound_visible_methods(bare)
            .into_iter()
            .filter(|(emitted, _)| {
                let name = emitted.split("__ov").next().unwrap_or(emitted);
                !inherited.contains(name)
            })
            .collect()
    }

    /// True when `bare` is a concrete LEAF of a polymorphic hierarchy that
    /// sits in bound position on the shared-handle representation: the class
    /// whose own members a `? extends <bare>` read or call has to reach
    /// through its own marker (GAPS 11).
    fn is_bound_position_leaf(&self, bare: &str) -> bool {
        self.bound_position_classes.contains(bare)
            && self.is_dispatch_relevant_class(bare)
            && !self.is_poly_base_class(bare)
            && !self.class_is_extended(bare)
            && self.is_wrapper_class(bare)
            && self.lookup_class_ast_by_bare_or_fqn(bare).is_some_and(|cd| !cd.is_abstract)
    }

    /// `bare`'s ancestors, nearest first.
    fn ancestor_bares(&self, bare: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cursor = self.direct_parent_bare(bare);
        while let Some(ancestor) = cursor {
            if out.len() > 64 {
                break;
            }
            cursor = self.direct_parent_bare(&ancestor);
            out.push(ancestor);
        }
        out
    }

    /// True when some other class in the program extends `class_bare`.
    ///
    /// Deliberately weaker than [`Self::is_poly_base_class`], which also
    /// requires the class to be a legal `dyn` base (non-sealed, non-final). A
    /// SEALED class with subclasses is extended and is not a polymorphic base,
    /// and that is precisely the shape a bound-position marker must not
    /// populate: each child emits `impl <Parent>Kind for <Child> {}` with no
    /// bodies, so required methods on the parent's trait would go
    /// unimplemented.
    fn class_is_extended(&self, class_bare: &str) -> bool {
        self.symbols
            .classes
            .keys()
            .filter(|k| crate::backend_fqn::fqn_bare(k) != class_bare)
            .any(|k| self.direct_parent_bare(k).as_deref() == Some(class_bare))
    }

    /// Number of `__parent` hops from class `impl_class` up to `owner` (where
    /// the accessed field is declared). 0 when they're the same class.
    fn field_depth_from(&self, impl_class: &str, owner: &str) -> usize {
        if impl_class == owner {
            return 0;
        }
        let mut depth = 0usize;
        let mut cursor = self.direct_parent_bare(impl_class);
        while let Some(p) = cursor {
            depth += 1;
            if p == owner || depth > 64 {
                return depth;
            }
            cursor = self.direct_parent_bare(&p);
        }
        depth
    }

    /// Emit the `__get_<f>` / `__set_<f>` accessor *signatures* (required trait
    /// methods) for `owner_bare`'s own public/protected fields.
    fn emit_accessor_trait_sigs(&mut self, owner_bare: &str) {
        let fields: Vec<(String, juxc_ast::TypeRef, usize)> = self
            .class_accessor_fields(owner_bare)
            .into_iter()
            .map(|(n, t)| (n, t, 0))
            .collect();
        let setters = self.is_refcell_class(owner_bare);
        self.emit_accessor_trait_sigs_at(&fields, setters);
    }

    /// [`Self::emit_accessor_trait_sigs`] over a field list gathered with each
    /// field's `__parent` hop count already worked out.
    ///
    /// A bound-position class's marker trait is self-contained (ERRATA E100):
    /// nothing makes it a subtrait of its parent's marker, so it declares the
    /// accessors for the whole `extends` chain and the depths differ per field.
    /// The signatures do not mention the depth; the bodies
    /// ([`Self::emit_accessor_impl_methods_at`]) do.
    ///
    /// `setters` is false for a class without a cell (ERRATA E121):
    /// nothing writes its objects, so it has no `__set_<f>` to offer, and a
    /// write through the bound would have given it one (the selector marks
    /// every class a bound-typed store can reach).
    fn emit_accessor_trait_sigs_at(&mut self, fields: &[(String, juxc_ast::TypeRef, usize)], setters: bool) {
        for (name, ty, _) in fields {
            self.w.emit_indent();
            self.w.push_str("fn __get_");
            self.w.push_str(&to_rust_ident(name));
            self.w.push_str("(&self) -> ");
            self.emit_value_type_as_rust(ty);
            let clause = self.value_copy_where(ty);
            self.w.push_str(&clause);
            self.w.push_str(";\n");
            if !setters {
                continue;
            }
            self.w.emit_indent();
            self.w.push_str("fn __set_");
            self.w.push_str(&to_rust_ident(name));
            self.w.push_str("(&self, __v: ");
            self.emit_value_type_as_rust(ty);
            self.w.push_str(");\n");
        }
    }

    /// Emit the delegating accessor *bodies* for `owner_bare`'s fields in an
    /// `impl <Owner>Kind for <impl_class>` block — reading / writing the field
    /// through `self.0.borrow()[.__parent…]` at the right inheritance depth.
    fn emit_accessor_impl_methods(&mut self, owner_bare: &str, impl_class_bare: &str) {
        let depth = self.field_depth_from(impl_class_bare, owner_bare);
        let fields: Vec<(String, juxc_ast::TypeRef, usize)> = self
            .class_accessor_fields(owner_bare)
            .into_iter()
            .map(|(n, t)| (n, t, depth))
            .collect();
        self.emit_accessor_impl_methods_at(&fields, impl_class_bare);
    }

    /// [`Self::emit_accessor_impl_methods`] over a field list carrying its own
    /// per-field `__parent` hop count -- the bound-position chain form (ERRATA
    /// E100), where one impl block covers fields declared at several levels.
    ///
    /// `impl_class_bare` is the class the impl is for: its representation
    /// decides how the getter reaches the field and whether there is a setter
    /// (see [`Self::emit_accessor_trait_sigs_at`]).
    fn emit_accessor_impl_methods_at(&mut self, fields: &[(String, juxc_ast::TypeRef, usize)], impl_class_bare: &str) {
        let read = self.cell_read(impl_class_bare);
        let setters = self.is_refcell_class(impl_class_bare);
        for (name, ty, depth) in fields {
            // getter — clone out of the borrow guard before it drops.
            self.w.emit_indent();
            self.w.push_str("fn __get_");
            self.w.push_str(&to_rust_ident(name));
            self.w.push_str("(&self) -> ");
            self.emit_value_type_as_rust(ty);
            let clause = self.value_copy_where(ty);
            self.w.push_str(&clause);
            self.w.push_str(" { self.0");
            self.w.push_str(read);
            for _ in 0..*depth {
                self.w.push_str(".__parent");
            }
            self.w.push('.');
            self.w.push_str(&to_rust_ident(name));
            self.w.push_str(".clone() }\n");
            if !setters {
                continue;
            }
            // setter — scoped `borrow_mut()` write.
            self.w.emit_indent();
            self.w.push_str("fn __set_");
            self.w.push_str(&to_rust_ident(name));
            self.w.push_str("(&self, __v: ");
            self.emit_value_type_as_rust(ty);
            self.w.push_str(") { self.0.borrow_mut()");
            for _ in 0..*depth {
                self.w.push_str(".__parent");
            }
            self.w.push('.');
            self.w.push_str(&to_rust_ident(name));
            self.w.push_str(" = __v; }\n");
        }
    }

    /// Emit a `Kind` trait's / `Kind` impl's generic parameter list.
    ///
    /// Same shape as the class's own inherent impl, `Clone + Debug + 'static`
    /// and no `Display` (ERRATA E107). The bounds must match,
    /// because a `Kind` impl body calls straight into the inherent method
    /// (`fn get(&self) -> T { Holder::get(self) }`) — a weaker bound here would
    /// fail to satisfy the inherent impl's.
    fn emit_kind_generic_params(&mut self, class_decl: &juxc_ast::ClassDecl) {
        let params = class_decl.generic_params.clone();
        self.emit_generic_params_with_bounds(&params, &HashSet::new());
    }

    /// Emit a class's marker trait and the transitive marker impls
    /// covering its parent chain.
    ///
    /// For an ordinary class the trait is **empty** (`{}`) — it exists purely
    /// to let generic bounds reference Jux classes in a way Rust's type system
    /// accepts. For a **dispatch-relevant** class (a polymorphic base or a
    /// subclass of one — see [`Self::is_dispatch_relevant_class`]) the trait is
    /// **populated** with the base's virtual method signatures and a supertrait
    /// chain mirroring `extends`, and each `impl <Ancestor>Kind for <Child>`
    /// carries delegating bodies so a `Rc<dyn <Base>Kind>` value dispatches to
    /// the concrete override (Stage-2 virtual dispatch).
    pub(crate) fn emit_class_marker_trait(&mut self, class_decl: &juxc_ast::ClassDecl) {
        // **Method-carrying generic marker** (generics Step 7 / gap 1). A
        // generic class used in BOUND position (`V extends Container<? extends
        // K>`) needs its marker trait to actually expose its public instance
        // methods, so a bounded param `V: ContainerKind<K>` can call them
        // (`this.backing.peek()`). The empty-marker path below can't express
        // that, so we route qualifying classes to a dedicated synthesizer.
        // Gated to NON-dispatch-relevant generic classes — a polymorphic base
        // already owns a populated (object-`dyn`) Kind trait on a different
        // shape, and mixing the two would clash.
        if !class_decl.generic_params.is_empty()
            && self.bound_position_classes.contains(&class_decl.name.text)
            && !self.is_dispatch_relevant_class(&class_decl.name.text)
            && !class_decl.is_abstract
        {
            self.emit_generic_bound_marker_trait(class_decl);
            return;
        }
        // (Migrated to Writer indent-aware API)
        // pub trait <Name>Kind: std::fmt::Debug {} — no `Clone`
        // supertrait so the trait stays dyn-compatible (Clone's
        // `Self: Sized` would forbid `Box<dyn …Kind>`). Generic
        // bounds add `+ Clone` explicitly at use sites via
        // `emit_generic_params_with_clone_bound`.
        //
        // **`Debug` supertrait.** Every Jux class struct derives
        // `Debug`, so this bound always holds, and it makes
        // `dyn <Name>Kind` itself `Debug`. That lets a
        // `#[derive(Debug)]` container holding a `Box<dyn …Kind>`
        // (storage-position wildcards — `Box1<? extends Animal>`
        // erasing to `Box1<Box<dyn AnimalKind>>`) derive `Debug`
        // without a "doesn't implement Debug" error. `Debug` is
        // object-safe (no `Self: Sized`), so the trait stays usable
        // as a trait object.
        let class_bare = class_decl.name.text.clone();
        let relevant = self.is_dispatch_relevant_class(&class_bare);
        let c_is_poly = self.is_poly_base_class(&class_bare);

        // --- `trait <Name>Kind: <supertrait> { <method sigs?> }` ---
        self.w.emit_indent();
        self.emit_visibility(class_decl.visibility);
        self.w.push_str("trait ");
        self.w.push_str(&class_bare);
        self.w.push_str("Kind");
        // A generic class's `Kind` trait is parameterized by the class's own
        // params, so its members can mention them (`fn get(&self) -> T`).
        // Rust traits stay dyn-compatible with generic *trait* params — only
        // generic *methods* break object safety — so `dyn ContainerKind<isize>`
        // is still a valid trait object.
        let trait_is_generic = self.kind_trait_is_generic(&class_bare);
        if trait_is_generic {
            self.emit_kind_generic_params(class_decl);
        }
        self.w.push_str(": ");
        // Supertrait: the parent's `Kind` when the parent is itself a
        // polymorphic base (so `dyn ChildKind` can reach inherited methods);
        // `std::fmt::Debug` at the root of the chain (reachable transitively
        // either way, so `dyn …Kind` containers still derive `Debug`).
        let parent_super: Option<String> = if relevant {
            self.direct_parent_bare(&class_bare)
                .filter(|p| self.is_poly_base_class(p))
        } else {
            None
        };
        if let Some(parent) = &parent_super {
            // The parent's `Kind` trait may be in another package.
            let prefix = self.cross_package_prefix(parent);
            self.w.push_str(&prefix);
            self.w.push_str(parent);
            self.w.push_str("Kind");
            // `trait BoxKind<T>: ContainerKind<T>` — the args this class hands
            // its parent, read off the `extends` clause.
            let parent = parent.clone();
            let args = self
                .ancestor_kind_type_args(&class_bare, &parent)
                .unwrap_or_default();
            self.emit_kind_trait_args(&parent, &args);
        } else {
            // `Display` alongside `Debug`: a base-typed value is a
            // `Rc<dyn …Kind>`, and a type parameter that reaches a format
            // position carries a `Display` bound. Without this supertrait a
            // polymorphic class could not be another generic's type argument
            // -- `Loud<Store<int>>` did not compile, though `Loud<int>` did.
            // Every class emits an identity `Display` (O.4.1), so nothing can
            // implement a `Kind` trait without satisfying it.
            // `JuxIdentity` so a base-typed handle can say which object it
            // points at (`===`, and identity `==` / hashing).
            self.w.push_str("std::fmt::Debug + std::fmt::Display + crate::JuxIdentity");
        }
        // A polymorphic base that IMPLEMENTS an interface carries it as a
        // supertrait, so a base-typed value — which is a `Rc<dyn <Base>Kind>`,
        // not a concrete struct — can be handed to a slot expecting the
        // interface. Rust's trait upcasting turns that into a plain coercion;
        // without the supertrait the only lowering left is boxing an already-
        // boxed value, which is what used to fail.
        if c_is_poly {
            let ifaces: Vec<juxc_ast::TypeRef> = class_decl
                .implements
                .iter()
                .filter(|t| {
                    t.name.segments.last().is_some_and(|s| {
                        // Foreign (`@rust`) interfaces lower to an owned
                        // `Box<dyn …>` on a different path; only Jux-internal
                        // ones participate in the `Kind` supertrait chain.
                        self.lookup_interface_by_bare_or_fqn(&s.text)
                            .is_some_and(|(_, i)| !i.is_external)
                    })
                })
                .cloned()
                .collect();
            for iface in ifaces {
                self.w.push_str(" + ");
                self.emit_type_as_rust(&iface);
            }
        }
        let own_methods = if relevant && c_is_poly {
            self.class_introduced_virtual_methods(&class_bare)
        } else {
            Vec::new()
        };
        // A method with type parameters of its own is dispatched on the
        // object's own type (ERRATA E136), which the object tells.
        if own_methods.iter().any(|(_, s)| !s.generic_params.is_empty()) {
            self.w.push_str(" + crate::JuxDynAny");
        }
        // Runtime-type downcast hooks (`__jux_as_<T>`) live on traits that can
        // be a `dyn` value — polymorphic-base Kind traits — for every
        // cast/type-test target reachable from this base.
        let hook_targets = if c_is_poly {
            self.hook_targets_for_base(&class_bare)
        } else {
            Vec::new()
        };
        // Field accessors (`__get_<f>` / `__set_<f>`) for this base's own
        // public/protected fields — so they're reachable through a base
        // reference (a `dyn` can't expose struct fields).
        let accessor_fields = if c_is_poly {
            self.class_accessor_fields(&class_bare)
        } else {
            Vec::new()
        };
        // §P + inheritance: a polymorphic base's observable props get
        // observer-helper signatures on the trait, so `.observers`
        // operations dispatch through a base-typed reference too.
        let has_observer_sigs = c_is_poly && self.class_has_kind_observer_props(&class_bare);
        // **A class in BOUND position carries its member surface too** (§T.4.8,
        // ERRATA E100). `Vec<? extends Animal>` lifts the parameter to
        // `fn f<__W0: AnimalKind>(…)`, so `it.nm2()` and `it.nm` can only
        // resolve if `AnimalKind` itself declares them. A polymorphic base
        // already does that through `own_methods` / `accessor_fields` above,
        // which is why one and the same program worked as soon as some class
        // extended `Animal` and broke again when none did: an `Animal` with no
        // subclass got an EMPTY marker, and the two reads reached rustc as
        // E0599 and E0609. Generic-ness is not part of the test -- a GENERIC
        // bound-position class took the dedicated synthesizer at the top of this
        // function, and every other one lands here.
        //
        // Restricted to a class NOTHING extends. A sealed base with subclasses
        // is not a polymorphic base, yet its children emit
        // `impl <Parent>Kind for <Child> {}` with no bodies, so populating the
        // parent's trait there would leave required methods unimplemented.
        let bound_pos = self.carries_bound_position_members(&class_bare);
        let bound_methods = if bound_pos {
            self.class_bound_visible_methods(&class_bare)
        } else {
            self.leaf_bound_methods(&class_bare)
        };
        // The accessor BODIES read `self.0.borrow()…`, so they only make sense
        // for a class that uses the shared-handle representation. A class on the
        // legacy plain-struct path reads its fields directly and needs none.
        let bound_accessors = if bound_pos && self.carries_bound_position_accessors(&class_bare) {
            self.class_chain_accessor_fields(&class_bare)
        } else {
            // A LEAF of a polymorphic hierarchy reaches its inherited fields
            // through the parent marker it has as a supertrait, and its own
            // through these (GAPS 11).
            self.leaf_bound_accessor_fields(&class_bare)
        };
        if own_methods.is_empty()
            && hook_targets.is_empty()
            && accessor_fields.is_empty()
            && bound_methods.is_empty()
            && bound_accessors.is_empty()
            && !has_observer_sigs
        {
            self.w.push_str(" {}\n");
        } else {
            self.w.push_str(" {\n");
            self.w.indent_inc();
            for (name, sig) in &own_methods {
                self.emit_kind_trait_method_sig(name, sig);
            }
            for t in &hook_targets {
                self.emit_downcast_hook_sig(t, &class_bare);
            }
            if !accessor_fields.is_empty() {
                self.emit_accessor_trait_sigs(&class_bare);
            }
            // The bound-position surface. Disjoint from the two lists above by
            // construction: those are gated on `c_is_poly`, this one on
            // `!relevant`.
            for (name, sig) in &bound_methods {
                self.emit_kind_trait_method_sig(name, sig);
            }
            let setters = self.is_refcell_class(&class_bare);
            self.emit_accessor_trait_sigs_at(&bound_accessors, setters);
            if has_observer_sigs {
                self.emit_observer_trait_sigs(&class_bare);
            }
            self.w.indent_dec();
            self.w.emit_indent();
            self.w.push_str("}\n");
        }

        // **A concrete value converts into a base handle.** `? super Animal`
        // lifts to a `From<Animal>`-bounded parameter, so a caller passing a
        // `Vec<Animal>` (element `Rc<dyn AnimalKind>`) needs that conversion to
        // exist for every class the callee might write. One impl per class in
        // the hierarchy provides it, and it is the same wrap the ordinary
        // base-slot coercion performs.
        if c_is_poly {
            self.emit_kind_from_impls(&class_bare);
        }
        // **A handle to a base behaves as the base.** A polymorphic-base element
        // lowers to `Rc<dyn <Name>Kind>`, and Rust does not consider that handle
        // an implementer of `<Name>Kind` — so a bound like `V: AnimalKind`
        // (which is what `? extends Animal` and `V extends Animal` lift to)
        // rejected a perfectly ordinary `Box<Dog>`. Forwarding the trait over
        // `Rc<T>` says what is already true: dereferencing the handle gives
        // something that implements the trait.
        //
        // Skipped when the base has observable properties: their helper
        // signatures are generated per property and there is no enumeration to
        // forward from, and a base-typed observer surface is rare enough to
        // leave on the direct path.
        if c_is_poly && !has_observer_sigs {
            self.emit_kind_rc_forwarding_impl(
                class_decl,
                &own_methods,
                &hook_targets,
                &accessor_fields,
            );
        }
        // A base-typed value compares and hashes by identity unless the
        // hierarchy declares its own equality. A generic base's trait carries
        // parameters the impl would have to bound, so it keeps the old surface.
        if c_is_poly && !trait_is_generic {
            if self.class_chain_declares_equality(class_decl) {
                self.emit_dyn_operator_eq_hash(&class_bare);
            } else {
                self.emit_dyn_identity_eq_hash(&format!("{class_bare}Kind"));
            }
        }
        // --- impls ---
        // A dispatch-relevant ABSTRACT class provides no concrete bodies, so it
        // emits NO `impl …Kind for Self` blocks (its populated trait's required
        // methods are satisfied by each concrete subclass instead). Every other
        // class emits its self + ancestor impls — empty markers, or delegating
        // bodies where the implemented trait is populated.
        let emit_impls = !(relevant && class_decl.is_abstract);
        if emit_impls {
            // `impl[<T: Clone…>] <Name>Kind for <Name>[<T…>] { … }`. The class's
            // own generic params (with bounds) travel onto the impl so a
            // generic class's marker still satisfies (`Box<T>` only Clones when
            // `T: Clone`).
            self.w.emit_indent();
            self.w.push_str("impl");
            self.emit_kind_generic_params(class_decl);
            self.w.push(' ');
            self.w.push_str(&class_bare);
            self.w.push_str("Kind");
            if trait_is_generic {
                self.emit_generic_params_as_args(&class_decl.generic_params);
            }
            self.w.push_str(" for ");
            self.w.push_str(&class_bare);
            self.emit_generic_params_as_args(&class_decl.generic_params);
            // Hook overrides this class provides for its OWN Kind trait: the
            // targets `class_bare` IS-A (so `__jux_as_T` returns `Some(self)`).
            let self_hooks: Vec<String> = hook_targets
                .iter()
                .filter(|t| self.class_is_a(&class_bare, t))
                .cloned()
                .collect();
            if own_methods.is_empty()
                && self_hooks.is_empty()
                && accessor_fields.is_empty()
                && bound_methods.is_empty()
                && bound_accessors.is_empty()
                && !has_observer_sigs
            {
                self.w.push_str(" {}\n");
            } else {
                self.w.push_str(" {\n");
                self.w.indent_inc();
                for (name, sig) in &own_methods {
                    self.emit_kind_delegating_method(&class_bare, name, sig);
                }
                for t in &self_hooks {
                    self.emit_downcast_hook_impl(t, &class_bare);
                }
                if !accessor_fields.is_empty() {
                    self.emit_accessor_impl_methods(&class_bare, &class_bare);
                }
                // The bodies behind the bound-position signatures above. Each
                // accessor reads at its own `__parent` depth, so this one impl
                // block covers the whole `extends` chain.
                for (name, sig) in &bound_methods {
                    self.emit_kind_delegating_method(&class_bare, name, sig);
                }
                self.emit_accessor_impl_methods_at(&bound_accessors, &class_bare);
                if has_observer_sigs {
                    self.emit_observer_impl_methods(&class_bare, &class_bare);
                }
                self.w.indent_dec();
                self.w.emit_indent();
                self.w.push_str("}\n");
            }

            // Walk the ancestor chain via tycheck's pre-resolved `extends_fqn`
            // (cross-package safe). For each ancestor emit
            // `impl <ancestor-marker-path> for <Child> { … }`, populated with
            // delegating bodies when the ancestor is a polymorphic base.
            let child_fqn = self.classsig_lookup_fqn(&class_bare);
            let child_pkg = child_fqn
                .as_deref()
                .and_then(crate::backend_fqn::fqn_package)
                .unwrap_or("");
            let mut cursor_fqn: Option<String> = child_fqn
                .as_deref()
                .and_then(|f| self.symbols.classes.get(f))
                .and_then(|c| c.extends_fqn.clone());
            while let Some(ancestor_fqn) = cursor_fqn.clone() {
                let ancestor_bare = crate::backend_fqn::fqn_bare(&ancestor_fqn).to_string();
                let ancestor_pkg = crate::backend_fqn::fqn_package(&ancestor_fqn).unwrap_or("");

                self.w.emit_indent();
                self.w.push_str("impl");
                self.emit_kind_generic_params(class_decl);
                self.w.push(' ');
                if !ancestor_pkg.is_empty() && ancestor_pkg != child_pkg {
                    self.w.push_str("crate::");
                    for seg in ancestor_pkg.split('.') {
                        self.w.push_str(seg);
                        self.w.push_str("::");
                    }
                }
                self.w.push_str(&ancestor_bare);
                self.w.push_str("Kind");
                let anc_args = self
                    .ancestor_kind_type_args(&class_bare, &ancestor_bare)
                    .unwrap_or_default();
                self.emit_kind_trait_args(&ancestor_bare, &anc_args);
                self.w.push_str(" for ");
                self.w.push_str(&class_bare);
                self.emit_generic_params_as_args(&class_decl.generic_params);
                let anc_methods = if self.is_poly_base_class(&ancestor_bare) {
                    self.class_introduced_virtual_methods(&ancestor_bare)
                } else {
                    Vec::new()
                };
                // Hook overrides this class provides for the ANCESTOR's Kind
                // trait: ancestor's hook targets that `class_bare` IS-A.
                let anc_hook_targets = if self.is_poly_base_class(&ancestor_bare) {
                    self.hook_targets_for_base(&ancestor_bare)
                } else {
                    Vec::new()
                };
                let anc_hooks: Vec<String> = anc_hook_targets
                    .iter()
                    .filter(|t| self.class_is_a(&class_bare, t))
                    .cloned()
                    .collect();
                let anc_accessor_fields = if self.is_poly_base_class(&ancestor_bare) {
                    self.class_accessor_fields(&ancestor_bare)
                } else {
                    Vec::new()
                };
                let anc_observer_sigs = self.is_poly_base_class(&ancestor_bare)
                    && self.class_has_kind_observer_props(&ancestor_bare);
                if anc_methods.is_empty()
                    && anc_hooks.is_empty()
                    && anc_accessor_fields.is_empty()
                    && !anc_observer_sigs
                {
                    self.w.push_str(" {}\n");
                } else {
                    self.w.push_str(" {\n");
                    self.w.indent_inc();
                    // The ancestor's member signatures name the ANCESTOR's type
                    // params, but this impl block is generic over the CHILD's.
                    // Install the mapping so every type emitted below is
                    // rewritten: `fn get(&self) -> T` declared on `Container<T>`
                    // becomes `fn get(&self) -> U` inside `impl … for Box<U>`.
                    let subst = self.kind_subst_for_ancestor(&class_bare, &ancestor_bare);
                    let saved_subst = std::mem::replace(&mut self.kind_type_subst, subst);
                    for (name, sig) in &anc_methods {
                        self.emit_kind_delegating_method(&class_bare, name, sig);
                    }
                    for t in &anc_hooks {
                        self.emit_downcast_hook_impl(t, &ancestor_bare);
                    }
                    if !anc_accessor_fields.is_empty() {
                        self.emit_accessor_impl_methods(&ancestor_bare, &class_bare);
                    }
                    if anc_observer_sigs {
                        self.emit_observer_impl_methods(&ancestor_bare, &class_bare);
                    }
                    self.kind_type_subst = saved_subst;
                    self.w.indent_dec();
                    self.w.emit_indent();
                    self.w.push_str("}\n");
                }

                cursor_fqn = self
                    .symbols
                    .classes
                    .get(&ancestor_fqn)
                    .and_then(|c| c.extends_fqn.clone());
            }
        }
        self.w.newline();
    }

    /// Emit `impl From<C> for Rc<dyn <Base>Kind>` for the base and every class
    /// that IS-A it — the conversion a contravariant (`? super`) parameter
    /// needs, and the same `Rc::new(...) as Rc<dyn …>` wrap a base-typed slot
    /// performs.
    fn emit_kind_from_impls(&mut self, base_bare: &str) {
        // Only non-generic hierarchies: a generic base's handle carries type
        // arguments the impl would have to thread through, and `? super` over
        // a generic base is not a shape the language surfaces yet.
        if self
            .lookup_class_by_bare_or_fqn(base_bare)
            .is_some_and(|c| !c.generic_params.is_empty())
        {
            return;
        }
        // Subclasses by FQN: a same-named class in another package is not one.
        let mut subs: Vec<String> = self
            .symbols
            .classes
            .iter()
            .filter(|(fqn, sig)| {
                sig.generic_params.is_empty()
                    && !sig.is_abstract
                    && self.class_is_a(fqn, base_bare)
            })
            .map(|(fqn, _)| fqn.clone())
            .collect();
        subs.sort();
        for sub_fqn in subs {
            let sub = crate::backend_fqn::fqn_bare(&sub_fqn).to_string();
            self.w.emit_indent();
            self.w.push_str("impl From<");
            // The subclass is often in another package than the base whose
            // upcast impl this is.
            // A subclass in the ROOT package (`main.jux` subclassing a library
            // class) lives at the crate root, which a packaged base must name
            // as `crate::` (gap 35).
            let sub_pkg = crate::backend_fqn::fqn_package(&sub_fqn).unwrap_or("");
            let sub_prefix = if sub_pkg == self.current_package_path() {
                String::new()
            } else if sub_pkg.is_empty() {
                "crate::".to_string()
            } else {
                format!("crate::{}::", juxc_lex::to_rust_path(sub_pkg))
            };
            self.w.push_str(&sub_prefix);
            self.w.push_str(&to_rust_ident(&sub));
            self.w.push_str("> for std::rc::Rc<dyn ");
            self.w.push_str(&to_rust_ident(base_bare));
            self.w.push_str("Kind> {
");
            self.w.indent_inc();
            self.w.emit_indent();
            self.w.push_str("fn from(__v: ");
            self.w.push_str(&sub_prefix);
            self.w.push_str(&to_rust_ident(&sub));
            self.w.push_str(") -> Self { std::rc::Rc::new(__v) }
");
            self.w.indent_dec();
            self.w.emit_indent();
            self.w.push_str("}
");
        }
    }

    /// Emit `impl <Name>Kind for Rc<T>` — the forwarding impl that lets a shared
    /// HANDLE to a polymorphic base satisfy a bound naming that base.
    ///
    /// `Rc<dyn AnimalKind>` is the lowering of an `Animal`-typed element, but
    /// Rust sees it as a smart pointer, not an `AnimalKind`. Forwarding every
    /// member through the deref makes the handle usable wherever the base is —
    /// and because the blanket is over any `T: <Name>Kind`, it also covers a
    /// handle to a SUBCLASS trait (`Rc<dyn DogKind>` satisfies `AnimalKind`
    /// through `DogKind`'s supertrait).
    fn emit_kind_rc_forwarding_impl(
        &mut self,
        class_decl: &juxc_ast::ClassDecl,
        own_methods: &[(String, MethodSig)],
        hook_targets: &[String],
        accessor_fields: &[(String, juxc_ast::TypeRef)],
    ) {
        let twin_mark = self.w.mark();
        self.emit_kind_rc_forwarding_impl_inner(class_decl, own_methods, hook_targets, accessor_fields);
        // An erased value bounded by the class implements its `Kind` through
        // the dispatch object it keeps (ERRATA E142).
        if self.erased_bound_trait(&class_decl.name.text) {
            let text = self.w.text_from(twin_mark).to_string();
            if let Some(twin) = Self::erased_twin_of_forwarding_impl(&text) {
                self.w.push_str(&twin);
            }
            // A bound at the family's own parameters (`T extends Shape<T>`)
            // is reached through an adapter (ERRATA E143).
            self.erased_kind_adapters(class_decl, &text);
        }
    }

    fn emit_kind_rc_forwarding_impl_inner(
        &mut self,
        class_decl: &juxc_ast::ClassDecl,
        own_methods: &[(String, MethodSig)],
        hook_targets: &[String],
        accessor_fields: &[(String, juxc_ast::TypeRef)],
    ) {
        let class_bare = class_decl.name.text.clone();
        self.w.emit_indent();
        // `::core`, not `core`: the emitted crate has a module per Jux
        // package, so a program with a `demo.core` package shadows Rust's
        // own `core` for every path inside `mod demo`. The absolute form
        // cannot be shadowed by anything the user names.
        self.w.push_str("impl<__JuxH: ?::core::marker::Sized + ");
        // The object answers what it is (`JuxDynAny`), which asks `'static`.
        if own_methods.iter().any(|(_, s)| !s.generic_params.is_empty()) {
            self.w.push_str("'static + ");
        }
        self.w.push_str(&to_rust_ident(&class_bare));
        self.w.push_str("Kind");
        let own_args: Vec<juxc_ast::TypeRef> = class_decl
            .generic_params
            .iter()
            .map(|p| Self::param_type_ref(&p.name.text, p.name.span))
            .collect();
        self.emit_kind_trait_args(&class_bare, &own_args);
        // The class's own params ride along on the impl so a generic `Kind`
        // trait's arguments stay in scope — with their REAL bounds, since the
        // forwarded members are typed against them (a `T extends Id & Label`
        // param whose bound went missing here failed on the first member call).
        if !class_decl.generic_params.is_empty() {
            self.w.push_str(", ");
            let defaulted = Self::class_default_bound_params(class_decl);
            let params = class_decl.generic_params.clone();
            self.emit_generic_params_bounds_body(&params, &defaulted);
        }
        self.w.push_str("> ");
        self.w.push_str(&to_rust_ident(&class_bare));
        self.w.push_str("Kind");
        self.emit_kind_trait_args(&class_bare, &own_args);
        self.w.push_str(" for std::rc::Rc<__JuxH> {
");
        self.w.indent_inc();
        for (name, sig) in own_methods {
            self.emit_kind_forwarding_method(&class_bare, &own_args, name, sig);
        }
        for t in hook_targets {
            self.w.emit_indent();
            self.w.push_str("fn __jux_as_");
            self.w.push_str(t);
            self.w.push_str("(&self) -> Option<");
            self.emit_hook_target_type(t, &class_bare);
            self.w.push_str("> { ");
            self.emit_forwarding_qualifier(&class_bare, &own_args);
            self.w.push_str("__jux_as_");
            self.w.push_str(t);
            self.w.push_str("(&**self) }
");
        }
        for (name, ty) in accessor_fields {
            let ty = ty.clone();
            self.w.emit_indent();
            self.w.push_str("fn __get_");
            self.w.push_str(&to_rust_ident(name));
            self.w.push_str("(&self) -> ");
            self.emit_value_type_as_rust(&ty);
            let clause = self.value_copy_where(&ty);
            self.w.push_str(&clause);
            self.w.push_str(" { ");
            self.emit_forwarding_qualifier(&class_bare, &own_args);
            self.w.push_str("__get_");
            self.w.push_str(&to_rust_ident(name));
            self.w.push_str("(&**self) }
");
            // A hierarchy nothing writes has no setters to forward
            // (`emit_accessor_trait_sigs_at`).
            if !self.is_refcell_class(&class_bare) {
                continue;
            }
            self.w.emit_indent();
            self.w.push_str("fn __set_");
            self.w.push_str(&to_rust_ident(name));
            self.w.push_str("(&self, __v: ");
            self.emit_value_type_as_rust(&ty);
            self.w.push_str(") { ");
            self.emit_forwarding_qualifier(&class_bare, &own_args);
            self.w.push_str("__set_");
            self.w.push_str(&to_rust_ident(name));
            self.w.push_str("(&**self, __v) }
");
        }
        self.w.indent_dec();
        self.w.emit_indent();
        self.w.push_str("}
");
    }

    /// `<__JuxH as XKind<args>>::` — the qualified call prefix a forwarding
    /// body uses. An unqualified `(**self).m()` is ambiguous whenever the trait
    /// and one of its supertraits declare the same name, which a class
    /// implementing an interface with a same-named method routinely produces.
    fn emit_forwarding_qualifier(&mut self, class_bare: &str, own_args: &[juxc_ast::TypeRef]) {
        self.w.push_str("<__JuxH as ");
        self.w.push_str(&to_rust_ident(class_bare));
        self.w.push_str("Kind");
        self.emit_kind_trait_args(class_bare, own_args);
        self.w.push_str(">::");
    }

    /// One forwarded `Kind` method: same signature, body delegating through the
    /// deref with an explicit trait qualifier.
    fn emit_kind_forwarding_method(
        &mut self,
        class_bare: &str,
        own_args: &[juxc_ast::TypeRef],
        name: &str,
        sig: &MethodSig,
    ) {
        self.w.emit_indent();
        let is_async = matches!(sig.return_type, ReturnType::AsyncType(_));
        self.w.push_str("fn ");
        self.w.push_str(&to_rust_ident(name));
        let own_generics = self.kind_member_generics(sig);
        self.emit_method_own_generics(&own_generics);
        self.w.push_str("(&self");
        for p in &sig.params {
            self.w.push_str(", ");
            self.w.push_str(&p.name);
            self.w.push_str(": ");
            self.emit_value_type_as_rust(&p.ty);
        }
        self.w.push(')');
        match &sig.return_type {
            ReturnType::Void => {}
            ReturnType::Type(t) | ReturnType::AsyncType(t) => {
                if is_async {
                    self.w.push_str(
                        " -> std::pin::Pin<::std::boxed::Box<dyn std::future::Future<Output = ",
                    );
                    self.emit_return_type_as_rust(t);
                    self.w.push_str("> + '_>>");
                } else {
                    self.w.push_str(" -> ");
                    self.emit_return_type_as_rust(t);
                }
            }
        }
        let clause = self.kind_member_where(name, sig);
        self.w.push_str(&clause);
        if !sig.generic_params.is_empty() {
            // Answered by the concrete type behind the handle (ERRATA
            // E136).
            self.w.push(' ');
            let base_fqn = self
                .resolve_bare_class_fqn(class_bare)
                .unwrap_or_else(|| class_bare.to_string());
            let trait_args = {
                let mark = self.w.mark();
                self.emit_kind_trait_args(class_bare, own_args);
                self.w.split_off_from(mark)
            };
            let base_params: Vec<String> = own_args
                .iter()
                .map(|a| a.name.segments.last().map(|s| s.text.clone()).unwrap_or_default())
                .collect();
            let own: Vec<String> = Self::names_of(&sig.generic_params);
            let names: Vec<String> = sig.params.iter().map(|p| p.name.clone()).collect();
            let path = format!("{}Kind", to_rust_ident(class_bare));
            self.emit_generic_dispatch_body(&base_fqn, &path, &trait_args, &base_params, name, &own, &names, false);
            self.w.push('\n');
            return;
        }
        self.w.push_str(" { ");
        self.emit_forwarding_qualifier(class_bare, own_args);
        self.w.push_str(&to_rust_ident(name));
        self.w.push_str("(&**self");
        for p in &sig.params {
            self.w.push_str(", ");
            self.w.push_str(&p.name);
        }
        self.w.push_str(") }
");
    }

    /// Emit a **method-carrying generic marker trait** for a generic class
    /// that appears in bound position (generics Step 7 / gap 1).
    ///
    /// For `class Container<T> { … T peek() { … } }` used as
    /// `V extends Container<? extends K>` this emits:
    ///
    /// ```text
    /// pub trait ContainerKind<T: Clone + Debug>: Debug { fn peek(&self) -> T; }
    /// impl<T: Clone + Debug> ContainerKind<T> for Container<T> {
    ///     fn peek(&self) -> T { Container::<T>::peek(self) }
    /// }
    /// ```
    ///
    /// so a bounded param `V: ContainerKind<K>` can call `v.peek()` and get a
    /// `K` back. The trait stays **object-safe**: every method takes `&self`
    /// and methods carrying their OWN generic params are skipped (a generic
    /// method would make the trait non-dyn-compatible, and they're rarely the
    /// surface a bound actually needs).
    ///
    /// The trait is parameterized by the class's own (non-const) type params,
    /// reusing their names, so method return/param types referencing `T`
    /// resolve directly. The bound use site (`emit_bound_type`) supplies the
    /// concrete element type for these params.
    fn emit_generic_bound_marker_trait(&mut self, class_decl: &juxc_ast::ClassDecl) {
        let class_bare = &class_decl.name.text;
        // Public, non-static, instance methods with no own generic params —
        // the object-safe surface a bound can call. Property-accessor methods
        // (`is_property`) are included: they're plain `&self` getters.
        let trait_methods: Vec<&juxc_ast::FnDecl> = class_decl
            .methods
            .iter()
            .filter(|m| {
                matches!(m.visibility, juxc_ast::Visibility::Public)
                    && !m.modifiers.contains(&juxc_ast::FnModifier::Static)
                    && m.generic_params.is_empty()
            })
            .collect();
        // The field half of the surface (GAPS 11): `it.count` through
        // `? extends Container<int>` reads `it.__get_count()`. Written in the
        // class's own parameters, which are the trait's, so the bound's
        // `ContainerKind<isize>` makes the accessor answer an `isize`.
        let accessors = if self.carries_bound_position_accessors(class_bare) {
            self.class_chain_accessor_fields(class_bare)
        } else {
            Vec::new()
        };

        // --- trait ContainerKind<T…>: Debug { fn peek(&self) -> T; } ---
        self.w.emit_indent();
        self.emit_visibility(class_decl.visibility);
        self.w.push_str("trait ");
        self.w.push_str(class_bare);
        self.w.push_str("Kind");
        // Trait generic params = the class's params, carrying the SAME bounds
        // the inherent impl uses, so the delegating impl below can name them.
        self.emit_class_impl_generic_params(class_decl);
        self.w.push_str(": std::fmt::Debug {\n");
        self.w.indent_inc();
        for m in &trait_methods {
            self.w.emit_indent();
            self.w.push_str("fn ");
            self.w.push_str(&to_rust_ident(&m.name.text));
            self.w.push_str("(&self");
            for p in &m.params {
                self.w.push_str(", ");
                self.w.push_str(&to_rust_ident(&p.name.text));
                self.w.push_str(": ");
                self.emit_value_type_as_rust(&p.ty);
            }
            self.w.push(')');
            match &m.return_type {
                juxc_ast::ReturnType::Void => {}
                juxc_ast::ReturnType::Type(t) | juxc_ast::ReturnType::AsyncType(t) => {
                    self.w.push_str(" -> ");
                    self.emit_return_type_as_rust(t);
                }
            }
            let clause = self.relaxed_where(m.span, None);
            self.w.push_str(&clause);
            self.w.push_str(";\n");
        }
        let setters = self.is_refcell_class(class_bare);
        self.emit_accessor_trait_sigs_at(&accessors, setters);
        self.w.indent_dec();
        self.w.emit_indent();
        self.w.push_str("}\n");

        // --- impl<T…> ContainerKind<T…> for Container<T…> { … } ---
        self.w.emit_indent();
        self.w.push_str("impl");
        self.emit_class_impl_generic_params(class_decl);
        self.w.push(' ');
        self.w.push_str(class_bare);
        self.w.push_str("Kind");
        self.emit_generic_params_as_args(&class_decl.generic_params);
        self.w.push_str(" for ");
        self.w.push_str(class_bare);
        self.emit_generic_params_as_args(&class_decl.generic_params);
        self.w.push_str(" {\n");
        self.w.indent_inc();
        for m in &trait_methods {
            self.w.emit_indent();
            self.w.push_str("fn ");
            self.w.push_str(&to_rust_ident(&m.name.text));
            self.w.push_str("(&self");
            for p in &m.params {
                self.w.push_str(", ");
                self.w.push_str(&to_rust_ident(&p.name.text));
                self.w.push_str(": ");
                self.emit_value_type_as_rust(&p.ty);
            }
            self.w.push(')');
            match &m.return_type {
                juxc_ast::ReturnType::Void => {}
                juxc_ast::ReturnType::Type(t) | juxc_ast::ReturnType::AsyncType(t) => {
                    self.w.push_str(" -> ");
                    self.emit_return_type_as_rust(t);
                }
            }
            // Delegating body — call the class's inherent method via the
            // fully-qualified `Container::<T…>::peek(self, args)` path so it
            // resolves to the inherent impl (not this trait method, which
            // would recurse). The turbofish keeps the generic args explicit.
            let clause = self.relaxed_where(m.span, None);
            self.w.push_str(&clause);
            self.w.push_str(" { ");
            self.w.push_str(class_bare);
            if !class_decl.generic_params.is_empty() {
                self.w.push_str("::");
            }
            self.emit_generic_params_as_args(&class_decl.generic_params);
            self.w.push_str("::");
            self.w.push_str(&to_rust_ident(&m.name.text));
            self.w.push_str("(self");
            for p in &m.params {
                self.w.push_str(", ");
                self.w.push_str(&to_rust_ident(&p.name.text));
            }
            self.w.push_str(") }\n");
        }
        self.emit_accessor_impl_methods_at(&accessors, class_bare);
        self.w.indent_dec();
        self.w.emit_indent();
        self.w.push_str("}\n");
        self.w.newline();
    }

    /// Find this class's FQN in the workspace symbol table by
    /// scanning for an entry whose bare name matches and whose
    /// package matches the unit currently being emitted. Returns
    /// `None` when the class isn't (yet) registered — happens
    /// during some isolated unit tests that bypass the symbol-
    /// table build.
    fn classsig_lookup_fqn(&self, bare: &str) -> Option<String> {
        // The unit's own meaning of the name first; the scan below is only for
        // a name the unit cannot see.
        if let Some(fqn) = self.resolve_bare_class_fqn(bare) {
            return Some(fqn);
        }
        // Pick the lexicographically smallest matching FQN. `classes` is a
        // `HashMap`, so iterating it directly and returning "the first match"
        // is non-deterministic across runs when two packages share a bare
        // name — that surfaced as flaky codegen (e.g. `stress_exceptions`
        // sometimes building, sometimes not). `min()` makes the choice stable.
        self.symbols
            .classes
            .keys()
            .filter(|fqn| crate::backend_fqn::fqn_bare(fqn) == bare)
            .min()
            .cloned()
    }

    /// Emit the generic-parameter list for an `impl` header **on this class** -
    /// exactly the bounds the class's own inherent `impl` block carries.
    ///
    /// Every `impl ... for Class<T>` whose bodies call the class's inherent
    /// methods (`fn take(&self) -> V { Node::<K, V>::take(self) }`) has to
    /// repeat those bounds. A weaker list is not merely untidy: under it the
    /// inherent `impl` does not apply, so `Node::<K, V>::take` re-resolves to
    /// the TRAIT method this very block is defining, and the delegating body
    /// calls itself forever. rustc reports that as the `unconditional_recursion`
    /// LINT, not an error, so the program builds and then overflows its stack at
    /// runtime. Hence: one place to compute the list.
    pub(crate) fn emit_class_impl_generic_params(&mut self, class_decl: &juxc_ast::ClassDecl) {
        let defaulted = Self::class_default_bound_params(class_decl);
        let declared = Self::class_declared_types(class_decl);
        self.collect_key_bound_params(&class_decl.generic_params, declared.iter());
        self.collect_equality_bound_params(class_decl);
        let params = class_decl.generic_params.clone();
        self.emit_generic_params_with_bounds(&params, &defaulted);
    }

    /// Emit one `impl Interface for Class { … delegating methods … }`
    /// block per interface listed in the class's `implements` clause.
    ///
    /// Each method's **declared signature** comes from the interface's
    /// [`MethodSig`] in tycheck's [`SymbolTable`] (Phase G), not from
    /// the class — that way the trait impl's signature matches the
    /// trait declaration exactly, even when the class has incidental
    /// extra methods or differing param names. The body is always a
    /// delegating `self.method(args)` call.
    ///
    /// **Iteration order.** The symbol table stores methods in a
    /// `HashMap<String, MethodSig>` keyed by name. The map has no
    /// inherent order, so we sort the (name, sig) entries
    /// alphabetically before emission. Trait impls don't care about
    /// method order (Rust resolves by name), and a deterministic sort
    /// keeps the emitted output stable across runs.
    pub(crate) fn emit_class_trait_impls(&mut self, class_decl: &juxc_ast::ClassDecl) {
        // **An abstract class implements an interface only as far as it can.**
        // The general rule is E0046: an `impl Iface for AbstractC` that leaves
        // a required method unwritten does not compile, and an abstract class
        // is precisely the one that may leave methods unwritten. So the impl is
        // emitted per interface, and only when every method the interface
        // REQUIRES already has a body on this class or a concrete ancestor —
        // the `method_targets` map below decides that, exactly as it does for a
        // concrete class. An abstract class that satisfies an interface in full
        // is an ordinary implementer and is treated as one; that is what lets
        // its own concrete method call an interface DEFAULT (`this.tag()`),
        // which otherwise had nothing to resolve against.
        //
        // Interfaces it cannot satisfy are still propagated: the trait-impl
        // walk for each concrete subclass rolls up `extends`, so the abstract
        // intermediate's `implements` clause reaches the class that does carry
        // the bodies.
        let abstract_class = class_decl.is_abstract;
        // Concrete classes pick up interfaces from their own
        // `implements` clause AND from every ancestor in the
        // `extends` chain — Java's "an Employee IS-A Payable
        // because Person says so" rule. We walk the chain via the
        // symbol table since the AST only carries the class's own
        // `implements` list.
        let mut implements: Vec<juxc_ast::TypeRef> = class_decl.implements.clone();
        {
            let mut seen: std::collections::HashSet<String> = implements
                .iter()
                .filter_map(|t| t.name.segments.first().map(|s| s.text.clone()))
                .collect();
            // Walk parent chain via the bare-or-FQN helper so a
            // multi-package program (parent class keyed at its
            // FQN, source's `extends` clause carrying only the
            // bare name) still rolls inherited interfaces down to
            // the concrete subclass. Stop at the first missing
            // entry — tycheck already surfaced any broken chain.
            // An inherited interface is spelled in the PARENT's type-param
            // vocabulary: `Node<T> implements Source<T>` reaches a
            // `Tagged extends Node<Item>` as `Source<T>`, and `T` means nothing
            // on `Tagged`. Compose each hop's substitution so the interface
            // arrives instantiated (`Source<Item>`) — the same walk the
            // inherited METHOD copy-down performs on signatures.
            let mut subst: std::collections::HashMap<String, juxc_ast::TypeRef> =
                std::collections::HashMap::new();
            let mut cursor: Option<&juxc_ast::TypeRef> = class_decl.extends.as_ref();
            while let Some(parent_ref) = cursor {
                let Some(parent_name) = parent_ref.name.segments.first() else { break };
                let Some(parent_sig) = self.lookup_class_by_bare_or_fqn(parent_name.text.as_str())
                else { break };
                for (param, arg) in parent_sig
                    .generic_params
                    .iter()
                    .zip(parent_ref.generic_args.iter())
                {
                    if let Some(arg_ty) = arg.as_type() {
                        let resolved = substitute_type_ref(arg_ty, &subst);
                        subst.insert(param.name.text.clone(), resolved);
                    }
                }
                for inherited in &parent_sig.implements {
                    let Some(iface_seg) = inherited.name.segments.first() else { continue };
                    if seen.insert(iface_seg.text.clone()) {
                        implements.push(substitute_type_ref(inherited, &subst));
                    }
                }
                cursor = parent_sig.extends.as_ref();
            }
        }
        if implements.is_empty() {
            return;
        }
        // **Transitive interface impls (Java "an Entity IS-A Id").** When a
        // class `implements Entity<User>` and `interface Entity<E> extends
        // Id, Named, Comparable<E>`, rustc needs `impl Id for User`,
        // `impl Named for User`, `impl Comparable<User> for User` too —
        // a `User: Id` bound (e.g. through `K extends Id`) won't resolve
        // otherwise. We expand each directly-implemented interface's
        // `extends` chain, substituting the interface's type params with the
        // concrete args the class supplied (`E ↦ User`), and add each
        // ancestor interface to the impl list. The delegating-impl loop
        // below then emits a body for each (the class already defines the
        // shared inherent methods `id()` / `name()` / `compareTo()`).
        {
            let mut seen: std::collections::HashSet<String> = implements
                .iter()
                .filter_map(|t| t.name.segments.first().map(|s| s.text.clone()))
                .collect();
            let direct: Vec<juxc_ast::TypeRef> = implements.clone();
            for iface_ty in &direct {
                let ancestors = self.transitive_interface_supers(iface_ty);
                for anc in ancestors {
                    let Some(seg) = anc.name.segments.first() else { continue };
                    if seen.insert(seg.text.clone()) {
                        // The impl below names the ancestor by its bare name,
                        // which resolves only if something imported it -- and
                        // the program has no reason to import an interface it
                        // never mentions. `Collection extends Iterable` made
                        // every implementor fail on a trait it had not heard
                        // of. Bring each packaged ancestor into scope here,
                        // where the need arises.
                        self.emit_ancestor_trait_use(&class_decl.name.text, &seg.text);
                        implements.push(anc);
                    }
                }
            }
        }
        let interfaces: Vec<juxc_ast::TypeRef> = implements;
        for interface_ty in &interfaces {
            // Interface name must be a single-segment path today —
            // imports and module-qualified interfaces are a future
            // extension.
            let Some(iface_name) = interface_ty.name.segments.first() else {
                continue;
            };
            // Build a name→TypeRef substitution from the interface's
            // generic params and the args the class supplied
            // (`implements Box<int>` → `T ↦ int`). Applied to each
            // emitted param/return type below so the trait impl
            // uses the class's concrete type args rather than the
            // interface's bare type parameter, which would otherwise
            // be out of scope inside `impl Trait for Class {}`.
            let iface_sig = self
                .lookup_interface_by_bare_or_fqn(iface_name.text.as_str())
                .map(|(_, i)| i);
            let mut type_subst: std::collections::HashMap<String, juxc_ast::TypeRef> =
                std::collections::HashMap::new();
            if let Some(iface) = iface_sig {
                for (param, arg) in iface
                    .generic_params
                    .iter()
                    .zip(interface_ty.generic_args.iter())
                {
                    // Wildcards in an `implements` clause don't make
                    // sense as concrete substitutions — skip them and
                    // let the emitted type carry through unchanged
                    // (rustc will surface anything we miss).
                    if let Some(arg_ty) = arg.as_type() {
                        type_subst.insert(param.name.text.clone(), arg_ty.clone());
                    }
                }
            }
            // Pull (name, MethodSig) pairs from the symbol table and
            // sort by name for deterministic emission order. Empty
            // when the interface isn't in the table (e.g. unresolved
            // name — tycheck would have already flagged that).
            let mut methods: Vec<(String, MethodSig)> = iface_sig
                .map(|sig| {
                    sig.methods
                        .iter()
                        .map(|(name, m)| (name.clone(), m.clone()))
                        .collect()
                })
                .unwrap_or_default();
            if methods.is_empty() {
                // **Marker interface** (no methods — e.g. `interface
                // Entity<E> extends Id, Named, Comparable<E> {}`). Still
                // emit an empty `impl Iface<Args> for Class {}` so a bound
                // like `E extends Entity<E>` resolves (`User: Entity<User>`).
                // Skipping it entirely (the old behavior) left the marker
                // un-implemented and broke F-bounded generic call sites.
                self.w.emit_indent();
                self.w.push_str("impl");
                self.emit_class_impl_generic_params(class_decl);
                self.w.push(' ');
                self.emit_type_as_rust(interface_ty);
                self.w.push_str(" for ");
                self.w.push_str(&to_rust_ident(&class_decl.name.text));
                self.emit_generic_params_as_args(&class_decl.generic_params);
                self.emit_method_less_iface_impl_body(class_decl, interface_ty);
                continue;
            }
            methods.sort_by(|a, b| a.0.cmp(&b.0));
            // Filter to methods this class **overrides** — the
            // ones we need to emit a delegating impl for. Methods
            // the class doesn't define inherently inherit the
            // interface's default body via Rust's native trait
            // default mechanism (no delegation needed). Without
            // this filter every default method would recurse
            // infinitely: `fn greet(&self) { self.greet() }`. We
            // also drop static methods — they're emitted as free
            // functions adjacent to the trait, never as trait
            // items, so they have no place in `impl Trait for ...`.
            // Decide a call target for each trait method:
            //
            //   - **Empty string** → `self.method()` resolves to
            //     this class's inherent (no recursion because
            //     method resolution finds inherent first).
            //   - **Ancestor FQN** → `<crate::pkg::Parent>::method(self, args)`
            //     for methods whose body lives on an ancestor and
            //     this class doesn't override. Bypasses the
            //     trait-impl recursion that bare `self.method()`
            //     would trigger when there's no inherent.
            //   - **Absent from the map** → drop from `methods`,
            //     let Rust's trait default fire (interface
            //     method has a default body).
            //
            // **Caveat.** Ancestor delegation calls the parent's
            // inherent directly, so `self.something_else()`
            // inside the parent's body resolves against the
            // parent (not via virtual dispatch back to the
            // subclass). For methods that depend on virtual
            // dispatch of OTHER methods, mark the interface
            // method `default` so this path drops it and Rust's
            // trait default does the right thing.
            let class_method_names: std::collections::HashSet<&str> = class_decl
                .methods
                .iter()
                .map(|m| m.name.text.as_str())
                .collect();
            let mut method_targets: std::collections::HashMap<String, Option<String>> =
                std::collections::HashMap::new();
            // An operator contract (LANG-V1 §7.14.6) is met by the class's
            // operator of that symbol, its own or an inherited one (which a
            // wrapper class carries inline), so the trait method delegates to
            // that operator's inherent method. With several operators of the
            // symbol (§O.2.3) it is the one whose operand is the contract's.
            let class_ops = self.class_effective_operators(class_decl);
            let mut operator_aliases: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for (name, sig) in &methods {
                let Some(kind) = juxc_tycheck::symbol_table::operator_contract_kind(name) else { continue };
                let candidates: Vec<&juxc_ast::OperatorDecl> =
                    class_ops.iter().filter(|o| o.kind == kind && !o.is_deleted && o.params.len() == 1).collect();
                let wanted = sig.params.first().map(|p| substitute_type_ref(&p.ty, &type_subst));
                let same_shape = |a: &juxc_ast::TypeRef, b: &juxc_ast::TypeRef| {
                    a.name.segments.last().map(|s| &s.text) == b.name.segments.last().map(|s| &s.text)
                        && a.nullable == b.nullable
                        && a.array_shape.is_some() == b.array_shape.is_some()
                        && a.generic_args.len() == b.generic_args.len()
                };
                let chosen = wanted
                    .as_ref()
                    .and_then(|w| candidates.iter().find(|o| same_shape(&o.params[0].ty, w)))
                    .or_else(|| candidates.first());
                if let Some(op) = chosen {
                    operator_aliases.insert(name.clone(), self.operator_method_name(op));
                }
            }
            for (name, sig) in &methods {
                if sig.is_static {
                    continue;
                }
                if class_method_names.contains(name.as_str()) || operator_aliases.contains_key(name) {
                    method_targets.insert(name.clone(), Some(String::new()));
                    continue;
                }
                // A property contract met by a public field (§M.7.10): the
                // impl reads (or writes) the field itself.
                if self.property_contract_field(class_decl, name, sig, &methods).is_some() {
                    method_targets.insert(name.clone(), Some(FIELD_BACKED_TARGET.to_string()));
                    continue;
                }
                {
                    // **An ancestor class may carry the override.** This runs
                    // for BOTH kinds of interface method, and for different
                    // reasons. An abstract one has no body at all, so a body
                    // must be found or the impl does not compile. A DEFAULT one
                    // does have a body, but Java says a class method beats an
                    // interface default -- and when the override lives on an
                    // ancestor class rather than on this class, nothing else
                    // notices: `class_method_names` holds only what THIS class
                    // declares, so skipping here would silently let the
                    // interface default win. That is the wrong answer, and a
                    // quiet one, because the program still compiles and runs.
                    //
                    // Either way the walk is the same: find the nearest
                    // ancestor with a real body, and if there is none, leave
                    // the entry out so Rust's own trait default fires.
                    let mut cursor: Option<&juxc_ast::TypeRef> = class_decl.extends.as_ref();
                    let mut found: Option<String> = None;
                    while let Some(parent_ref) = cursor {
                        let Some(seg) = parent_ref.name.segments.first() else { break };
                        let Some((fqn, parent_sig)) = self
                            .symbols
                            .classes
                            .iter()
                            .find(|(k, _)| {
                                k.as_str() == seg.text.as_str()
                                    || k.rsplit('.').next().unwrap_or(k.as_str())
                                        == seg.text.as_str()
                            })
                            .map(|(k, v)| (k.clone(), v))
                        else { break };
                        if let Some(parent_method) = parent_sig.methods.get(name.as_str()) {
                            // Skip abstract parent methods — they
                            // have no body to delegate to.
                            if !parent_method.is_abstract {
                                found = Some(fqn);
                                break;
                            }
                        }
                        cursor = parent_sig.extends.as_ref();
                    }
                    if let Some(fqn) = found {
                        // **Wrapper hierarchies inline ancestor methods.**
                        // For a wrapper class, `emit_inherited_wrapper_methods`
                        // already copied the concrete ancestor body into
                        // THIS class's inherent impl, so the method
                        // resolves on `Self` directly. Use the inherent
                        // (empty) target — an `<Ancestor>::method(self, …)`
                        // call would pass `&mut Child` where the ancestor
                        // wants `&Ancestor`, and the wrapper path has no
                        // `Deref` to bridge that (E0308). The legacy path
                        // keeps the ancestor-FQN form (Deref coercion
                        // carries `&mut Child` → `&Ancestor`).
                        if self.is_wrapper_class(&class_decl.name.text) {
                            method_targets.insert(name.clone(), Some(String::new()));
                        } else {
                            method_targets.insert(name.clone(), Some(fqn));
                        }
                    }
                }
                // Default interface method that nobody overrides:
                // skip entry → Rust trait default fires.
            }
            // **The methods an abstract class leaves to its subclasses.**
            // `method_targets` holds a target for every method with a body to
            // reach; a REQUIRED method missing from it is one this class does
            // not write. Rust has no partial `impl`, so the choice is between
            // no impl at all — which is what the backend used to do, leaving
            // the abstract class's OWN methods unable to call an interface
            // default (`this.name()` → E0599) — and an impl whose unwritten
            // methods are marked unreachable.
            //
            // Unreachable is the truthful one: an abstract class cannot be
            // instantiated, so no value of this Rust type ever exists to
            // receive the call. Every concrete subclass re-emits the whole
            // surface against its own bodies, and a base-typed variable is an
            // `Rc<dyn …Kind>` pointing at one of those. The stub exists so the
            // TYPE satisfies the trait, nothing more.
            let mut abstract_stubs: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            if abstract_class {
                for (name, sig) in &methods {
                    if !sig.is_static && sig.is_abstract && !method_targets.contains_key(name) {
                        abstract_stubs.insert(name.clone());
                        method_targets.insert(name.clone(), Some(String::new()));
                    }
                }
            }
            methods.retain(|(name, _)| method_targets.contains_key(name));
            if methods.is_empty() {
                // The class implements the interface entirely via
                // default methods; we still emit an empty impl
                // block so `impl Trait for Class` registers and
                // trait-dispatch works.
                self.w.emit_indent();
                self.w.push_str("impl");
                self.emit_class_impl_generic_params(class_decl);
                self.w.push(' ');
                self.emit_type_as_rust(interface_ty);
                self.w.push_str(" for ");
                self.w.push_str(&to_rust_ident(&class_decl.name.text));
                self.emit_generic_params_as_args(&class_decl.generic_params);
                self.emit_method_less_iface_impl_body(class_decl, interface_ty);
                continue;
            }
            self.w.emit_indent();
            self.w.push_str("impl");
            // The class's own generic params travel onto the trait impl -
            // `impl<T: Clone> Interface for Box<T>` - carrying the SAME bounds
            // the inherent impl declares, because every method body below
            // delegates to one of the class's inherent methods.
            self.emit_class_impl_generic_params(class_decl);
            self.w.push(' ');
            self.emit_type_as_rust(interface_ty);
            self.w.push_str(" for ");
            self.w.push_str(&to_rust_ident(&class_decl.name.text));
            self.emit_generic_params_as_args(&class_decl.generic_params);
            self.w.push_str(" {\n");
            self.w.indent_inc();
            for (method_name, method) in &methods {
                self.w.emit_indent();
                // An `async T` trait method is declared on the trait as a plain
                // `fn` returning a BOXED future (an `async fn` would make the
                // trait non-dyn-compatible, and a Jux interface exists to be a
                // `Rc<dyn Trait>`), so the impl matches that shape rather than
                // re-emitting `async`.
                self.w.push_str("fn ");
                self.w.push_str(&to_rust_ident(method_name));
                // A method with type parameters of its own implements them
                // here too (ERRATA E136), read through the
                // interface-to-class map.
                if !method.generic_params.is_empty() {
                    let outer: Vec<String> = type_subst.keys().cloned().collect();
                    let params: Vec<juxc_ast::TypeParam> = bounds_into_outer_params(&method.generic_params, &outer)
                        .into_iter()
                        .map(|mut p| {
                            p.bounds = p.bounds.iter().map(|b| substitute_type_ref(b, &type_subst)).collect();
                            p
                        })
                        .collect();
                    self.emit_method_own_generics(&params);
                }
                // Match the interface's declared receiver: `&self`
                // (stage-1 dispatch). The implementer is a forced wrapper
                // class whose inherent method is also `&self` (mutation via
                // interior `borrow_mut()`), and the delegating body names
                // the inherent path explicitly (`ClassName::method(self,
                // …)`), which resolves to the inherent impl ahead of this
                // trait method — so `&self` here neither recurses nor needs
                // a mutable receiver.
                self.w.push_str("(&self");
                // `MethodSig.params` is `Vec<ParamSig>`; ParamSig
                // carries `name: String` (not `Ident`) and `ty: TypeRef`.
                // Substituting the interface's type params with the
                // class's `implements` args here keeps `impl Box<isize>
                // for IntBox { fn unwrap(&self) -> isize }` instead of
                // leaving `T` floating free in the impl scope.
                for param in &method.params {
                    self.w.push_str(", ");
                    self.w.push_str(&param.name);
                    self.w.push_str(": ");
                    let subst = substitute_type_ref(&param.ty, &type_subst);
                    // Value position, and it must match the trait method's
                    // param type exactly — both render an interface param as
                    // `Rc<dyn Trait>`.
                    self.emit_value_type_as_rust(&subst);
                }
                self.w.push(')');
                match &method.return_type {
                    ReturnType::Void => {}
                    ReturnType::Type(t) => {
                        self.w.push_str(" -> ");
                        let subst = substitute_type_ref(t, &type_subst);
                        self.emit_return_type_as_rust(&subst);
                    }
                    ReturnType::AsyncType(t) => {
                        // Matches the trait's boxed-future signature.
                        self.w.push_str(
                            " -> std::pin::Pin<::std::boxed::Box<dyn std::future::Future<Output = ",
                        );
                        let subst = substitute_type_ref(t, &type_subst);
                        self.emit_return_type_as_rust(&subst);
                        self.w.push_str("> + '_>>");
                    }
                }
                // Delegating body. Two shapes per the method_targets
                // table built above:
                //
                //   - **Empty target** (`Some("")`) → method lives
                //     on this class inherently; emit `self.X(args)`
                //     which method-resolves to the inherent first.
                //   - **Ancestor FQN target** → method lives on a
                //     parent class; emit
                //     `<crate::pkg::Parent>::X(self, args)` to
                //     bypass the trait method (which is this
                //     impl's own — using `self.X()` would recurse).
                //
                // Gap 2: the interface member's `Clone + Debug`, read through
                // the interface-to-class map, exactly as the trait states it.
                let clause = self.relaxed_where(method.span, Some(&type_subst));
                self.w.push_str(&clause);
                self.w.push_str(" {\n");
                self.w.indent_inc();
                self.w.emit_indent();
                let target = method_targets.get(method_name.as_str()).cloned().flatten();
                // `async` trait methods need the inherent call to be
                // awaited so the rollup yields the trait's declared
                // value type (not the inner Future). The enclosing
                // method header was emitted as `async fn`, so the
                // `.await` is legal here.
                let is_async = matches!(method.return_type, ReturnType::AsyncType(_));
                if is_async {
                    self.w.push_str("::std::boxed::Box::pin(async move { ");
                }
                match target {
                    Some(ref t) if t == FIELD_BACKED_TARGET => {
                        // Implementers of an interface are wrapper classes, so
                        // the field sits behind the handle's `RefCell`, `depth`
                        // `__parent` hops up when an ancestor declares it:
                        // `self.0.borrow().Size.clone()` reads it and
                        // `self.0.borrow_mut().Size = value` writes it.
                        let (field, depth) = self
                            .property_contract_field(class_decl, method_name, method, &methods)
                            .unwrap_or_default();
                        let write = !method.params.is_empty();
                        self.w.push_str("self.0");
                        self.w.push_str(if write {
                            self.cell_write(&class_decl.name.text)
                        } else {
                            self.cell_read(&class_decl.name.text)
                        });
                        for _ in 0..depth {
                            self.w.push_str(".__parent");
                        }
                        self.w.push('.');
                        self.w.push_str(&to_rust_ident(&field));
                        if write {
                            self.w.push_str(" = ");
                            self.w.push_str(&method.params[0].name);
                            self.w.push(';');
                        } else {
                            self.w.push_str(".clone()");
                        }
                    }
                    _ if abstract_stubs.contains(method_name.as_str()) => {
                        // Left abstract here — see `abstract_stubs` above. The
                        // message names the class and method so a stub that
                        // somehow DID run reads as a compiler bug, not as a
                        // user error.
                        self.w.push_str("unreachable!(\"`");
                        self.w.push_str(&class_decl.name.text);
                        self.w.push_str("` is abstract and leaves `");
                        self.w.push_str(method_name);
                        self.w.push_str("` to its subclasses\")");
                    }
                    Some(ref fqn) if !fqn.is_empty() => {
                        // Cross-package: FQN-rooted path, `crate::`
                        // when the FQN has a package portion.
                        if fqn.contains('.') {
                            self.w.push_str("crate::");
                        }
                        let parent_path: String =
                            juxc_lex::to_rust_path(fqn);
                        self.w.push_str(&parent_path);
                        self.w.push_str("::");
                        self.w.push_str(&to_rust_ident(method_name));
                        self.w.push_str("(self");
                        for param in &method.params {
                            self.w.push_str(", ");
                            self.w.push_str(&param.name);
                        }
                        self.w.push(')');
                        if is_async {
                            self.w.push_str(".await");
                        }
                    }
                    _ => {
                        // Inherent on this class — emit as an
                        // explicit `ClassName::method(self, args)`
                        // call. Both the trait method we're inside
                        // and the inherent method now take `&self`,
                        // but the fully-qualified `ClassName::method`
                        // path resolves to the inherent impl ahead of
                        // the trait, so this delegates without
                        // recursing.
                        self.w.push_str(&to_rust_ident(&class_decl.name.text));
                        // Turbofish in **call** position — `Box::<T>::get(self)`.
                        // The leading `::` is required: `Box<T>::get` parses as
                        // chained comparison operators ("comparison operators
                        // cannot be chained"). `emit_generic_params_as_args` is
                        // correct only in type position, so add the `::` here.
                        if !class_decl.generic_params.is_empty() {
                            self.w.push_str("::");
                        }
                        self.emit_generic_params_as_args(&class_decl.generic_params);
                        self.w.push_str("::");
                        match operator_aliases.get(method_name) {
                            Some(inherent) => self.w.push_str(inherent),
                            None => self.w.push_str(&to_rust_ident(method_name)),
                        }
                        self.w.push_str("(self");
                        for param in &method.params {
                            self.w.push_str(", ");
                            self.w.push_str(&param.name);
                        }
                        self.w.push(')');
                        if is_async {
                            self.w.push_str(".await");
                        }
                    }
                }
                if is_async {
                    self.w.push_str(" })");
                }
                self.w.push('\n');
                self.w.indent_dec();
                self.w.line("}");
            }
            // Runtime-type downcast hook overrides: for each target this class
            // IS-A, override the interface's `__jux_as_<T>` hook with
            // `Some(self)` so `(T) ifaceRef` / `ifaceRef => T` works.
            if let Some(iface_seg) = interface_ty.name.segments.first() {
                for t in self.interface_hook_targets(&iface_seg.text) {
                    if self.class_is_a(&class_decl.name.text, &t) {
                        self.emit_downcast_hook_impl(&t, &iface_seg.text);
                    }
                }
            }
            self.w.indent_dec();
            self.w.line("}");
            self.w.newline();
        }
    }

    /// The field that meets interface property contract `method` for this
    /// class (§M.7.10), with how many `__parent` hops up the class chain it is
    /// declared, or `None`: the getter of a property named like a public
    /// instance field of the class or an ancestor, or the `__set_` half when
    /// that field is not `final`. The class's own getter or setter, when it
    /// has one, wins before this is asked.
    fn property_contract_field(
        &self,
        class_decl: &juxc_ast::ClassDecl,
        method: &str,
        sig: &MethodSig,
        methods: &[(String, MethodSig)],
    ) -> Option<(String, usize)> {
        let (field, needs_write) = if sig.is_property {
            (method, false)
        } else {
            let prop = method.strip_prefix("__set_")?;
            if !methods.iter().any(|(n, m)| n == prop && m.is_property) {
                return None;
            }
            (prop, true)
        };
        let mut class = Some(class_decl.clone());
        for depth in 0..64 {
            let Some(c) = class else { break };
            if let Some(f) = c.fields.iter().find(|f| f.name.text == field && !f.is_static) {
                let usable = f.visibility == juxc_ast::Visibility::Public && (!needs_write || !f.is_final);
                return usable.then(|| (field.to_string(), depth));
            }
            class = c
                .extends
                .as_ref()
                .and_then(|t| t.name.segments.last())
                .and_then(|s| self.class_ast_named(&s.text));
        }
        None
    }

    /// Close an `impl Iface for Class` that has no methods to write: a
    /// marker interface, or one whose every method is a default the class
    /// keeps.
    ///
    /// The impl is `{}` unless the program type-tests that interface against
    /// something this class is (`cmd => Ins`, `case Ins i ->`). Then it still
    /// needs the `__jux_as_<T>` overrides: without them the trait's default
    /// `None` answers and the test is false for a value that IS an `Ins`.
    fn emit_method_less_iface_impl_body(
        &mut self,
        class_decl: &juxc_ast::ClassDecl,
        interface_ty: &juxc_ast::TypeRef,
    ) {
        let hooks: Vec<String> = match interface_ty.name.segments.first() {
            Some(iface) => self
                .interface_hook_targets(&iface.text)
                .into_iter()
                .filter(|t| self.class_is_a(&class_decl.name.text, t))
                .collect(),
            None => Vec::new(),
        };
        if hooks.is_empty() {
            self.w.push_str(" {}\n\n");
            return;
        }
        let iface = interface_ty.name.segments[0].text.clone();
        self.w.push_str(" {\n");
        self.w.indent_inc();
        for t in &hooks {
            self.emit_downcast_hook_impl(t, &iface);
        }
        self.w.indent_dec();
        self.w.line("}");
        self.w.newline();
    }

    /// Expand an interface `TypeRef` (with concrete args, e.g.
    /// `Entity<User>`) into the list of **transitive parent interfaces** it
    /// pulls in, each carrying the args substituted down the chain.
    ///
    /// `interface Entity<E> extends Id, Named, Comparable<E>` invoked with
    /// `Entity<User>` yields `[Id, Named, Comparable<User>]` — the chain is
    /// walked breadth-first, substituting each level's type params (here
    /// `E ↦ User`) into its own `extends` clause. Cycles and re-visits are
    /// guarded by a `seen` set keyed on bare interface name. The returned
    /// list does NOT include the input interface itself.
    ///
    /// Used by [`Self::emit_class_trait_impls`] to satisfy Java's "an Entity
    /// IS-A Id" rule: a class implementing `Entity<User>` must also produce
    /// `impl Id for User`, etc., so a `User: Id` bound resolves.
    /// `use crate::<pkg>::<Iface>;` for an interface a generated impl names
    /// but the source never did.
    ///
    /// Keyed on the interface's own FQN from the symbol table, so nothing is
    /// guessed; a package-less interface (declared in the same file) needs
    /// nothing and gets nothing. `crate::` rather than a relative path because
    /// the impl may be emitted inside a package module or at the root, and the
    /// absolute form reads the same from both.
    fn emit_ancestor_trait_use(&mut self, class_bare: &str, iface_bare: &str) {
        let Some((fqn, _)) = self.lookup_interface_by_bare_or_fqn(iface_bare) else {
            return;
        };
        let fqn = fqn.to_string();
        let iface_pkg = package_of(&fqn);
        // An interface in the class's OWN package is a sibling item in the
        // same module -- already in scope, and importing it is E0255.
        if iface_pkg.is_empty() || iface_pkg == self.class_package(class_bare) {
            return;
        }
        let line = format!("use crate::{};", fqn.replace('.', "::"));
        if self.emitted_uses_in_module.insert(line.clone()) {
            self.w.line(&line);
        }
    }

    /// The package a class was declared in, from its symbol-table key, or the
    /// empty string when it has none.
    fn class_package(&self, class_bare: &str) -> String {
        if let Some((k, _)) = self.symbols.classes.get_key_value(class_bare) {
            return package_of(k);
        }
        let suffix = format!(".{class_bare}");
        let mut hits = self.symbols.classes.keys().filter(|k| k.ends_with(&suffix));
        match (hits.next(), hits.next()) {
            (Some(k), None) => package_of(k),
            _ => String::new(),
        }
    }

    fn transitive_interface_supers(
        &self,
        iface_ty: &juxc_ast::TypeRef,
    ) -> Vec<juxc_ast::TypeRef> {
        let mut out: Vec<juxc_ast::TypeRef> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Work queue of (interface TypeRef with concrete args) to expand.
        let mut queue: std::collections::VecDeque<juxc_ast::TypeRef> =
            std::collections::VecDeque::new();
        queue.push_back(iface_ty.clone());
        while let Some(cur) = queue.pop_front() {
            let Some(name_seg) = cur.name.segments.first() else { continue };
            let Some(iface) = self
                .lookup_interface_by_bare_or_fqn(name_seg.text.as_str())
                .map(|(_, i)| i.clone())
            else {
                continue;
            };
            // Build this level's param → arg substitution from the
            // interface's declared params zipped with the supplied args.
            let mut subst: std::collections::HashMap<String, juxc_ast::TypeRef> =
                std::collections::HashMap::new();
            for (param, arg) in iface.generic_params.iter().zip(cur.generic_args.iter()) {
                if let Some(arg_ty) = arg.as_type() {
                    subst.insert(param.name.text.clone(), arg_ty.clone());
                }
            }
            for parent in &iface.extends {
                // Substitute this level's params into the parent ref so a
                // generic parent (`Comparable<E>`) lands as `Comparable<User>`.
                let parent_subst = substitute_type_ref(parent, &subst);
                let Some(parent_seg) = parent_subst.name.segments.first() else { continue };
                if seen.insert(parent_seg.text.clone()) {
                    out.push(parent_subst.clone());
                    // Recurse into the parent's own `extends` chain.
                    queue.push_back(parent_subst);
                }
            }
        }
        out
    }

    /// Emit one instance method as an inherent function inside the
    /// class's `impl` block. Caller (`emit_class_decl` or
    /// `emit_record_decl`) has the writer positioned at level 0; the
    /// method signature sits at depth 1 inside the `impl`, and the
    /// body at depth 2. Method emission is host-agnostic — the same
    /// shape works for classes and records.
    /// Emit a `static` class field as an associated item inside the
    /// inherent `impl` block. `final` / `const` fields land as
    /// `pub const`; bare `static` fields emit `pub static`.
    ///
    /// **Phase-1 caveat.** A static field without an initializer
    /// would need `Default::default()` evaluated at compile time,
    /// which Rust doesn't permit. We emit a TODO marker — the
    /// resulting Rust won't compile, but `cargo build` produces a
    /// clear error pointing at the field. A future pass either
    /// rejects this at tycheck or routes through `lazy_static!`.
    pub(crate) fn emit_static_field(&mut self, field: &juxc_ast::FieldDecl) {
        self.w.indent_inc();
        self.w.emit_indent();
        self.emit_visibility(field.visibility);
        if field.is_final {
            self.w.push_str("const ");
        } else {
            self.w.push_str("static ");
        }
        self.w.push_str(&to_rust_ident(&field.name.text));
        self.w.push_str(": ");
        // `const`/`static` slots can't run `.to_string()` at init
        // time, so the const-context flag asks both the type
        // emitter (`String` → `&'static str`) and `emit_literal`
        // (suppress the Fix-1 `.to_string()` wrap) to stay
        // const-evaluatable. See `emit_const_decl` for the
        // top-level mirror.
        self.emitting_const_context = true;
        let field_ty = juxc_tycheck::resolved_field_type(field);
        self.emit_field_type_as_rust(&field_ty);
        self.w.push_str(" = ");
        if let Some(init) = &field.default {
            // A `const String` slot is a `&'static str`; a non-literal
            // initializer folds to one (§T.11.7) or emits verbatim.
            // An int or bool initializer that folds (`total(4)`, a call to a
            // const-evaluable function) emits the computed literal: a Rust
            // `const` cannot call the emitted, non-`const` function (§T.11.1).
            if let Some(folded) = self.const_string_fold(&field_ty, init) {
                self.emit_rust_string_literal(&folded);
            } else if let Some(v) = self.try_const_int(init) {
                self.w.push_str(&v.to_string());
            } else if let Some(b) = self.try_const_bool(init) {
                self.w.push_str(if b { "true" } else { "false" });
            } else {
                self.emit_expr(init);
            }
        } else {
            // No initializer — Rust requires one at the const/static
            // site. Emit a placeholder so the build fails with a
            // clear error rather than silently producing wrong code.
            self.emit_field_default_value_for(&juxc_tycheck::resolved_field_type(field));
        }
        self.emitting_const_context = false;
        self.w.push_str(";\n");
        self.w.indent_dec();
    }

    /// Emit a non-`final` `static` class field as a module-scope
    /// `LazyLock<Mutex<T>>` named `<Class>_<field>`.
    ///
    /// Rust forbids `static` items inside `impl` blocks and requires
    /// any global mutable state to be `Sync`. `LazyLock<Mutex<T>>`
    /// satisfies both: the `LazyLock` defers initializer evaluation
    /// to first access (so runtime-allocated initializers like
    /// `new Foo()` work), and the `Mutex` provides interior
    /// mutability with `Sync` for free. The cost is one lock per
    /// access, which is acceptable for Phase-1 — perf-sensitive
    /// users have `final` for the const path.
    ///
    /// **Access pattern (mirrored in `emit_field` / `emit_assign`):**
    ///
    /// - Read  (`Foo.x`)   → `Foo_x.lock().unwrap().clone()`
    /// - Write (`Foo.x = e`) → `*Foo_x.lock().unwrap() = e`
    ///
    /// Caller-positioned at depth 0; this emits the declaration at
    /// depth 0 too (module scope, not nested in any impl).
    /// Emit the `fn __static_init()` associated function for a class that
    /// declares `static { }` blocks (§S.4.1). The block bodies run **once**,
    /// guarded by a `std::sync::Once` (thread-safe, runs to completion before
    /// any other thread observes the class as initialized). It's invoked from
    /// the observable-use trigger points — instance construction and static
    /// method calls — via [`Self::emit_static_init_trigger`].
    ///
    /// `enclosing_class` is already set by the caller, so static-field writes
    /// inside the block lower to their module-scope `LazyLock<Mutex<T>>`.
    pub(crate) fn emit_static_init_fn(&mut self, class_decl: &juxc_ast::ClassDecl) {
        if !self.emitting_class_has_static_init {
            return;
        }
        use crate::analysis::collect_mutated_names;
        use crate::stmts::stmt_span;
        self.w.indent_inc();
        // `pub`: a read of `other.pkg.Config.x` triggers it from another module.
        self.w.line("pub fn __static_init() {");
        self.w.indent_inc();
        // Re-entrancy-safe once-latch. `Once` alone deadlocks/panics if the
        // initializer re-enters (a static block that reads a static field or
        // calls a static method of the same class). A thread-local "in progress"
        // flag lets a re-entrant call return early — reading the partially-set
        // state (a forward reference, which Java permits) — while a *different*
        // thread's first use still blocks on the single `Once` execution.
        self.w.line(
            "thread_local! { static __JUX_STATIC_BUSY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }",
        );
        self.w
            .line("static __JUX_STATIC_GUARD: std::sync::Once = std::sync::Once::new();");
        // Erroneous-class latch: a class whose initializer threw is never
        // initialized again, and every later use says so.
        self.w.line(
            "static __JUX_STATIC_FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);",
        );
        let failed_raise = format!(
            "std::panic::panic_any(crate::jux::std::exceptions::ExceptionInInitializerError::new(String::from(\"class {} failed to initialize\")))",
            class_decl.name.text
        );
        self.w.line(&format!(
            "if __JUX_STATIC_FAILED.load(std::sync::atomic::Ordering::SeqCst) {{ {failed_raise} }}"
        ));
        self.w
            .line("if __JUX_STATIC_GUARD.is_completed() || __JUX_STATIC_BUSY.with(|b| b.get()) { return; }");
        self.w.line("__JUX_STATIC_BUSY.with(|b| b.set(true));");
        self.w.line("let mut __jux_failure = None;");
        self.w.line("__JUX_STATIC_GUARD.call_once(|| {");
        self.w.indent_inc();
        // The initializer's exception is caught here rather than left to
        // unwind through `Once`, which would poison it and leave the busy flag
        // set, so the next use would silently see a half-initialized class.
        // Rust's own `Err`, spelled in full: a user class NAMED `Err` puts a
        // tuple struct of that name in scope, which shadows the prelude variant
        // and made a bare `Err(..)` pattern here stop compiling.
        self.w.line(
            "if let ::std::result::Result::Err(__jux_p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {",
        );
        self.w.indent_inc();
        // Static context: no `this`. Collect mutated locals so reassignments
        // inside the block promote to `let mut`.
        let prev_this = self.this_alias.take();
        let mut muts = std::collections::HashSet::new();
        for block in &class_decl.static_init_blocks {
            collect_mutated_names(block, &mut muts, &self.user_mut_methods);
            self.collect_mut_slot_locals(block, &mut muts);
        }
        self.mutated_in_fn = muts;
        // Static field initializers and `static { }` blocks run in textual
        // order (§S.4.1). A field's storage is lazy, so forcing it here is
        // what runs its initializer at its place in the sequence.
        enum Step<'a> {
            Field(&'a juxc_ast::FieldDecl),
            Block(&'a juxc_ast::Block),
        }
        let mut steps: Vec<(usize, Step)> = Vec::new();
        for field in &class_decl.fields {
            let runtime_storage = field.is_static
                && (!field.is_final
                    || self.final_static_needs_runtime_init(&juxc_tycheck::resolved_field_type(field), field.default.as_ref()));
            if runtime_storage && field.default.is_some() {
                steps.push((field.span.start as usize, Step::Field(field)));
            }
        }
        for block in &class_decl.static_init_blocks {
            steps.push((block.span.start as usize, Step::Block(block)));
        }
        steps.sort_by_key(|(start, _)| *start);
        for (_, step) in steps {
            match step {
                Step::Field(field) => {
                    let slot = format!("{}_{}", class_decl.name.text, to_rust_ident(&field.name.text));
                    if self.static_field_is_thread_local(field.is_ref, &juxc_tycheck::resolved_field_type(field)) {
                        self.w.line(&format!("{slot}.with(|_| ());"));
                    } else {
                        self.w.line(&format!("std::sync::LazyLock::force(&{slot});"));
                    }
                }
                Step::Block(block) => {
                    for stmt in &block.statements {
                        self.emit_source_marker(stmt_span(stmt));
                        self.w.emit_indent();
                        self.emit_stmt(stmt);
                    }
                }
            }
        }
        self.this_alias = prev_this;
        self.w.indent_dec();
        self.w.line("})) {");
        self.w.indent_inc();
        self.w.line("__JUX_STATIC_FAILED.store(true, std::sync::atomic::Ordering::SeqCst);");
        self.w.line("__jux_failure = Some(__jux_p);");
        self.w.indent_dec();
        self.w.line("}");
        self.w.indent_dec();
        self.w.line("});");
        self.w.line("__JUX_STATIC_BUSY.with(|b| b.set(false));");
        // The use that ran the failing initializer gets the original exception
        // as the cause; a thread that waited on another thread's failed
        // attempt gets the plain error.
        self.w.line("if let Some(__jux_p) = __jux_failure {");
        self.w.indent_inc();
        // The cause is the `Exception` part of what was thrown (the crate's
        // `__jux_exception_part` helper), or none for a payload that is not one.
        self.w.line(&format!(
            "std::panic::panic_any(crate::jux::std::exceptions::ExceptionInInitializerError::new__1(String::from(\"class {} failed to initialize\"), crate::__jux_exception_part(&*__jux_p).cloned()));",
            class_decl.name.text
        ));
        self.w.indent_dec();
        self.w.line("}");
        self.w.line(&format!(
            "if __JUX_STATIC_FAILED.load(std::sync::atomic::Ordering::SeqCst) {{ {failed_raise} }}"
        ));
        self.w.indent_dec();
        self.w.line("}");
        self.w.newline();
        self.w.indent_dec();
    }

    /// Emit the `Self::__static_init();` first-use trigger when the class
    /// being emitted declares `static { }` blocks (per the
    /// `emitting_class_has_static_init` flag). No-op otherwise. Called at the
    /// top of every constructor body and every static method body. The writer
    /// is expected to be at statement depth; `line` supplies the indent.
    pub(crate) fn emit_static_init_trigger(&mut self) {
        if self.emitting_class_has_static_init {
            self.w.line("Self::__static_init();");
        }
    }

    /// True when this declared type lowers to the SINGLE-THREADED handle
    /// `crate::JuxArr<..>`, an `Rc` around the storage.
    ///
    /// Every collection and array takes that handle unless it is in the shared
    /// tier (`shared_tier.rs`), an array's element type forces the atomic
    /// flavour (see [`Self::array_handle_is_sync`]), or the slot is a `const`, where there is no identity to share and the storage
    /// is emitted bare. The distinction matters here because `JuxSync` IS
    /// `Send` and so needs none of the `thread_local!` treatment.
    fn type_ref_lowers_to_local_handle(&self, ty: &juxc_ast::TypeRef) -> bool {
        let bare = ty
            .name
            .segments
            .last()
            .map(|s| s.text.as_str())
            .unwrap_or_default();
        // An array's element is the type itself minus its shape.
        if ty.array_shape.is_some() {
            return self.arrays_are_handles_here() && !self.array_handle_is_sync(bare);
        }
        {
            // `String` answers yes to `collection_name_is_handle` -- it is an
            // external `Clone` type with `@MutSelf` methods -- but it lowers
            // to a plain `String`, not a handle. Every other caller asks
            // through a checked `Ty::User`, which a string never is; asking
            // through a declared type has to rule it out here instead.
            if crate::analysis::is_jux_string_type(ty)
                || crate::types::jux_primitive_to_rust(ty).is_some()
                || !self.collection_name_is_handle(bare)
            {
                return false;
            }
        }
        !self.collection_qn_is_sync(&ty.name)
    }

    /// True when a static slot of this declared type can't live in the
    /// default `LazyLock<Mutex<T>>` shape because the lowered Rust type
    /// is **`!Send`** — a wrapper class (`Rc<RefCell<…>>`), an interface
    /// or polymorphic-base value (`Rc<dyn …>`), or a container carrying
    /// one as a generic arg / element. Those statics lower to a
    /// `thread_local!` + `RefCell` instead (sound for Phase 1's
    /// single-threaded execution model; a `Mutex` over an `Rc` would be
    /// a rustc E0277 leak).
    pub(crate) fn static_type_needs_thread_local(&self, ty: &juxc_ast::TypeRef) -> bool {
        // A collection or an array is a reference type on the same terms as a
        // class (JUX-LANG-V1 6.5.1 / 6.5.2), so it carries the same handle and
        // is `!Send` for the same reason. Missing this meant a plain
        // `public static Vec<String> events;` -- a log every program writes --
        // reached the `Mutex` shape and failed to compile.
        if self.type_ref_lowers_to_local_handle(ty) {
            return true;
        }
        if let Some(seg) = ty.name.segments.last() {
            let bare = seg.text.as_str();
            let not_send = |name: &str| {
                self.is_wrapper_class(name)
                    || self.is_poly_base_class(name)
                    || self.lookup_interface_by_bare_or_fqn(name).is_some()
            };
            if not_send(bare) {
                return true;
            }
            // A nested type named bare from inside its owner
            // (`public static Counter counter;` in `Stats`) is lifted to
            // `Stats__Counter`, which the bare name does not find. Every read,
            // write and initializer of the static asks this same question, so
            // one answer has to hold wherever it is asked: when the bare name
            // names nothing, any lifted nested type of that name that is
            // `!Send` sends the slot to `thread_local!`, which is correct for a
            // `Send` payload too.
            if self.resolve_bare_class_fqn(bare).is_none() {
                let suffix = format!("__{bare}");
                let lifted: Vec<String> = self
                    .symbols
                    .classes
                    .keys()
                    .chain(self.symbols.interfaces.keys())
                    .filter(|k| crate::backend_fqn::fqn_bare(k).ends_with(&suffix))
                    .cloned()
                    .collect();
                if lifted.iter().any(|k| not_send(k)) {
                    return true;
                }
            }
        }
        ty.generic_args.iter().any(|a| match a {
            juxc_ast::GenericArg::Type(t) => self.static_type_needs_thread_local(t),
            juxc_ast::GenericArg::Wildcard(_) => true,
        })
    }

    /// True when a **`final` static** of this declared type can't emit
    /// as a Rust `pub const` associated item: constructing a class or
    /// record runs a non-`const` `new` (rustc E0015), so the slot needs
    /// runtime initialization — the module-scope `LazyLock` shape (or
    /// `thread_local!` when the payload is also `!Send`). Primitives,
    /// `String` (as `&'static str`), and enum variants stay `pub const`.
    ///
    /// A BLANK `static final` (no initializer, assigned once in a `static { }`
    /// block, §S.4.1) has no value to put in a `const`, so it always takes the
    /// runtime storage its `static` block writes.
    pub(crate) fn final_static_needs_runtime_init(&self, ty: &juxc_ast::TypeRef, initializer: Option<&juxc_ast::Expr>) -> bool {
        let Some(init) = initializer else {
            return true;
        };
        if self.static_type_needs_thread_local(ty) {
            return true;
        }
        // Primitives and `String` are const-constructible (`&'static
        // str` for String) — the stdlib's `String` CLASS stub in the
        // symbol table must not drag them onto the runtime path.
        if crate::types::jux_primitive_to_rust(ty).is_some()
            || crate::analysis::is_jux_string_type(ty)
        {
            return false;
        }
        // A value built by a CALL (`PdfCanvas.rgb(30, 41, 59)`, `new Rgb(..)`,
        // `font()!!`) runs Jux or library code a Rust `const` cannot run
        // (E0015), whatever its type: it is initialized on first use.
        if initializer_is_call(init) {
            return true;
        }
        let Some(seg) = ty.name.segments.last() else { return false };
        let bare = seg.text.as_str();
        self.lookup_class_by_bare_or_fqn(bare).is_some()
            || self
                .symbols
                .records
                .keys()
                .any(|k| k == bare || k.rsplit('.').next().unwrap_or(k) == bare)
    }

    /// Whether a static field's storage is the `thread_local!` slot: a `!Send`
    /// payload ([`Self::static_type_needs_thread_local`]) or a `ref` static
    /// (§M.13), whose slot IS the shared `Rc<RefCell<T>>` cell. Every read,
    /// write and initializer of a static asks this, so all of them agree.
    /// Whether a static slot starts **empty**: a non-nullable class or
    /// interface reference with no initializer. Its type has no default
    /// value, so the slot (a thread_local, like every class-typed static)
    /// holds an `Option` that a write fills; reading it before any write
    /// throws `NullPointerException`, as reading a field before it is
    /// assigned does (SEMANTICS §S.4.4).
    pub(crate) fn static_is_late(&self, is_ref: bool, ty: &juxc_ast::TypeRef, has_default: bool) -> bool {
        if is_ref || has_default || ty.nullable || ty.array_shape.is_some() || ty.ptr_depth > 0 {
            return false;
        }
        if ty.fn_shape.is_some() || ty.fn_pointer_shape().is_some() {
            return false;
        }
        if !self.static_type_needs_thread_local(ty) {
            return false;
        }
        let Some(bare) = ty.name.segments.last().map(|s| s.text.as_str()) else { return false };
        self.lookup_class_by_bare_or_fqn(bare).is_some_and(|c| !c.is_external)
            || self.lookup_interface_by_bare_or_fqn(bare).is_some_and(|(_, i)| !i.is_external)
    }

    /// The text a read of an empty static ([`Self::static_is_late`]) ends
    /// with: the value, or `NullPointerException` while it has none.
    pub(crate) fn late_static_read(class: &str, field: &str) -> String {
        format!(
            ".with(|__s| __s.borrow().clone()).unwrap_or_else(|| std::panic::panic_any(crate::jux::std::exceptions::NullPointerException::new(String::from(\"static field {class}.{field} read before it was assigned\"))))"
        )
    }

    pub(crate) fn static_field_is_thread_local(&self, is_ref: bool, ty: &juxc_ast::TypeRef) -> bool {
        is_ref || self.static_type_needs_thread_local(ty)
    }

    pub(crate) fn emit_mutable_static_field(
        &mut self,
        class_name: &str,
        field: &juxc_ast::FieldDecl,
    ) {
        // **`static ref` (§M.13).** A static is already one place, but a
        // `ref` one is a shared CELL: a `ref` local or parameter taken from
        // it aliases it, so the callee's writes are the static's writes. The
        // slot holds the `Rc<RefCell<T>>` itself (never reassigned: a write
        // stores through, §M.13.2), and because `Rc` derefs to the `RefCell`
        // the ordinary thread_local read and write shapes work unchanged; the
        // aliasing read is `.with(|__s| __s.clone())`.
        if field.is_ref {
            let ty = juxc_tycheck::resolved_field_type(field);
            self.w.emit_indent();
            self.w.push_str("thread_local! {\n");
            self.w.indent_inc();
            self.w.emit_indent();
            self.w.push_str("pub static ");
            self.w.push_str(class_name);
            self.w.push('_');
            self.w.push_str(&to_rust_ident(&field.name.text));
            self.w.push_str(": std::rc::Rc<crate::JuxCell<");
            self.emit_field_type_as_rust(&ty);
            self.w.push_str(">> = std::rc::Rc::new(crate::JuxCell::new(");
            if let Some(init) = &field.default {
                self.emit_expr(init);
            } else {
                self.emit_field_default_value_for(&ty);
            }
            self.w.push_str("));\n");
            self.w.indent_dec();
            self.w.emit_indent();
            self.w.push_str("}\n");
            return;
        }
        // **`!Send` payload → `thread_local!` storage.** See
        // `static_type_needs_thread_local`. The `RefCell` makes the
        // SLOT reassignable (`Registry.global = new Counter()`);
        // sharing/mutation of the held object goes through the
        // object's own wrapper. Reads hand out a shared handle via
        // `.with(|__s| __s.borrow().clone())` — an `Rc` refcount bump,
        // identical semantics to an instance-field read.
        if self.static_type_needs_thread_local(&juxc_tycheck::resolved_field_type(field)) {
            self.w.emit_indent();
            self.w.push_str("thread_local! {\n");
            self.w.indent_inc();
            self.w.emit_indent();
            self.w.push_str("pub static ");
            self.w.push_str(class_name);
            self.w.push('_');
            self.w.push_str(&to_rust_ident(&field.name.text));
            let ty = juxc_tycheck::resolved_field_type(field);
            if self.static_is_late(field.is_ref, &ty, field.default.is_some()) {
                self.w.push_str(": std::cell::RefCell<Option<");
                self.emit_field_type_as_rust(&ty);
                self.w.push_str(">> = const { std::cell::RefCell::new(None) };\n");
                self.w.indent_dec();
                self.w.emit_indent();
                self.w.push_str("}\n");
                return;
            }
            self.w.push_str(": std::cell::RefCell<");
            self.emit_field_type_as_rust(&ty);
            self.w.push_str("> = std::cell::RefCell::new(");
            if let Some(init) = &field.default {
                self.emit_expr(init);
            } else {
                self.emit_field_default_value_for(&juxc_tycheck::resolved_field_type(field));
            }
            self.w.push_str(");\n");
            self.w.indent_dec();
            self.w.emit_indent();
            self.w.push_str("}\n");
            return;
        }
        self.w.emit_indent();
        // `pub` so cross-package reads (`other_pkg.MyClass.x`) can see
        // the module-scope static through the emitted `pub mod`
        // package tree. Visibility checks already gate access at the
        // Jux level (tycheck E0414/E0415/E0416); the Rust pub is
        // the structural minimum that lets the path resolve.
        self.w.push_str("pub static ");
        self.w.push_str(class_name);
        self.w.push('_');
        self.w.push_str(&to_rust_ident(&field.name.text));
        self.w.push_str(": std::sync::LazyLock<std::sync::Mutex<");
        // Field-position type mapping (`String` → owned `String`) —
        // we want the inner storage to own its data, just like a
        // regular instance field would.
        self.emit_field_type_as_rust(&juxc_tycheck::resolved_field_type(field));
        self.w.push_str(">> = std::sync::LazyLock::new(|| std::sync::Mutex::new(");
        if let Some(init) = &field.default {
            // Not in const-context here — runtime allocation is fine
            // because the closure runs on first access, not at link
            // time. So `String` literals can keep their normal
            // `.to_string()` wrap and `new Foo(…)` works as expected.
            self.emit_expr(init);
        } else {
            self.emit_field_default_value_for(&juxc_tycheck::resolved_field_type(field));
        }
        self.w.push_str("));\n");
    }

    /// Whether this class's instance fields are listed in REVERSE in the
    /// emitted struct (and its parent slice last), so Rust's declaration-order
    /// field drop gives §S.5.2's order: own `drop` block, own fields last to
    /// first, then the parent.
    ///
    /// Only where the order can be seen: at least two owned parts (fields,
    /// and the parent slice) whose destruction runs a `drop` block somewhere.
    /// Everywhere else the struct keeps the source order, which is what a
    /// person reading the emitted Rust expects. A `@layout(c)` struct never
    /// reorders: its field order is its C ABI.
    pub(crate) fn fields_drop_in_reverse(&self, class_decl: &juxc_ast::ClassDecl) -> bool {
        if crate::is_layout_c_struct(class_decl) {
            return false;
        }
        let own = class_decl
            .fields
            .iter()
            .filter(|f| !f.is_static && !f.is_weak)
            .filter(|f| self.type_drop_observable(&juxc_tycheck::resolved_field_type(f), 0))
            .count();
        let parent = class_decl
            .extends
            .as_ref()
            .and_then(|t| t.name.segments.last())
            .and_then(|seg| self.class_ast_named(&seg.text))
            .is_some_and(|p| self.class_drop_observable(&p, 1));
        own + usize::from(parent) >= 2
    }

    /// Whether dropping a value of this type can run a `drop` block: a class
    /// or struct that has one, or owns (through a field, a parent, an array
    /// element or a type argument) something that does.
    fn type_drop_observable(&self, ty: &juxc_ast::TypeRef, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        if ty.generic_args.iter().filter_map(|a| a.as_type()).any(|a| self.type_drop_observable(a, depth + 1)) {
            return true;
        }
        let Some(seg) = ty.name.segments.last() else { return false };
        self.class_ast_named(&seg.text).is_some_and(|c| self.class_drop_observable(&c, depth + 1))
    }

    fn class_drop_observable(&self, class_decl: &juxc_ast::ClassDecl, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        !class_decl.drop_blocks.is_empty()
            || class_decl
                .fields
                .iter()
                .filter(|f| !f.is_static && !f.is_weak)
                .any(|f| self.type_drop_observable(&juxc_tycheck::resolved_field_type(f), depth + 1))
            || class_decl
                .extends
                .as_ref()
                .and_then(|t| t.name.segments.last())
                .and_then(|seg| self.class_ast_named(&seg.text))
                .is_some_and(|p| self.class_drop_observable(&p, depth + 1))
    }

    /// Emit `impl Drop for <target>` from the class's `drop { }`
    /// block (§6.6 / §S.5). `target` is the struct that owns the
    /// fields — the class itself for inline classes, `<C>_Inner` for
    /// wrapper classes (so the body runs once, on last-handle
    /// release). The body emits in INLINE style — `this.f` →
    /// `self.f`, no `.0.borrow()` — which is achieved for wrapper
    /// classes by lifting the class out of `wrapper_classes` for the
    /// duration. Phase-1 limitation: instance METHOD calls inside a
    /// wrapper class's `drop` don't resolve (methods live on the
    /// wrapper handle, which no longer exists) — keep destructor
    /// bodies to field access plus free/static calls.
    fn emit_drop_impl(&mut self, class_decl: &juxc_ast::ClassDecl, target: &str) {
        use crate::stmts::stmt_span;
        if class_decl.drop_blocks.is_empty() {
            return;
        }
        self.w.emit_indent();
        self.w.push_str("impl");
        self.emit_generic_params_with_clone_bound(&class_decl.generic_params);
        self.w.push_str(" Drop for ");
        self.w.push_str(target);
        self.emit_generic_params_as_args(&class_decl.generic_params);
        self.w.push_str(" {\n");
        self.w.indent_inc();
        self.w.line("fn drop(&mut self) {");
        self.w.indent_inc();
        let key = self.resolve_bare_class_fqn(&class_decl.name.text);
        let removed = key.as_ref().is_some_and(|k| self.wrapper_classes.remove(k));
        let prev_this = self.this_alias.replace("self".to_string());
        let mut muts = std::collections::HashSet::new();
        for block in &class_decl.drop_blocks {
            collect_mutated_names(block, &mut muts, &self.user_mut_methods);
            self.collect_mut_slot_locals(block, &mut muts);
        }
        let prev_muts = std::mem::replace(&mut self.mutated_in_fn, muts);
        for block in &class_decl.drop_blocks {
            for stmt in &block.statements {
                self.emit_source_marker(stmt_span(stmt));
                self.w.emit_indent();
                self.emit_stmt(stmt);
            }
        }
        self.mutated_in_fn = prev_muts;
        self.this_alias = prev_this;
        if let (true, Some(k)) = (removed, key) {
            self.wrapper_classes.insert(k);
        }
        self.w.indent_dec();
        self.w.line("}");
        self.w.indent_dec();
        self.w.line("}");
        self.w.newline();
    }

    /// True for a method declared `static`.
    fn fn_is_static(method: &FnDecl) -> bool {
        method
            .modifiers
            .iter()
            .any(|m| matches!(m, juxc_ast::FnModifier::Static))
    }

    /// True when `method` should be lifted out of `class_decl`'s impl into a
    /// module-scope free function: a **generic class's plain static method**.
    /// Property accessors / operator / observer helpers (synthesized names
    /// beginning with `__`) are excluded — they're invoked via `Self::…` from
    /// the observer machinery and must stay associated. The single shared
    /// predicate keeps the skip (in the method loop) and the emit (in
    /// `emit_generic_class_static_fns`) in lock-step.
    fn generic_class_lifts_static(class_decl: &juxc_ast::ClassDecl, method: &FnDecl) -> bool {
        !class_decl.generic_params.is_empty()
            && Self::fn_is_static(method)
            && !method.name.text.starts_with("__")
    }

    /// Emit a **generic class's static methods as free functions** named
    /// `<Class>_<method>` at module scope (generics: static-on-generic-class).
    ///
    /// A static method of `class Registry<K, V, int N>` lives, by default,
    /// inside `impl<K, V, const N: usize> Registry<K, V, N>`, so calling
    /// `Registry.maxById(xs)` forces rustc to infer K/V/N — impossible for a
    /// static that never names them, and outright unsupported for the const
    /// `N` (E0284). Lifting them to free functions drops that dependency: the
    /// function carries ONLY its own generics (`fn Registry_maxById<E>(…)`).
    /// The call-site rewrite in `emit_call` maps `Registry.maxById(args)` to
    /// `Registry_maxById(args)` for generic classes.
    ///
    /// Non-generic classes keep their associated-function form (no inference
    /// problem), so this runs only when `generic_params` is non-empty.
    pub(crate) fn emit_generic_class_static_fns(&mut self, class_decl: &juxc_ast::ClassDecl) {
        if class_decl.generic_params.is_empty() {
            return;
        }
        for method in &class_decl.methods {
            if !Self::generic_class_lifts_static(class_decl, method) {
                continue;
            }
            self.emit_static_free_fn(class_decl, method);
        }
    }

    /// Emit one static class method as a module-scope free function
    /// `<Class>_<method>`. Shares the body pipeline (`emit_fn_body_at`) with
    /// the associated-function path; only the header differs (free `fn`, no
    /// `&self`, no enclosing impl). See [`Self::emit_generic_class_static_fns`].
    fn emit_static_free_fn(&mut self, class_decl: &juxc_ast::ClassDecl, method: &FnDecl) {
        let prev_enclosing = self.enclosing_class.clone();
        self.enclosing_class = Some(class_decl.name.text.clone());
        self.w.emit_indent();
        self.emit_visibility(method.visibility);
        // An async generator returns its `Stream<T>` without awaiting (§M.2.2).
        if matches!(method.return_type, ReturnType::AsyncType(_))
            && !method.body.as_ref().is_some_and(juxc_tycheck::generators::body_yields)
        {
            self.w.push_str("async ");
        }
        if method.modifiers.contains(&juxc_ast::FnModifier::Unsafe) {
            self.w.push_str("unsafe ");
        }
        self.w.push_str("fn ");
        self.w.push_str(&to_rust_ident(&class_decl.name.text));
        self.w.push('_');
        self.w.push_str(&to_rust_ident(&method.name.text));
        // The free function carries ONLY the method's own generics (plus any
        // wildcard lifts) — never the class's params, which is the whole point.
        let mut in_scope = crate::collect_type_param_names(&method.generic_params);
        let mut lifter = crate::analysis::WildcardLifter::new(in_scope.clone());
        let lifted_param_tys: Vec<juxc_ast::TypeRef> = method
            .params
            .iter()
            .map(|p| {
                if crate::analysis::type_ref_has_wildcard(&p.ty) {
                    lifter.rewrite_type_ref(&p.ty)
                } else {
                    p.ty.clone()
                }
            })
            .collect();
        let mut combined = method.generic_params.clone();
        combined.extend(lifter.new_params.iter().cloned());
        in_scope.extend(crate::collect_type_param_names(&lifter.new_params));
        if combined.is_empty() {
            self.emit_generic_params(&method.generic_params);
        } else {
            // A METHOD's own type parameter needs `Display` when its values
            // reach a format position, exactly as a class's does (§T.2.1).
            // Without it the universal renderer falls back to `Debug` and a
            // `String` prints with quotes. Methods are `FnDecl`, so the same
            // collector the free-function path uses applies unchanged.
            // A method's own `T` in a `new T[n]` needs `Default` (§T.2.1).
            let defaulted = crate::analysis::new_array_element_params(
                &method.generic_params,
                &method.body.iter().collect::<Vec<_>>(),
                &[],
            );
            let keys = self.add_fn_key_bound_params(method);
            self.emit_generic_params_with_bounds(&combined, &defaulted);
            self.drop_key_bound_params(&keys);
        }
        self.w.push('(');
        for (i, param) in method.params.iter().enumerate() {
            if i > 0 {
                self.w.push_str(", ");
            }
            self.w.push_str(&to_rust_ident(&param.name.text));
            self.w.push_str(": ");
            self.emit_value_type_as_rust(&lifted_param_tys[i]);
        }
        self.w.push(')');
        match &method.return_type {
            ReturnType::Void => {}
            ReturnType::Type(t) | ReturnType::AsyncType(t) => {
                self.w.push_str(" -> ");
                self.emit_return_type_as_rust(t);
            }
        }
        self.w.push_str(" {\n");
        self.w.indent_inc();
        if let Some(body) = &method.body {
            let mut muts = HashSet::new();
            collect_mutated_names(body, &mut muts, &self.user_mut_methods);
            self.collect_mut_slot_locals(body, &mut muts);
            self.mutated_in_fn = muts;
            self.nullable_locals.clear();
            for p in &method.params {
                if p.ty.nullable {
                    self.nullable_locals.insert(p.name.text.clone());
                }
            }
            self.current_fn_params =
                method.params.iter().map(|p| p.name.text.clone()).collect();
            let saved = self.current_return_type.take();
            self.current_return_type = Some(method.return_type.clone());
            let prev_const_ints = self.const_int_params.clone();
            self.const_int_params
                .extend(crate::collect_const_int_params(&method.generic_params));
            let prev_type_params = self.current_type_params.clone();
            self.current_type_params.extend(in_scope);
            // A static use triggers the class's `static { }` init (§S.4.1).
            self.emit_static_init_trigger();
            self.emit_fn_body_at(body, &method.return_type);
            self.const_int_params = prev_const_ints;
            self.current_type_params = prev_type_params;
            self.current_return_type = saved;
            self.current_fn_params.clear();
        }
        self.w.indent_dec();
        self.w.line("}");
        self.w.newline();
        self.enclosing_class = prev_enclosing;
    }

    /// Emit one method. A method type parameter that SHADOWS one of the
    /// enclosing type's (`<T> T echo(T t)` in `class Shelf<T>`, Java's rule)
    /// is a second `T` to Rust, which refuses it (E0403), so it is renamed
    /// for the method's whole signature and body: `T` there is the method's
    /// (ERRATA E135).
    pub(crate) fn emit_method(&mut self, method: &FnDecl) {
        // The declaration is the code being emitted while its signature is:
        // the safe level's type-path switch (sweep C2) asks for it there.
        let prev = self.body_span.replace(method.span);
        self.emit_method_at_level(method);
        self.body_span = prev;
    }

    fn emit_method_at_level(&mut self, method: &FnDecl) {
        // An override of a supertype method whose type parameter is bounded
        // by the supertype's own parameter lowers its bound as the trait does
        // (ERRATA E137).
        if let Some(class) = self.enclosing_class.clone() {
            let (lowered, originals) = self.lowered_method_generics(&class, &method.name.text, &method.generic_params);
            if !originals.is_empty() {
                let mut m = method.clone();
                m.generic_params = lowered;
                let receivers = match &method.body {
                    Some(b) => self.collect_into_receiver_spans(b, &originals),
                    None => std::collections::HashMap::new(),
                };
                let prev_params = std::mem::replace(&mut self.into_params, originals.clone());
                let prev_receivers = std::mem::replace(&mut self.into_receivers, receivers.clone());
                self.emit_method_inner(&m);
                // The twin a supertype's dispatch calls (`decls::generic_dispatch`).
                let (twin, via) = Self::via_twin(&m, &originals);
                let prev_via = std::mem::replace(&mut self.into_via, via);
                self.into_receivers = receivers;
                self.emit_method_inner(&twin);
                self.into_via = prev_via;
                self.into_params = prev_params;
                self.into_receivers = prev_receivers;
                return;
            }
        }
        self.emit_method_inner(method);
    }

    fn emit_method_inner(&mut self, method: &FnDecl) {
        let shadowing: Vec<&juxc_ast::TypeParam> = method
            .generic_params
            .iter()
            .filter(|p| !p.is_const() && self.current_type_params.contains(p.name.text.as_str()))
            .collect();
        let prev_used = std::mem::take(&mut self.param_into_used);
        if shadowing.is_empty() {
            self.emit_method_unshadowed(method);
            self.param_into_used = prev_used;
            return;
        }
        let rename: std::collections::HashMap<String, juxc_ast::TypeRef> = shadowing
            .iter()
            .map(|p| {
                let ident = juxc_ast::Ident { text: format!("{}__m", p.name.text), span: p.name.span };
                let to = juxc_ast::TypeRef {
                    name: juxc_ast::QualifiedName { segments: vec![ident], span: p.name.span },
                    generic_args: Vec::new(),
                    nullable: false,
                    array_shape: None,
                    fn_shape: None,
                    ptr_depth: 0,
                    span: p.name.span,
                };
                (p.name.text.clone(), to)
            })
            .collect();
        let mut renamed = method.clone();
        for p in &mut renamed.generic_params {
            if let Some(to) = rename.get(&p.name.text) {
                p.name.text = to.name.segments[0].text.clone();
            }
            for b in &mut p.bounds {
                *b = substitute_type_ref(b, &rename);
            }
        }
        let prev_subst = self.kind_type_subst.clone();
        self.kind_type_subst.extend(rename);
        self.emit_method_unshadowed(&renamed);
        self.kind_type_subst = prev_subst;
        self.param_into_used = prev_used;
    }

    /// Write `Into<K> + ` into the generic list just emitted, for each
    /// `<R extends K>` whose `R` the body converted into a `K` (recorded in
    /// [`crate::RustEmitter::param_into_used`], ERRATA E135). The marks
    /// are positions in that list, so they are filled last to first.
    pub(crate) fn insert_param_into_bounds(&mut self, marks: &[(String, String, usize)]) {
        let mut due: Vec<&(String, String, usize)> =
            marks.iter().filter(|(r, _, _)| self.param_into_used.contains(r)).collect();
        due.sort_by_key(|m| std::cmp::Reverse(m.2));
        for (_, k, at) in due {
            self.w.insert_at(*at, &format!("Into<{k}> + "));
        }
    }

    fn emit_method_unshadowed(&mut self, method: &FnDecl) {
        // (Migrated to Writer indent-aware API)
        // Caller (`emit_class_decl`) is at level 0; method signature
        // sits at depth 1 (inside the `impl` block), body at depth 2.
        // Walk the body once to decide on `&self` vs `&mut self`. A
        // method that contains `this.field = …` (lvalue base is `this`)
        // needs a mutable receiver in Rust. The lvalue walker we use
        // for locals also recognizes `Expr::This` as a root.
        let body = method.body.as_ref();
        // `&mut self` is needed when the body either directly
        // writes to `this.field` OR calls a `&mut self` method
        // (one in `user_mut_methods`) on a `this`-rooted receiver.
        // The second condition handles the cascade through trait
        // methods: interface methods all emit as `&mut self` now,
        // so any method that calls a trait method on `self.field`
        // propagates the mut-self requirement up.
        // Wrapper-shape classes (§CR.4.1) always take `&self`:
        // interior mutability through `Rc<RefCell<C_Inner>>` means a
        // field write doesn't need a mutable receiver. Mutation goes
        // through `self.0.borrow_mut()` inside the body instead.
        // C6: a body with a self-aliasing by-`&mut` foreign-collection
        // call (`this.m(this.field)`) lowers to a `std::mem::take`
        // write-back that ASSIGNS `self.field`, so the method genuinely
        // needs `&mut self` — fold that into the receiver decision.
        let has_self_aliasing_byref = body
            .map(|b| {
                let mut found = false;
                self.scan_block_for_self_aliasing_byref(b, &mut found);
                found
            })
            .unwrap_or(false);
        // A field written without `this.` (`n += 1;`) needs the mutable
        // receiver as much as `this.n += 1;` does.
        let instance_fields: HashSet<String> = self
            .enclosing_class
            .as_deref()
            .and_then(|c| self.lookup_class_ast_by_bare_or_fqn(c))
            .map(|decl| {
                decl.fields.iter().filter(|f| !f.is_static).map(|f| f.name.text.clone()).collect()
            })
            .unwrap_or_default();
        let param_names: HashSet<String> = method.params.iter().map(|p| p.name.text.clone()).collect();
        let needs_mut_self = !self.emitting_wrapper_class
            && !self.emitting_inline_class()
            && (has_self_aliasing_byref
                || body
                    .map(|b| {
                        body_writes_to_this(b)
                            || crate::analysis::body_writes_bare_field(b, &instance_fields, &param_names)
                            // A record's components are final (§7.6), so a
                            // call on one never needs the record itself
                            // mutable. The name-keyed mut-method set could
                            // not tell `this.inner.eval()` on an interface
                            // from a mutating `eval` elsewhere, and a `&mut
                            // self` method could not be called from the
                            // record's `&self` interface impl (gap 35).
                            || (!self.in_record_body
                                && crate::analysis::body_calls_mut_method_on_this(
                                    b,
                                    &self.user_mut_methods,
                                ))
                    })
                    .unwrap_or(false));

        // Wildcard-lift pre-pass (same rule as `emit_fn_decl`):
        // promote each `? extends T` / `? super T` / `?` in a param
        // type to a synthetic `__Wn` generic on this method with the
        // matching bound. In-scope params = the enclosing class's
        // (`current_type_params`) plus this method's own — so a wildcard
        // bounded by one (`MyList<? extends E>`) substitutes it directly.
        let mut in_scope = self.current_type_params.clone();
        in_scope.extend(crate::collect_type_param_names(&method.generic_params));
        let mut lifter = crate::analysis::WildcardLifter::new(in_scope);
        let lifted_param_tys: Vec<juxc_ast::TypeRef> = method
            .params
            .iter()
            .map(|p| {
                if crate::analysis::type_ref_has_wildcard(&p.ty) {
                    lifter.rewrite_type_ref(&p.ty)
                } else {
                    p.ty.clone()
                }
            })
            .collect();
        let mut combined_method_generics = method.generic_params.clone();
        combined_method_generics.extend(lifter.new_params.iter().cloned());

        self.w.indent_inc();
        self.w.emit_indent();
        // P2 (§P.4.2): an OBSERVABLE property's setter emits its real
        // body under `__set_X_raw` (always `pub` — binding closures in
        // other modules call it; Jux-level access stays enforced by
        // tycheck E0972), and a thin public `__set_X` gate wrapper is
        // appended after the method (E0973 bound-assignment guard).
        let p2_setter = self
            .pending_setter_observer
            .as_ref()
            .is_some_and(|o| !o.is_static)
            && method.name.text.starts_with("__set_");
        if p2_setter {
            self.w.push_str("pub ");
        } else {
            self.emit_visibility(method.visibility);
        }
        // `async T` method → `async fn`. Same rule as `emit_fn_decl`:
        // Rust's `async` keyword sits before `fn`, so we prepend it
        // when the declared return type is async.
        // An async generator returns its `Stream<T>` without awaiting (§M.2.2).
        if matches!(method.return_type, ReturnType::AsyncType(_))
            && !method.body.as_ref().is_some_and(juxc_tycheck::generators::body_yields)
        {
            self.w.push_str("async ");
        }
        // `unsafe T m()` → `unsafe fn m()` (§A.2.4 modifier).
        if method.modifiers.contains(&juxc_ast::FnModifier::Unsafe) {
            self.w.push_str("unsafe ");
        }
        self.w.push_str("fn ");
        self.w.push_str(&to_rust_ident(&method.name.text));
        if p2_setter {
            self.w.push_str("_raw");
        }
        if let Some(sfx) = self.pending_decl_suffix.take() { self.w.push_str(&sfx); }
        // Method's own generic parameters plus any synthetic wildcards.
        // `<R extends K>` records where `R: Into<K>` goes (ERRATA
        // E135); the body decides whether it is written.
        let prev_marks = self.param_into_marks.replace(Vec::new());
        if combined_method_generics.is_empty() {
            self.emit_generic_params(&method.generic_params);
        } else {
            // A METHOD's own type parameter needs `Display` when its values
            // reach a format position, exactly as a class's does (§T.2.1).
            // Without it the universal renderer falls back to `Debug` and a
            // `String` argument prints with quotes.
            // A method's own `T` in a `new T[n]` needs `Default` (§T.2.1).
            let defaulted = crate::analysis::new_array_element_params(
                &method.generic_params,
                &method.body.iter().collect::<Vec<_>>(),
                &[],
            );
            let keys = self.add_fn_key_bound_params(method);
            self.emit_generic_params_with_bounds(&combined_method_generics, &defaulted);
            self.drop_key_bound_params(&keys);
        }
        let param_into_marks = std::mem::replace(&mut self.param_into_marks, prev_marks).unwrap_or_default();
        self.w.push('(');
        // Static methods have no implicit receiver in Rust either —
        // skip the `&self` / `&mut self` slot so callers do
        // `Foo::method(args)` directly.
        let is_static = method
            .modifiers
            .iter()
            .any(|m| matches!(m, juxc_ast::FnModifier::Static));
        let mut first_param = true;
        if !is_static {
            if needs_mut_self {
                self.w.push_str("&mut self");
            } else {
                self.w.push_str("&self");
            }
            first_param = false;
        }
        // Params the body mutates in place (`xs.push(…)` on a by-value
        // collection param, reassignment) need Rust's `mut` binding —
        // same inference the `let mut` choice uses for locals.
        let mut param_muts = HashSet::new();
        if let Some(b) = &method.body {
            collect_mutated_names(b, &mut param_muts, &self.user_mut_methods);
            self.collect_mut_slot_locals(b, &mut param_muts);
        }
        // C6: foreign-collection params the body mutates lower to `&mut T`.
        // Keyed by the enclosing (bare) class — the SAME key every call
        // site uses (`m::Class::method`), so decl and call never diverge.
        let byref_idxs = self
            .enclosing_class
            .as_ref()
            .map(|cls| format!("m::{cls}::{}", method.name.text))
            .and_then(|k| self.byref_params.get(&k).cloned())
            .unwrap_or_default();
        let byref_shared = self
            .enclosing_class
            .as_ref()
            .map(|cls| format!("m::{cls}::{}", method.name.text))
            .and_then(|k| self.shared_byref_params.get(&k).cloned())
            .unwrap_or_default();
        for (i, param) in method.params.iter().enumerate() {
            if !first_param {
                self.w.push_str(", ");
            }
            first_param = false;
            let is_byref = byref_idxs.contains(&i);
            if !is_byref
                && !param.is_out
                && !param.is_shared_ref
                && param_muts.contains(&param.name.text)
            {
                self.w.push_str("mut ");
            }
            self.w.push_str(&to_rust_ident(&param.name.text));
            self.w.push_str(": ");
            if param.is_out {
                self.w.push_str("&mut "); // `out T` (§M.4) lowers to `&mut T`
            }
            if is_byref {
                // C6: foreign collection by exclusive ref; a borrowed foreign
                // object the method only reads is shared (E127).
                self.w.push_str(if byref_shared.contains(&i) { "&" } else { "&mut " });
            }
            if param.is_shared_ref {
                // `ref T` (§M.13) — shared reference to a value object.
                self.w.push_str("std::rc::Rc<crate::JuxCell<");
                self.emit_value_type_as_rust(&lifted_param_tys[i]);
                self.w.push_str(">>");
            } else {
                self.emit_value_type_as_rust(&lifted_param_tys[i]);
            }
        }
        self.w.push(')');
        match &method.return_type {
            ReturnType::Void => {}
            ReturnType::Type(t) => {
                self.w.push_str(" -> ");
                self.emit_return_type_as_rust(t);
            }
            ReturnType::AsyncType(t) => {
                // `async T` → `async fn (...) -> T`. The `async`
                // keyword was already emitted ahead of `fn`.
                self.w.push_str(" -> ");
                self.emit_return_type_as_rust(t);
            }
        }
        // A relaxed declaration's method states the `Clone + Debug` it needs
        // (gap 2, `decls::clone_bounds`); a copy of an ancestor's method reads
        // the ancestor's answer through the ancestor-to-this-class map.
        let clause = self.relaxed_where(method.span, self.relaxed_member_subst.as_ref());
        self.w.push_str(&clause);
        // A CLASS parameter `V extends K` converted in this body gets its
        // `V: Into<K>` here, on the method alone (ERRATA E135): on the
        // struct it would bind every use of the class.
        let where_mark = self.w.mark();
        let where_open = clause.contains("where");
        let method_own: HashSet<&str> = method.generic_params.iter().map(|g| g.name.text.as_str()).collect();
        let class_param_into: Vec<(String, String)> = self
            .type_param_bounds
            .iter()
            .filter(|(r, _)| self.current_type_params.contains(r.as_str()) && !method_own.contains(r.as_str()))
            .flat_map(|(r, bounds)| {
                bounds
                    .iter()
                    .filter(|b| b.generic_args.is_empty() && b.name.segments.len() == 1)
                    .map(|b| b.name.segments[0].text.clone())
                    .filter(|k| self.current_type_params.contains(k.as_str()) && !method_own.contains(k.as_str()))
                    .map(|k| (r.clone(), k))
                    .collect::<Vec<_>>()
            })
            .collect();
        self.w.push_str(" {\n");
        // Body sits at depth 2 — push one more level so
        // `emit_fn_body_at` sees the writer at the body depth.
        self.w.indent_inc();
        // §P setter observer bracket: capture the property's value
        // BEFORE the setter body runs. The matching post-body fire is
        // emitted after the body below. An early `return` in a custom
        // setter body skips the fire (W0973 semantics).
        let setter_observer = self.pending_setter_observer.take();
        if let Some(obs) = &setter_observer {
            let (prop, dependents) = (&obs.prop, &obs.dependents);
            // Static setters read through the associated getter; the
            // class-scoped storage has no `self`.
            let recv = if obs.is_static { "Self::" } else { "self." };
            self.w.line(&format!("let __jux_old = {recv}{getter}();", getter = to_rust_ident(prop)));
            // §P.1.5: pre-capture every dependent COMPUTED property's
            // value so the post-body bracket can fire on change.
            for (c, _) in dependents {
                self.w
                    .line(&format!("let __jux_cold_{c} = {recv}{getter}();", getter = to_rust_ident(c)));
            }
        }
        if let Some(body) = body {
            // Static methods have no `self` — leave `this_alias`
            // unset so an accidental `this` in the body produces a
            // visible Rust error (tycheck E0425 catches it first,
            // but defense-in-depth).
            if !is_static {
                self.this_alias = Some("self".to_string());
            }
            let mut muts = HashSet::new();
            collect_mutated_names(body, &mut muts, &self.user_mut_methods);
            self.collect_mut_slot_locals(body, &mut muts);
            self.mutated_in_fn = muts;
            // Seed nullable-locals from this method's params so
            // value-consuming sites in the body know which paths
            // are already `Option<T>` shape. Reset first to drop
            // any leftover entries from a previous fn's body.
            self.nullable_locals.clear();
            for p in &method.params {
                if p.ty.nullable {
                    self.nullable_locals.insert(p.name.text.clone());
                }
            }
            // `ref` bindings (§M.13): reset per method, seeded from
            // `ref` params.
            self.ref_locals.clear();
            // `weak` params (§M.14.3): reset per method, mapped to target class.
            self.weak_params.clear();
            for p in &method.params {
                if p.is_shared_ref {
                    self.ref_locals.insert(p.name.text.clone());
                }
                if p.is_weak {
                    let cls = p.ty.name.segments.last().map_or("", |s| s.text.as_str());
                    self.weak_params.insert(p.name.text.clone(), cls.to_string());
                }
            }
            // Raw-pointer params (§L.6): reset + seed for the `p == null` peephole.
            self.seed_pointer_params(&method.params);
            // Record this method's parameter names so the implicit-`this`
            // rewrite (bare instance-field → `this.field`) doesn't fire for a
            // parameter that shadows a field.
            self.current_fn_params = method.params.iter().map(|p| p.name.text.clone()).collect();
            let saved = self.current_return_type.take();
            self.current_return_type = Some(method.return_type.clone());
            // Method-level generic params extend the class-level sets
            // for this body (`T pick<int K>()` / `<U> U map(…)`).
            let prev_const_ints = self.const_int_params.clone();
            self.const_int_params
                .extend(crate::collect_const_int_params(&method.generic_params));
            let prev_type_params = self.current_type_params.clone();
            self.current_type_params
                .extend(crate::collect_type_param_names(&method.generic_params));
            // Their bounds too (an operator reached through one, §7.14.6).
            let prev_type_param_bounds = self.type_param_bounds.clone();
            self.type_param_bounds
                .extend(crate::collect_type_param_bounds(&method.generic_params));
            // A bound lowered to `Into<C>` still reaches C's members in the
            // body, through the converted receiver.
            for (p, b) in self.into_params.clone() {
                self.type_param_bounds.insert(p, vec![b]);
            }
            // `out` params (§M.4): in scope for the body so reads/writes deref.
            let prev_out = std::mem::replace(
                &mut self.out_params,
                method
                    .params
                    .iter()
                    .filter(|p| p.is_out)
                    .map(|p| p.name.text.clone())
                    .collect(),
            );
            // C6: register `&mut T` foreign-collection params for the body.
            let prev_byref = std::mem::replace(
                &mut self.byref_param_names,
                method
                    .params
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| byref_idxs.contains(i))
                    .map(|(_, p)| p.name.text.clone())
                    .collect(),
            );
            // First-use trigger for `static { }` blocks (§S.4.1): a static
            // method call is an observable use. (Instance methods aren't —
            // constructing the receiver already triggered init.)
            if is_static {
                self.emit_static_init_trigger();
            }
            // An inherited body names its ancestor's type params; read them
            // in this class's vocabulary (ERRATA E135).
            let body_subst = self.inherited_body_subst.take().filter(|m| !m.is_empty());
            let prev_kind_subst = body_subst.map(|m| {
                let prev = self.kind_type_subst.clone();
                // A shadowing rename (`emit_method`) already in the map wins.
                for (k, v) in m {
                    self.kind_type_subst.entry(k).or_insert(v);
                }
                prev
            });
            self.emit_fn_body_at(body, &method.return_type);
            if let Some(prev) = prev_kind_subst {
                self.kind_type_subst = prev;
            }
            let class_into: Vec<String> = class_param_into
                .iter()
                .filter(|(r, _)| self.param_into_used.contains(r))
                .map(|(r, k)| format!("{}: Into<{}>", to_rust_ident(r), to_rust_ident(k)))
                .collect();
            if !class_into.is_empty() {
                let joined = class_into.join(", ");
                let text = if where_open { format!(", {joined}") } else { format!(" where {joined}") };
                self.w.insert_at(where_mark, &text);
            }
            self.insert_param_into_bounds(&param_into_marks);
            self.byref_param_names = prev_byref;
            self.out_params = prev_out;
            self.const_int_params = prev_const_ints;
            self.current_type_params = prev_type_params;
            self.type_param_bounds = prev_type_param_bounds;
            self.current_return_type = saved;
            self.current_fn_params.clear();
            self.this_alias = None;
            // §P setter observer fire — after the body, before the
            // close. Comparable property types fire only on an actual
            // value change; user-class types (no `PartialEq` on the
            // wrapper) fire on every completed set.
            if let Some(obs) = &setter_observer {
                let (prop, comparable, dependents) = (&obs.prop, &obs.comparable, &obs.dependents);
                let recv = if obs.is_static { "Self::" } else { "self." };
                self.w.line(&format!("let __jux_now = {recv}{getter}();", getter = to_rust_ident(prop)));
                if *comparable {
                    // §P.3.6 re-entrant sets: an observer may set this
                    // same property — the nested set COMMITS its value
                    // but its firing pass is a no-op (the observer
                    // list is detached during the pass). Detect the
                    // change after each pass and fire the next
                    // transition, looping until quiescent. Every
                    // distinct transition fires exactly once, in
                    // order (JavaFX-equivalent).
                    self.w.line(&format!(
                        "if __jux_old != __jux_now {{ {recv}__obs_{prop}_fire(&__jux_old, &__jux_now); }}"
                    ));
                    self.w.line("let mut __jux_prev = __jux_now;");
                    self.w.line("loop {");
                    self.w.indent_inc();
                    self.w.line(&format!("let __jux_cur = {recv}{getter}();", getter = to_rust_ident(prop)));
                    self.w.line("if __jux_cur == __jux_prev { break; }");
                    self.w.line(&format!(
                        "{recv}__obs_{prop}_fire(&__jux_prev, &__jux_cur);"
                    ));
                    self.w.line("__jux_prev = __jux_cur;");
                    self.w.indent_dec();
                    self.w.line("}");
                } else {
                    // Non-comparable property types can't detect the
                    // nested change, so they keep the single-pass fire.
                    self.w
                        .line(&format!("{recv}__obs_{prop}_fire(&__jux_old, &__jux_now);"));
                }
                // §P.1.5: recompute each dependent COMPUTED property
                // (after the quiescence loop, so the final value is
                // read) and fire its observers. Comparable computed
                // types fire only on a real change; non-comparable
                // ones fire whenever the driving setter completed.
                for (c, c_comparable) in dependents {
                    self.w.line(&format!("let __jux_cnow_{c} = {recv}{getter}();", getter = to_rust_ident(c)));
                    if *c_comparable {
                        self.w.line(&format!(
                            "if __jux_cold_{c} != __jux_cnow_{c} {{ {recv}__obs_{c}_fire(&__jux_cold_{c}, &__jux_cnow_{c}); }}"
                        ));
                    } else {
                        self.w.line(&format!(
                            "{recv}__obs_{c}_fire(&__jux_cold_{c}, &__jux_cnow_{c});"
                        ));
                    }
                }
            }
        } else {
            // Abstract method — no Jux body. Emit `unimplemented!()`
            // so the Rust compiler accepts the function and any
            // accidental call against the base class itself panics
            // clearly. Subclass overrides shadow this body via Rust's
            // inherent-method-shadowing-via-Deref behavior.
            self.w.emit_indent();
            self.w.push_str("unimplemented!(\"abstract method ");
            self.w.push_str(&to_rust_ident(&method.name.text));
        if let Some(sfx) = self.pending_decl_suffix.take() { self.w.push_str(&sfx); }
            self.w.push_str("\")\n");
        }
        self.w.indent_dec();
        self.w.line("}");
        self.w.newline();
        // P2 gate wrapper (§P.4.2): every existing call site reaches
        // the property through `__set_X`, which now refuses a direct
        // assignment while a binding drives the property — an
        // `IllegalStateException` in debug builds (E0973). The binding
        // machinery writes through `__set_X_raw` above.
        if let Some((prop, depth)) = setter_observer
            .as_ref()
            .filter(|o| !o.is_static)
            .map(|o| (&o.prop, &o.parent_depth))
        {
            if let Some(p0) = method.params.first() {
                let mark = self.w.len();
                self.emit_value_type_as_rust(&p0.ty);
                let vt = self.w.split_off_from(mark);
                // The bind slot lives on the DECLARING class's slice —
                // `depth` `__parent` hops up for an inherited setter copy.
                let h = "__parent.".repeat(*depth);
                self.w
                    .line(&format!("pub fn __set_{prop}(&self, value: {vt}) {{"));
                self.w.indent_inc();
                // Only ONE-WAY bindings refuse direct sets — both
                // sides of a bidirectional binding stay settable
                // (JavaFX semantics; the third slot flag records it).
                self.w.line(&format!(
                    "if cfg!(debug_assertions) && matches!(&self.0.borrow().{h}__bind_{prop}, Some((_, _, false))) {{"
                ));
                self.w.indent_inc();
                self.w.line(&format!(
                    "std::panic::panic_any(crate::jux::std::exceptions::IllegalStateException::new(\"E0973: property `{prop}` is bound - direct assignment is not allowed while a binding drives it; unbind() first\".to_string()));"
                ));
                self.w.indent_dec();
                self.w.line("}");
                self.w.line(&format!("self.__set_{prop}_raw(value);"));
                self.w.indent_dec();
                self.w.line("}");
                self.w.newline();
            }
        }
        self.w.indent_dec();
    }
}

/// Walk `ty` and substitute any name in `subst` with its
/// replacement TypeRef. The substitution is structural — generic
/// args, array element, and fn-shape param/return types all
/// recurse. Used by `emit_class_trait_impls` to propagate the
/// class's `implements Box<int>` choice down to the trait
/// method's `T` references so the emitted Rust doesn't dangle a
/// free `T` inside the impl scope.
/// True iff `ty` (or any of its nested generic args / array element /
/// fn-shape param/return types) names any identifier in `names`.
/// Used to gate mutable-static emission on generic classes — a
/// static whose type mentions the class's `T` can't lift to module
/// scope since `T` isn't in scope there.
fn type_ref_mentions_any(
    ty: &juxc_ast::TypeRef,
    names: &std::collections::HashSet<&str>,
) -> bool {
    if ty.name.segments.len() == 1
        && names.contains(ty.name.segments[0].text.as_str())
    {
        return true;
    }
    for arg in &ty.generic_args {
        if let Some(t) = arg.as_type() {
            if type_ref_mentions_any(t, names) {
                return true;
            }
        }
    }
    if let Some(fn_shape) = &ty.fn_shape {
        for p in &fn_shape.params {
            if type_ref_mentions_any(p, names) {
                return true;
            }
        }
        if type_ref_mentions_any(&fn_shape.return_type, names) {
            return true;
        }
    }
    false
}

/// Clone a method declaration with its **signature types** rewritten
/// through `subst` (a `parent-type-param → concrete-type` map). Used by
/// the wrapper inherited-method inlining pass so a generic parent's
/// `name(&self) -> T` lowers as `-> isize` when copied into a child that
/// bound `T` to `int` via `extends Container<int>`.
///
/// Only the return type and parameter types are substituted — the body
/// is left verbatim. The body's `this.field` reads resolve through the
/// `__parent`-walk + field-type lookup (which already monomorphizes the
/// field's declared type), and value expressions inside it are emitted
/// by the regular expression walkers, so a textual type-param rewrite of
/// the body isn't needed for the signature to type-check.
///
/// A method that declares its OWN generic params shadowing a parent
/// param keeps them: those names are dropped from the effective subst so
/// the method-local parameter isn't accidentally replaced.
/// A method's type parameters with every bound that names one of `outer` (the
/// parameters of the interface declaring the method) rewritten to `Into<K>`:
/// `<V extends K>` in `interface Store<K>` is `V: Into<K>` (Type system §T.4.6
/// rule 4, "every `V` is usable wherever a `K` is expected"; ERRATA
/// E135). An implementing class forwards to the trait's method with `K`
/// replaced by its own argument, so the trait states the conversion outright
/// rather than only when its default body needs it.
pub(crate) fn bounds_into_outer_params(
    params: &[juxc_ast::TypeParam],
    outer: &[String],
) -> Vec<juxc_ast::TypeParam> {
    params
        .iter()
        .map(|p| {
            let mut p = p.clone();
            for b in &mut p.bounds {
                let names_outer = b.generic_args.is_empty()
                    && b.name.segments.len() == 1
                    && b.array_shape.is_none()
                    && !b.nullable
                    && outer.iter().any(|o| *o == b.name.segments[0].text);
                if names_outer {
                    let span = b.span;
                    let ident = juxc_ast::Ident { text: "Into".to_string(), span };
                    *b = juxc_ast::TypeRef {
                        name: juxc_ast::QualifiedName { segments: vec![ident], span },
                        generic_args: vec![juxc_ast::GenericArg::Type(b.clone())],
                        nullable: false,
                        array_shape: None,
                        fn_shape: None,
                        ptr_depth: 0,
                        span,
                    };
                }
            }
            p
        })
        .collect()
}

fn substitute_fn_signature(
    m: &juxc_ast::FnDecl,
    subst: &std::collections::HashMap<String, juxc_ast::TypeRef>,
) -> juxc_ast::FnDecl {
    // Drop any subst entry shadowed by the method's own type params.
    let effective: std::collections::HashMap<String, juxc_ast::TypeRef> = if m
        .generic_params
        .is_empty()
    {
        subst.clone()
    } else {
        let shadow: std::collections::HashSet<&str> = m
            .generic_params
            .iter()
            .map(|p| p.name.text.as_str())
            .collect();
        subst
            .iter()
            .filter(|(k, _)| !shadow.contains(k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    let return_type = match &m.return_type {
        juxc_ast::ReturnType::Void => juxc_ast::ReturnType::Void,
        juxc_ast::ReturnType::Type(t) => {
            juxc_ast::ReturnType::Type(substitute_type_ref(t, &effective))
        }
        juxc_ast::ReturnType::AsyncType(t) => {
            juxc_ast::ReturnType::AsyncType(substitute_type_ref(t, &effective))
        }
    };
    let params = m
        .params
        .iter()
        .map(|p| juxc_ast::Param {
            annotations: Vec::new(),
            name: p.name.clone(),
            ty: substitute_type_ref(&p.ty, &effective),
            is_final: p.is_final,
            final_kw: juxc_ast::FinalKw::None,
            final_span: None,
            is_ref: p.is_ref,
            is_mut_ref: p.is_mut_ref,
            default: p.default.clone(),
            is_varargs: p.is_varargs,
            is_out: p.is_out,
            is_shared_ref: p.is_shared_ref,
            is_weak: p.is_weak,
            span: p.span,
        })
        .collect();
    juxc_ast::FnDecl {
        annotations: m.annotations.clone(),
        visibility: m.visibility,
        modifiers: m.modifiers.clone(),
        return_type,
        name: m.name.clone(),
        generic_params: m.generic_params.clone(),
        params,
        throws: m.throws.clone(),
        wheres: m.wheres.clone(),
        body: m.body.clone(),
        is_property: m.is_property,
        is_c_variadic: false,
        span: m.span,
    }
}

/// Substitute generic type parameters inside a [`TypeRef`] using `subst`
/// (param name -> replacement type), recursing through generic args, array,
/// and nullable shapes. A bare single-segment name present in the table is
/// replaced wholesale; everything else is rebuilt with its sub-terms
/// substituted. Used to specialize a generic method/interface signature with a
/// concrete or inferred instantiation (e.g. `Container<T>::peek -> T` becomes
/// `peek -> K` when emitting the `ContainerKind<K>` marker-trait impl).
pub(crate) fn substitute_type_ref(
    ty: &juxc_ast::TypeRef,
    subst: &std::collections::HashMap<String, juxc_ast::TypeRef>,
) -> juxc_ast::TypeRef {
    // Single-segment names with no generic args or shape: bare
    // type-parameter reference. Look it up in the table and
    // return the replacement directly — but preserve the
    // outer ty's `nullable` flag so `T?` becomes `Replacement?`,
    // not just `Replacement`.
    if ty.fn_shape.is_none()
        && ty.array_shape.is_none()
        && ty.generic_args.is_empty()
        && ty.name.segments.len() == 1
    {
        let key = &ty.name.segments[0].text;
        if let Some(replacement) = subst.get(key) {
            let mut out = replacement.clone();
            if ty.nullable {
                out.nullable = true;
            }
            return out;
        }
    }
    // Recurse into composite shapes. Generic-arg wildcards keep
    // their original shape; only the `Type(...)` variant carries a
    // TypeRef that can be substituted.
    let generic_args: Vec<juxc_ast::GenericArg> = ty
        .generic_args
        .iter()
        .map(|a| match a {
            juxc_ast::GenericArg::Type(t) => {
                juxc_ast::GenericArg::Type(substitute_type_ref(t, subst))
            }
            // A wildcard's bound can name a substitutable param too — e.g.
            // `Sink<? super K>` with `K ↦ User` becomes `Sink<? super User>`.
            // Without this, the wildcard kept its original `K` and a call-site
            // coercion lowered it to a dangling `dyn K` (gap 5).
            juxc_ast::GenericArg::Wildcard(w) => {
                let bound = w.bound.as_ref().map(|b| match b {
                    juxc_ast::WildcardBound::Extends(t) => {
                        juxc_ast::WildcardBound::Extends(substitute_type_ref(t, subst))
                    }
                    juxc_ast::WildcardBound::Super(t) => {
                        juxc_ast::WildcardBound::Super(substitute_type_ref(t, subst))
                    }
                });
                juxc_ast::GenericArg::Wildcard(juxc_ast::WildcardArg {
                    bound,
                    span: w.span,
                })
            }
        })
        .collect();
    let fn_shape = ty.fn_shape.as_ref().map(|fs| {
        Box::new(juxc_ast::FnTypeShape {
            params: fs
                .params
                .iter()
                .map(|p| substitute_type_ref(p, subst))
                .collect(),
            return_type: substitute_type_ref(&fs.return_type, subst),
            is_async: fs.is_async,
            throws: fs.throws.clone(),
            is_pointer: fs.is_pointer,
        })
    });
    juxc_ast::TypeRef {
        name: ty.name.clone(),
        generic_args,
        nullable: ty.nullable,
        array_shape: ty.array_shape.clone(),
        fn_shape,
        ptr_depth: ty.ptr_depth,
        span: ty.span,
    }
}

/// Whether a sealed class is lowered to a **Rust enum** of its permitted
/// subclasses. Always `false`, and the language has no other answer.
///
/// A sealed base is a base class like any other: it takes the `Rc<dyn …Kind>`
/// polymorphic-base representation whether or not it has state, because a Jux
/// class is a shared reference (§CR.4.1, §CR.5.6, ERRATA E101). The enum form
/// this predicate once selected gave a stateless sealed hierarchy VALUE
/// semantics, so an alias did not see a mutation, a subclass would not go into
/// a `Vec<Base>`, and the enum's `&self` match dispatcher could not reach a
/// `&mut self` override. All of that lowering is deleted.
///
/// The package part of a fully-qualified name -- everything before the last
/// dot, or the empty string for a bare name.
fn package_of(fqn: &str) -> String {
    match fqn.rfind('.') {
        Some(i) => fqn[..i].to_string(),
        None => String::new(),
    }
}

/// Whether a value of type `t` holds a closure (`Rc<dyn Fn(…)>`) anywhere:
/// the type itself, an `observer<T>` (§P.2, the same closure shape), or a
/// type argument of a collection (`Vec<(T) -> void> listeners`). A closure
/// has no `Debug`, so a class with such a field cannot derive it and gets
/// the name-printing impl instead.
pub(crate) fn type_holds_closure(t: &juxc_ast::TypeRef) -> bool {
    t.closure_shape().is_some()
        || (t.fn_shape.is_none() && t.name.segments.len() == 1 && t.name.segments[0].text == "observer")
        || t.generic_args.iter().any(|a| match a {
            juxc_ast::GenericArg::Type(inner) => type_holds_closure(inner),
            juxc_ast::GenericArg::Wildcard(_) => false,
        })
}

/// The instance fields of a class in the order its struct lists them:
/// declaration order, or reversed when [`RustEmitter::fields_drop_in_reverse`]
/// says the drop order is observable (§S.5.2).
fn field_drop_order(fields: &[juxc_ast::FieldDecl], reverse: bool) -> Vec<&juxc_ast::FieldDecl> {
    let mut out: Vec<&juxc_ast::FieldDecl> = fields.iter().collect();
    if reverse {
        out.reverse();
    }
    out
}

/// Whether a static's initializer is a call (`f()`, `T.make()`, `new T(..)`,
/// `f()!!`, `(T) f()`): code a Rust `const` item cannot run.
fn initializer_is_call(init: &juxc_ast::Expr) -> bool {
    match init {
        juxc_ast::Expr::Call(_) | juxc_ast::Expr::NewObject(_) => true,
        juxc_ast::Expr::NotNullAssert(inner, _) => initializer_is_call(inner),
        juxc_ast::Expr::Cast(c) => initializer_is_call(&c.value),
        _ => false,
    }
}
