# Jux Native Backend — Phase 1

**Status:** implemented on branch `native-compiler`. Phase 1 of
`JUX-NATIVE-BACKEND-STUDY.md` §8: hello world and a first language subset on
Windows x86-64, behind `--backend native`. The Rust backend stays the default.

## 1. What phase 1 delivers

```text
juxc --backend native --run hello.jux
juxc: built target\native\hello.exe with the native backend (1536 bytes: 227 code, 22 data)
Hello, world!
```

The executable is produced entirely inside `juxc`: no Rust is generated, and
no `cargo`, `rustc`, C compiler, assembler or linker runs.

```text
checked AST ──juxc-native::lower──▶ LIR ──prune──▶ verify ──juxc-codegen──▶ Object ──juxc-link──▶ .exe
                                     ▲
                       juxc-sys shims (entry, print, panic)
```

| Crate | Role | Rux counterpart (reference, MIT) |
|---|---|---|
| `juxc-lir` | LIR types, builder, verifier, pruning, text form | `Compiler/Ir/Lir` |
| `juxc-object` | sections, symbols, relocations | `Compiler/Object/Rcu` |
| `juxc-codegen` | x86-64 encoding and code generation, Microsoft x64 ABI | `Compiler/CodeGen/X86_64` |
| `juxc-link` | PE32+ writer: layout, imports, relocation | `Compiler/Linker/Pe` |
| `juxc-sys` | OS shims written as LIR; not a runtime | Rux `Packages/Windows` |
| `juxc-native` | Jux AST to LIR lowering; pipeline | `Compiler/Lowering` |

The code is written for Jux, in Rust, following Rux's architecture; it is
not a line-by-line translation.

### Command line

| Flag | Effect |
|---|---|
| `--backend native` | use the native backend (`rust` is the default) |
| `--run` | run the executable after building, forwarding its exit code |
| `--emit-dir <dir>` | where `<name>.exe` goes (default `target/native/` under the project root or the input's folder) |
| `--name <name>` | executable name (default: input stem or the manifest's first `[[bin]]`) |
| `--emit-lir` | also write `<name>.lir`, the pruned LIR in text form |

`--build` is implied: the native backend always produces the executable.

## 2. The language subset

Phase 1 compiles programs made of **top-level functions** using:

| Area | Supported |
|---|---|
| Types | signed `byte`, `short`, `i32`, `long`, `int` (and `i8 i16 i64`); unsigned `ubyte`, `ushort`, `u32`, `ulong`, `uint` (and `u8 u16 u64`); `char`; `bool` (also spelled `boolean`); `String` (literals only) |
| Constants | top-level `const` / `final`, typed or inferred, of any type above, defined in terms of each other in any order |
| Functions | top-level, any number of parameters, overloads by parameter type, recursion, `void main()` or `int main()` (exit code) |
| Locals | typed and `var` declarations, `final`, assignment, `+= -= *= /= %= &= \|= ^= <<= >>=`, `++`/`--` prefix and postfix |
| Expressions | integer, `char`, bool and string literals (`L b s u ub us uL` suffixes), `+ - * / %`, `+% -% *% <<% >>%`, `& \| ^ ~ << >>`, `== != < <= > >=`, `&& \|\| !` (short-circuit), `?:`, integer casts, calls |
| Structs and records | fields of any type above or another struct or record (nested by value), methods (instance and `static`, overloads, calling each other by bare name), struct constructors with field initializers and `this(...)`, struct construction from all fields in order, record canonical, compact and additional constructors, `record.with(field: value)`, `==`/`!=`, `print`, `@layout(c)` |
| Classes | fields of any type above (a struct by value, another class by reference), field initializers, constructors with overloads, `this(...)` and `super(...)` (or the parent's no-argument constructor implied), the implied constructor of a class without any, instance and `static` methods, static fields (`Type.x`, or `x` inside the class and its subclasses) and `static { }` blocks, single inheritance with `extends`, `abstract` classes and methods, replacing a method in a subclass (`@Override`), `final` and `private` methods, `super.method()`, nullable class types (`Node?`), `null`, `==`/`!=` by identity, type tests `x => C` with or without a binder, `print` as `Name@0x<address>` |
| Interfaces | abstract, `default` and `static` methods; `extends` of other interfaces; classes implementing several (`implements A, B`), directly or through a parent class; replacing a `default`; interface types as locals, fields, parameters and results (nullable too); calls through them; `x => I` with or without a binder; `==`/`!=` by identity |
| Anonymous structs | `{ int x, int y }` as a local, field, parameter or result type; values in full form (`{ int x = 1, var s = "a" }`) and by field names where the place gives the type (`{ x: 1, y: 2 }`, also for named structs and records); printed as `{ x: 1, y: 2 }` (`JUX-ANONYMOUS-STRUCTS.md`) |
| Statements | `if`/`else if`/`else`, `while`, `do`/`while`, C-style `for`, `break`/`continue` with or without labels, `return`, blocks, `unsafe { }` |
| Output | `print(x)` of an integer, `char` (as UTF-8), `bool`, `String`, struct, record or object; string interpolation (`$x`, `${expr}`) and `+` concatenation inside `print` |

**`int` and `uint` are pointer-sized**, as Jux defines them (they are
`isize`/`usize` in the Rust backend): 64 bits on x86-64, 32 bits on a 32-bit
chip. Use `i32`/`u32` for a fixed 32 bits. They stay distinct from `long` for
overloading even where the width is the same.

**Integer semantics** are Jux's: `+ - *` and unary `-` stop the program on
overflow (unsigned too: `0u - 1u` stops); `/` and `%` stop it on a zero
divisor and, signed, on `MIN / -1`; `<<` and `>>` stop it when the shift
amount is outside the type's width; `>>` is arithmetic on signed types and
logical on unsigned ones; comparisons follow the signedness; the
`+% -% *% <<% >>%` family wraps. Casts between integer types truncate or
extend the bit pattern (`(ubyte) 300` is 44, `(ulong) -1L` is
18446744073709551615); `char` and `bool` cast to any integer, `ubyte` to
`char`. When operands differ in width, the narrower is widened to the wider
type.

**Panics read exactly as in the default build:** the program writes
`panic: <what happened>` and `    at <file>:<line>:<col>` (the statement) to
stderr and exits with code 101, e.g. `panic: integer overflow in addition`,
`panic: / by zero`. The location is baked into the message at compile time;
no line table ships in the executable.

**Constants cost nothing at run time.** Each is folded once at compile time
by the rules above (an out-of-range value, a zero divisor, an over-wide
shift or a cycle is reported at the constant). A use is one immediate load
or a string datum; inside `print` the value joins the literal text, so
`print($"limit ${LIMIT}")` writes one literal. A local of the same name
shadows the constant.

**Structs and records are values**, as the language defines them:
assignment, passing and returning copy; a method changes the value it is
called on (`c.bump()`, `h.c.bump()`); `==` compares field by field (strings
by content); `print` writes `Name(field: value, ...)`. A value lives in
memory and a register carries its address; whatever keeps a value copies
it. A call passes the address of a fresh copy and returns through storage
the caller provides (the Microsoft x64 aggregate convention). Fields are in
declaration order at natural alignment, which is C layout, so `@layout(c)`
costs nothing extra. Printing and `==` are generated once per type, only
when used. String `==` compares length and bytes (`__jux_str_eq`).

**Classes are references.** Assignment and passing share one object, `==`
compares identity, and a nullable class type holds `null` (address 0). An
object lives on the heap, zeroed by `__jux_alloc`: a reference count
(reserved), the class id, then the fields, the root class's first. A
subclass starts with its parent's layout, so a `Rect` is a `Shape` at the
same address. Class ids are numbered depth-first, so a class and its
subclasses hold one range and `x => C` is one range check.

A call reaches a replaced method **without a table**. The whole program is
known, so a call whose receiver's static type has no subclass replacing the
method is a direct call. Otherwise it calls a dispatcher generated once per
(static type, method), which reads the class id and calls the most derived
replacement directly. No function addresses, indirect calls or relocated
tables are needed.

**Interfaces dispatch the same way.** An interface value is the object's
address, so converting a class reference to an interface costs nothing. A
`default` method is compiled once, taking the object as `this`. For a call
of `m` through a static type (a class or an interface), the compiler works
out what `m` reaches for each class an object of that type can have: the
class's own method, an inherited one, or a `default`. One target is a
direct call. Several targets go through a dispatcher that tests ranges of
class ids sharing a target. `x => I` tests the ranges of the classes that
implement `I`.

**Static fields are globals.** Each lives in the writable `.data` section.
An initializer that folds to an integer, `bool` or `char` constant is the
global's initial value, with no code. When a class's statics need code (a
`static { }` block, or an initializer that does not fold), it gets an
initializer function guarded by one byte. That function runs the field
initializers and blocks in textual order, after the parent's initializer.
The first use of the class from outside it calls the function (§S.4.1):
reading or writing a static, calling a static method, `new`, or `=>`. Code
inside the class or a subclass skips the call, since getting there was a
use. A use that re-enters a class during its initialization sees the
state so far, as in the default build.

**Objects are not freed yet.** The reference count is in the header, but
nothing reads it: an object lives until the program ends. Freeing at the
last reference, and `drop { }`, come with ownership drops (§10). Programs
that build many short-lived objects therefore use more memory than in the
default build.

**Printing allocates nothing.** `print($"x = ${x}")` and `print("a" + n)` are
written piece by piece: literal pieces are merged at compile time, values are
formatted on the stack.

Everything else is reported, at the construct, as:

```text
hello.jux:1:1: [E0909] error: the native backend does not support classes yet
  = help: build without `--backend native`; JUX-NATIVE-PHASE1.md §2 lists what the native backend compiles today
```

One run lists every unsupported spot. `E0909` is in the master catalog
(`JUX-DIAGNOSTICS-ADDENDUM.md` §D.4). Not yet supported: generic classes and
interfaces, interface constants, records and structs implementing
interfaces, `I.super.m()`, static fields of structs and records, class operators, properties,
`drop` and `init` blocks, casts between classes, enums, arrays, strings built at run time,
floating point, pointers, lambdas, `switch`, exceptions, generics,
the standard library, `@extern`, and every target but `windows-x86_64`.

## 3. LIR

LIR (`juxc-lir`) is register-based and close to the machine. A function is a
list of blocks; each block is a list of instructions and one terminator.

| Instruction | Meaning |
|---|---|
| `Const dst, v` | `dst = v` |
| `DataAddr dst, #d` | address of read-only datum `d` |
| `GlobalAddr dst, #g` | address of writable global `g` (initial bytes in `Module::globals`) |
| `Bin dst, op, ty, a, b [check #m]` | `add sub mul sdiv srem udiv urem and or xor shl sar shr` at width `ty`; `check` stops with message `m` on overflow |
| `Cmp dst, op, a, b` | `eq ne lt le gt ge ult uge`, result `0`/`1` |
| `Un dst, op, ty, a [check #m]` | `neg bitnot not` |
| `Trunc dst, ty, a` | truncate to `ty` and sign-extend back |
| `Alloca dst, size` | address of a stack slot living for the whole function |
| `Load dst, ty, addr` / `Store ty, addr, val` | memory access, loads sign-extend |
| `Call [dst], callee, args` | `@function` of the module or `dll!name` import |

Terminators: `jump`, `branch cond, then, else`, `ret [v]`, `unreachable`.

**Value invariant.** A register holds 64 bits; a narrower integer is kept
sign-extended, a `bool` is 0 or 1. Widening is therefore free and comparisons
work on the full register.

**Locals are memory.** Each Jux local is an `Alloca` slot accessed with
`Load`/`Store`, so LIR needs no `Phi` in phase 1. Phase 2 promotes slots to
registers (mem2reg) and adds `Phi`, as Rux's LIR has.

**Pruning.** `Module::prune` keeps only functions reachable from the entry,
plus the panic shim when any checked operation remains. Data is emitted only
when code references it. This is how a program that never prints carries no
print code.

**Strings.** A Jux string datum is a little-endian `u64` byte length followed
by the UTF-8 bytes; a `String` value is a pointer to it (one word).

Example (`--emit-lir` of hello world, shims omitted):

```text
func @jux$main() {
b0:
    %0 = data #0
    call @__jux_write_str(%0)
    ret
}
```

## 4. Code generation (x86-64)

`juxc-codegen` targets the Microsoft x64 calling convention: arguments in
`rcx`, `rdx`, `r8`, `r9`, then the stack above a 32-byte shadow area; result
in `rax`; `rsp` 16-byte aligned at each call.

Phase 1 gives **every virtual register an 8-byte home** in an `rbp`-based
frame and works through `rax`/`rcx`/`rdx`. This is simple and correct; phase
2 adds a linear-scan register allocator (Rux `CodeGen/LinearScan.h`), which
is where most code size and speed comes from.

```text
[rbp + 16 + 8*i]   incoming argument i
[rbp + 8]          return address
[rbp]              saved rbp
[rbp - 8*(r+1)]    home of register r
...                alloca slots
[rsp + 32 + 8*k]   outgoing stack argument k+4
[rsp .. rsp+32)    shadow area (only when the function calls)
```

Encoding picks short forms: 8-bit displacements, `xor r32,r32` for zero,
`mov r32,imm32` for small constants, fallthrough instead of a jump to the
next block, one shared failure stub per message per function. Checked
operations test the overflow flag at 64 bits and compare against the
sign-extended result at narrower widths.

## 5. Object model

`juxc-object::Object` holds `text`, `rdata`, `data` (writable, with initial
values), symbols (`name`, section,
offset) and relocations. Phase 1 uses one relocation kind, `Rel32`
(`target - (field + 4)`), for `call rel32`, `call [rip+disp32]` and
`lea r,[rip+disp32]`. All code is position-independent.

## 6. PE writer

`juxc-link::link_pe` merges objects, resolves symbols, builds the import
tables and writes a PE32+ console executable:

```text
0x000   DOS header (MZ, e_lfanew), PE signature, COFF header, PE32+ optional
        header, 2 or 3 section headers; padded to 0x200
RVA 0x1000  .text   (CODE | EXECUTE | READ)
RVA next    .rdata  (INITIALIZED_DATA | READ): data, then the import address
            table, import descriptors, lookup tables, hint/name entries, DLL names
RVA next    .data   (INITIALIZED_DATA | READ | WRITE): writable globals, only
            when the program has some
```

- `.data` is stored in the file only up to its last nonzero byte. The
  loader zero-fills the rest, so all-zero statics add no file bytes.

- File alignment 0x200, section alignment 0x1000.
- No base relocations: code is RIP-relative, so the image is still marked
  `DYNAMIC_BASE | HIGH_ENTROPY_VA | NX_COMPAT`.
- `TimeDateStamp` is 0: identical input gives an identical file.
- Stack: 1 MiB reserved, 4 KiB committed; heap: 1 MiB reserved, 4 KiB
  committed.

## 7. `juxc-sys`: OS shims, not a runtime

| Symbol | Does | OS calls |
|---|---|---|
| `__jux_start` | entry point: calls `main`, exits with its result or 0 | `ExitProcess` |
| `__jux_write(fd, ptr, len)` | write bytes to stdout (-11) or stderr (-12) | `GetStdHandle`, `WriteFile` |
| `__jux_write_str(s)` | write a Jux string | |
| `__jux_write_u64(v)` | decimal digits into a 24-byte stack buffer, one write | |
| `__jux_write_i64(v)` | `-` when negative, then the magnitude through `__jux_write_u64` | |
| `__jux_write_char(c)` | a `char` as 1 to 4 UTF-8 bytes | |
| `__jux_str_eq(a, b)` | same length and bytes (same datum: equal at once) | |
| `__jux_write_bool(b)` | `true` / `false` | |
| `__jux_panic(msg)` | `panic: <msg>\n` to stderr, exit 101 | `ExitProcess` |
| `__jux_alloc(size)` | zeroed heap memory; stops the program with `out of memory` when there is none | `GetProcessHeap`, `HeapAlloc` |
| `__jux_write_hex(v)` | `0x` and lowercase hex digits (an object's address) | |

They are LIR functions compiled with the program and pruned like its own
code. No C runtime is linked; the only import is `kernel32.dll`.

**Known limit:** output goes through `WriteFile`, so non-ASCII text shows
correctly only when the console code page is UTF-8. Phase 3 switches console
output to `WriteConsoleW`.

## 8. Measurements

`examples/native/hello.jux`, Windows 11 x86-64. Peak memory measured with
`GetProcessMemoryInfo` after exit.

| | Native backend | Rust backend (`--release`) |
|---|---|---|
| Executable size | **1,536 bytes** (227 code, 22 data) | 176,128 bytes |
| Peak private memory | **~456 KB** | ~736–792 KB |
| Peak working set | ~3.2 MB | ~4.3–4.8 MB |

The working set of any Windows process includes shared system DLL pages
(`ntdll`, `kernel32`) and console attachment, about 3 MB here, so private
memory is the figure the program controls. `examples/native/basics.jux`
(the whole subset, with the register-home code generator) is 8,192 bytes.

## 9. Tests

- Unit tests in each crate: LIR building, verification and pruning; byte-exact
  instruction encodings; frame layout; PE layout and import resolution; a PE
  written by `juxc-link` that runs and exits 0.
- `bin/juxc/tests/native_backend.rs`: **parity tests.** Each
  `examples/native/<name>.jux` is compiled natively, run, and compared with
  golden files recorded from the default (Rust) backend: `<name>.stdout`,
  `<name>.stderr`, and the exit code. Matching them byte for byte is the
  definition of "the native backend gives Jux's semantics". Also: the hello
  world size bound (≤ 2,048 bytes), a division-by-zero panic site, and
  `E0909` reporting.

## 10. Next: phase 2

Done so far: the full integer family (unsigned types, pointer-sized `int`),
`char`, Jux's exact panic wording with source locations, and top-level
constants, structs and records, anonymous structs, and classes with
inheritance and virtual calls, static fields and `static { }` blocks, and
interfaces (all in this document). Next: strings built at run time, arrays
and generics, which the native std needs (`JUX-NATIVE-BACKEND-STUDY.md`
§9.2). Remaining: enums and `match`
through a HIR layer
(`juxc-hir`, Rux `Ir/Hir`), ownership drops and reference counting
(`JUX-NATIVE-BACKEND-STUDY.md` §6), the `pointer<T>` syntax, register
allocation, and mem2reg.
