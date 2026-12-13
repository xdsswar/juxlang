# Jux Spec Addendum — Diagnostic Codes Catalog

**Status:** Proposed insertion. Provides the master index of every diagnostic code referenced in JUX-LANG-V1 and the prior addenda, the JSON schema for machine-readable output, the format for human-readable rendering, and the stability promise.

**Insertion points:**
- New §D.1 ("Diagnostic Format")
- New §D.2 ("JSON Schema")
- New §D.3 ("Code Allocation by Phase")
- New §D.4 ("Master Catalog")
- New §D.5 ("Stability and Lifecycle")

---

## Design Philosophy (Non-Normative)

Compiler diagnostics are the most-read part of any compiler's output. They must be:

- **Stable.** A code (`E0450`) means the same thing forever. Programmers who memorize codes shouldn't be retrained.
- **Machine-readable.** CI systems, IDEs, and editor plugins parse diagnostics. JSON output is mandatory.
- **Human-readable.** The default terminal output is multi-line, color-coded, and context-rich.
- **Catalogued.** Every code has a docs page with description, example, and remediation.
- **Actionable.** When a fix is plausible, the diagnostic suggests it (sometimes with a code action the editor can apply).

Rust set the bar here. Jux follows it.

---

## §D.1 — Diagnostic Format

### D.1.1. Anatomy of a Diagnostic

Every diagnostic carries:

- **`code`** — the stable identifier (e.g., `E0450`).
- **`severity`** — `error`, `warning`, `lint`, or `note`.
- **`message`** — a one-line summary in plain English.
- **`primary_span`** — the source location the diagnostic is "about."
- **`secondary_spans`** — zero or more related locations with their own messages.
- **`hint`** — optional one-line suggested fix.
- **`code_action`** — optional structured edit the editor can apply (replacement text + range).
- **`docs_url`** — the URL to the full documentation page.

### D.1.2. Severity Levels

| Severity | Meaning                                                     | Exit code impact |
|----------|-------------------------------------------------------------|------------------|
| `error`  | The compilation cannot produce correct output.               | Fails the build  |
| `warning`| Likely a problem but compilation continues.                  | Does not fail unless `-Werror` |
| `lint`   | A style or best-practice suggestion. Configurable per project.| Same as warning |
| `note`   | Supplementary context attached to another diagnostic.        | Never fails      |

### D.1.3. Default Terminal Format

```
error[E0450]: ambiguous overload of `log`
  --> src/foo.jux:14:5
   |
14 |     log(value);
   |     ^^^ ambiguous: could be `log(int)` or `log(String)`
   |
note: candidate `log(int)` defined here
  --> src/util.jux:8:5
   |
 8 | public void log(int code) { ... }
   |             ---
note: candidate `log(String)` defined here
  --> src/util.jux:12:5
   |
12 | public void log(String message) { ... }
   |             ---
help: cast the argument to disambiguate
   |
14 |     log(value as int);
   |        +++++++++++

For more information about this error, see https://docs.jux-lang.org/diag/E0450
```

The format is identical to Rust's. Color: red for `error` markers, yellow for `warning`, blue for `note`, green for `help`.

### D.1.4. Compact Format

`--diagnostic-format=compact` produces one line per diagnostic, suitable for older tooling:

```
src/foo.jux:14:5: error[E0450]: ambiguous overload of `log`
src/util.jux:8:5: note: candidate `log(int)` defined here
src/util.jux:12:5: note: candidate `log(String)` defined here
```

### D.1.5. Short Format

`--diagnostic-format=short` produces one line per diagnostic with no notes/hints, only the primary message:

```
src/foo.jux:14:5: error[E0450]: ambiguous overload of `log`
```

### D.1.6. Phase-1 Status

All five formats are implemented in `juxc` and `jux` through `--diagnostic-format human|compact|short|line|json`, with `--color auto|always|never` for `human` (`auto` colors a terminal unless `NO_COLOR` is set or `TERM=dumb`). Without the flag a terminal gets `human` and anything else gets `line`, `file:line:col: [E0410] error: message`, the form tools already parse (ERRATA E72). The `human` block draws each span's source lines with a gutter, `^` under the primary span and `-` under each label (a label in another file gets its own `note:` and `-->`), then the diagnostic's `note:` and `help:` lines, and closes with a pointer to `juxc explain <code>` and an `aborting due to N errors` count. JSON (§D.2) goes to stdout, every text format to stderr.

`juxc explain <code>` and `jux explain <code>` (§D.5.3) print, offline, the code's catalog row from §D.4, the description the compiler's code table gives it, and any section of this addendum whose heading names the code. `e414`, `0414` and `E414` all mean `E0414`.

---

### Reserved But Not Implemented (`E0203`)

A word the lexer reserves is a word the program cannot use as an identifier.
When the parser has no production for it either, the user gets the worst of
both: the name is taken, and the error blames whatever the parser tripped over
next. Four keywords were in that state, two of them with worked examples in
the spec:

```
p_annotation.jux:1:8: expected return type ('void', 'async T', or a type name)
p_volatile.jux:5:28:  no field `status` on type `Reg`
p_volatile.jux:5:32:  cannot find `Reg` in this scope
```

Three errors, none of them about the thing that is wrong.

`E0203` says the true thing once. It names the construct, says where the
construct IS specified, and says it is not implemented here. Each site then
consumes the construct so nothing cascades behind it: `volatile` is dropped
from the modifier list and the field parses as a field, `move` reports and
then parses its operand. (`yield` was on this list until generators landed,
Missing-defs §M.2, and a `yield` outside a generator is now `E0990`;
`annotation` left it when annotation declarations got their production,
JUX-ANNOTATIONS-ADDENDUM §A.2.)

```
error[E0203]: the `move` operator is not implemented yet
              (specified in JUX-LANG-V1 §6.4, deferred per
              JUX-MISSING-DEFS-ADDENDUM) -- rewrite without it
```

**The rule for adding a keyword.** A keyword enters the lexer's inventory only
with either a production or an `E0203` site. Reserving one with neither is
what produced the output above.

**A second consequence.** Recovery can revisit a construct -- the top-level
loop rewinds a failed declaration and retries it as a statement, and a
recovery anchor can land the cursor back where it started -- which reported
the same error twice. Identical diagnostics (same code, file, span and text)
are now collapsed before printing: the same error twice is a defect in the
report, not information.

---

### Near-Name Suggestions (`E0413`, `E0412`)

"No method `sort` on type `rust.std.Vec`" is accurate and useless: the type has
`sort_unstable`, which is what the program wanted. An unresolved member
diagnostic therefore carries the near misses from the receiver's OWN surface:

```
error[E0413]: no method `sort` on type `rust.std.Vec` -- did you mean
              `sort_floats`, `sort_unstable`, `sort_unstable_by`?
```

Rules:

- **Candidates come from the receiver's discovered surface**, never a curated
  list. For a foreign type that is what the rustdoc scan found, so the
  suggestion stays correct as the scanned library changes; for a Jux type it is
  its own declared members.
- **At most three**, best first, shortest first within a tie, sorted so the
  output does not depend on hash iteration order. Several candidates often
  score identically, and naming one would be a guess presented as an answer.
- **A name that is a prefix of the other scores high** whatever the lengths.
  That is the shape of the misses that actually happen: a Rust name the user
  shortened (`sort` for `sort_unstable`), or a Java habit whose Jux spelling
  differs.
- **Where there is a real replacement, say it.** `String` has no `equals` or
  `compareTo` (§K.7); the diagnostic names `==` and `<=>` rather than only
  refusing.

This operationalizes "Actionable" from the philosophy section above for
name resolution, which it asked for and nothing implemented.

### Java Habits (`E0413`, `E0200`, `E0301`)

Most people writing Jux write Java first. The syntax is familiar on purpose,
so the habits carry over, and where Jux does something differently the
diagnostic says what the Jux way is instead of only refusing:

```
error[E0413]: no method `add` on type `rust.std.Vec` -- Jux collections are the
              Rust std ones: use `push`
error[E0413]: no method `equals` on type `Point` -- equality is an operator:
              write `a == b` (override `operator==` to define it)
error[E0413]: no method `qty` on type `Item` -- `qty` is a record component:
              read it as `item.qty`
```

Rules:

- **Library habits name only what the receiver has.** A collection method
  Java spells differently (`add`, `size`, `put`, `get`, `remove`,
  `containsKey`, `isEmpty`, `clear`, ...) suggests the Rust std spelling only
  when the receiver's discovered surface has that member, so the help can never
  point at a method that does not exist.
- **Language habits have one fixed answer**, because they are language rules
  rather than library surface:
  - Jux has no `equals`, `hashCode`, `compareTo` or `toString` methods.
    Equality, hashing, ordering and text are operator overrides: `==`,
    `.operator hash()`, `<=>` and `operator string` (interpolation prints it),
    each defined by overriding the operator. JUX-OPERATORS-ADDENDUM §O.2.
  - A getter call, `x.name()` or `x.getName()`, on a type whose record
    component, field or property is `name` reads it directly: `x.name`.
  - `System.out.println(x)` and `System.out.print(x)` are `print(x)`.
  - Java's utility classes do not exist: a call through `Math`, `Integer`,
    `Long`, `Double`, `Character`, `Boolean`, `Objects`, `Arrays`,
    `Collections`, `List`, `Map` or `Set` that names nothing visible is
    `E0301` with the Jux form (the number's own method, `s.parse<int>()`,
    `a == b`, the Rust std collections).
  - `String` is Rust's: a static it lacks (`String.valueOf`, `String.format`,
    `String.join`) is `E0413`, pointing at interpolation.
  - Any static-looking call whose head names nothing visible (no local,
    member, type, package, import or built-in) is `E0301`, and a static a
    record or enum does not declare (a variant, a declared static or an enum
    helper) is `E0413`; neither reaches the Rust compiler.
  - An array literal is written with braces, `{1, 2, 3}`, as Java writes an
    initializer. `[1, 2, 3]` is one diagnostic naming that form, not a cascade
    of parse errors.
- **Help is added to the diagnostic the habit already raises.** It never
  turns a program that compiles into one that does not, and it never replaces
  a near-name suggestion that fits better.

## §D.2 — JSON Schema

`--diagnostic-format=json` emits one JSON object per line (NDJSON), one object per top-level diagnostic.

### D.2.1. Top-Level Object

```json
{
  "code": "E0450",
  "severity": "error",
  "message": "ambiguous overload of `log`",
  "primary_span": {
    "file": "src/foo.jux",
    "byte_start": 142,
    "byte_end": 145,
    "line_start": 14,
    "line_end": 14,
    "column_start": 5,
    "column_end": 8,
    "snippet": "    log(value);",
    "highlight_start": 4,
    "highlight_end": 7,
    "label": "ambiguous: could be `log(int)` or `log(String)`"
  },
  "secondary_spans": [
    {
      "file": "src/util.jux",
      "byte_start": 80,
      "byte_end": 83,
      "line_start": 8,
      "line_end": 8,
      "column_start": 13,
      "column_end": 16,
      "snippet": "public void log(int code) { ... }",
      "highlight_start": 12,
      "highlight_end": 15,
      "label": "candidate `log(int)` defined here",
      "severity": "note"
    },
    {
      "file": "src/util.jux",
      "byte_start": 132,
      "byte_end": 135,
      "line_start": 12,
      "line_end": 12,
      "column_start": 13,
      "column_end": 16,
      "snippet": "public void log(String message) { ... }",
      "highlight_start": 12,
      "highlight_end": 15,
      "label": "candidate `log(String)` defined here",
      "severity": "note"
    }
  ],
  "hint": "cast the argument to disambiguate",
  "code_action": {
    "title": "Cast to int",
    "edits": [
      {
        "file": "src/foo.jux",
        "byte_start": 145,
        "byte_end": 145,
        "replacement": " as int"
      }
    ]
  },
  "docs_url": "https://docs.jux-lang.org/diag/E0450"
}
```

### D.2.2. Span Object Schema

Every span has:

- `file` — path relative to the project root, forward-slash separated.
- `byte_start`, `byte_end` — UTF-8 byte offsets into the file.
- `line_start`, `line_end` — 1-indexed line numbers.
- `column_start`, `column_end` — 1-indexed column numbers (Unicode-character columns, not byte offsets within the line).
- `snippet` — the line(s) containing the span, exactly as in the source.
- `highlight_start`, `highlight_end` — 0-indexed byte offsets within `snippet` for the highlighted region.
- `label` — optional short string explaining the span's role.
- `severity` — for secondary spans, one of `note`, `help`, `error`, `warning`. Defaults to `note`.

### D.2.3. Code Action Schema

When the compiler can suggest an automated fix:

```json
"code_action": {
  "title": "Add the missing override marker",
  "edits": [
    {
      "file": "src/foo.jux",
      "byte_start": 100,
      "byte_end": 100,
      "replacement": "@Override\n    "
    }
  ]
}
```

Each edit is an insertion (start == end), deletion (replacement == ""), or replacement. Multiple edits in one action are applied atomically.

### D.2.4. NDJSON Stream

Diagnostics stream one per line; the consumer (LSP, editor, CI) reads them as they arrive. This lets fast feedback in editors: parse errors appear before type errors, type errors before borrow errors.

A trailing summary line:

```json
{"summary": {"errors": 2, "warnings": 5, "files_compiled": 12, "duration_ms": 1840}}
```

---

## §D.3 — Code Allocation by Phase

Each compiler phase (per `JUX-COMPILER-PIPELINE-ADDENDUM.md` §C.1.2) owns a contiguous range of error codes. Codes never cross phases.

| Range          | Phase | Owner module          | Description                              |
|----------------|-------|-----------------------|------------------------------------------|
| `E0100–E0199`  | 1     | `juxc::lex`           | Lexical errors                           |
| `E0200–E0299`  | 2     | `juxc::parse`         | Syntax errors                            |
| `E0300–E0399`  | 4     | `juxc::resolve`       | Name resolution and module errors         |
| `E0400–E0499`  | 6–9   | `juxc::tycheck`       | Type checking and inference               |
| `E0500–E0599`  | 11    | `juxc::borrow`        | Borrow checker                            |
| `E0600–E0699`  | 12–13 | `juxc::lower`         | Drop, move, refcount lowering            |
| `E0700–E0799`  | 15    | `juxc::async`         | Async / generator lowering                |
| `E0800–E0899`  | 16    | `juxc::const-eval`    | Const evaluation                          |
| `E0900–E0999`  | 17–19 | `juxc::backend`       | Monomorphization, codegen, link errors    |
| `W0100–W0999`  | any   | various               | Warnings (one digit higher than the corresponding error range) |

Cross-phase codes (e.g., overflow detected in const eval and runtime) reuse the same code and clarify in the message.

The build driver has no band of its own, because until 2026-09-25 it raised no
coded diagnostic at all: a `jux.toml` it could not read was an uncoded warning
on stderr. Its checks (`E0901`-`E0903`, `W0901`-`W0903`, BUILD-SYSTEM §B.2.5)
sit in `E0900`-`E0999` beside the whole-build errors this table already
reserves there for the driver, `E0905` (a dependency that cannot be fetched
or built, raised since gap 33) and `E0908` (a linkage the target cannot provide). They run before phase 1
rather than after phase 19, so the band is the build's, not the backend's alone.
The rest of the build's failures sit there too: `E0904` (an uninstalled
`--target`), `E0906` (a failed link) and `E0900`, the internal compiler error
raised when rustc rejects the Rust the backend emitted (ERRATA E116).

---

## §D.4 — Master Catalog

The complete catalog of error and warning codes referenced across JUX-LANG-V1 and all addenda. Each entry includes a one-line description and, where useful, the addendum and section that introduced it.

The catalog contains two kinds of entries: codes **implemented** in the compiler (the `juxc_diagnostics::Code` enum mirrors this catalog) and codes **reserved** for checks that are specced but not yet implemented — the latter are marked *(reserved)*. Where the implementation and an older draft of this table disagreed, the implementation's meaning is canonical (codes already emitted to users cannot be reassigned; see §D.5.1).

### Lexical (`E0100–E0199`)

| Code     | Description                                         | Source                        |
|----------|-----------------------------------------------------|-------------------------------|
| `E0100`  | Invalid character in source                          | Grammar §A.1                   |
| `E0101`  | Unterminated string literal                          | Grammar §A.1.5                 |
| `E0102`  | Invalid digit separator placement                    | Grammar §A.1.4                 |
| `E0103`  | Invalid Unicode escape (surrogate code point) *(reserved)*| Grammar §A.1.5                 |
| `E0104`  | Block comment never terminated *(reserved)*          | Grammar §A.1.2                 |
| `E0105`  | Numeric literal out of range for its declared type *(reserved)*| Grammar §A.1.4                 |
| `E0150`  | Invalid `@cfg(...)` / `if cfg(...)` predicate: unknown key or flag, non-literal value, malformed `all`/`any`/`not` | Pipeline §C.2.5 |
| `E0144`  | Colon type annotation on a local (`var x: int = 5;`): Jux writes the type first, `int x = 5;` or `var x = 5;` | JUX-LANG-V1 §5.6 |

### Syntax (`E0200–E0299`)

| Code     | Description                                         | Source                        |
|----------|-----------------------------------------------------|-------------------------------|
| `E0200`  | Unexpected token                                     | Generic parse error            |
| `E0201`  | Expression or type nesting exceeds the depth limit    | Grammar §A.2                   |
| `E0202`  | Numeric literal out of range for its storage: beyond 64 bits, or not fitting the integer slot it flows into (`byte b = 300;`, `u32 x = -1;`) | Grammar §A.1.4 / Semantics §S.2.6 |
| `E0203`  | Reserved keyword that this phase does not implement (`move`, `volatile`) | see below |
| `E0204`  | A Jux keyword written as the name of a parameter or local variable (`int f(int type)`, `int record = 1;`); reported once, and later uses of the name read as the name | Grammar §A.1.3 / `ERRATA.md` E131 |
| `E0205`  | An anonymous struct written wrongly: no fields, a field named twice, `var` without a value or with a value whose type is not readable from it alone, a field whose type has no default left without a value, or a field type an anonymous struct cannot hold yet | `JUX-ANONYMOUS-STRUCTS.md` §2-5 |
| `E0210`  | `super(...)` or `this(...)` not first statement      | Grammar §A.2.4                 |
| `E0211`  | Constructor missing required `super(...)` call      | Grammar §A.2.4                 |
| `E0212`  | Varargs (`T...`) parameter is not the last parameter | Entry Points §E (varargs) |
| `E0213`  | Single-element tuple `(e,)`: reserved in v1 | Grammar §A.4.1 |
| `E0220`  | Sealed type with `permits` clause needed *(reserved)* | Grammar §A.2.5                 |
| `E0240`  | `try` block without `catch` or `finally` *(reserved)* | Grammar §A.2.8                 |
| `E0241`  | `break name;` / `continue name;` names no enclosing labeled statement, or `continue` names a labeled block | Grammar §A.2.8 |
| `E0260`  | `if`-expression missing `else` branch                | Grammar §A.2.9                 |
| `E0262`  | Expression body `= expr;` on a `void` function        | Grammar §A.2.4                 |
| `E0263`  | Constructor declared as `new(...)` instead of with its class name | JUX-LANG-V1 §7.3.1 / ERRATA E39 |
| `E0261`  | `switch` expression must be exhaustive *(reserved; statement form is `E0440`)* | Type system §T.5 |
| `E0270`  | Or-pattern alternatives bind incompatible names *(reserved)* | Grammar §A.3            |
| `E0271`  | Local-variable destructuring requires an irrefutable pattern: the value must always be the pattern's record | Grammar §A.3 / JUX-LANG-V1 §5.4 |
| `E0272`  | Pattern guard expression must have type `bool` | Grammar §A.3             |

### Resolution (`E0300–E0399`)

| Code     | Description                                         | Source                        |
|----------|-----------------------------------------------------|-------------------------------|
| `E0301`  | Name not found in scope                              | Build system §B.4.1           |
| `E0302`  | Import of a type from the importing file's own package | Build system §B.4 / `ERRATA.md` E25 |
| `E0308`  | Dependency cycle between modules (`jux.toml` packages) | Build system §B.4.6 / ERRATA E41 |
| `E0303`  | Multiple resolution candidates for a name — two imports bind the same simple name to different packages' types (`import a.Foo; import b.Foo;`); import only one, alias one (`as`) or use the FQN. Also a USE of a simple name two wildcard imports bring for different types (JLS 6.5.5.1; an unused one is no error) | Build system §B.4.1, §B.4.2 / `ERRATA.md` E132 |
| `E0304`  | Duplicate local declaration in the same scope        | JUX-LANG-V1 §6.1 / Semantics §S.1.4 |
| `E0306`  | A struct value written by field names (`{ x: 1, y: 2 }`) where nothing says its type. Give the place a type or write the struct in full (`{ int x = 1, int y = 2 }`) | `JUX-ANONYMOUS-STRUCTS.md` §8 |
| `E0307`  | Duplicate annotation name (case-insensitive collision) | JUX-LANG-V1 §3.6 / Annotations §A.13 |
| `E0320`  | Two entry points in one binary: both implicit forms, or an `@entry` beside a `main` | Entry Points §E.6 |
| `E0321`  | Multiple functions carry `@entry` in the same binary  | Entry Points §E.6              |
| `E0322`  | `@entry(convention = ...)` unsupported on current target | Entry Points §E.6           |
| `E0323`  | `main`'s signature does not match any accepted form  | Entry Points §E.6              |
| `E0324`  | `@entry` cannot select this declaration as the entry point (signature, or not a free function) | Entry Points §E.6 |
| `E0325`  | `freestanding = true` but no `@entry` function declared *(reserved)* | Entry Points §E.6 |
| `E0326`  | A class member named `main` with an entry-shaped signature is not `static` | Entry Points §E.1.2.2 |
| `E0327`  | A program built as a binary has no entry point: no `main`, no class `static main`, no `@entry` function and no top-level statements (an empty file included). Raised wherever the build would raise it and only then: by `jux check`, `juxc --check`, the language server and the build alike, for a loose file, a directory given as a program, a `[[bin]]` or an example, once the program has no other error; never for a library member (a lib-only package, or a file the editor analyses with no binary entry in its set). Placed at the start of the target's entry file | Entry Points §E.1 / `ERRATA.md` E131, E146 |
| `E0305`  | Identifier is a Rust keyword and cannot be lowered    | Bindgen §G.2                   |
| `E0306`  | Stub declaration collides with a user declaration in the same package *(reserved)* | Bindgen §G.12 |

### Type Checking (`E0400–E0499`)

| Code     | Description                                         | Source                        |
|----------|-----------------------------------------------------|-------------------------------|
| `E0400`  | Duplicate top-level declaration (class, record, enum, interface, or function) | Single-namespace rule. Two FUNCTIONS of one name form an overload group (T.3.1), not a duplicate, unless their parameter shapes are identical |
| `E0401`  | Duplicate field in the same class body              | —                              |
| `E0402`  | Duplicate method in the same class body (lifted once overload resolution lands); a second operator of one symbol, unless both are binary arithmetic or bitwise operators with different operand types | Type system §T.3, Operators §O.2.3 |
| `E0403`  | Duplicate variant in the same enum body             | —                              |
| `E0410`  | Type mismatch — assignments, returns, call arguments, a user operator's operand; also mixed-type arithmetic without explicit `as` and nullable-primitive types | Semantics §S.2.6 / ERRATA E5, Operators §O.2.3 |
| `E0411`  | Wrong number of positional call arguments; also `Result.from` with other than one argument or with a function that takes parameters, and `task.await()` with arguments | EXCEPTIONS §X.5.4, Async §18.1.4 / `ERRATA.md` E146 |
| `E0412`  | `obj.field` doesn't exist on the receiver (inheritance chain walked); `Type.NAME` names no static field or constant of a class, interface or foreign (stub) class, or no variant or constant of an enum, a foreign one's included, however the type was reached (a bare `rust.std` name, an import alias, a crate family's nested package), with the near names it does have | `ERRATA.md` E149 |
| `E0413`  | `obj.method(...)` / `new T(...)` target doesn't resolve — carries near-name suggestions, see below. `Result.ok(v)` / `Result.err(e)` get help naming the variants; `Result.from(() -> ...)` is provided (EXCEPTIONS §X.5.4) and is not an `E0413`; `Task`'s members include `await()`. A static a foreign (stub) class does not declare is an `E0413` however the class was reached, with the near names it does declare, Java spellings of Rust names included (`Duration.ofMillis` -- did you mean `from_millis`?); the statics a type has through a trait impl count as its own, and a primitive's Rust statics are checked the same way (`u32.nonsense()`). A suggestion is of the call's kind: instance members for a call on a value, statics for a call on a type; a candidate a typo away ranks above one the typed name merely starts with | Core lib §K.7 (String) / `ERRATA.md` E131, E146, E149, E151 |
| `E0414`  | Access to a `private` member from outside the declaring class | —                    |
| `E0415`  | Access to a `protected` member from outside the extends-chain | ERRATA E4            |
| `E0416`  | Access to a package-private / `internal` member, **or use of a package-private TYPE**, from outside its package | §4.4 |
| `E0420`  | `class C extends F` where `F` is `final`            | JUX-LANG-V1 §7.4               |
| `E0421`  | Override of a `final` method                        | JUX-LANG-V1 §7.4.1             |
| `E0422`  | Sealed class extended, or sealed interface implemented, outside its `permits` list | JUX-LANG-V1 §7.4 |
| `E0423`  | `extends` target is not a class                     | classes-rules §1.2             |
| `E0424`  | `implements` target is not an interface             | classes-rules §3               |
| `E0425`  | `this` referenced in a static context               | —                              |
| `E0426`  | `@Override` on a method that overrides nothing      | Annotations                    |
| `E0427`  | Static method called via an instance receiver       | —                              |
| `E0428`  | `new X(...)` where `X` is not instantiable (interface, enum, alias) | —             |
| `E0429`  | Interface abstract method(s) not implemented        | classes-rules §3               |
| `E0430`  | Conflicting default methods (diamond) — class must override explicitly | Type system §T.8.2 |
| `E0431`  | Invalid method-modifier combination                  | classes-rules §1.4  |
| `E0432`  | Invalid visibility on a top-level type (`private` / `protected`) | classes-rules §1.1 / §3.1 |
| `E0433`  | Override narrows visibility relative to the overridden method | classes-rules §1.4   |
| `E0434`  | Cyclic `extends` chain: a class that is its own ancestor, or an interface whose `extends` list leads back to itself | classes-rules §1.2 / `ERRATA.md` E131 |
| `E0435`  | Interface not usable as a dyn-dispatched value type: a generic interface used without its type arguments (a generic METHOD no longer blocks it, `ERRATA.md` E136) | Interface dispatch, stage 1 |
| `E0436`  | Exception-hierarchy class also `implements` an interface (deferred combination) | Interface dispatch, stage 1 |
| `E0437`  | *(retired by `ERRATA.md` E139: a private member reached through a class's dispatch value, where it is visible, has a hidden stand-in; elsewhere it is `E0414`. The number is not reused.)* | Polymorphism, stage 2     |
| `E0438`  | *(retired by `ERRATA.md` E145: every bound on a polymorphic-recursion cycle is now kept -- a dispatch object, an adapter, a linked collection, a copied `Box` / tuple / nullable, a same-pointer `Rc` / `Arc` -- and the one case left, a parameter held in a foreign type with no known shape, is `E0620`. The number is not reused.)* | Type system §T.4.6 |
| `E0439`  | Pattern cannot match the scrutinee: wrong number of tuple elements or record components, or a record pattern for a different type | Grammar §A.3 |
| `E0440`  | Switch is not exhaustive                             | Type system §T.5.5            |
| `E0441`  | Type-test smart-cast binder (`x => T name`) used outside an `if` condition | Polymorphism |
| `E0442`  | Reference cast / type-test between unrelated types  | Polymorphism                   |
| `E0443`  | Malformed explicit type-argument list: a call's (`id<int>(5)`), a class's, or a generic `type` alias used with the wrong number of type arguments; a Jux type written with the wrong number at any depth of nesting; `Result.from<A, B>(...)` (it takes one, the exception) | Generics (Gap 5) / `ERRATA.md` E133, E135, E146 |
| `E0444`  | Bounded wildcard as a storage type over a user generic class (Phase-1 limitation) | Generics (Gap 4) |
| `E0445`  | Const-generic form outside the Phase-1 core subset  | Type system §T.11.3 / Grammar §A.2.6 |
| `E0446`  | Generic argument violates its parameter's `extends` bound, or a foreign method's bound on the receiver's element type (`sort` needs `operator<=>`); the error type of a `Result.from` (written, or spelled by the `Result<T, E>` it is returned or assigned as) that is not `Exception` or a subclass | Type system §T.2.2, Bindgen §G.6.4.4, EXCEPTIONS §X.5.4 |
| `E0455`  | `weak` modifier on a non-(plain-class) field **or parameter** type    | JUX-LANG-V1 §6.5 / Semantics §S.5.2 / §M.14.3 |
| `E0456`  | `weak` field **or parameter** read without `.get()`, or a `weak` field with an initializer | JUX-LANG-V1 §6.5 / Semantics §S.4.5 / §M.14.3 |
| `E0447`  | Or-pattern alternatives bind different names, or one name at different types (`case A(var x) \| B ->`) | Grammar §A.3 |
| `E0448`  | Malformed named-argument list (unknown name, duplicate slot, positional after named) | Grammar §A.2.9 / Type system §T.3.2 |
| `E0449`  | Default-value expression references another parameter (Phase-1 limitation; §S.1.3 full form deferred) | Semantics §S.1.3 |
| `E0450`  | Ambiguous overload (Phase 1: overlapping constructor arity ranges) | Type system §T.3 |
| `E0451`  | No overload candidate produces required return type *(reserved)* | Type system §T.3.4 |
| `E0452`  | No matching operator overload *(reserved)*          | Type system §T.3.5            |
| `E0453`  | Type inference has no solution: an uninferable `new X<>()`, or a `var` lambda whose parameter has no written type and which nothing uses to give it one | Type system §T.4.2 / `ERRATA.md` E145 |
| `E0454`  | A foreign object a crate lends to a lambda (a `@RustClosureRefs` slot's parameter of a foreign class with no `Clone`, such as egui's `Ui`) is kept past the call: returned, stored in a field or element, or passed to a constructor or array | Bindgen §G.3.4 / `ERRATA.md` E127 |
| `E0488`  | A lambda writes through an argument a crate lends it read-only (a closure slot whose Rust signature passes it as `&T`, recorded as `@RustClosureShared`): assigns to its field or element, or calls a mutating method on it | Bindgen §G.3.4 / `ERRATA.md` E128 |
| `E0457`  | A type argument lacks a capability the generic declaration asks of it: a member used on `Cell<File>` copies (or prints) its `T` and `File` cannot be copied (or has no debug form); likewise a parameter that keeps `Clone + Debug` given such an argument, an `extends`/`implements` clause whose inherited members need it, a field read that copies one | Type system §T.2.1 / `ERRATA.md` E118, E120 |
| `E0458`  | `new T[n]` where `T` has no default value to start its elements from (a class, an ordinary struct, an interface, a function type, or an enum or record built only from those); list the elements with `new T[]{…}` or collect them in a `Vec<T>` | JUX-LANG-V1 §5.5 |
| `E0459`  | A type parameter's `extends` bound names a type no other type can extend: a Rust type (`rust.std.Vec`), a record, an enum, a primitive or `String`. The bound admits only that type, so write the type where the parameter was used, or bound the parameter by an interface; a `final` Jux class is still a legal bound | Type system §T.4.6 / `ERRATA.md` E135 |
| `E0460`  | Non-void function can finish without returning a value (missing return; conservative, JLS-14.21-style reachability) | Semantics §S.4.6 |
| `E0464`  | Reassignment of a `final`/`const` binding (parameter or local) | §M.14.2 |
| `E0465`  | Reassignment of a `final`/`const` field outside its declaration initializer or a constructor / `init` block | §5.6 |
| `E0466`  | Invalid parameter binding-mode combination (`ref`+`weak`, `ref`/`weak` on varargs, `weak`+default) | §M.14.5 |
| `E0467`  | A defaulted parameter precedes a non-defaulted parameter | §M.14.4 |
| `E0461`  | `sizeof` of a generic type written without its type arguments | JUX-LANG-V1 §5.9.4 |
| `E0462`  | `sizeof` of a type with a wildcard (`?`) argument | JUX-LANG-V1 §5.9.4 |
| `E0463`  | `sizeof(void)` | JUX-LANG-V1 §5.9.4 |
| `E0468`  | A `T[N]` array cannot be shared with a `T[]` slot here: one local handed to both a `T[]` and a `T[N]` slot, or a fixed-size parameter or field handed to a `T[]` slot | JUX-LANG-V1 §5.5 / ERRATA E42 |
| `E0469`  | A foreign method whose return type is an associated-type projection the binder could not resolve | Bindgen §G.6.4.6 / ERRATA E86 |
| `E0470`  | Annotation applied outside its `@Target` set | Annotations §A.13        |
| `E0471`  | Runtime annotation read requires reflection *(reserved)* | Annotations §A.13         |
| `E0472`  | Missing required annotation parameter   | Annotations §A.13              |
| `E0473`  | Annotation is not `@Repeatable` but appears more than once | Annotations §A.13 |
| `E0474`  | Wrong type for annotation parameter     | Annotations §A.13              |
| `E0475`  | Ambiguous overloaded call: several members apply and none is more specific; likewise an operator overloaded by operand type that two members take equally well | Type system §T.3.3, Operators §O.2.3 |
| `E0478`  | Write through a `? extends` wildcard (read-only in `T`) | Type system §T.2.2 |
| `E0479`  | `s.length` on a String: pick `byteLength` or `charLength` | Semantics §S.3.2 |
| `E0481`  | A file's public type must be the only one and share the file's name | JUX-LANG-V1 §3.1 |
| `E0482`  | `I.super.m()` outside an instance member of a class that directly implements `I`, or `I.super` used as a value | Type system §T.8.3 |
| `E0483`  | `I.super.m()` names a method `I` declares without a default body | Type system §T.8.3 |
| `E0484`  | An arithmetic or bitwise operator (or its compound assignment), or a `..` / `..=` range, on a user type that declares no such operator, with no free-function operator for the operands | Operators §O.2.3, §O.2.4, §O.2.6 |
| `E0485`  | A function whose return type is `never` can reach the end of its body; every path must throw, loop forever, or call another `never` function | Core lib §K.4.1 |
| `E0486`  | A `return` inside a function whose return type is `never` | Core lib §K.4.1 |
| `E0487`  | The time span given to `withTimeout` or `Task.delay` is neither milliseconds (an integer) nor a `Duration` | Async §18.1.9 |
| `E0489`  | An `any` used for something other than `===`, `=>` or its text: a member, an operator, indexing, `==` | Type system §T.1.2 |
| `E0490`  | A `sealed enum`'s `permits` list does not name exactly its variants | LANG-V1 §7.7.6 / `ERRATA.md` E33 |
| `E0491`  | A record's compact constructor reads `this`, `return`s, or is declared twice | LANG-V1 §7.6.1 |
| `E0492`  | An additional record constructor does not begin with `this(...)` | LANG-V1 §7.6.1 |
| `E0493`  | An additional record constructor redeclares the canonical one (the header's parameter types) | LANG-V1 §7.6.1 |
| `E0494`  | An enum's per-variant field is not `final` | LANG-V1 §7.7.4 |
| `E0495`  | An enum constructor does more than give each field its value once | LANG-V1 §7.7.4 / `ERRATA.md` E34 |
| `E0496`  | Variant arguments without an enum constructor, a payload variant in an enum with one, or a generic enum with one | LANG-V1 §7.7.4 / `ERRATA.md` E34 |
| `E0497`  | A cycle among static-field initializers: no order initializes them | Semantics §S.4.2 / `ERRATA.md` E89 |
| `E0498`  | A `type` alias that stands for itself, directly or through other aliases (`type A = B; type B = A;`): it names no type | Type system §T.1 / `ERRATA.md` E133 |
| `E0499`  | An instance field initializer reads a field of its own class that holds no value yet: one declared after it, or one only the constructor body assigns (it runs after the class's initializers), whose type has no default value (a class, an interface, a function type, a type parameter) | LANG-V1 §7.3.1 / `ERRATA.md` E139, E140 |
| `E0480`  | `s[i]` on a String: pick `bytes()` or `chars()`          | Semantics §S.3.2 |
| `E0476`  | Comparisons chained (`a < b < c`): the middle result is a `bool` | Grammar §A.4 |
| `E0477`  | `@Test` / test hook on a method, or on a function with parameters or a non-`void` return | Testing §TS.1 |
| `E0417`  | Unknown type name in a type position                  | Type system §T.1               |
| `E0418`  | A field, property or method reached on a `T?` receiver no null test has narrowed; also an operator (arithmetic, bitwise, shift, ordering, logical, unary, compound assignment) applied to such an operand | LANG-V1 §7.10 |
| `E0419`  | An intersection bound names two classes (`T extends Animal & Machine`): a class extends one class, so no argument is both; keep one class (the more derived one when they are related) and any number of interfaces | Type system §T.4.6 / `ERRATA.md` E135 |

> **Collision history (resolved 2026-06-12):** the inference-failure
> diagnostic ("generic type inference has no solution", §T.4.2) originally
> shipped printing `E0431`, colliding with the method-modifier check above.
> It now prints **`E0453`** — the slot this catalog had reserved for §T.4.2
> all along. (An earlier revision of this note proposed `E0446`; that slot
> was since allocated to "generic argument violates its `extends` bound"
> during the generics wave, so the catalog's own §T.4.2 reservation was
> used instead.)

### Borrow Checker, `unsafe` and FFI (`E0500–E0599`)

The band opened as the borrow checker's, and `E0500`–`E0505` are still
reserved for it. `E0506` onward are the `unsafe` / C-interop checks, which
landed here first and cannot be moved: §D.5.1 forbids reassigning a published
code, and all of `E0506`–`E0510` are emitted today.

> **Jux has no user-visible borrow checker, and is not getting one.**
>
> This is a decision, not a gap. Every class lowers to a shared handle
> (`Rc<RefCell<T>>`, §CR), so a Jux program has no borrows for a user to get
> wrong: aliasing is the normal case and the language is designed around it,
> the way Java is. There is no `&`, no lifetime to name, and nothing a
> programmer could write that `E0500`–`E0505`, `E0610`–`E0612` or `E0820`
> would refuse.
>
> Those nine codes stay allocated because §D.5.1 forbids reusing a number, and
> they stay *(reserved)* because a specification that describes checks the
> compiler cannot perform is making a promise in the user's name. If the
> representation model ever gains a tier where a borrow IS visible, this is the
> band to build in. Until then, treat the absence as intended.
>
> What does the work instead: the shared-handle discipline is enforced at
> lowering time (§CR.4.1's statement-scoped borrows), and a program that would
> alias itself into trouble gets a runtime `RefCell` panic rather than a
> compile error. That is the honest trade Phase 1 makes.

| Code     | Description                                                | Source                         |
|----------|------------------------------------------------------------|--------------------------------|
| `E0500`  | Cannot use value: borrowed *(reserved)*                     | Type system §T.7               |
| `E0501`  | Borrow outlives source *(reserved)*                          | Type system §T.7               |
| `E0502`  | Cannot mutate while borrowed (whole-object rule) *(reserved)*| Inheritance §6.9.1, §6.9.7    |
| `E0503`  | Cannot move while borrowed *(reserved)*                     | Type system §T.7               |
| `E0504`  | Use after move *(reserved)*                                 | Lowering §C.6.1                |
| `E0505`  | Cannot hold exclusive borrow across `await` *(reserved)*     | Async §18.1.6                 |
| `E0506`  | `unsafe` operation outside `unsafe` block                    | Layout-ABI §L.5.2              |
| `E0507`  | `delete` is not a Jux keyword — use a `drop { }` block       | Missing-defs §M (drop blocks)  |
| `E0508`  | Type has no stable C representation in an FFI signature      | Layout-ABI §L.4                |
| `E0509`  | `@layout(c)` on a non-aggregate (use a `struct`)             | Layout-ABI §L.1.2              |
| `E0510`  | Explicit discriminant outside a C enum                       | Layout-ABI §L.2                |
| `E0512`  | Interpolating an expression of type `void`                   | Semantics §S.3.5               |
| `E0513`  | A function given where a function pointer is expected does not fit it: not a free function, generic, overloaded, declares `throws`, or its parameters or result do not correspond | Layout-ABI §L.6.4 |
| `E0514`  | A lambda that captures a local, a parameter, a field or `this` is given where a function pointer is expected | Layout-ABI §L.6.4 |
| `E0515`  | A method called through a class pointer (`(*p).get()`): the pointer reaches the object's fields, not its methods | Layout-ABI §L.6.5 |
| `E0516`  | `&` of something that is not a place: a literal, a call, an arithmetic result, or a class object's field | Layout-ABI §L.6.1a |
| `E0517`  | `*` on a value that is not a pointer, or on a `void*` | Layout-ABI §L.6.1a |
| `E0518`  | An operation pointers do not have: a non-integer step, stepping a `void*`, `p + q`, `p * n`, a bitwise operator | Layout-ABI §L.6.1a |
| `E0519`  | An `@align(N)` that cannot hold: `N` not an integer literal, not a power of two, above 2^29, or below an alignment a field already needs | Layout-ABI §L.1.4, ERRATA E62 |
| `E0520`  | `@align` where it cannot apply: a field, an enum or an interface | Layout-ABI §L.1.4, ERRATA E62 |
| `E0521`  | `array as T*` that cannot give a lasting pointer: a temporary array, a nested array, or a pointer-to-pointer target | Layout-ABI §L.6.3 |
| `E0522`  | Invalid `transmute<A, B>(value)`: wrong argument count, or sizes not equal on every target | Layout-ABI §L.7.4, ERRATA E63 |
| `E0523`  | A `ref` return type, deferred in Phase 1 | JUX-MISSING-DEFS §M.13.2 |
| `E0524`  | A nested `ref` (`ref ref T`) | JUX-MISSING-DEFS §M.13.4 |
| `E0526`  | A `ref` generic argument (`Vec<ref int>`) | JUX-MISSING-DEFS §M.13.4 |
| `E0527`  | `@export(convention = ...)` names a convention the compiler cannot give the export: a name that is not a convention, or `"Stdcall"`/`"Fastcall"`/`"Vectorcall"` (every export uses the C convention today) | Layout-ABI §L.4.1 / `ERRATA.md` E131 |

### Lowering (`E0600–E0699`)

| Code     | Description                                                | Source                         |
|----------|------------------------------------------------------------|--------------------------------|
| `E0600`  | Field not definitely assigned                               | Semantics §S.4.5               |
| `E0601`  | Local read before it is definitely assigned                 | Semantics §S.4.6               |
| `E0620`  | A type parameter on a polymorphic-recursion cycle is held, in a bound, inside a foreign generic type whose shape the compiler does not know (`T extends Rel<OnceLock<T>>`): the erased value cannot be converted into it | Type system §T.4.6 / `ERRATA.md` E145 |
| `E0610`  | `drop` block in `jux-core` may not throw *(reserved)*       | Semantics §S.5.3               |
| `E0611`  | Use of moved-from binding *(reserved)*                      | Lowering §C.6.1                |
| `E0612`  | Conditional move requires re-initialization on join *(reserved)*| Lowering §C.6.1                |

### Async / Generators (`E0700–E0799`)

| Code     | Description                                                | Source                         |
|----------|------------------------------------------------------------|--------------------------------|
| `E0700`  | `await` requires async context; so does `task.await()`, the keyword's method spelling (§18.1.4) | Async §18.1.2, §18.1.4 / `ERRATA.md` E146 |
| `E0701`  | `async` not available in current profile                     | Async §18.1.11                |
| `E0702`  | A `Worker.spawn` closure captures a value that is not transferable: a function value, an interface handle, a stream, a `ref` binding, or a class or record holding one. (A collection is never a copy any more, captured or held by a shared object, and writing it is not an error: `ERRATA.md` E147 and E150 retired every copy case.) | Async §18.2 / ERRATA E27, E147, E150 |
| `E0710`  | `throw` requires `Exception` or subtype                      | Exceptions §X.2.1              |
| `E0711`  | Uncaught checked exception must be caught or declared in `throws` | Exceptions §X.1.3        |
| `E0720`  | Unreachable `catch` clause                                   | Exceptions §X.3.4              |
| `E0721`  | Multi-catch types must be unrelated                         | Exceptions §X.3.6              |
| `E0730`  | `?` operator's enclosing function has incompatible return    | Exceptions §X.4.1              |
| `E0731`  | `?` requires explicit error-type conversion                 | Exceptions §X.4.3              |
| `E0703`  | `for await` requires an async context                       | Async §18.6                    |
| `E0704`  | `for await` requires a `Stream<T>` (and a stream requires `for await`) | Async §18.6         |
| `E0705`  | Async call is never awaited                                 | Async §18.1.2                  |
| `E0706`  | Async `try` mutates a local captured from outside it        | Async §18.1.6                  |
| `E0707`  | A task is used after it was consumed: awaited, `blockingGet()`, `map`/`flatMap`, or passed to `Task.all`/`any`/`race`/`allSettled` (a task yields its result once) | Async §18.1.4 / `ERRATA.md` E116 |
| `E0708`  | `spawn(x)` given the result of a call that is not async: the call has already run, so there is no task to start; `spawn` takes a function or an async call's future | JUX-LANG-V1 §10.1.3 / `ERRATA.md` E131 |

### Const Evaluation (`E0800–E0899`)

| Code     | Description                                                | Source                         |
|----------|------------------------------------------------------------|--------------------------------|
| `E0800`  | `unsafe` operation in const context *(reserved)*            | Type system §T.11              |
| `E0810`  | Operation requires `unsafe` block *(reserved)*               | Layout-ABI §L.5.2              |
| `E0820`  | Inferred closure capture violates lifetime *(reserved)*     | Type system §T.9.4            |
| `E0830`  | `protected` member access through unrelated type *(reserved)*| Type system §T.10.3           |
| `E0840`  | Const evaluation exceeded resource limits                    | Type system §T.11.4           |
| `E0841`  | Non-const operation in const context                         | Type system §T.11.6           |
| `E0842`  | Const evaluation panicked at compile time                    | Type system §T.11.6           |
| `E0850`  | Heap-requiring construct in `jux-core` *(reserved)*          | Pipeline §C.2.6                |

### Backend / Codegen (`E0900–E0999`)

| Code     | Description                                                | Source                         |
|----------|------------------------------------------------------------|--------------------------------|
| `E0900`  | Backend cannot lower construct: rustc rejected the Rust the backend emitted, at the fast lowering level and again at the safe level the driver retries with (the functions rustc refused, then the whole program; a successful retry is silent). An internal compiler error, reported at the Jux line of the fast lowering's error with the rustc code as a note, exit status 101. Under `JUX_SELFCHECK=1` a retry that succeeded is itself an `E0900` per function, "`C.m` compiled only in compatibility mode", quoting the fast lowering's rustc error. Also raised, under `JUX_SELFCHECK=1`, by the borrow self-check for a cell conflict it finds in the emitted Rust ("the compiler would emit a borrow conflict here"), and by the leak guard in place of a diagnostic whose text would show Rust ("this diagnostic's text was not written in Jux terms", naming the code it replaces; under `JUX_SELFCHECK=1` the guard stops the compiler instead). The safe level covers the ownership, borrow and inference families (E130) and, since sweep C, the type and trait families a backend judgement causes: a missing derived bound (rustc `E0277`, `E0599`), a stale overload pick (`E0061`), an unconverted numeric boundary (`E0308`, `E0277`), a relative type path (`E0433`, `E0412`), an uninferable type argument (`E0282`, `E0283`) and a binding without `mut` (`E0596`, `E0384`) | Pipeline §C.9.4 / `ERRATA.md` E116, E119, E129, E130, E146 |
| `E0901`  | The project's `jux.toml` cannot be read, or is not valid TOML | Build system §B.2.5 / `ERRATA.md` E106 |
| `E0902`  | The manifest has no `[package]` table, or a `[package]` with no `name` (a `[workspace]`-only manifest is exempt) | Build system §B.2.5 / `ERRATA.md` E106 |
| `E0903`  | A `[package]` value this compiler cannot honour: a `name` with a character the package grammar forbids, a non-SemVer `version`, or an `edition` other than `"2026"` | Build system §B.2.5 / `ERRATA.md` E106 |
| `E0904`  | `--target` names a target whose Rust standard library is not installed (`rustup target add` it) | Build system §B.14 / `ERRATA.md` E116 |
| `E0905`  | A dependency of the program could not be fetched or built: the build of an accepted program failed with no compiler error in it (a registry out of reach, a version that does not exist, a dependency's own build step). The build tools' report is shown only under `--verbose` | Build system §B.5.4 / `ERRATA.md` E129 |
| `E0906`  | The program could not be linked: a native library named by `@extern(lib=...)` or `[ffi.*]` was not found, or the linker failed | Build system §B.14 / `ERRATA.md` E116 |
| `E0907`  | A `.jux.d` stub has a body, or stops parsing as declarations and reads as statements: an internal bindgen error, reported against the stub with the line it stopped at, never as a duplicate `main` of the program | Bindgen §G.12 / `ERRATA.md` E128 |
| `E0908`  | A linkage the target cannot provide: `linkage = "framework"` in an `[ffi.*]` entry on a non-Apple target (dynamic linkage in the `core` profile, §B.14.6, is the same code and is not checked yet) | Build system §B.14.6 / `ERRATA.md` E116 |
| `E0909`  | Not yet available in a native build: the program uses a construct a native build cannot compile yet. The program is valid Jux and builds the default way | `JUX-NATIVE-PHASE1.md` §2 |
| `E0909`  | C++ template referenced without `instantiate` *(reserved)*   | Bindgen §G.8.4 / `ERRATA.md` E25 |
| `E0910`  | `init` block escapes `this` *(reserved)*                     | Missing-defs §M.1.3            |
| `E0930`  | Conflicting operator declarations (`<=>` plus an individual ordering operator); also: auto-derive cannot satisfy required interface | Operators §O.2.1 / §O.5.1 |
| `E0931`  | `operator==` defined without `operator hash`                 | Operators §O.2.7               |
| `E0932`  | An operator must be `public`                                 | Operators §O.2.8               |
| `E0933`  | A type with no `operator hash` used as a hash key (`HashMap` key, `HashSet` element) or given `.operator hash()`: a function value, an array, a collection, a float by itself, or a type holding one | Operators §O.3.1 / §O.2.7 |
| `E0935`  | Call to a `delete`d operator                                 | Operators §O.3.4               |
| `E0936`  | An interface operator that is not an abstract binary arithmetic or bitwise operator (a body, other than one operand, or `==`, `string`, indexing and the like); or an operator with no body outside an interface | LANG-V1 §7.14.6 |
| `E0940`  | Out-parameter not assigned on every path                    | Missing-defs §M.4.2            |
| `E0942`  | `out` argument is not an assignable place                   | Missing-defs §M.4.2            |
| `E0943`  | `out` argument / parameter disagreement                     | Missing-defs §M.4             |
| `E0944`  | Misuse of the `out` parameter modifier (`out` + `final`/`ref`/`weak`/varargs/default, or on a constructor param) | Missing-defs §M.4.1 / §M.14.5 |
| `E0941`  | No matching operator definition for required capability     | Operators §O.5.1               |
| `E0950`  | Orphan free-function operator: no operand (nor a record/struct/enum result) is declared by this program | Runtime/ABI §R.3.1, ERRATA E65 |
| `E0951`  | The same free-function operator declared twice for the same operand types | Runtime/ABI §R.3.3, ERRATA E65 |
| `E0952`  | Orphan free-function operator definition *(reserved: a free `operator hash`/`string` cannot be written, ERRATA E65)* | Runtime/ABI §R.3.6 |
| `E0953`  | A class compared by identity (`===`, `!==`) was selected as a value representation (Inline or `Box`). The selector's own check: it escalates past this, so the code reports a selector that did not | Class representation §CR.7 / `ERRATA.md` E121 |
| `E0954`  | A `weak` field or parameter targets a class selected as a value representation. The selector's own check, as `E0953` | Class representation §CR.7 / `ERRATA.md` E121 |
| `E0955`  | A class whose fields, followed through other classes' fields, contain itself was selected as a value representation. The selector's own check, as `E0953` | Class representation §CR.7 / `ERRATA.md` E121 |
| `E0961`  | Mutable static requires thread-safe wrapper *(reserved)*     | Missing-defs §M.12.3           |
| `E0970`  | Write to a read-only or computed (get-only) property outside its settable window | Missing-defs §M.7.2 / Properties §P.1.5 |
| `E0972`  | Property accessor visibility violation (setter more visible than getter; `private set` written from outside) | Missing-defs §M.7.2 / §M.7.7 / Properties §P.1.3 / §P.3.5 |
| `E0973`  | Direct assignment to a bound property *(reserved)*          | Properties §P.4.2              |
| `E0974`  | `bindBidirectional` called with mismatched property types   | Properties §P.4.3              |
| `E0975`  | `observer<T>` lambda shape does not match any accepted form | Properties §P.2.2              |
| `E0981`  | An observer field's initializer lambda uses the object it belongs to (`this` or a bare instance member): an observer is attached while the object is built. Any other field initializer may use the object (`ERRATA.md` E139) | ERRATA E43 |
| `E0980`  | Method reference is ambiguous: several overloads (or constructors) and no expected function type picks exactly one | Missing-defs §M.8.3            |
| `E0991`  | Inner classes not supported *(reserved)*                    | Missing-defs §M.9.2            |
| `E0992`  | Anonymous classes not supported *(reserved)*                | Missing-defs §M.9.2            |
| `E0993`  | Local classes not supported                                 | Missing-defs §M.9.2            |
| `E0990`  | `yield` outside a generator's own body: in a lambda, a constructor, or a switch expression's arm (Java's arm-value `yield`) | Missing-defs §M.2.1 |
| `E0994`  | `return` with a value inside a generator                     | Missing-defs §M.2.4            |
| `E0995`  | An interface's default method is a generator (its iterator would outlive the object it borrows) | Missing-defs §M.2.4 |
| `E0996`  | A generator's return type is not `Iterator<T>` (`Stream<T>` when `async`) | Missing-defs §M.2.1 |
| `E0997`  | `yield` inside an `unsafe { }` block                         | Missing-defs §M.2.4            |

> **These three do not describe the compiler as it stands (checked 2026-09-09).**
>
> `E0992` is retired in all but number. Anonymous classes ARE supported:
> `new Initializable() { … }` compiles and runs, and
> `examples/stress_anonymous_minimal.jux` is one of several gating it. The
> restriction the code names no longer exists, so nothing will ever raise it.
> It keeps its number because §D.5.1 forbids reuse.
>
> `E0993` is raised (since 2026-09-13) for a `class`, `interface`, `enum`,
> `record` or `struct` declared inside a function body, once, with the
> alternatives; the declaration is skipped so the rest of the body still
> parses. Before that the parser produced a cascade that ended by reporting
> `E0320 multiple entry points` for the one function it had split in two.
>
> `E0991` is genuinely reserved. Static nested types work (§M.9.1,
> `examples/nested_types.jux`); a non-static inner class holding an implicit
> reference to its enclosing instance does not.

### Warnings (`W0100–W0999`)

| Code     | Description                                                | Source                         |
|----------|------------------------------------------------------------|--------------------------------|
| `W0001`  | Doc comment in non-attaching position *(reserved)*          | Grammar §A.1.2                 |
| `W0240`  | `@Derive(...)` is a no-op (operators auto-derive) — remove the annotation | Missing-defs §M.3 / Operators §O.9 |
| `W0241`  | Unknown annotation: neither built in nor declared (often a misspelling) | Annotations §A.12 |
| `W0242`  | `@lint(...)` names neither a lint nor a warning code, so it sets nothing | Diagnostics §D.5.4 |
| `W0470`  | Override of an inherited class method without `@Override` | JUX-LANG-V1 §7.4.1 |
| `W0490`  | `ref` on a type that is already a reference (class, interface, array, collection) | JUX-MISSING-DEFS §M.13.2, ERRATA E84 |
| `W0491`  | Use of a `@Deprecated` declaration: a call to a deprecated function, method or constructor, quoting the declaration's `message`. A crate's `#[deprecated]` item reaches its stub as `@Deprecated` | Bindgen §G.5.8 / ERRATA E132 |
| `W0301`  | Equality chained with reference identity *(reserved)*       | Grammar §A.4                   |
| `W0305`  | Two foreign symbols map to one Jux name; the second is renamed *(reserved)* | Bindgen §G.12 |
| `W0306`  | C-pointer ownership defaulted to `borrow` *(reserved)*       | Bindgen §G.12                  |
| `W0307`  | A foreign item was skipped (macro, unmappable type) *(reserved)* | Bindgen §G.12              |
| `W0457`  | Un-annotated reference cycle (strong field re-references owning class) will leak — mark a back-edge `weak` | JUX-LANG-V1 §6.5 |
| `W0530`  | Cyclic class initialization within a module *(retired: the check is the error `E0497`, ERRATA E93; the number is not reused)* | Semantics §S.4.2 |
| `W0720`  | `return` inside `finally` discards exception                | Exceptions §X.3.5              |
| `W0820`  | `unsafe` block missing `// SAFETY:` justification (raised by `juxc --check`, `jux check` and the editor; by a build only when the package's `[lints]` names it, §D.5.4) | Layout-ABI §L.5.5 |
| `W0901`  | A required `[package]` key is absent and was defaulted (`version` → `0.0.0`, `edition` → `"2026"`) | Build system §B.2.5 / `ERRATA.md` E106 |
| `W0902`  | An unknown key or table in `jux.toml`: nothing reads it | Build system §B.2.5 / `ERRATA.md` E106 |
| `W0903`  | A `package.name` that is legal but not reverse-DNS shaped: a dotted name whose first segment holds `_` (a single segment is clean) | Build system §B.2.3 / `ERRATA.md` E106 |
| `W0906`  | An `[ffi.*]` entry no `@extern` block names; it is not linked | Build system §B.14 / `ERRATA.md` E116 |
| `W0960`  | Mutable static in single-threaded profile *(reserved)*       | Missing-defs §M.12.3           |
| `W0970`  | `observer<T>` attached but never detached and target has no `drop` *(reserved)*| Properties §P.6         |
| `W0971`  | Property declared `{ get; set; }` but never observed or bound *(reserved)*| Properties §P.7.2            |
| `W0972`  | Binding source property has `private set` — binding will never update *(reserved)*| Properties §P.6      |
| `W0973`  | Early `return` in a custom setter body may skip the observer fire *(reserved)*| Properties §P.7.6        |
| `W0974`  | Property name not PascalCase (naming convention — preferred, never an error) | Properties §P.1.1 / §P.7.1 |

### Notes (`N0xxx`)

Notes don't have stable codes; they are auxiliary spans attached to a primary error. Some categories of recurring notes get tag-style codes (`N1001` for "candidate defined here", `N1002` for "borrowed at this point") for the catalog page, but they aren't surfaced to users — only the primary error code is what programmers look up.

---

## §D.5 — Stability and Lifecycle

### D.5.1. Code Allocation Discipline

- **A code, once published, cannot be reassigned.** `E0450` means "ambiguous overload" forever.
- **A code can be marked `deprecated`** when a check is removed (because the underlying language rule changed). The code then reports `note: code E0450 is deprecated; this check no longer applies` if a stale tool emits it. The number is not reused.
- **New codes** are allocated at the end of each phase's range. The compiler maintainer keeps a registry; PRs that introduce diagnostics also update this catalog.

### D.5.2. Documentation Per Code

Every code gets a docs page at `https://docs.jux-lang.org/diag/E####` containing:

- Title (one line, matches the diagnostic message).
- "What this means" section.
- Minimal example code that triggers the error.
- "Why this is rejected" section.
- "How to fix it" section with corrected code.

The docs page is auto-generated from a `diag.toml` file in the compiler repository:

```toml
[E0450]
title = "Ambiguous overload"
since = "0.1.0"
phase = "tycheck"
description = """
Multiple overloads of a function or method are applicable to a call,
and the resolution rules in §T.3 cannot pick a unique most-specific candidate.
"""

[[E0450.example]]
title = "Untyped literal"
code = '''
public void log(int code) { ... }
public void log(String message) { ... }
log(value);    // ambiguous if value's type is too general
'''

[[E0450.fix]]
title = "Cast the argument"
code = '''
log(value as int);
'''
```

### D.5.3. The `juxc explain` Subcommand

```
juxc explain E0450
```

Prints the docs page for the named code in the terminal. This works offline (the doc text is bundled with the compiler).

### D.5.4. Lint Configuration

Every warning is a lint: its level is configurable per package, per
declaration, and for a whole build.

```toml
# in jux.toml
[lints]
warnings-as-errors = false             # default: false
all = "warn"                            # default level for unlisted lints
unused-import = "deny"
shadowed-name = "warn"
unsafe-without-justification = "deny"
W0470 = "allow"                         # any warning code is a key too
```

Levels: `allow` (silent), `warn` (emit warning), `deny` (emit error). The level can be overridden for one declaration, and everything inside it, via attribute:

```jux
@lint(allow = "shadowed-name")
public class Builder { ... }

@lint(deny = {"W0820", "W0457"})
void lowLevel() { ... }
```

**Keys.** A key is a lint name from the table below or a warning code
(`W0820`; written as `juxc explain` accepts it, so `w820` is the same key).
There are no `L####` codes: a lint reports under its warning code, and the
name is an alias for it.

| Lint name                      | Code    | Status in v0.1 |
|--------------------------------|---------|----------------|
| `unsafe-without-justification` | `W0820` | raised |
| `unused-import`                | --      | specified, not raised yet |
| `shadowed-name`                | --      | specified, not raised yet |

**Validation** (with the rest of the manifest, `JUX-BUILD-SYSTEM-ADDENDUM.md`
§B.2.5). A value that is not a level, a `warnings-as-errors` that is not a
boolean, and an error code as a key (`E0410 = "allow"`: an error has no level)
are `E0903`. A key that names nothing is `W0902`, as any unread key is; so is a
lint named above that is not raised yet, whose setting is legal and has no
effect. In source, `@lint` takes the keys `allow`, `warn` and `deny`, each a
string or an array of strings: any other key is `E0448`, a value that is not a
string (or an error code) is `E0474`, and a string that names no lint is
`W0242`.

**Precedence**, innermost first: the nearest enclosing `@lint` that names the
warning, then the per-lint key of the `[lints]` table of the package the file
belongs to, then that table's `all`, then `warn`. Last, whatever is still a
warning becomes an error under `warnings-as-errors = true` or the command-line
`-Werror` (same as `--deny-warnings`, on both `jux` and `juxc`). `allow` wins
over `-Werror`: a silenced warning is not reported at all.

**What a promoted warning looks like.** It keeps its `W` code, is reported
with severity `error`, fails the build like any error, and carries a note
naming the setting that promoted it, so an author who did not know they had
asked for the error can find out where it came from.

**Scope.** Each package's `[lints]` governs that package's own files; a path
dependency is governed by its own table, not its consumer's. The manifest's
own warnings (`W0901`-`W0903`) answer to the table in it. `-Werror` governs
the whole build. A file under no package has only the defaults.

**Review lints and builds.** `W0820` is a review lint: `juxc --check`, `jux
check` and the editor raise it, and a build does not -- unless the package's
`[lints]` names it (by code or by name), because a table that says
`unsafe-without-justification = "deny"` is asking the build to enforce it. An
`@lint` alone does not make a build raise it.

New lints are added with each compiler release at minor-version bumps.

### D.5.5. The Stability Promise

| Item                              | Stability                                  |
|-----------------------------------|--------------------------------------------|
| Code numbers (`E####`, `W####`)    | Stable forever — no reassignment           |
| Code message text                  | Stable for one major version; may improve  |
| Diagnostic JSON schema             | Stable for one major version; additive change OK |
| Span byte offsets                  | Stable per-source-version                   |
| Hint code-action edits             | Best-effort; may improve with each release  |
| Docs URLs                          | Stable forever; old codes redirect to current docs |

CI scripts that grep on `error[E####]` continue to work across compiler versions.

### D.5.6. Editor Integration

LSP (per `JUX-COMPILER-PIPELINE-ADDENDUM.md` §C.11.4) emits diagnostics in the JSON schema above, with one exception: the `docs_url` is converted to a clickable link in the editor. Some editors also display the code-action as a quick-fix.

---

## Summary

This addendum:

- Specifies the **diagnostic format** (terminal, compact, short, JSON).
- Locks the **JSON schema** for machine consumption.
- Allocates **code ranges by compiler phase**.
- Catalogs **every diagnostic code** referenced across the spec, with its source and meaning.
- Establishes the **stability promise** so codes can be safely memorized and tooled around.

Every prior addendum's `E####` reference now resolves to a concrete catalog entry. The codes form a stable contract between the compiler, its tooling, and its users.

---

*End of diagnostics addendum. The Tier-1 set is complete: build system, runtime/ABI, diagnostics. The Phase-1 implementer now has every concrete plumbing detail spec'd.*
