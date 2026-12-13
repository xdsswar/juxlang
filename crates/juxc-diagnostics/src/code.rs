//! Stable E-codes for the Jux compiler.
//!
//! Adding a code here is a spec change — allocate the number in
//! `JUX-DIAGNOSTICS-ADDENDUM.md` §D.4 **first**, then expose it here. The
//! `as u16` representation is stable; tooling depends on it.

/// A stable diagnostic identifier. Codes are documented in
/// `JUX-DIAGNOSTICS-ADDENDUM.md` §D.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
#[allow(non_camel_case_types)]
pub enum Code {
    // ---- Lexical (E0100–E0199) ----
    /// E0100 — Invalid character in source.
    E0100_InvalidCharacter,
    /// E0101 — Unterminated string literal.
    E0101_UnterminatedString,
    /// E0102 — Invalid digit separator placement.
    E0102_BadDigitSeparator,
    /// E0150 -- A malformed `@cfg(...)` / `if cfg(...)` predicate: an unknown
    /// key or flag, a value that is not a literal, or `all` / `any` / `not`
    /// used with the wrong shape (JUX-LANG-V1 11.2, grammar A.2.10).
    E0150_InvalidCfgPredicate,

    // ---- Syntax (E0200–E0299) ----
    /// E0200 — Unexpected token.
    E0200_UnexpectedToken,
    /// E0201 — **Expression, type or block nested past the parser's depth
    /// limit.** The parser is recursive descent, so nesting depth in the source
    /// becomes stack depth in the compiler; without a bound, input like ten
    /// thousand nested parentheses overflows the stack and the process dies
    /// with no diagnostic at all. A hand-written program never comes close to
    /// the limit, so hitting this means either generated source or a mistake --
    /// either way a reported error beats a crash.
    E0201_NestingTooDeep,
    /// E0202 — **A numeric literal too large for the type it is written
    /// as.** Integer literals are stored as `i64`, so a decimal literal
    /// above `9223372036854775807` (or below `-9223372036854775808`) has no
    /// value to carry. It used to silently become `0`, which compiled and
    /// ran and printed the wrong number.
    ///
    /// `-9223372036854775808` is legal: the sign is folded into the literal
    /// the way Java's §3.10.1 does it, so the magnitude `9223372036854775808`
    /// is in range exactly when it is negated.
    E0202_NumericLiteralOutOfRange,
    /// E0203 — A keyword the language reserves, and the spec documents, that
    /// this phase does not implement. Two sites raise it: the `move`
    /// call-site operator and the `volatile` field modifier. (`yield` and
    /// `annotation` were once here too; both have productions now, and a
    /// `yield` outside a generator is `E0990`.)
    ///
    /// Reserving a word without recognizing it is the worst of both: the
    /// program cannot use the name as an identifier AND the error blames
    /// whatever the parser tripped over next. This code says the true thing
    /// once, and the parser then skips the construct so nothing cascades.
    E0203_ReservedNotImplemented,
    /// E0204 -- a Jux keyword written as the name of a parameter or a local
    /// variable (`int f(int type)`, `int record = 1;`).
    ///
    /// Every keyword of Grammar A.1.3 is reserved, so a binding cannot be
    /// called `type`, `record`, `sealed`, `yield` or `ref`. Rename it
    /// (`kind`, `typeName`, `rec`). Later uses of the name are read as the
    /// name, so the one mistake is reported once.
    ///
    /// Before gap 35 the declaration parsed and every use of it cascaded into
    /// unrelated parse errors.
    E0204_KeywordAsBindingName,
    /// E0205 -- an anonymous struct written wrongly
    /// (`JUX-ANONYMOUS-STRUCTS.md`): no fields (`{}` is an empty block), a
    /// field named twice, `var` without a value or with a value whose type
    /// cannot be read from it alone, a field whose type has no default left
    /// without a value, or a field type an anonymous struct cannot hold yet.
    E0205_AnonymousStruct,

    /// E0210 — `super(...)` or `this(...)` not first statement.
    E0210_ConstructorCallNotFirst,
    /// E0144: A **colon type annotation** on a local, `var x: int = 5;`.
    /// Jux writes the type first, the Java way (JUX-LANG-V1 §5.6): the
    /// declaration is `int x = 5;` or `var x = 5;`. One diagnostic, and the
    /// parser reads on as if the annotation were absent, so nothing cascades.
    E0144_ColonTypeAnnotation,
    /// E0262: An **expression body on a `void` function**:
    /// `void log(String s) = print(s);`. The `= expression;` form is
    /// shorthand for `{ return expression; }` (Grammar §A.2.4), so it only
    /// fits a function that returns a value; a `void` one takes a block.
    E0262_ExpressionBodyOnVoid,
    /// E0263: A constructor **declared as `new(...)`**. JUX-LANG-V1 §7.3
    /// declares a constructor with its class name, the Java way, and keeps
    /// `new` for the call site (`new User("Alice")`). The declaration is read
    /// as the constructor anyway, so nothing else in the class cascades.
    E0263_NewConstructorForm,
    /// E0241: A **label that doesn't fit its jump**: `break name;` or
    /// `continue name;` naming no enclosing labeled statement, or `continue`
    /// aimed at a labeled block, which has no next iteration (Grammar §A.2.8).
    E0241_LabelMismatch,
    /// E0271: A **refutable pattern in a declaration**: `var Pt(x, y) = s;`
    /// where `s` might not be a `Pt` (a supertype, or nullable). A declaration
    /// has no other branch to take when the pattern fails, so the pattern
    /// must always match (Grammar §A.3); test first with `switch` or `=>`.
    E0271_RefutableDestructuring,
    /// E0211 — Constructor missing required `super(...)` call.
    E0211_MissingSuperCall,

    // ---- Resolution (E0300–E0399) ----
    /// E0301 — Name not found in scope.
    E0301_NameNotFound,
    /// E0302 — A file `import`s a type from its **own package**. Types in the
    /// same package are mutually visible without an import (Java semantics), so
    /// a same-package import is redundant — and the backend would emit a `use`
    /// that collides with the type's own definition in the emitted module. Drop
    /// the import; refer to the sibling type by its bare name.
    E0302_SamePackageImport,
    /// E0304 — A `var` or typed-local declaration uses a name
    /// already bound in the **same** lexical scope. Per
    /// `JUX-DIAGNOSTICS-ADDENDUM.md` §D.4 / `JUX-LANG-V1.md` §6.1,
    /// re-declaring a name in the same block silently shadows in
    /// many languages but bites users; Jux forbids it. Outer-scope
    /// shadowing (a new scope re-using a name) is still allowed —
    /// only same-scope collisions fire this code.
    E0304_DuplicateLocalDeclaration,
    /// E0306 -- a struct value written by field names (`{ x: 1, y: 2 }`)
    /// where nothing says which type it is: give the place a type (a typed
    /// local, a parameter, a return type) or write the struct in full form
    /// (`{ int x = 1, int y = 2 }`) (`JUX-ANONYMOUS-STRUCTS.md` §8).
    E0306_StructValueNeedsType,
    /// E0303 — **Multiple resolution candidates for a name** — in practice, two
    /// `import` declarations in the same file bind the same simple name to
    /// DIFFERENT fully-qualified types (`import a.Foo; import b.Foo;`). Each
    /// package may declare its own `Foo`, but a bare `Foo` would then be
    /// ambiguous, so the second import silently shadowing the first is
    /// forbidden — give one an `as` alias (`import b.Foo as BFoo;`) or refer to
    /// it by its fully-qualified name.
    E0303_ConflictingImport,
    /// E0305 — A user declaration uses a name that is a **Rust reserved word**.
    /// Jux lowers to Rust source, so a Jux identifier equal to a Rust keyword
    /// (`fn`, `impl`, `let`, `loop`, `match`, `mut`, `use`, `where`, …) cannot
    /// survive lowering without `r#` escaping and would otherwise collide in the
    /// emitted Rust. Rather than leak a cryptic `rustc` error, Jux rejects the
    /// name at resolution and asks the user to rename it. (Foreign `.jux.d`
    /// stubs are exempt — a Rust API member named like a keyword is surfaced
    /// verbatim and `r#`-escaped by the backend.)
    E0305_RustKeywordIdentifier,
    /// E0308: A **dependency cycle between modules**: `jux.toml` packages
    /// whose `[dependencies]` lead back to themselves. Each module builds as
    /// its own library after the modules it depends on (§B.4.6), so a circle
    /// has no first module to build. Imports between packages INSIDE one
    /// module may be cyclic, as in Java (ERRATA E41).
    E0308_ModuleDependencyCycle,
    /// E0320 — Entry file has both top-level statements and a `main` function.
    E0320_AmbiguousEntryPoint,
    /// E0326 — A class member named `main` with an entry-shaped signature is
    /// not `static`. Per `JUX-ENTRY-POINTS-ADDENDUM.md` §E.1.2.2, a `main`
    /// inside a class must be `static` (it has no receiver — the runtime can't
    /// construct an instance to call it on). A non-static `main` is an ordinary
    /// method, not an entry point; the spec makes the likely mistake an error.
    E0326_ClassMainNotStatic,
    /// E0327 — A program built as a binary has no entry point: no free
    /// `main`, no class `static main`, no `@entry` function and no top-level
    /// statements (an empty file, or one holding only declarations).
    ///
    /// Entry Points §E.1 gives every binary exactly one entry; with none there
    /// is nothing to run. Declare `void main() { ... }`, write the program's
    /// statements at the top level of the entry file, or mark a function
    /// `@entry`.
    ///
    /// Raised when the build finds no entry, since the same file is a fine
    /// member of a library; before gap 35 it was an internal compiler error.
    E0327_NoEntryPoint,
    /// E0323 — `main`'s signature does not match any accepted form.
    ///
    /// Per `JUX-ENTRY-POINTS-ADDENDUM.md` §E.1.2 the accepted forms are
    /// `void main()`, `void main(String[])`, `int main()`, and
    /// `int main(String[])`, each optionally with a `throws` clause.
    E0323_MainSignatureMismatch,
    /// E0321 — More than one function in the binary carries `@entry`.
    ///
    /// Per `JUX-ENTRY-POINTS-ADDENDUM.md` §E.2 exactly one function per
    /// emitted binary may carry the annotation, and §E.2.3's paired entry
    /// symbols (`init_module` / `cleanup_module`, `DllMain`) need a crate type
    /// this milestone does not emit. The check spans every unit compiled into
    /// the binary, because a second `@entry` in another file leaves the same
    /// two candidates and no way to choose.
    E0321_DuplicateEntryAnnotation,
    /// E0322 — `@entry(convention = "...")` names a convention the target does
    /// not support.
    ///
    /// Per `JUX-ENTRY-POINTS-ADDENDUM.md` §E.2.2 that is the code for a
    /// convention a target rejects. The compiler emits no convention attribute
    /// yet, so today every convention but `c` lands here. Rejecting beats
    /// warning and emitting the C convention anyway: the loader would call the
    /// function with the wrong register and stack discipline, which no
    /// diagnostic ever reports.
    E0322_EntryConventionUnsupported,
    /// E0324 — A declaration carrying `@entry` cannot serve as the entry point.
    ///
    /// Per `JUX-ENTRY-POINTS-ADDENDUM.md` §E.2 the accepted signatures are
    /// exactly §E.1.2's set for `main`, and the annotation belongs on a free
    /// function. A signature outside the set (the C-style
    /// `(int argc, String[] argv)` pair included) and an `@entry` on a class
    /// method both land here, rather than being ignored: an annotation the
    /// compiler drops is how a program ends up with no entry point and no
    /// diagnostic saying so.
    E0324_EntryNotEntryShaped,

    // ---- Type checking (E0400–E0499) ----
    /// E0400 — A top-level name (class, record, enum, interface, or
    /// function) is declared more than once in the same compilation
    /// unit. Per the language's single-namespace rule for top-level
    /// declarations, two `class Foo` declarations conflict.
    E0400_DuplicateDeclaration,
    /// E0401 — A class field is declared more than once in the same
    /// class body. Same name → conflict.
    E0401_DuplicateField,
    /// E0402 — A class method is declared more than once in the same
    /// class body. (Overloads will lift this restriction once method-
    /// overload resolution lands; today same-name methods conflict.)
    E0402_DuplicateMethod,
    /// E0403 — An enum variant is declared more than once in the same
    /// enum body.
    E0403_DuplicateVariant,
    /// E0410 — General type-mismatch error. Used for assignments, returns,
    /// and call arguments. The single code covers three usage sites; the
    /// `message` text distinguishes (e.g. "expected X, found Y", "cannot
    /// assign T to U", "expected return value of type X").
    E0410_TypeMismatch,
    /// E0411 — A function, method, or constructor was called with the
    /// wrong number of positional arguments.
    E0411_WrongArgCount,
    /// E0412 — `obj.field` where `field` doesn't exist on the receiver's
    /// class/record (walking the inheritance chain).
    E0412_UnresolvedField,
    /// E0413 — `obj.method(...)` where `method` doesn't exist on the
    /// receiver's class (walking the inheritance chain), or `new T(...)`
    /// where no class/record `T` is in scope.
    E0413_UnresolvedMethod,
    /// E0414 — Access to a `private` member from outside the
    /// declaring class. Fires on field reads/writes, method calls,
    /// and `new T(...)` against a private constructor.
    E0414_PrivateAccess,
    /// E0415 — Access to a `protected` member from outside the
    /// declaring class's extends-chain. Subclasses (transitive) of
    /// the declaring class may use the member; unrelated code can't.
    E0415_ProtectedAccess,
    /// E0416 — Access to a package-private (default-visibility) or
    /// `internal` member from outside the declaring class's package
    /// (Phase 1 packages = compilation units). Mirrors Java's
    /// default visibility scoped to the same package.
    E0416_PackagePrivateAccess,
    /// E0417 — A bare type name in a signature position (parameter,
    /// return, or field type) doesn't resolve to any known type: not a
    /// primitive, not `String`, not an in-scope generic parameter, not a
    /// user/stdlib class/record/enum/interface, and not a builtin. The
    /// classic case is an override that writes the *interface's* type-
    /// parameter name (`void test(T t)`) instead of the concrete argument
    /// it was bound to by `implements Holder<Object>` (`void test(Object
    /// t)`). Without this, the unknown name leaks straight into the
    /// emitted Rust and surfaces as a much less helpful rustc `E0412
    /// cannot find type`.
    E0417_UnknownType,
    /// E0418 — A field, property or method reached through a receiver typed
    /// `T?` that no null test has narrowed (`cur.v` on an `N? cur`). The
    /// value may be null, and the member belongs to the `T` inside: narrow
    /// it, use `?.`, or assert it with `!!` (LANG-V1 §7.10). Without this
    /// the access reached rustc as a method or field lookup on `Option<T>`.
    E0418_MemberOfNullable,
    /// E0419 -- An intersection bound names **two classes**
    /// (`T extends Animal & Machine`, Type system §T.4.6). A class extends
    /// exactly one class, so no type argument could be both; when one of the
    /// two extends the other, the more derived one alone says the same thing.
    /// An intersection holds at most one class, in any position, and any
    /// number of interfaces.
    E0419_BoundNamesTwoClasses,
    /// E0420 — `class C extends F` where `F` is declared `final`.
    /// Final classes cannot be subclassed.
    E0420_FinalClassExtended,
    /// E0421 — Subclass declares a method that shadows a `final`
    /// method on the parent. Final methods cannot be overridden.
    E0421_FinalMethodOverridden,
    /// E0422 — `class C extends S` where `S` is `sealed` and `C`
    /// isn't in `S`'s `permits` list. Sealed classes restrict
    /// inheritance to the explicitly named subclasses.
    E0422_SealedClassNotPermitted,
    /// E0423 — `class C extends X` where `X` names something other
    /// than a class (e.g. an interface, record, enum, or type
    /// alias). Per Jux's inheritance rule a class can only extend
    /// another non-final class.
    E0423_ExtendsNotAClass,
    /// E0424 — `class C implements X` where `X` names something
    /// other than an interface. `implements` requires interface
    /// names.
    E0424_ImplementsNotAnInterface,
    /// E0425 — `this` referenced inside a `static` method or
    /// `static` field initializer. Static members aren't tied to
    /// an instance, so there's no `this` to refer to.
    E0425_ThisInStaticContext,
    /// E0426 — `@Override` annotation on a method that doesn't
    /// actually override an ancestor's method. Mirrors Java's
    /// `error: method does not override a method from its
    /// superclass` (which is the whole point of `@Override`).
    E0426_OverrideMissing,
    /// E0427 — A `static` method (on a class or interface) was
    /// called via an **instance** receiver — `obj.staticMethod()`
    /// instead of `Type.staticMethod()`. Java rejects this form
    /// because the receiver isn't actually used (the dispatch is
    /// resolved at the declaration's owning type), so the syntax
    /// suggests a per-instance call that doesn't happen. Jux
    /// follows suit: name the type explicitly.
    E0427_StaticCalledOnInstance,
    /// E0428 — `new X(...)` where `X` is not a class or record —
    /// for instance, an interface, enum, or type alias. Only
    /// classes and records can be instantiated. Without this
    /// code, the emitted Rust falls through to a confusing
    /// `expected a type, found a trait` from rustc.
    E0428_CannotInstantiate,
    /// E0429 — A class with `implements` doesn't supply every
    /// abstract method from the interface(s) it implements.
    /// Missing implementations are listed in the diagnostic so
    /// the fix is mechanical. Java raises the same error at
    /// compile time; Rust would surface it as E0046 with much
    /// less context.
    E0429_AbstractNotImplemented,
    /// E0430 — Diamond default-method conflict. A class
    /// `implements A, B` where both `A` and `B` provide a default
    /// implementation of the same method, and the class does
    /// not override it. The fix is to either pick one or
    /// override the method explicitly. Java requires this in the
    /// same shape; without it, rustc surfaces a much less
    /// readable "multiple applicable items" error.
    E0430_AmbiguousDefaultMethod,
    /// E0431 — A method carries a combination of modifiers that
    /// cannot coexist. Examples (per `classes-rules.md` §1.4):
    /// `abstract` declared inside a non-abstract class; `abstract`
    /// paired with `static`, `final`, or `private`. The
    /// diagnostic names the offending combination so the fix is
    /// mechanical.
    E0431_InvalidMethodModifiers,
    /// E0432 — A top-level class or interface declared `private`
    /// or `protected`. Per `classes-rules.md` §1.1 / §3.1 the
    /// only legal visibility for a top-level type is `public` or
    /// package-private (no modifier). Nested types can use the
    /// narrower modifiers, but Phase 1 doesn't have nested types
    /// yet.
    E0432_InvalidTopLevelVisibility,
    /// E0433 — An overriding method narrows its visibility
    /// relative to the method it overrides. Per
    /// `classes-rules.md` §1.4 the override must be **at least as
    /// visible** as the parent's. Without this code the lowered
    /// Rust still compiles but the narrowed override silently
    /// breaks Liskov substitutability — callers holding the
    /// parent type can't reach the override.
    E0433_OverrideNarrowsAccess,
    /// E0434 — A class's `extends` chain forms a cycle (direct
    /// `class A extends A` or transitive `A extends B extends A`), or an
    /// interface's `extends` list does (`interface I extends J {}` with
    /// `interface J extends I {}`).
    ///
    /// A type cannot be its own ancestor: inheritance has to have a top.
    /// Change the `extends` of one of the types named so the chain ends.
    ///
    /// Per `classes-rules.md` §1.2 inheritance must be a DAG. The
    /// pre-fix symptom was a runtime OOM in the backend's ancestor
    /// walk; with this code the cycle is caught at tycheck. The interface
    /// form reached the generated program until gap 35.
    E0434_CyclicInheritance,
    /// E0435 — An interface is used as a **dynamically-dispatched value
    /// type** (an interface-typed local / parameter / field / return —
    /// lowered to `Rc<dyn Trait>`) but its shape isn't object-safe / not
    /// yet supported in this form. Per stage-1 interface dispatch, two
    /// Jux-expressible shapes are deferred: a **generic interface**
    /// (`interface A<T>` — a value slot would need `dyn A<Arg>`, threaded
    /// args land later) and an interface with a **generic method**
    /// (`<R> R map(...)` — genuinely not `dyn`-compatible in Rust).
    /// Firing here keeps the emitted `Rc<dyn Trait>` from leaking rustc's
    /// `E0038`/`E0107`. The interface itself remains a perfectly valid
    /// declaration — only its use as a `dyn` value type is restricted; it
    /// can still be implemented and called through concrete classes.
    E0435_InterfaceNotDynDispatchable,
    /// E0436 — A class that **extends the exception hierarchy** also
    /// `implements` an interface. Stage-1 interface dispatch makes
    /// interface trait methods `&self`, which is only satisfiable by the
    /// interior-mutable wrapper representation (`Rc<RefCell<…>>`). An
    /// exception class can't use that representation — the payload of
    /// `panic_any` must be `Send`, and `Rc<RefCell<…>>` is `!Send` — so it
    /// stays on the legacy `&mut self` value path, which a `&self`
    /// interface impl can't back. Rejecting the combination here keeps the
    /// emitted `impl Trait for ExcClass` from leaking rustc's `E0308` /
    /// `E0596`. (Exception classes and interfaces are each fine on their
    /// own; only their combination is deferred.)
    E0436_InterfaceOnExceptionClass,
    /// E0437 — A **data field is accessed through a polymorphic-base
    /// reference** (`Animal a = new Dog(); … a.someField …`). A polymorphic
    /// base lowers to a `Rc<dyn <Name>Kind>` trait object so virtual method
    /// dispatch works; a trait object can't expose the underlying struct's
    /// fields, so field access through such a reference isn't supported yet.
    /// Use an accessor method (`a.getSomeField()`) instead, or hold the value
    /// at its concrete type. (Stage-2 polymorphism; auto-generated field
    /// accessors are a planned follow-up.) Field access on `this` and on a
    /// concrete (non-base) receiver is unaffected.
    ///
    /// Retired by ERRATA E139: a private member reached where it is
    /// visible has a hidden stand-in on the dispatch trait, and anywhere else
    /// it is `E0414`. Nothing emits it; the number is not reused.
    E0437_FieldThroughPolymorphicBase,
    /// E0438 — *retired* (ERRATA E145). It was polymorphic recursion
    /// that could not be erased (E137, E141..E144). Every bound on such a
    /// cycle is now kept: a dispatch object, an adapter, a linked collection,
    /// a copied `Box` / tuple / nullable, a same-pointer `Rc` / `Arc`. The one
    /// case left, a parameter held inside a foreign type with no known shape,
    /// has its own code, [`Code::E0620_ErasedThroughForeignType`]. Nothing
    /// emits this one; the number is not reused.
    E0438_GenericVirtualMethod,
    /// E0442 — A **reference cast / type-test between unrelated types**
    /// (`(Dog) someString`, `x as Cat` where `x` can't be a `Cat`,
    /// `x => Unrelated`). A class/interface cast or `=>` test is only valid
    /// when the source and target are in a subtype relationship (one is the
    /// other's ancestor/implementer), or the target is `any` — otherwise the
    /// cast can never succeed. Use the related type, or `=>` to test before
    /// casting. (Sealed-type narrowing should go through `switch` instead.)
    E0442_UnrelatedCast,
    /// E0441 — A **type-test smart-cast binder used outside an `if`
    /// condition** (`var b = x => Dog d;`). The bound form `x => T name`
    /// introduces `name` as a smart-cast and is only meaningful as (or within)
    /// an `if` condition's then-branch. In any other position write the bare
    /// boolean test `x => T` (no binder).
    E0441_TypeTestBinderMisplaced,
    /// E0440 — A `switch` over a sealed type (enum or sealed
    /// class) doesn't cover every variant / permitted subclass
    /// and has no wildcard arm. Per `JUX-DIAGNOSTICS-ADDENDUM.md`
    /// §D.4 / type-system §T.5.5: exhaustiveness is mandatory
    /// for sealed-shape scrutinees so missed cases are caught at
    /// compile time, not via a runtime panic.
    E0440_NotExhaustive,
    /// E0439 -- A tuple or record pattern that cannot match the `switch`
    /// value at all: a different number of elements or components than the
    /// value has, or a record pattern naming another type (grammar §A.3).
    E0439_PatternShapeMismatch,
    /// E0453 — Generic type inference has no solution. Per the type-system
    /// addendum §T.4.2, a bare `new X<>()` whose type argument can't be
    /// inferred from the construction site AND is never pinned by later use
    /// (an unused, ambiguous local) fires this code — instead of leaking
    /// `rustc`'s `E0282 type annotations needed`. Write the argument
    /// explicitly (`new Vec<String>()`).
    ///
    /// (History: originally shipped as `E0431`, colliding with
    /// `E0431_InvalidMethodModifiers`; renumbered to the catalog's
    /// reserved §T.4.2 slot — see DIAGNOSTICS §D.4's collision note.)
    E0453_GenericInferenceNoSolution,
    /// E0454 — A foreign object that a crate LENDS to a lambda (a closure
    /// slot marked `@RustClosureRefs` whose parameter is a foreign class with
    /// no `Clone`, like egui's `Ui`) is kept past the call: returned, stored
    /// in a field or an element, or passed to a constructor. It exists only
    /// while the crate's call runs (ERRATA E127).
    E0454_LentObjectKept,
    /// E0488 -- A lambda WRITES THROUGH an object a crate lends it read-only:
    /// the closure slot's Rust signature passes that argument as `&T`, not
    /// `&mut T` (bindgen records which, `@RustClosureShared`). Assigning to one
    /// of its fields or calling a mutating method on it is refused here rather
    /// than by rustc (ERRATA E128).
    E0488_LentReadOnlyWritten,
    /// E0443 — A malformed **explicit call-site type-argument list** —
    /// the `<…>` in `id<int>(5)` / `obj.pick<String>(x)`. Fires when:
    /// the callee isn't generic (no type params to apply the args to),
    /// the count of explicit args doesn't match the callee's type-param
    /// count, or an argument names a type that doesn't resolve. Catching
    /// it here keeps `rustc`'s `E0107` ("wrong number of generic
    /// arguments") / `E0412` ("cannot find type") from leaking out of
    /// the emitted crate. Drop the `<…>` to rely on inference, or fix
    /// the argument list to match the declaration.
    E0443_ExplicitTypeArgs,
    /// E0444 — A **bounded wildcard used as a storage type over a
    /// user-defined generic class** — `Box<? extends Animal>` as a
    /// field, local-variable, or return slot. Phase 1 lowers such a
    /// slot by erasing the wildcard arg to a trait object inside the
    /// container (`Box<Rc<dyn AnimalKind>>`), but Rust generics are
    /// invariant: a concrete `Box<Dog>` can't flow into that slot
    /// without a structural conversion the compiler doesn't synthesize
    /// (Java gets this for free via erasure). Catching it here keeps
    /// `rustc`'s `E0308` from leaking. Wildcards in **parameter**
    /// position still work (they lift to a synthetic function generic);
    /// for storage, use a concrete type argument (`Box<Animal>`) or pass
    /// the value through a parameter instead. Full covariant-container
    /// storage is deferred to a later phase.
    E0444_WildcardStorageUnsupported,
    /// E0447 — The **alternatives of an or-pattern bind different
    /// names**, or one name at different types —
    /// `case Circle(var r) | Square(var s) ->` or `case var x | 0 ->`.
    /// Per grammar §A.3, every alternative of `p1 | p2` binds the same
    /// names with the same types (`case Num(var n) | Neg(var n) ->` is
    /// fine): the arm body can only use a name that exists whichever
    /// alternative matched. (Rust surfaces this as `E0408 variable not
    /// bound in all patterns`; we catch it first.) Bind the name in
    /// every alternative, or split the arm into one `case` each.
    /// E0212 — A **variadic parameter that isn't last** —
    /// `void f(int... xs, int y)`. The call-site packer maps every
    /// trailing argument into the varargs slot, so no parameter can
    /// follow it (§7.2, Entry Points §E.1.2.1). Move the `T...` to
    /// the end of the parameter list.
    E0212_VarargsNotLast,
    /// E0468 — A `T[N]` array that cannot be **shared with a `T[]` slot**
    /// (JUX-LANG-V1 §5.5, ERRATA E42). A fixed and a runtime-sized array lower
    /// to different storage, and an array is a reference (§6.5.2), so one
    /// array can only live under both types when it is a local the compiler
    /// can store runtime-sized from the start. Raised for one local handed to
    /// both a `T[]` and a `T[N]` slot, and for a fixed-size parameter or field
    /// handed to a `T[]` slot. Declare it `T[]`, or pass `a.clone()`.
    /// E0461 — `sizeof` of a **generic type written without its arguments**
    /// (`sizeof(Vec)`, a user `Box`): its size depends on the arguments
    /// (JUX-LANG-V1 §5.9.4).
    E0461_SizeofUnboundGeneric,
    /// E0462 — `sizeof` of a type with a **wildcard** argument
    /// (`sizeof(Vec<?>)`): `?` stands for some type, so no size belongs to it
    /// (§5.9.4).
    E0462_SizeofWildcard,
    /// E0463 — **`sizeof(void)`**: `void` has no values and no size (§5.9.4).
    E0463_SizeofVoid,
    E0468_FixedArrayNotShareable,
    /// E0980 — An **ambiguous method reference** (Missing-defs §M.8.3):
    /// `Type::member` names several overloads (or constructors), and the
    /// expected function type at the use site picks none or more than one --
    /// or there is no expected type at all. Give the reference a function
    /// type, or write a lambda.
    E0980_AmbiguousMethodRef,
    /// E0981 — An **observer field's initializer lambda uses the object** it
    /// belongs to (`observer<int> watch = (o, n) -> { count++; }`). An
    /// observer is attached while the object is being built, before the
    /// shared handle a capture needs exists (ERRATA E43). Any other field
    /// initializer may use the object (ERRATA E139).
    E0981_FieldLambdaUsesThis,
    /// E0213 — A **single-element tuple** `(e,)`. Grammar §A.4.1 reserves
    /// the form: a tuple has two or more elements (§5.3), and a trailing
    /// comma after ONE expression would otherwise read as plain grouping
    /// that silently drops the comma. Remove the comma, or use a record.
    E0213_SingleElementTuple,
    /// E0450 — An **ambiguous overload**: more than one candidate
    /// (constructor today; methods when §T.3 lands) can accept the
    /// call's argument count, and the Phase-1 arity-based selector
    /// has no way to rank them. Declared eagerly at the DEFINITION
    /// when two constructors' acceptable-argument-count ranges
    /// overlap (counting omittable defaults and varargs), since any
    /// call in the overlap would be unresolvable. Make the ranges
    /// disjoint, or fold the variants into one constructor with
    /// default parameters.
    /// E0260 — An **if-expression without an `else` branch** —
    /// `var x = if (cond) a;`. The value form must produce a value on
    /// every path (grammar §A.2.9: `if-expr = 'if' '(' expr ')' expr
    /// 'else' expr`), so `else` is mandatory; only the STATEMENT form
    /// may omit it. Add the `else`, or restructure as a statement.
    E0260_IfExprMissingElse,
    /// W0720 — A **`return` inside a `finally` block** (§X.3.5). The
    /// finally's return wins over everything: it discards a value
    /// being returned from the `try`/`catch` body AND swallows any
    /// in-flight exception — almost never what was meant. Move the
    /// return after the `try` statement, or compute the value in the
    /// body and return it there.
    W0720_ReturnInFinally,
    /// E0721 — **Multi-catch types must be unrelated** (§X.3.6):
    /// `catch (IOException | FileNotFoundException e)` is rejected
    /// when one listed type is a subtype of another — the broader
    /// type alone already catches both. List only the broader type,
    /// or split into separate clauses.
    E0721_MultiCatchRelated,
    /// E0711 — An **undeclared checked exception** (§X.1.3): the
    /// function's body can raise a CHECKED exception (a `throw` of a
    /// checked type, or a call to a function declared `throws` one)
    /// that no enclosing `catch` absorbs and the function's own
    /// `throws` clause doesn't list. Checked = extends `Exception`
    /// without passing through `RuntimeException`. Catch it, or add
    /// `throws <Type>` to the signature.
    E0711_UncaughtChecked,
    /// E0730 — The **`?` operator's enclosing function has an
    /// incompatible return type** (§X.4.1): `expr?` on a
    /// `Result<T, E>` needs the function to return `Result<U, E>`;
    /// on a `T?` nullable it needs a nullable return. Also fires for
    /// `?` on a non-propagatable operand type, and (Phase 1) for `?`
    /// inside a `try` body, where the early return would bypass the
    /// unwinding machinery.
    /// E0941 — A **where-constraint isn't satisfied** (§O.5): the
    /// type bound to a constrained generic parameter doesn't declare
    /// the required operator — `max<T>(..) where T has operator<=>(T)`
    /// called with a class that has no `operator<=>`. Primitives and
    /// String satisfy the comparison/equality/hash/string families
    /// natively. Declare the operator on the type, or call with one
    /// that has it.
    E0941_ConstraintNotSatisfied,
    /// E0940 — An **`out` parameter is not assigned on every path** (§M.4.2).
    /// The callee must write the `out` parameter before every `return` and
    /// before the body ends — the caller relies on it being initialized after
    /// the call. The check is the same flow analysis as field definite-assignment.
    E0940_OutParamNotDefinitelyAssigned,
    /// E0942 — An **`out` argument is not an assignable place** (§M.4.2). The
    /// `out` argument must be a variable, a field, or an array element the
    /// caller can mutate — not a literal, a call result, or an arithmetic
    /// expression.
    E0942_OutArgNotPlace,
    /// E0943 — An **`out` argument / parameter disagreement** (§M.4): an `out`
    /// argument was passed to a non-`out` parameter, or an ordinary argument was
    /// passed where the parameter is declared `out`.
    E0943_OutArgMismatch,
    /// E0944 — **Misuse of the `out` parameter modifier** (§M.4): `out` combined
    /// with `final`, applied to a varargs or defaulted parameter, or used on a
    /// constructor parameter.
    E0944_OutParamModifierMisuse,
    E0730_QuestionIncompatibleReturn,
    /// E0731 — A **`?` propagation needs an explicit error-type
    /// conversion** (§X.4.3): the operand's error type isn't the
    /// enclosing function's. Convert explicitly before propagating.
    E0731_QuestionNeedsConversion,
    E0450_AmbiguousOverload,
    /// E0451 — A **non-void function can fall off its end without
    /// returning a value** (`int f(int x) { if (x > 0) return 1; }` —
    /// the false path reaches the closing brace). Every path through a
    /// value-returning function must `return` (or `throw`); add a return
    /// for the missing path. Mirrors Java's "missing return statement"
    /// reachability rule (JLS 14.21) — conservative, so it only fires
    /// when control CLEARLY falls through.
    E0460_MissingReturn,
    /// E0458 -- `new T[n]` where `T` has **no default value** (JUX-LANG-V1
    /// §5.5): a class, an ordinary struct, an interface, a function type, or
    /// an enum or record built only from those. The array has nothing to put
    /// in its elements before the program writes them. `new T[]{…}` lists
    /// them; a `Vec<T>` grows as they are made.
    E0458_ArrayElementHasNoDefault,
    /// E0457 -- A **type argument lacks a capability** the generic
    /// declaration asks of it (Type system §T.2.1, ERRATA E118,
    /// E120). A generic class, interface, record or enum asks for
    /// `Clone + Debug` only in the members that copy or print a `T`, so
    /// `Cell<File>` is a legal type; calling `get()` on it, which returns a
    /// copy of the `T`, is not, because `File` cannot be copied. Also raised
    /// for a parameter that keeps the bound for the whole declaration (the
    /// reason is named), for an `extends` / `implements` clause whose
    /// inherited members need it, and for a field read that copies one.
    E0457_TypeArgumentLacksCapability,
    /// E0459 -- A type parameter's `extends` bound names a type **no other
    /// type can extend** (Type system §T.4.6): a Rust type (`rust.std.Vec`),
    /// a record, an enum, a primitive or `String`. The only type such a bound
    /// admits is the bound itself, so the parameter says nothing a plain type
    /// would not: write the type (`Vec<Pair<K, T>>`) where the parameter was
    /// used, or bound the parameter by an interface every type you mean to
    /// accept implements. A `final` Jux class is still a legal bound.
    E0459_BoundCannotBeExtended,
    /// E0513 -- A function given where a **function pointer** is expected does
    /// not fit it (Layout-ABI §L.6.4): it is a method rather than a free
    /// function, it is generic or overloaded, it declares `throws`, or its
    /// parameters or result do not correspond to the pointer's.
    E0513_FunctionDoesNotFitPointer,
    /// E0514 -- A lambda that reads a local, a parameter, a field or `this`
    /// from the code around it is given where a **function pointer** is
    /// expected (Layout-ABI §L.6.4). A code address has nowhere to keep them.
    E0514_CapturingLambdaAsPointer,
    /// E0515 -- A method called through a **class pointer**, `(*p).get()`
    /// (Layout-ABI §L.6.5). The pointer addresses the object's payload, whose
    /// fields it reaches; methods belong to the reference-counted handle.
    E0515_MethodThroughClassPointer,
    /// E0516 -- `&` applied to something with no address: a literal, a call,
    /// an arithmetic result, or a class object's field (Layout-ABI §L.6.1a).
    E0516_AddressOfNonPlace,
    /// E0517 -- `*` applied to a value that is not a pointer, or to a `void*`,
    /// whose pointee has no type to read (Layout-ABI §L.6.1a).
    E0517_DerefOfNonPointer,
    /// E0518 -- An operation pointers do not have: stepping by a non-integer,
    /// stepping a `void*`, adding two pointers, multiplying or dividing one,
    /// or a bitwise operator on one (Layout-ABI §L.6.1a).
    E0518_InvalidPointerOperation,
    /// E0519 -- An `@align(N)` that cannot hold (Layout-ABI §L.1.4, ERRATA
    /// E62): `N` is not an integer literal, not a power of two, above the
    /// largest alignment the target supports (2^29), or lower than an
    /// alignment the type's own fields already need (aligning down).
    E0519_InvalidAlignment,
    /// E0520 -- `@align(N)` somewhere it cannot apply (Layout-ABI §L.1.4,
    /// ERRATA E62): on a field (Phase 1 aligns whole types only; wrap the
    /// field in an `@align` struct), or on an interface, enum or function.
    E0520_AlignNotApplicable,
    /// E0521 -- `array as T*` that cannot give a lasting pointer (Layout-ABI
    /// §L.6.3): the array is a temporary (freed at the end of the statement),
    /// nested (`int[][]`, whose elements are handles), or the target is a
    /// pointer to a pointer.
    E0521_ArrayToPointer,
    /// E0522 -- An invalid `transmute<A, B>(value)` (Layout-ABI §L.7.4,
    /// ERRATA E63): not exactly two type arguments and one argument, or two
    /// types whose sizes are not equal on every target (including a type
    /// with no size fixed that way, such as a class or a `String`).
    E0522_InvalidTransmute,
    /// E0523 -- A **`ref` return type** (`ref int f()`). JUX-MISSING-DEFS
    /// §M.13.2 defers `ref` returns to a later phase: a returned cell would
    /// outlive the body that made it, which Phase 1's lowering cannot check.
    /// Return the value, or take a `ref` parameter and write through it.
    E0523_RefReturnType,
    /// E0524 -- A **nested `ref`** (`ref ref T`, §M.13.4). `ref` is a binding
    /// mode, not a type constructor, so there is nothing for a second one to
    /// apply to.
    E0524_NestedRef,
    /// E0526 -- A **`ref` generic argument** (`Vec<ref T>`, §M.13.4): a type
    /// argument names a type, and `ref` is a binding mode. Store the values
    /// and share the container, which is already a reference type.
    E0526_RefGenericArgument,
    /// E0527 -- `@export(convention = ...)` names a calling convention this
    /// compiler cannot give the export: a name that is not a convention, or
    /// one of Layout-ABI L.4.1's Windows conventions (`"Stdcall"`,
    /// `"Fastcall"`, `"Vectorcall"`).
    ///
    /// Every export uses the C convention today. Remove `convention` (or
    /// write `"C"`), and call the export with the C convention.
    ///
    /// Accepting and ignoring the value let a `__stdcall` caller corrupt its
    /// stack at run time; the backend only emits `extern "C"` (gap 35).
    E0527_ExportConventionUnsupported,
    E0447_OrPatternBinding,
    /// E0448 — A **malformed named-argument list**: a positional
    /// argument after a named one, a name that doesn't match any
    /// declared parameter, or the same parameter supplied twice
    /// (by name, or by name AND position). Named arguments
    /// (`connect("h", port: 443)`) per grammar §A.2.9 / type-system
    /// §T.3.2: positional args fill parameter slots left-to-right,
    /// named args fill their named slot, every slot at most once.
    E0448_BadNamedArgument,
    /// E0470 -- An annotation applied to a kind of declaration its `@Target`
    /// set does not name (§A.3). An annotation with no `@Target` may go
    /// anywhere.
    E0470_AnnotationTargetMismatch,
    /// E0472 -- An annotation parameter with no `default` was not given a
    /// value, by name or by position (§A.6).
    E0472_MissingAnnotationParameter,
    /// E0473 -- An annotation that is not `@Repeatable` appears more than once
    /// on the same declaration (§A.7).
    E0473_AnnotationNotRepeatable,
    /// E0474 -- An annotation argument whose type does not fit the parameter
    /// it is given to (§A.12).
    E0474_AnnotationParameterType,
    /// E0272 -- A `when` guard on a switch arm whose expression is not a
    /// `bool` (Grammar §A.3).
    E0272_GuardNotBool,
    /// E0475 -- An overloaded call that more than one member accepts, none of
    /// them more specific than the others (Type system §T.3.3).
    E0475_AmbiguousOverload,
    /// E0476 -- Comparisons written as a chain (`a < b < c`). The first
    /// comparison is a `bool`, which the second cannot order against a number
    /// (Grammar §A.4 level 10).
    E0476_ChainedComparison,
    /// E0478 -- Writing through a `? extends` wildcard (Type system §T.2.2):
    /// the receiver holds SOME subtype, so no value is known to fit it.
    E0478_WildcardIsReadOnly,
    /// E0479 -- `s.length` on a String (Semantics §S.3.2): a string has two
    /// lengths, and the program has to say which one it means.
    /// E0307 -- Two annotations whose names differ only in case
    /// (`@MyTag` and `@mytag`). Annotation names are matched without case
    /// (LANG-V1 §3.6), so the two cannot be told apart (§A.12).
    E0307_DuplicateAnnotationName,
    /// E0481 -- A file's public type does not match its name, or a file
    /// declares more than one public type (JUX-LANG-V1 §3.1).
    E0481_PublicTypeFileName,
    /// E0482 -- `I.super.m()` where it has no meaning: outside an instance
    /// member, in a class that does not list `I` in its own `implements`
    /// clause, or `I.super` used as a value rather than a call receiver
    /// (Type system §T.8.3).
    E0482_InterfaceSuperMisplaced,
    /// E0483 -- `I.super.m()` names a method that `I` declares without a
    /// default body, so there is nothing to call (Type system §T.8.3).
    E0483_InterfaceSuperNoDefault,
    /// E0484 -- An arithmetic or bitwise operator (`+`, `*`, `&`, `<<`, ...),
    /// or its compound assignment, on a value of a user type that declares no
    /// such operator, when no free-function operator takes the operands
    /// either (§O.2.3, §O.2.6). Declare the operator on the type.
    E0484_OperatorNotDefined,
    /// E0485 -- A function whose return type is `never` can finish: some path
    /// reaches the end of its body. A `never` function does not return
    /// (JUX-CORE-LIB-ADDENDUM K.4.1); every path must throw, loop forever, or
    /// call another `never` function.
    E0485_NeverFunctionCompletes,
    /// E0486 -- A `return` inside a function whose return type is `never`
    /// (K.4.1). There is no value to return, and returning at all is what
    /// `never` rules out.
    E0486_ReturnInNeverFunction,
    /// E0487 -- The time span given to `withTimeout` or `Task.delay` is
    /// neither a count of milliseconds (an integer) nor a `rust.std`
    /// `Duration` (JUX-ASYNC-ADDENDUM 18.1.9).
    E0487_NotATimeSpan,
    /// E0489 -- An `any` used for something other than `===`, the `=>` type
    /// test or its text: a member, a call, an operator, indexing, `==`, a hash
    /// (JUX-TYPE-SYSTEM-ADDENDUM §T.1.2). Test it with `=>` first.
    E0489_AnyHasNoOperation,
    /// E0490 -- A `sealed enum`'s `permits` list does not name exactly its
    /// variants. An enum is sealed by default (JUX-LANG-V1 §7.7.6), so the
    /// list can only restate them; one that names something else, or leaves
    /// a variant out, says the enum is something it is not.
    E0490_EnumPermitsMismatch,
    /// E0491 -- A record's **compact constructor** (JUX-LANG-V1 §7.6.1) used
    /// as something else: it reads `this` (the record does not exist yet, the
    /// constructor's job is to decide what it will hold), it `return`s, or the
    /// record declares a second one. It works on the components as parameters.
    E0491_CompactConstructorMisuse,
    /// E0492 -- An **additional record constructor** does not begin with
    /// `this(...)` (§7.6.1). A record's state is its header, so every
    /// constructor has to reach the canonical one to set it.
    E0492_RecordConstructorMustDelegate,
    /// E0493 -- An additional record constructor with exactly the header's
    /// parameter types: that is the canonical constructor, which the header
    /// already declares. Validation goes in the compact form instead.
    E0493_RecordCanonicalRedeclared,
    /// E0494 -- An enum's per-variant field (JUX-LANG-V1 §7.7.4) that is not
    /// `final`. An enum value is immutable: each variant's fields are set
    /// once, by its constructor call, and a variant is the same value
    /// everywhere it is used.
    E0494_EnumFieldNotFinal,
    /// E0495 -- An enum constructor (§7.7.4) that does something other than
    /// give each field its value (`this.mass = mass;`), or that leaves a
    /// field unset or sets one twice. The values are computed once per
    /// variant, from the variant's arguments.
    E0495_EnumConstructorShape,
    /// E0496 -- Constructor arguments and payloads mixed up: a variant passes
    /// arguments (`Mercury(3.3e23)`) but the enum declares no constructor, a
    /// payload variant (`Ok(int status)`) sits in an enum that has one, or a
    /// generic enum declares one.
    E0496_EnumArgumentsWithoutConstructor,
    /// E0497 -- A cycle among static-field initializers (Semantics §S.4.2,
    /// ERRATA E93): each of the named fields needs another's value before it
    /// has one, so there is no order that initializes them.
    ///
    /// The graph has one node per static field with an initializer and an edge
    /// to every static field that initializer reads, following the static
    /// methods it calls. A dependency only a runtime value can reveal, through
    /// a virtual call or a function value, is outside it.
    ///
    /// `W0530` was reserved for this case as a lint, with a promise that the
    /// second entry into a partly-initialized class would read a partial value.
    /// Neither existed: a static lowers to a `LazyLock`, and re-entering one
    /// blocks forever, so `class A { public static int X = A.X + 1; }` checked
    /// clean, built, printed nothing and never exited. There is no value an
    /// initializer cycle can produce that is right, so it is an error.
    E0497_StaticInitializerCycle,
    /// E0498 -- A `type` alias that stands for itself, directly or through
    /// other aliases (`type A = B; type B = A;`): it names no type. Expanding
    /// one used to overflow the checker's stack.
    E0498_TypeAliasCycle,
    /// E0499 -- An instance field initializer reads a field that holds no
    /// value yet (ERRATA E139): one declared after it, or one only a
    /// constructor assigns (constructors run after every field initializer,
    /// JUX-LANG-V1 §7.3.1), whose type has no default value to read in the
    /// meantime (a class, an interface, a function type, a type parameter).
    E0499_FieldReadBeforeInitialized,
    /// E0479 -- `s.length` on a String (Semantics §S.3.2): a string has two
    /// lengths, and the program has to say which one it means.
    E0479_StringLengthAmbiguous,
    /// E0480 -- `s[i]` on a String (§S.3.2): bytes and characters index
    /// differently, so the program picks `bytes()` or `chars()`.
    E0480_StringIndexAmbiguous,
    /// E0477 -- `@Test` or a test hook (`@BeforeEach`, ...) on a method, or on a
    /// function that takes parameters or returns a value (Testing §TS.1).
    E0477_TestAnnotationMisplaced,
    /// E0512 -- An expression of type `void` inside a string interpolation
    /// (Semantics §S.3.5): there is no value to turn into text.
    E0512_VoidInInterpolation,
    /// E0993 -- A class, interface, enum, record or struct declared INSIDE a
    /// function body (JUX-MISSING-DEFS M.9.2). Local types are not part of the
    /// language: a lambda, or a nested type declared on the enclosing class,
    /// covers the same ground.
    E0993_LocalTypeDeclaration,
    /// E0990 -- `yield` outside a generator's own body (JUX-MISSING-DEFS
    /// §M.2.1): in a lambda, a constructor, an initializer, or a switch
    /// expression's arm (Java's arm-value `yield`, which Jux does not have).
    E0990_YieldOutsideGenerator,
    /// E0996 -- A generator (a function that yields) whose declared return
    /// type is not `Iterator<T>`, or `Stream<T>` when async (§M.2.1).
    E0996_GeneratorReturnType,
    /// E0997 -- `yield` inside an `unsafe { }` block (§M.2.4).
    E0997_YieldInUnsafe,
    /// E0994 -- `return` with a value inside a generator (§M.2.4): values
    /// come from `yield`, and a bare `return;` ends the sequence.
    E0994_GeneratorReturnsValue,
    /// E0995 -- An interface's default (non-static) method that yields
    /// (§M.2.4): its iterator would outlive the object the body borrows.
    E0995_InterfaceDefaultGenerator,
    /// E0449 — A **default-value expression references another
    /// parameter** (`int[] buf = new int[n]`). §S.1.3 allows
    /// defaults to read EARLIER parameters, but Phase 1 lowers a
    /// default by cloning it into the call site, where the
    /// parameter name doesn't exist — so any parameter reference
    /// is rejected with this code until the temp-hoisting lowering
    /// lands. Inline the computation into the function body
    /// (`if (buf == null) buf = new int[n];` with a `T?` param)
    /// as the Phase-1 workaround.
    E0449_DefaultArgParamRef,
    /// E0446 — A **generic argument violates its parameter's `extends`
    /// bound**: `class Box<T extends Shape>` instantiated with a type
    /// that neither implements nor extends `Shape`, or a generic
    /// method `<T extends B> f(T x)` called with an out-of-bound
    /// argument. Caught at the Jux level so the violation never leaks
    /// as rustc's E0277 trait-bound error on the emitted crate.
    E0446_GenericBoundNotSatisfied,
    /// E0445 — A **const-generic form outside the Phase-1 core subset**.
    /// The core subset (grammar §A.2.6, type-system §T.11.3) covers:
    /// declaring `<int N>` / `<bool B>` params, using `N` as a fixed
    /// array size (`T[N]`) or as an int value, and instantiating with a
    /// literal (`new RingBuffer<float, 256>()`). This code fires on the
    /// deferred rest: const params of other value types (`<long N>`),
    /// non-literal const arguments (`new R<float, x>()`), const-generic
    /// arithmetic in array sizes (`byte[N + 1]` — needs the const-eval
    /// interpreter, spec phase 16), and a kind mismatch between the
    /// param and the argument (a type where a const value is expected,
    /// or vice versa). Catching these here keeps rustc's E0747/E0308/
    /// `generic_const_exprs` errors from leaking. (E0840–E0842 stay
    /// reserved for the real const-eval phase.)
    E0445_ConstGenericUnsupported,
    /// E0455 — A **`weak` modifier on a non-class field type** (§6.5). A
    /// weak field breaks a refcount cycle and lowers to
    /// `std::rc::Weak<RefCell<Target_Inner>>`, which only exists for
    /// reference-semantics *classes*. Applying `weak` to a primitive,
    /// array, nullable, interface, record, enum, type parameter — or, in
    /// Phase 1, a generic-applied class (`weak Box<int>`) — is an error.
    E0455_WeakOnNonClass,
    /// E0456 — A **`weak` field read without `.get()`**, or a **`weak`
    /// field with an initializer** (§6.5). A weak field's strong view is
    /// reached only through `.get()` (→ `T?`); reading it bare would
    /// expose the raw `Weak<…>`. Weak fields also default to null and are
    /// wired by later assignment, so an initializer (`weak P p = …;`) is
    /// rejected in Phase 1.
    E0456_WeakReadNeedsGet,
    /// E0464 — **Reassignment of a `final`/`const` binding** (§M.14.2). A
    /// `final` (or its synonym `const`) parameter — or local — is an immutable
    /// binding: the name cannot be reassigned after it is bound. Reading it, and
    /// mutating the FIELDS of a `final` class binding, remain legal — only
    /// rebinding the name is rejected (Java's `final` parameter rule).
    E0464_FinalBindingReassigned,
    /// E0465 — **Reassignment of a `final`/`const` class field** (§5.6, the §M.14.2
    /// rule extended to fields). A `final` (or its synonym `const`) field is
    /// assign-once: it may be set only by its declaration initializer or in a
    /// constructor / instance `init` block of its own object — never reassigned
    /// in a method or by external code. Mutating the value a `final` field holds
    /// (`finalList.add(x)`) stays legal; only rebinding the field is rejected, the
    /// same shape as the `final` local-binding rule (E0464). A `static final`
    /// field may be set only in its initializer or a `static` init block.
    E0465_FinalFieldReassigned,
    /// E0466 — **Invalid parameter binding-mode combination** (§M.14.5). The
    /// `ref` (§M.13) and `weak` (§M.14.3) binding modes are mutually exclusive
    /// and cannot apply to a varargs parameter (which binds a `T[]` array — a
    /// `ref`/`weak` array element is barred), and a `weak` parameter may not
    /// carry a default value in Phase 1. Fires on `ref weak T`, `ref T...` /
    /// `weak T...`, and `weak T = <default>`.
    E0466_InvalidParamBindingCombo,
    /// E0467 — **A defaulted parameter precedes a non-defaulted one** (§M.14.4).
    /// Defaults fill trailing omitted arguments, so a required parameter after a
    /// defaulted one could never be omitted — move all defaulted parameters to
    /// the end of the list.
    E0467_DefaultParamOrdering,
    /// E0469 — A call to a **foreign method whose return is an associated-type
    /// projection the binder could not resolve** (Bindgen §G.6.4.6, ERRATA
    /// E86). A Rust `fn get<I>(&self, i: I) -> Option<&I::Output>` says what it
    /// gives back only once `I` is known; §G.6.4.5 resolves that from the
    /// bound's own impls, and when it cannot, the stub writes the projection as
    /// a name nothing declares. The checker would otherwise read that as an
    /// unknown type, which fits EVERY slot, so the mistyped value would travel
    /// to rustc and the error would arrive in Rust's words (§G.1). Reported at
    /// the call instead, naming the method and the projection.
    E0469_UnresolvedForeignProjection,
    // E0454 — **Retired.** Reserved: a generic class used as a polymorphic
    // base was a Phase-1 limitation. Generic `Kind` traits and generic trait
    // objects (`Rc<dyn ContainerKind<isize>>`) are emitted now, so
    // `Container<int> b = new Box<int>(…)` compiles and dispatches like any
    // other base. The number is not reused.
    /// W0457 — A class field forms an **un-annotated reference cycle** that will
    /// leak (§6.5). Classes are reference-counted, and objects that refer to
    /// each other in a cycle are never freed, so a strong field whose type
    /// transitively references the owning class (parent↔child, a `Node next`
    /// list, observer↔subject) keeps the whole cycle alive forever. Annotating
    /// one back-edge field `weak` breaks it. A **warning**, not an error — the
    /// program still compiles and runs.
    W0457_UnannotatedRefCycle,
    /// W0820 -- An `unsafe { }` block with no `// SAFETY:` comment saying why
    /// its obligations hold (Layout-ABI §L.5.5). Raised by the checking entry
    /// points (`juxc --check`, `jux check`, the editor); a build raises it only
    /// when the package's `[lints]` names it, which is how
    /// `unsafe-without-justification = "deny"` fails a build (DIAGNOSTICS
    /// §D.5.4). A warning unless a lint level says otherwise.
    W0820_UnsafeWithoutSafetyComment,
    /// W0240 -- `@Derive(...)` does nothing: records, structs and enums derive
    /// their operators without it (MISSING-DEFS §M.3, OPERATORS §O.9).
    W0240_DeriveNoOp,
    /// W0241 -- An annotation that is neither built in nor declared with
    /// `annotation`, usually a misspelling (`@Tset`). A warning, not an error:
    /// the annotation has no effect either way (ANNOTATIONS §A.12).
    W0241_UnknownAnnotation,
    /// W0242 -- `@lint(allow = "...")` (or `warn` / `deny`) names neither a
    /// lint from DIAGNOSTICS §D.5.4 nor a warning code, so it sets nothing.
    /// A warning for the reason `W0241` is one: the misspelt name has no effect
    /// either way, and the author meant it to have one.
    W0242_UnknownLint,
    /// W0470 -- A method that overrides an inherited one without `@Override`
    /// (JUX-LANG-V1 §7.4.1). The annotation is what makes the intent checkable.
    W0470_MissingOverrideAnnotation,
    /// W0490 -- `ref` on a binding whose type is ALREADY a reference
    /// (a class, an interface, an array, a collection): §M.13.2 says such a
    /// `ref` is accepted and means nothing, and reserves this warning for it.
    W0490_RefOnReferenceType,
    /// W0491 -- A call to a `@Deprecated` function, method or constructor,
    /// with the declaration's `message`. A crate's `#[deprecated]` item is
    /// marked in its stub, so the program hears it from Jux, never from rustc
    /// (LEAKS L39).
    W0491_DeprecatedUse,

    /// E0600 — A **non-nullable, non-`weak` field is not definitely assigned**
    /// by the end of construction (§S.4.5). A field with no textual initializer
    /// must be assigned on every normal path through every constructor (and the
    /// instance `init` blocks that run before it); a class with no constructor
    /// can only satisfy this via an initializer or an init block. `weak` and
    /// nullable fields default to null and are exempt.
    E0600_FieldNotDefinitelyAssigned,

    /// E0601 -- a local is read before it is definitely assigned (§S.4.6).
    /// The local counterpart of `E0600`. Without it, reading an unassigned
    /// local silently produced the type's default value: `int x; print(x);`
    /// compiled and printed `0`.
    E0601_LocalNotDefinitelyAssigned,

    /// E0620 -- a type parameter on a polymorphic-recursion cycle is held,
    /// in a bound, inside a FOREIGN generic type whose shape the compiler does
    /// not know (`T extends Rel<Cell<T>>`, a crate's own `Tree<T>`). The cycle
    /// is compiled by erasure, and the erased code and the value's own code
    /// see two Rust types there; a collection, a `Box`, a tuple, a nullable,
    /// an `Rc` or an `Arc` is converted between them, anything else cannot be
    /// (ERRATA E145). Replaces `E0438` for this one case.
    E0620_ErasedThroughForeignType,

    // ---- Const evaluation (E0800–E0899) ----
    /// E0840 — A **const evaluation exceeded its resource limits** (§T.11.4) —
    /// too many operations or too deep a recursion while folding a const
    /// expression (e.g. a function that recurses without converging, called in
    /// a const position). Bounded to keep compilation tractable.
    E0840_ConstEvalLimitExceeded,
    /// E0841 — A **non-const operation in a const context** (§T.11.6). A const
    /// position (a `const`/`final` initializer, a fixed-array size, a
    /// const-generic argument) must reduce to a compile-time value, but the
    /// expression does something that can't be evaluated then — heap `new`, I/O,
    /// a call to a function whose body isn't const-evaluable, a field/index
    /// read, etc.
    E0841_NonConstInConstContext,
    /// E0842 — A **const evaluation panicked at compile time** (§T.11.6):
    /// integer overflow, divide-by-zero, or a shift out of range while folding
    /// a const expression. Reported at compile time rather than aborting the
    /// compiler.
    E0842_ConstEvalPanic,

    // ---- Async / Generators (E0700–E0799) ----
    /// E0710 — `throw` of a non-`Exception` value. Per the exceptions
    /// addendum §X.2.1 (`JUX-EXCEPTIONS-ADDENDUM.md`), `throw expr`
    /// requires `expr` to be of type `Exception` or a subclass. Throwing
    /// a primitive / `String` / unrelated value fires this code at type
    /// check, instead of leaking a `rustc` trait-bound error from the
    /// emitted `panic_any`.
    E0710_ThrowRequiresException,
    /// E0701 — `async` declared in a profile that has no async runtime. Per the
    /// async addendum §18.1.11, the `jux-core` profile has no event loop, so
    /// declaring an `async` function/method is a compile error; rewrite it with
    /// `Result<T, E>` and explicit state machines (§16.7).
    E0701_AsyncNotInProfile,
    /// E0702 — A **class object captured by a `Worker.spawn` closure**.
    /// `Worker.spawn` runs its closure on another OS thread (async
    /// addendum §18.2), but Phase-1 Jux objects are single-threaded
    /// shared references (`Rc<RefCell<…>>` — `!Send`), so the capture
    /// can't cross the thread boundary. Catching it here keeps rustc's
    /// `Rc<…> cannot be sent between threads safely` (E0277) from
    /// leaking. Pass primitive / `String` data into the closure and
    /// return results out; share state after `block_on` joins the task.
    E0702_ObjectCapturedBySpawn,
    /// E0720 — An unreachable `catch` clause. Per the exceptions addendum
    /// §X.3.4, catch clauses are tried in source order; a clause whose type is
    /// the same as, or a subtype of, an earlier clause's type can never run
    /// (the earlier, broader clause already caught it). The likely mistake —
    /// ordering `catch (Exception)` before `catch (IOException)` — is an error.
    E0720_UnreachableCatch,
    /// E0700 — `await` used outside an async context. Per the async
    /// addendum §18.1.2 (`JUX-ASYNC-ADDENDUM-v2.md`), `await` is only
    /// permitted inside an `async` function/method, an async lambda, or
    /// an `async main`. Using it in a plain function, a constructor, or a
    /// non-async lambda fires this code — catching it here keeps the
    /// `.await outside async fn` failure from leaking out of `rustc`.
    E0700_AwaitRequiresAsyncContext,
    /// E0703 — `for await` used outside an async context (§18.6.3). The
    /// loop awaits the stream's `next()` per element, so it is only
    /// permitted inside an `async` function/method/lambda — same rule
    /// (and same fix) as a bare `await` (E0700).
    E0703_ForAwaitRequiresAsyncContext,
    /// E0704 — `for await` / `Stream<T>` iteration mismatch (§18.6.3).
    /// Fires in both directions: a `for await` whose iterable isn't a
    /// `Stream<T>` (streams are the only async-iterable type), and a
    /// plain `for` over a `Stream<T>` (a stream has no synchronous
    /// iteration protocol — use `for await`).
    E0704_ForAwaitRequiresStream,
    /// E0705 — a call to an `async` function/method used as a plain
    /// value (§18.1.2: direct async calls require `await`). Without
    /// the await the call expression is an unstarted future — the
    /// body never runs — which previously leaked rustc E0277 noise
    /// (`Display`/type errors on `impl Future`) or silently dropped
    /// the work. Legal future-valued positions are exempt: the
    /// `await` operand and the executor builtins
    /// (`spawn`/`block_on`/`parallel`/`withTimeout`/`Task.*`/
    /// `Worker.spawn`).
    E0705_AsyncCallNotAwaited,
    /// E0706 — an ASYNC `try` body assigns to a primitive/String
    /// local declared outside the try. The async block captures such
    /// locals **by value** (a copy moves in), so the assignment
    /// silently updates the copy and the outer binding never changes
    /// — the worst kind of wrong. Accumulate through a shared handle
    /// instead (`AtomicInt`/`AtomicLong`, a class field) or restructure
    /// to return the value out of the try.
    E0706_AsyncTryMutatesOuterLocal,
    /// E0707 — a task used after something consumed it (§18.1.4). A task
    /// yields its result once: `await t`, `t.blockingGet()`, `t.map(f)`, `t.flatMap(f)` and passing `t`
    /// to `Task.all`/`any`/`race`/`allSettled` each take it, and a later use
    /// of `t` used to leak rustc's E0382 ("use of moved value"). Carries a
    /// label on the consuming site.
    E0707_TaskAlreadyConsumed,
    /// E0708 -- `spawn(x)` is given the result of a call that is not async.
    ///
    /// The call has already run by the time `spawn` sees its result, so there
    /// is no work left to start as a task. `spawn` takes a function,
    /// `spawn(() -> makeUser("bob"))`, or the call of an `async` function,
    /// `spawn(fetch())` (LANG-V1 §10.1.3).
    E0708_SpawnNotATask,

    // ---- Memory / Unsafe (E0500–E0599) ----
    /// E0506 — An `unsafe` operation used outside an `unsafe` context. Per
    /// the layout/ABI addendum §L.5.2, calling an `unsafe` function (e.g. a
    /// foreign `unsafe fn` such as `libc::getpid`) — or, in the future,
    /// dereferencing a raw pointer — is only legal inside an `unsafe { … }`
    /// block or the body of another `unsafe` fn. Catching it here turns what
    /// would be a `rustc` E0133 ("call to unsafe function") into a precise Jux
    /// diagnostic.
    E0506_UnsafeOpOutsideUnsafe,

    /// E0507 — A `delete <expr>;` statement. Jux has **no `delete`/`free`
    /// keyword** by design (`JUX-POINTERS-REFERENCES-GUIDE.md` §5.2,
    /// Layout-ABI §L.7-L.8): memory is freed by calling the foreign
    /// deallocator (`free`, or a C++ `delete` wrapper) inside an `unsafe`
    /// block, idiomatically from the owning class's `drop { }` destructor.
    /// Without this code, `delete p;` matches the typed-local lookahead
    /// (`Ident Ident ;`), so `delete` is read as a *type* and the user gets
    /// a baffling `E0304 cannot find type 'delete'`. We intercept the shape
    /// in the parser and point them at the spec-correct drop-block model.
    E0507_NoDeleteKeyword,

    /// E0508 — A foreign-function (`unsafe native`) signature uses a type that
    /// is not allowed at the C FFI boundary (Layout-ABI §L.7 / JUX-LANG-V1 §8).
    /// Permitted: primitives, raw pointers (`T*`, `void*`), `String` (the
    /// compiler marshals it to/from C `const char*`), and `void` (return only).
    /// Rejected: classes, generics, arrays, collections, and `throws` — they
    /// have no stable C representation. The diagnostic names the offending type
    /// and points at the allowed set.
    E0508_FfiTypeNotAllowed,

    /// E0509 — `@layout(c)` applied to a `class`. The C-compatible memory layout
    /// (Layout-ABI §L.1.2) is permitted only on a value aggregate (`struct`,
    /// later `record`/`enum`), never a `class` — a class is a reference type
    /// with an `Rc`/vtable header that has no portable C representation. Use a
    /// `struct` for C-interop data.
    E0509_LayoutCOnNonAggregate,

    /// E0510 — An explicit enum discriminant (`Variant = <const>`) on an enum
    /// that is not `@layout(c)`. Discriminant values are only meaningful for a
    /// C-compatible integer enum (Layout-ABI §L.1.3); a regular Jux enum is a
    /// sum type whose variants have no caller-assignable integer value, so a
    /// stray `= N` would be silently dropped. Add `@layout(c, repr = "i32")` to
    /// make it a C enum, or remove the discriminant.
    E0510_DiscriminantOutsideCEnum,

    // ---- Operators / Auto-derivation (E0900–E0999) ----
    /// E0930 — Conflicting operator declarations. Per
    /// `JUX-OPERATORS-ADDENDUM.md` §O.2.1, defining BOTH `operator<=>`
    /// AND any individual ordering operator (`<`, `<=`, `>`, `>=`) on
    /// the same type is a conflict — pick one form, not both. The
    /// spec's diagnostics table also lists this code for "auto-derive
    /// cannot satisfy required interface" (§O.5.1); both share the
    /// same E0930 slot and are distinguished by the diagnostic
    /// message.
    E0930_OperatorConflict,
    /// E0931 — `operator==` defined without `operator hash`. Per
    /// `JUX-OPERATORS-ADDENDUM.md` §O.2.7 and `JUX-LANG-V1.md` §7.14,
    /// a class/record/enum that defines structural equality must also
    /// define a consistent `hash` — otherwise the type behaves
    /// inconsistently as a `Map`/`Set` key. Emitting this code makes
    /// the pairing rule a build-time error rather than a runtime
    /// surprise.
    E0931_EqWithoutHash,
    /// E0932 — A non-`public` operator declaration. Per
    /// `JUX-OPERATORS-ADDENDUM.md` §O.2.8, an operator must be
    /// `public`.
    ///
    /// An operator is not addressed by name: `a + b` carries no
    /// receiver whose visibility could be consulted, and a
    /// `where T has operator+` constraint promises the operator to
    /// every holder of a `T`. So a narrower modifier selects no
    /// behaviour the language can honour, and this is a
    /// declaration-site rejection rather than a use-site one so the
    /// error lands on the modifier that is wrong.
    E0932_OperatorNotPublic,
    /// E0933 — A type with no `operator hash` used as a **hash key**: the key
    /// of a `HashMap` or the element of a `HashSet`
    /// (`JUX-OPERATORS-ADDENDUM.md` §O.3.1, §O.2.7). A record, struct or enum
    /// derives its hash from its components, so one component with none (a
    /// function value, an array, a collection) leaves the whole type without
    /// one; a floating-point value hashes as a component but is not a key by
    /// itself. The message names the component, which is what has to change.
    ///
    /// It also fires at a TYPE ARGUMENT. A type parameter is assumed hashable
    /// where it is declared, because the lowering bounds it
    /// (`JUX-TYPE-SYSTEM-ADDENDUM.md` §T.2.1), so the instantiation is what
    /// gets checked: `Store<double>` over a `class Store<K>` holding a
    /// `HashMap<K, int>` is the same error as the literal `HashMap<double, int>`
    /// one indirection away, and used to leak rustc's `f64: Eq` instead
    /// (`ERRATA.md` E99).
    E0933_KeyHasNoHash,
    /// E0935 — Call to a `delete`d operator. Per
    /// `JUX-OPERATORS-ADDENDUM.md` §O.3.4, a record/struct/enum can
    /// suppress an auto-derived operator with `operator <op>(...) = delete;`.
    /// Using the operator at a call site after deletion fires this
    /// diagnostic — most commonly seen as `print($"$myToken")` after
    /// `OpaqueToken` deleted `operator string`.
    E0935_DeletedOperator,
    /// E0936 -- An interface declares an operator other than an abstract
    /// binary arithmetic or bitwise one (LANG-V1 §7.14.6): a body, the wrong
    /// operand count, or an operator a bounded `T` could not call (`==`,
    /// `string`, indexing...). Also an operator with no body declared outside
    /// an interface, which only an interface may leave abstract.
    E0936_InterfaceOperatorShape,
    /// E0950 -- An orphan free-function operator (Runtime/ABI §R.3.1-R.3.3):
    /// neither operand type, nor a record/struct/enum return type, is
    /// declared by this program. `double * int` or `String + int` would
    /// redefine arithmetic on types someone else owns.
    E0950_OrphanOperator,
    /// E0951 -- The same free-function operator declared twice for the same
    /// operand types (Runtime/ABI §R.3.3): a call could not tell which one
    /// runs.
    E0951_DuplicateOperator,
    /// E0953 -- A class compared by identity (`===` / `!==`) was selected
    /// as a value representation, Inline or `Box` (Class representation
    /// §CR.7): a copied value has no stable address to compare. The selector
    /// escalates past this on its own; the code reports a selector that did
    /// not (ERRATA E121).
    E0953_ValueRepIdentity,
    /// E0954 -- A `weak` field or parameter targets a class selected as a
    /// value representation (§CR.7): a `Weak` needs a refcount.
    E0954_ValueRepWeakTarget,
    /// E0955 -- A class whose fields contain itself was selected as a value
    /// representation (§CR.7): a cycle needs a refcount.
    E0955_ValueRepSelfContaining,

    // ---- Properties (E0970–E0979) — JUX-MISSING-DEFS §M.7 ----
    /// E0970 — Write to a read-only property outside the place where
    /// it's settable. Per §M.7.2, a `{ get; }` property is settable
    /// only inside the declaring type's constructor; any later
    /// assignment fires this code. (The `init` accessor this code once
    /// also covered was removed by the §P observable-properties
    /// addendum — `get`/`set` are the only accessor kinds.)
    E0970_PropertyNotWritable,
    /// E0972 — Property accessor visibility violation. Per §M.7.2 /
    /// §M.7.7, writing through a property whose `set` / `init`
    /// accessor is more restrictive than the access site allows
    /// (e.g. a `{ get; private set; }` property written from outside
    /// the declaring class) fires this code.
    E0972_PropertyAccessorVisibility,
    /// E0975 — `observer<T>` lambda shape mismatch (§P.2.2). An
    /// observer accepts exactly three lambda shapes: `()` (invalidation),
    /// `(old, now)` (full), or `(prop, old, now)` (full with property
    /// reference). Any other parameter count fires this code — at the
    /// observer variable's initializer or at an
    /// `.observers.attach(...)` argument.
    E0975_ObserverShapeMismatch,
    /// E0974 — Property binding type mismatch (§P.4.3). `bind` /
    /// `bindBidirectional` connect two properties of the SAME declared
    /// type; binding an `int` property to a `String` property fires
    /// this at the bind site instead of leaking a rustc error from the
    /// emitted closure.
    E0974_BindTypeMismatch,
    /// W0974 — Property name doesn't start with an uppercase letter
    /// (§P.1.1). PascalCase property names are the PREFERRED visual
    /// signal that a member is a property rather than a plain field —
    /// a convention, never a requirement, so this is a suppressible
    /// warning and compilation proceeds unchanged.
    W0974_PropertyNamePascalCase,

    // ---- Project manifest / build configuration (E0900-E0999) ----
    // `jux.toml` is read before any Jux source is, so these codes belong to
    // the same band as the rest of the build driver's errors (DIAGNOSTICS
    // §D.3: E0900-E0999 is the backend/build phase). BUILD-SYSTEM §B.2.5
    // is the check table; ERRATA E106 records why each severity is what it is.
    /// E0901 -- The project's `jux.toml` **cannot be read or is not valid
    /// TOML** (BUILD-SYSTEM §B.2.5).
    ///
    /// This used to be an `eprintln!` warning plus a `None` return, which made
    /// a manifest with a typo in it indistinguishable from no manifest at all:
    /// the build carried on with `name = "app"`, version `0.0.0` and no
    /// dependencies, and the first thing the user saw was an unresolved import.
    /// A manifest the compiler cannot read is not a manifest it may guess at.
    E0901_ManifestUnreadable,
    /// E0902 -- The manifest has **no `[package]` table, or one with no
    /// `name`** (BUILD-SYSTEM §B.2.2, §B.2.5).
    ///
    /// Every other `[package]` key has a defensible default; the name has
    /// none. It is the key consumers write in their own `[dependencies]`, the
    /// default package path for every file under `src/`, and the stem of the
    /// emitted artifact's name, so a defaulted one silently builds a package
    /// nobody can import under the name they wrote. A manifest that declares
    /// only `[workspace]` is exempt: it has no package to name.
    E0902_ManifestMissingName,
    /// E0903 -- A `[package]` key's **value is not one this compiler can
    /// honour** (BUILD-SYSTEM §B.2.5): a `name` holding a character the
    /// package grammar does not allow (`MyApp`, `my-app`), a `version` that is
    /// not SemVer 2.0, or an `edition` other than `"2026"`.
    ///
    /// Absence is a warning and a wrong value is an error, because the two are
    /// different mistakes: a project written before a key existed simply lacks
    /// it, whereas `edition = "2015"` asks for a language this compiler does
    /// not implement, and answering it with edition 2026 anyway would be a
    /// silent substitution.
    E0903_ManifestInvalidValue,
    /// W0901 -- A **required `[package]` key is absent** and was defaulted
    /// (BUILD-SYSTEM §B.2.5): `version` (assumed `0.0.0`) or `edition`
    /// (assumed `"2026"`, the only edition v0.1 has).
    ///
    /// §B.2.2 calls both REQUIRED, and they are: `jux publish` needs a real
    /// version, and an edition-less manifest stops being unambiguous the day a
    /// second edition ships. Neither is worth refusing to build a project that
    /// worked yesterday, so this says so once per manifest and carries on.
    W0901_ManifestMissingRequiredKey,
    /// W0902 -- An **unknown key or table in `jux.toml`** (BUILD-SYSTEM
    /// §B.2.5). Nothing reads it, so a misspelt `[depedencies]` or
    /// `verison = "1.0"` used to behave exactly like a correct key that
    /// happened to have no effect.
    W0902_ManifestUnknownKey,
    /// W0903 -- A `package.name` that is **legal but not reverse-DNS shaped**
    /// (BUILD-SYSTEM §B.2.3): a dotted name whose first segment, the
    /// reverse-DNS root, holds an underscore (`my_co.app`).
    ///
    /// A single segment (`myapp`, `my_app`) is not warned about: it resolves
    /// unambiguously, and it is what `jux new` writes. Illegal characters are
    /// the error (`E0903`); the wrong shape is this warning.
    W0903_ManifestNameNotReverseDns,

    // ---- Build and backend failures (E0900-E0999) ----
    // What goes wrong after the front end has accepted the program: rustc
    // rejecting the emitted crate, a target that is not installed, a link that
    // fails. Each used to reach the user as cargo's own text. ERRATA
    // E116 records the change.
    /// E0900 -- **rustc rejected the Rust the backend emitted**: an internal
    /// compiler error. Every such failure is a bug in the Jux compiler (ERRATA
    /// E23: Jux has no user-visible borrow checker), so it is reported the way
    /// an ICE is: at the Jux line the failure maps to, in Jux words, with the
    /// rustc code as a note, and exit status 101.
    E0900_BackendEmittedInvalidRust,
    /// E0904 -- **`--target` names a target whose standard library is not
    /// installed.** Checked before the build starts; it used to surface as a
    /// flood of rustc `E0463` ("can't find crate for `std`"), one per crate.
    E0904_TargetNotInstalled,
    /// E0905 -- **a dependency could not be fetched or built**: the build of
    /// an accepted program failed with no compiler error in it (a registry out
    /// of reach, a crate version that does not exist, a dependency's own build
    /// step failing). It used to print the build tools' text verbatim; the
    /// full report is shown only under `--verbose` (GAPS.md gap 33).
    E0905_DependencyUnavailable,
    /// E0906 -- **the program could not be linked**: a native library an
    /// `@extern(lib=...)` or `[ffi.*]` entry names was not found, or the linker
    /// failed. Reported with the one line of the linker's output that says why;
    /// the full linker command line is shown only under `--verbose`.
    E0906_LinkFailed,
    /// E0907 -- **a generated `.jux.d` stub did not parse as declarations.**
    /// Bindgen wrote text the parser read as statements (a script body) or as a
    /// body where a stub has only signatures. It is an internal error of the
    /// binding generator, reported against the stub with the line it went wrong
    /// at; the declarations from that line on are left out, and nothing of the
    /// stub is mistaken for the program's own `main` (Bindgen G.12, ERRATA
    /// E128).
    E0907_StubBody,
    /// E0908 -- **a linkage the target cannot provide**: an `[ffi.*]` entry
    /// with `linkage = "framework"` built for a target that is not Apple's.
    /// Frameworks exist only there, and rustc's `-l framework=` is refused
    /// everywhere else.
    E0908_LinkageUnavailable,
    /// E0909 -- **not yet available in a native build**: the program uses a
    /// construct that a native build (no Rust toolchain involved) cannot
    /// compile yet. The program is valid Jux and builds the default way; the
    /// list of what a native build compiles is in JUX-NATIVE-PHASE1.md §2.
    E0909_NativeUnsupported,
    /// W0906 -- **an `[ffi.*]` entry no `@extern` block names.** It is left
    /// out of the build script rather than linked for nothing: an unused
    /// `linkage = "framework"` entry used to fail every non-Apple build.
    W0906_UnusedFfiEntry,
}

impl Code {
    /// The canonical four-digit code as printed in diagnostics (`E0200`).
    pub fn as_str(self) -> &'static str {
        match self {
            Code::E0100_InvalidCharacter         => "E0100",
            Code::E0101_UnterminatedString       => "E0101",
            Code::E0102_BadDigitSeparator        => "E0102",
            Code::E0150_InvalidCfgPredicate      => "E0150",
            Code::E0200_UnexpectedToken          => "E0200",
            Code::E0201_NestingTooDeep           => "E0201",
            Code::E0202_NumericLiteralOutOfRange => "E0202",
            Code::E0203_ReservedNotImplemented   => "E0203",
            Code::E0204_KeywordAsBindingName     => "E0204",
            Code::E0205_AnonymousStruct          => "E0205",
            Code::E0210_ConstructorCallNotFirst  => "E0210",
            Code::E0144_ColonTypeAnnotation      => "E0144",
            Code::E0262_ExpressionBodyOnVoid     => "E0262",
            Code::E0263_NewConstructorForm       => "E0263",
            Code::E0241_LabelMismatch            => "E0241",
            Code::E0271_RefutableDestructuring   => "E0271",
            Code::E0211_MissingSuperCall         => "E0211",
            Code::E0301_NameNotFound             => "E0301",
            Code::E0302_SamePackageImport        => "E0302",
            Code::E0304_DuplicateLocalDeclaration => "E0304",
            Code::E0306_StructValueNeedsType     => "E0306",
            Code::E0303_ConflictingImport        => "E0303",
            Code::E0305_RustKeywordIdentifier    => "E0305",
            Code::E0308_ModuleDependencyCycle    => "E0308",
            Code::E0320_AmbiguousEntryPoint      => "E0320",
            Code::E0321_DuplicateEntryAnnotation => "E0321",
            Code::E0322_EntryConventionUnsupported => "E0322",
            Code::E0323_MainSignatureMismatch    => "E0323",
            Code::E0324_EntryNotEntryShaped      => "E0324",
            Code::E0326_ClassMainNotStatic       => "E0326",
            Code::E0327_NoEntryPoint             => "E0327",
            Code::E0400_DuplicateDeclaration     => "E0400",
            Code::E0401_DuplicateField           => "E0401",
            Code::E0402_DuplicateMethod          => "E0402",
            Code::E0403_DuplicateVariant         => "E0403",
            Code::E0410_TypeMismatch             => "E0410",
            Code::E0411_WrongArgCount            => "E0411",
            Code::E0412_UnresolvedField          => "E0412",
            Code::E0413_UnresolvedMethod         => "E0413",
            Code::E0414_PrivateAccess            => "E0414",
            Code::E0415_ProtectedAccess          => "E0415",
            Code::E0416_PackagePrivateAccess     => "E0416",
            Code::E0417_UnknownType              => "E0417",
            Code::E0418_MemberOfNullable         => "E0418",
            Code::E0419_BoundNamesTwoClasses     => "E0419",
            Code::E0420_FinalClassExtended       => "E0420",
            Code::E0421_FinalMethodOverridden    => "E0421",
            Code::E0422_SealedClassNotPermitted  => "E0422",
            Code::E0423_ExtendsNotAClass         => "E0423",
            Code::E0424_ImplementsNotAnInterface => "E0424",
            Code::E0425_ThisInStaticContext      => "E0425",
            Code::E0426_OverrideMissing          => "E0426",
            Code::E0427_StaticCalledOnInstance   => "E0427",
            Code::E0428_CannotInstantiate        => "E0428",
            Code::E0429_AbstractNotImplemented   => "E0429",
            Code::E0430_AmbiguousDefaultMethod   => "E0430",
            Code::E0431_InvalidMethodModifiers   => "E0431",
            Code::E0432_InvalidTopLevelVisibility => "E0432",
            Code::E0433_OverrideNarrowsAccess    => "E0433",
            Code::E0434_CyclicInheritance        => "E0434",
            Code::E0435_InterfaceNotDynDispatchable => "E0435",
            Code::E0436_InterfaceOnExceptionClass => "E0436",
            Code::E0437_FieldThroughPolymorphicBase => "E0437",
            Code::E0438_GenericVirtualMethod     => "E0438",
            Code::E0442_UnrelatedCast            => "E0442",
            Code::E0441_TypeTestBinderMisplaced  => "E0441",
            Code::E0440_NotExhaustive            => "E0440",
            Code::E0439_PatternShapeMismatch     => "E0439",
            Code::E0453_GenericInferenceNoSolution => "E0453",
            Code::E0454_LentObjectKept           => "E0454",
            Code::E0488_LentReadOnlyWritten      => "E0488",
            Code::E0443_ExplicitTypeArgs         => "E0443",
            Code::E0444_WildcardStorageUnsupported => "E0444",
            Code::E0212_VarargsNotLast           => "E0212",
            Code::E0461_SizeofUnboundGeneric     => "E0461",
            Code::E0462_SizeofWildcard           => "E0462",
            Code::E0463_SizeofVoid               => "E0463",
            Code::E0468_FixedArrayNotShareable   => "E0468",
            Code::E0980_AmbiguousMethodRef       => "E0980",
            Code::E0981_FieldLambdaUsesThis      => "E0981",
            Code::E0213_SingleElementTuple       => "E0213",
            Code::E0260_IfExprMissingElse        => "E0260",
            Code::W0720_ReturnInFinally          => "W0720",
            Code::E0721_MultiCatchRelated        => "E0721",
            Code::E0711_UncaughtChecked          => "E0711",
            Code::E0941_ConstraintNotSatisfied   => "E0941",
            Code::E0940_OutParamNotDefinitelyAssigned => "E0940",
            Code::E0942_OutArgNotPlace           => "E0942",
            Code::E0943_OutArgMismatch           => "E0943",
            Code::E0944_OutParamModifierMisuse   => "E0944",
            Code::E0730_QuestionIncompatibleReturn => "E0730",
            Code::E0731_QuestionNeedsConversion  => "E0731",
            Code::E0450_AmbiguousOverload        => "E0450",
            Code::E0460_MissingReturn            => "E0460",
            Code::E0458_ArrayElementHasNoDefault => "E0458",
            Code::E0457_TypeArgumentLacksCapability => "E0457",
            Code::E0459_BoundCannotBeExtended    => "E0459",
            Code::E0513_FunctionDoesNotFitPointer => "E0513",
            Code::E0514_CapturingLambdaAsPointer => "E0514",
            Code::E0515_MethodThroughClassPointer => "E0515",
            Code::E0516_AddressOfNonPlace        => "E0516",
            Code::E0517_DerefOfNonPointer        => "E0517",
            Code::E0518_InvalidPointerOperation  => "E0518",
            Code::E0519_InvalidAlignment         => "E0519",
            Code::E0520_AlignNotApplicable       => "E0520",
            Code::E0521_ArrayToPointer           => "E0521",
            Code::E0522_InvalidTransmute         => "E0522",
            Code::E0523_RefReturnType            => "E0523",
            Code::E0524_NestedRef                => "E0524",
            Code::E0526_RefGenericArgument       => "E0526",
            Code::E0527_ExportConventionUnsupported => "E0527",
            Code::E0447_OrPatternBinding         => "E0447",
            Code::E0448_BadNamedArgument         => "E0448",
            Code::E0470_AnnotationTargetMismatch => "E0470",
            Code::E0472_MissingAnnotationParameter => "E0472",
            Code::E0473_AnnotationNotRepeatable  => "E0473",
            Code::E0474_AnnotationParameterType  => "E0474",
            Code::E0272_GuardNotBool             => "E0272",
            Code::E0475_AmbiguousOverload        => "E0475",
            Code::E0476_ChainedComparison        => "E0476",
            Code::E0478_WildcardIsReadOnly       => "E0478",
            Code::E0307_DuplicateAnnotationName  => "E0307",
            Code::E0481_PublicTypeFileName       => "E0481",
            Code::E0482_InterfaceSuperMisplaced  => "E0482",
            Code::E0483_InterfaceSuperNoDefault  => "E0483",
            Code::E0484_OperatorNotDefined       => "E0484",
            Code::E0485_NeverFunctionCompletes   => "E0485",
            Code::E0486_ReturnInNeverFunction    => "E0486",
            Code::E0487_NotATimeSpan             => "E0487",
            Code::E0489_AnyHasNoOperation        => "E0489",
            Code::E0490_EnumPermitsMismatch      => "E0490",
            Code::E0491_CompactConstructorMisuse => "E0491",
            Code::E0492_RecordConstructorMustDelegate => "E0492",
            Code::E0493_RecordCanonicalRedeclared => "E0493",
            Code::E0494_EnumFieldNotFinal        => "E0494",
            Code::E0495_EnumConstructorShape     => "E0495",
            Code::E0496_EnumArgumentsWithoutConstructor => "E0496",
            Code::E0497_StaticInitializerCycle   => "E0497",
            Code::E0498_TypeAliasCycle           => "E0498",
            Code::E0499_FieldReadBeforeInitialized => "E0499",
            Code::E0479_StringLengthAmbiguous    => "E0479",
            Code::E0480_StringIndexAmbiguous     => "E0480",
            Code::E0477_TestAnnotationMisplaced  => "E0477",
            Code::E0512_VoidInInterpolation      => "E0512",
            Code::E0993_LocalTypeDeclaration    => "E0993",
            Code::E0990_YieldOutsideGenerator  => "E0990",
            Code::E0996_GeneratorReturnType    => "E0996",
            Code::E0997_YieldInUnsafe          => "E0997",
            Code::E0994_GeneratorReturnsValue  => "E0994",
            Code::E0995_InterfaceDefaultGenerator => "E0995",
            Code::E0449_DefaultArgParamRef       => "E0449",
            Code::E0445_ConstGenericUnsupported  => "E0445",
            Code::E0446_GenericBoundNotSatisfied => "E0446",
            Code::E0455_WeakOnNonClass           => "E0455",
            Code::E0456_WeakReadNeedsGet         => "E0456",
            Code::E0464_FinalBindingReassigned   => "E0464",
            Code::E0465_FinalFieldReassigned     => "E0465",
            Code::E0466_InvalidParamBindingCombo => "E0466",
            Code::E0467_DefaultParamOrdering     => "E0467",
            Code::E0469_UnresolvedForeignProjection => "E0469",
            Code::W0457_UnannotatedRefCycle      => "W0457",
            Code::W0820_UnsafeWithoutSafetyComment => "W0820",
            Code::W0240_DeriveNoOp               => "W0240",
            Code::W0241_UnknownAnnotation        => "W0241",
            Code::W0242_UnknownLint              => "W0242",
            Code::W0470_MissingOverrideAnnotation => "W0470",
            Code::W0490_RefOnReferenceType       => "W0490",
            Code::W0491_DeprecatedUse            => "W0491",
            Code::E0600_FieldNotDefinitelyAssigned => "E0600",
            Code::E0601_LocalNotDefinitelyAssigned => "E0601",
            Code::E0620_ErasedThroughForeignType => "E0620",
            Code::E0840_ConstEvalLimitExceeded   => "E0840",
            Code::E0841_NonConstInConstContext   => "E0841",
            Code::E0842_ConstEvalPanic           => "E0842",
            Code::E0700_AwaitRequiresAsyncContext => "E0700",
            Code::E0703_ForAwaitRequiresAsyncContext => "E0703",
            Code::E0704_ForAwaitRequiresStream   => "E0704",
            Code::E0705_AsyncCallNotAwaited      => "E0705",
            Code::E0706_AsyncTryMutatesOuterLocal => "E0706",
            Code::E0707_TaskAlreadyConsumed      => "E0707",
            Code::E0708_SpawnNotATask            => "E0708",
            Code::E0701_AsyncNotInProfile        => "E0701",
            Code::E0702_ObjectCapturedBySpawn    => "E0702",
            Code::E0710_ThrowRequiresException   => "E0710",
            Code::E0720_UnreachableCatch         => "E0720",
            Code::E0506_UnsafeOpOutsideUnsafe    => "E0506",
            Code::E0507_NoDeleteKeyword          => "E0507",
            Code::E0508_FfiTypeNotAllowed        => "E0508",
            Code::E0509_LayoutCOnNonAggregate    => "E0509",
            Code::E0510_DiscriminantOutsideCEnum => "E0510",
            Code::E0930_OperatorConflict         => "E0930",
            Code::E0931_EqWithoutHash            => "E0931",
            Code::E0932_OperatorNotPublic        => "E0932",
            Code::E0933_KeyHasNoHash             => "E0933",
            Code::E0935_DeletedOperator          => "E0935",
            Code::E0936_InterfaceOperatorShape   => "E0936",
            Code::E0950_OrphanOperator           => "E0950",
            Code::E0951_DuplicateOperator        => "E0951",
            Code::E0953_ValueRepIdentity         => "E0953",
            Code::E0954_ValueRepWeakTarget       => "E0954",
            Code::E0955_ValueRepSelfContaining   => "E0955",
            Code::E0970_PropertyNotWritable      => "E0970",
            Code::E0972_PropertyAccessorVisibility => "E0972",
            Code::E0975_ObserverShapeMismatch    => "E0975",
            Code::E0974_BindTypeMismatch         => "E0974",
            Code::W0974_PropertyNamePascalCase   => "W0974",
            Code::E0901_ManifestUnreadable       => "E0901",
            Code::E0902_ManifestMissingName      => "E0902",
            Code::E0903_ManifestInvalidValue     => "E0903",
            Code::W0901_ManifestMissingRequiredKey => "W0901",
            Code::W0902_ManifestUnknownKey       => "W0902",
            Code::W0903_ManifestNameNotReverseDns => "W0903",
            Code::E0900_BackendEmittedInvalidRust => "E0900",
            Code::E0904_TargetNotInstalled       => "E0904",
            Code::E0905_DependencyUnavailable    => "E0905",
            Code::E0906_LinkFailed               => "E0906",
            Code::E0907_StubBody                 => "E0907",
            Code::E0908_LinkageUnavailable       => "E0908",
            Code::E0909_NativeUnsupported        => "E0909",
            Code::W0906_UnusedFfiEntry           => "W0906",
        }
    }
}

impl std::fmt::Display for Code {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod catalog_tests {
    /// Every code the compiler can emit must appear in the spec catalog.
    ///
    /// This file's own header says allocating a number is a SPEC change —
    /// §D.4 first, then the enum. Twelve codes had gone the other way and were
    /// emitted to users while documented nowhere, which also left
    /// `juxc explain` and the docs URL every diagnostic prints with nothing to
    /// point at. Nothing enforced the rule, so this does.
    ///
    /// The list is read out of THIS file's `as_str` arms rather than from a
    /// hand-kept array, so a new variant is covered the moment it is written.
    #[test]
    fn every_code_is_in_the_spec_catalog() {
        let source = include_str!("code.rs");
        let catalog = include_str!("../../../Architecture/JUX-DIAGNOSTICS-ADDENDUM.md");

        let mut emitted: Vec<String> = Vec::new();
        for line in source.lines() {
            // `Code::E0432_InvalidTopLevelVisibility => "E0432",`
            let Some((_, rest)) = line.split_once("=> \"") else { continue };
            let Some((code, _)) = rest.split_once('"') else { continue };
            let is_code = code.len() == 5
                && matches!(code.as_bytes()[0], b'E' | b'W')
                && code[1..].bytes().all(|b| b.is_ascii_digit());
            if is_code {
                emitted.push(code.to_string());
            }
        }
        assert!(emitted.len() > 50, "the arm scan found almost nothing -- did the format change?");

        let missing: Vec<&String> = emitted
            .iter()
            .filter(|code| !catalog.contains(&format!("`{code}`")))
            .collect();
        assert!(
            missing.is_empty(),
            "emitted but absent from JUX-DIAGNOSTICS-ADDENDUM.md §D.4: {missing:?}",
        );
    }

    /// And the catalog may not promise a check the compiler cannot perform.
    ///
    /// The test above closes one direction: nothing is emitted that the spec
    /// does not document. On its own that let the other direction rot. The
    /// catalog allocated 169 codes and the compiler implemented 108, so 61
    /// described checks that could never fire, including an entire borrow
    /// checker. A specification is a promise made in the user's name, and a
    /// reader has no way to tell an unbuilt check from a built one.
    ///
    /// So every catalog row must either exist in the `Code` enum or carry
    /// `*(reserved)*`. Implementing a reserved code means deleting the marker;
    /// documenting a new one without building it means adding it. Neither can
    /// happen by accident now.
    #[test]
    fn the_catalog_promises_nothing_the_compiler_cannot_raise() {
        let source = include_str!("code.rs");
        let catalog = include_str!("../../../Architecture/JUX-DIAGNOSTICS-ADDENDUM.md");

        let implemented: Vec<String> = source
            .lines()
            .filter_map(|line| line.split_once("=> \""))
            .filter_map(|(_, rest)| rest.split_once('"'))
            .map(|(code, _)| code.to_string())
            .filter(|code| {
                code.len() == 5
                    && matches!(code.as_bytes()[0], b'E' | b'W')
                    && code[1..].bytes().all(|b| b.is_ascii_digit())
            })
            .collect();

        // Catalog rows look like: `| `E0432`  | Description | Source |`
        let mut unmarked: Vec<String> = Vec::new();
        let mut rows = 0usize;
        for line in catalog.lines() {
            let trimmed = line.trim_start();
            let Some(rest) = trimmed.strip_prefix("| `") else { continue };
            let Some((code, after)) = rest.split_once('`') else { continue };
            let is_code = code.len() == 5
                && matches!(code.as_bytes()[0], b'E' | b'W')
                && code[1..].bytes().all(|b| b.is_ascii_digit());
            if !is_code {
                continue;
            }
            rows += 1;
            // The description cell is everything up to the next column break.
            let description = after.split('|').nth(1).unwrap_or("");
            // `(reserved` rather than `(reserved)`: a row may qualify the
            // marker, as E0261 does with "(reserved; statement form is E0440)".
            //
            // `(retired` is the third answer, and a stronger one: the check
            // exists, under a different number, and this one will never be
            // raised again (§D.5.1 keeps the row so `juxc explain` can still
            // answer for a code a user read in an old build). `W0530` is the
            // first, retired by ERRATA E93 in favour of the error `E0497`.
            let marked = description.contains("(reserved") || description.contains("(retired");
            if !implemented.iter().any(|c| c == code) && !marked {
                unmarked.push(code.to_string());
            }
        }
        assert!(rows > 100, "the catalog scan found {rows} rows -- did the table format change?");

        assert!(
            unmarked.is_empty(),
            "JUX-DIAGNOSTICS-ADDENDUM.md §D.4 documents {} code(s) that no `Code` \
             variant can raise, and does not mark them *(reserved)*: {unmarked:?}.\n\
             Either implement them, or mark them reserved so the spec stops \
             promising a check the compiler cannot perform.",
            unmarked.len(),
        );
    }
}
