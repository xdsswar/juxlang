# Jux Native Backend Study

**Status:** study, branch `native-compiler`. Phase 1 (section 8) is
implemented: see `JUX-NATIVE-PHASE1.md`. The rest is a plan until it moves into
an addendum. Reference implementation: `ref-only/Rux-main` (MIT,
Copyright 2025-2026 Ivan Muzyka and Rux Contributors).

## 1. Goal

Replace `juxc-backend-rust` + `cargo`/`rustc` with a compiler back end of our
own, keeping Jux syntax, features and the existing front end
(`juxc-lex`, `juxc-parse`, `juxc-resolve`, `juxc-tycheck`).

In one line: **Jux rules and syntax, no runtime, Rust-style automatic freeing,
very tiny binaries, very low memory.**

Hard requirements:

1. **Self-contained.** Jux code reaches a native executable with no assembler,
   C compiler or system linker.
2. **Link anything.** C, C++, Rust and Rux sources, objects and libraries,
   static or shared, both directions.
3. **C/C++ pointers.** Raw pointers with arithmetic, casts and C layout.
4. **No manual freeing, no GC.** The compiler frees memory, as Rust does.
5. **No runtime.** No VM, no GC, no CRT/libc, no startup machinery. The binary
   is the program's own code plus the few OS calls it makes.
6. **Very tiny, very low memory.** Smallest binary and smallest working set
   that the program allows; size and memory are tested like correctness.
7. **Any desktop platform and any chip.** The same language builds programs
   for every desktop and server operating system and firmware for any
   microcontroller (no OS). Rux targets operating systems only; chips go
   beyond it (section 7a).

## 2. What Rux gives us

Rux is a C++26 compiler (~160k lines) with its own x86-64 and AArch64 code
generators, its own object format (RCU) and its own PE, ELF and Mach-O writers,
for 8 targets (Windows, Linux, macOS, FreeBSD x x86-64, AArch64).

```text
Lexer -> Syntax -> Semantic -> AST->HIR -> HIR passes -> HIR->LIR -> LIR opt
      -> x86-64 / AArch64 codegen -> RCU objects -> link graph -> PE / ELF / Mach-O
```

| Rux area | Lines | Jux today | Plan |
|---|---|---|---|
| Lexer, Syntax | 12k | `juxc-lex`, `juxc-parse` | keep ours |
| Semantic, Types | 39k | `juxc-resolve`, `juxc-tycheck` | keep ours, adopt Rux's type set |
| Ir (HIR, LIR) | 3.8k | none | port |
| Lowering (AST->HIR->LIR) | 17k | none | port HIR->LIR, write Jux AST->HIR |
| Optimization | 11k | rustc/LLVM | port |
| CodeGen (x86-64, AArch64) | 36k | `juxc-backend-rust` (80k) | port |
| Object (RCU), Linker | 9.5k | cargo/rustc | port, then extend (section 5) |

**HIR** (`Compiler/Ir/Hir/Hir.h`) is a typed tree: patterns, `match`, interface
calls, and scheduled destruction (drop flags, partial-drop cleanup on early
exit). **LIR** (`Compiler/Ir/Lir/Lir.h`) is language-neutral SSA: `Const`,
`Alloca`, `Load`/`Store`, checked arithmetic, `Call`/`CallIndirect`, `Phi`,
`FieldPtr`/`IndexPtr`, atomics, thread-locals.

Jux lowers into HIR, because its destruction machinery is exactly what
Rust-style automatic freeing needs (section 6).

### What Rux does not give us

- **Foreign object input.** Rux's `Linker` takes only `RcuFile` objects; foreign
  libraries are reached as shared-library imports by name (`#Link`). It reads no
  COFF/ELF/Mach-O objects and no `.lib`/`.a` archives.
- **Capturing closures.** Rux function literals capture nothing.
- **Classes, inheritance, virtual dispatch.** Rux interface values (data pointer
  + method table) are the base to build on.
- **Reference-counted sharing.** Rux uses explicit owners and allocator
  handles; Jux's shared class instances need RC on top.
- **Unwinding.** Rux errors are values (`T ! E`, `throw`). Jux `try`/`catch`
  lowers onto that; no unwind tables are needed.

## 3. Integration choice

| Option | Verdict |
|---|---|
| **Port Rux's middle and back end to Rust crates** | **Chosen candidate.** One language, one build, we own and trim it. Keep Rux's MIT notice in `NOTICE`. |
| Call Rux's C++ through FFI | Rejected: needs Clang 23 / C++26, no stable internal API. |
| Emit Rux source and run `rux` | Rejected: swaps one external toolchain for a pre-1.0 one. |

Proposed crates:

```text
juxc-hir        HIR types + Jux AST -> HIR lowering
juxc-lir        LIR types, HIR -> LIR, verifier
juxc-opt        HIR/LIR passes
juxc-codegen    x86-64 first, AArch64 later; emits object model
juxc-object     object model (RCU-compatible) + readers for COFF/ELF/Mach-O/archives
juxc-link       link graph, PE/ELF/Mach-O writers
juxc-sys        not a runtime: inlinable OS shims (entry point, heap, write, exit)
```

`juxc-backend-rust` stays the default until the native back end passes the
test suite, selected by `--backend native`.

## 4. Lowering Jux features Rux lacks

- **Closures:** environment struct (captured values, owned) + code pointer; a
  closure value is two words. Non-capturing lambdas stay one code pointer.
- **Classes:** object header (reference count, class id); single inheritance
  lays fields out prefix-compatible. Implemented with whole-program dispatch
  instead of a vtable pointer: class ids are numbered depth-first, and a call
  to a replaced method goes through a generated dispatcher that tests id
  ranges and calls each replacement directly (`JUX-NATIVE-PHASE1.md` §2).
  Interfaces use Rux-style (data, table) pairs, or the same dispatch.
- **Exceptions:** functions that may throw return an outcome; `try`/`catch` is a
  branch on it. C++ exceptions are caught in generated shims (section 5).
- **Generics:** monomorphized by default; in size mode, types with the same
  layout share one instance (section 7).
- **Safety:** without rustc behind us, `juxc-tycheck` is the only checker. Any
  hole in it becomes a runtime bug, so the checker is tested as the last line.

## 5. Linking anything

```text
              +-- .jux  -> juxc-codegen -----------------+
              +-- .rux / Rux libs (RCU objects) ---------+
 juxc-link <--+-- .c/.cpp -> clang -> COFF/ELF/Mach-O ---+--> .exe / .dll / .so / .dylib / .lib / .a
              +-- .rs / crates -> one shim staticlib ----+
              +-- any .obj/.o/.lib/.a/.dll/.so/.dylib ---+
```

`juxc-link` must read COFF and ELF and Mach-O objects, MSVC and GNU archives
(including short-form import libraries), and handle what C++ puts in them:
COMDAT folding, static initializers (`.CRT$XC*`, `.init_array`), TLS, SEH
unwind data. Until it does, `linker = "lld"` in `jux.toml` falls back to a
system linker; pure-Jux projects never need it.

| Source | How Jux calls it | Tool needed at build time |
|---|---|---|
| C | libclang reads headers into Jux stubs (new `juxc-bindgen` ingest); C ABI calls | none after stubs exist |
| C++ `extern "C"`, non-template classes | libclang gives mangled names, record and vtable layouts; direct calls with MSVC ABI on Windows, Itanium elsewhere | none |
| C++ templates, inline-only code | generated C++ shim instantiates what Jux uses, compiled and linked | clang, only then |
| C++ exceptions | caught in the shim, returned as Jux exceptions; never unwind through Jux frames | as above |
| Rust crates | `juxc-bindgen` (rustdoc JSON) generates **one** shim crate of `extern "C"` wrappers plus the generic instances used, built as a staticlib; Rust values become handles that carry their drop function | cargo, only then |
| Rux libraries | RCU objects read directly, shared type set, matching ABI; non-generic items first | none |
| Jux exported | `.lib`/`.dll`/`.so` + generated `.h` for C/C++, and a Rust wrapper crate | none |

Limits:

- Rust has no stable ABI: Rust is reached only through C-ABI wrappers. Rust's
  std and crates.io stay reachable this way, as an option, not the foundation.
- One shim crate per program: two Rust staticlibs each carry Rust's std and
  collide.
- C++ templates and Rux generics need their source (clang, Rux front end).
- Mixed-language debug info (PDB/DWARF) comes last.

## 6. Memory: Rust-style automatic freeing, C pointers

The programmer never frees memory, and there is no garbage collector. As in
Rust, the compiler decides at compile time where every value dies and inserts
the free there. This is today's Jux model (classes as `Rc<RefCell<..>>`,
`weak`, deterministic `drop { }`, borrow checking; see
`JUX-POINTERS-REFERENCES-GUIDE.md`), now emitted directly instead of through
rustc.

**Ownership frees everything, at known points:**

1. **Owned values** (structs, records, arrays, strings, collections, closure
   environments) are freed when their owner goes out of scope, is overwritten,
   or is moved into something that later dies. Like Rust's `Box`/`Vec`/`String`.
   Zero runtime cost beyond the free itself.
2. **Shared class instances** are reference-counted, like Rust's `Rc`: freed
   when the last reference goes, `drop { }` runs right then. Non-atomic unless
   the value crosses threads (then like `Arc`).
3. **Cycles** are broken with `weak`, as in Rust. No cycle collector.
4. **Escape analysis** keeps the stack safe: a local whose address outlives its
   function is placed in an owned heap box instead, freed when that box dies.

**Pointers are C pointers:** `T*`, `void*`, `p + n`, `p[i]`, `p - q`,
pointer/integer casts, function pointers, `sizeof`, `offsetof`. 8 bytes, C
layout, passed to foreign code unchanged. As in Rust, a raw pointer **borrows**
and never owns: it does not keep its target alive and is never freed through.

**Pointer and reference syntax (decided).** Keywords are the main form; the C
symbols stay accepted.

```java
int n = 10;
pointer<int> p = pointer(n);     // address of n            also: int* p = &n;
p.value = 20;                    // write through           also: *p = 20;
int x = p.value;                 // read through            also: x = *p;

pointer<int> buf = new int[64];  // owned buffer, freed automatically
buf[3] = 7;                      // indexing
pointer<int> q = buf + 4;        // arithmetic
long gap = q - buf;              // difference
pointer<void> raw = buf;         // void*
long addr = raw.address;         // pointer -> integer
pointer<Point> pt = pointer<Point>(addr);   // integer -> pointer
pointer<int(int)> fn = square;   // function pointer

void bump(ref int n) { n += 5; } // ref: an alias, always valid, never null
```

- `pointer<T>` is the type spelling (`pointer<void>`, `pointer<pointer<char>>`);
  `T*` is accepted as the same type.
- `ref` keeps its current meaning, an alias. Natively a `ref` parameter is a
  plain pointer underneath and a `ref` local is a compile-time borrow: no heap
  cell, unlike today's `Rc<RefCell>` lowering.
- **`unsafe` stays in the language but is not required** for any pointer
  operation. Pointers work anywhere, as in C. A wrong operation (null, dangling,
  out of bounds) crashes the program; `unsafe` is an optional marker of intent.
- Neither keyword frees anything; ownership does.

**Allocation without freeing:** `new int[n]` returns an owned buffer (like
`Vec<int>`), freed when its owner dies; `pointer<int> p = buf;` borrows from it.
No `delete`, no `free`.

**Foreign boundary:** memory allocated by C/C++/Rust stays theirs. `adopt(p,
free)` wraps it in an owned Jux value so it is freed automatically like any
other. A pointer handed to foreign code is valid while its owner lives; the
checker warns when an owner dies while a pointer derived from it is still
used in the same function.

**Not covered (as in C):** a raw pointer used after its owner died,
out-of-bounds access, a cycle without `weak` (leaks, never crashes).
Debug builds may add checked pointers that carry their range and owner.

## 6a. Annotations and frameworks (Spring Boot style)

Annotations stay a front-end feature: `annotation` declarations, retention,
targets, and the compile-time registry of `RUNTIME`-retained uses already
exist and do not depend on the backend.

Frameworks in the style of Spring Boot (dependency injection, `@Component`,
`@Inject`, `@GetMapping("/users")`, configuration binding) work on the
native backend **without runtime reflection**. Spring finds annotated code
by scanning classes with reflection at startup: slow to start, heavy in
memory, and impossible without a reflection runtime. The native backend
does what Micronaut, Quarkus and Dagger do instead: `juxc` resolves the
annotations at compile time and emits

- the **registry** as read-only data tables in the executable (each
  annotated type and member, its annotation values, a constructor or invoker
  address), so a framework can ask "every class with `@Controller`" or "the
  method mapped to this route" with no scanning;
- **generated wiring**: constructor calls and injection code a framework's
  compile-time processor asks for.

The result starts instantly, stays small, and needs no runtime, which keeps
requirements 5 and 6. Depends on classes, interfaces and generics (phase 2)
and the std (phase 3); the registry tables land with classes.

## 7. No runtime, very tiny, very low memory

**What "no runtime" means.** Nothing runs that the program did not ask for:

- The entry point is the OS entry (`mainCRTStartup`-equivalent / `_start`)
  calling `main` directly. No initialization phase, no global constructors
  unless the program declares static initializers.
- Freeing is compiled into the program at the points the compiler chose
  (section 6). Reference counts are plain inline increments and decrements.
- The heap is the OS heap: `HeapAlloc`/`HeapFree` on Windows, `mmap` plus a
  minimal size-class allocator elsewhere, compiled in only when the program
  allocates. A program that never allocates has no allocator.
- Output, files and threads are thin wrappers over OS calls, linked only when
  used.

Binary size and memory are first-class requirements, checked in CI.

**Binary size**

- **No libc, no CRT.** Startup and system calls go straight to the OS
  (kernel32/ntdll on Windows, syscalls on Linux/FreeBSD, libSystem on macOS),
  as Rux does.
- **No collector, ever.** Freeing is compiled in, as in Rust.
- **Pay for what you use.** Every OS shim is ordinary code subject to dead-code
  elimination: no threads means non-atomic counts and no thread code; no
  formatting means no formatter.
- **Link-time pruning.** Unreachable functions and data dropped (Rux's
  `RcuGarbageCollection`), extended to foreign sections, COMDAT folding and
  identical-code folding.
- **No unwind tables.** Exceptions are return values.
- **Generic sharing in size mode.** Instances whose type arguments share a
  layout share code.
- **Opt-in heavy interop.** Rust crates bring Rust's std; C++ templates bring
  their instantiations. Reported in the build summary so the cost is visible.

**Memory use**

- **Stack first.** Values live on the stack or inline in their owner; the heap
  is used only for dynamic sizes, sharing, or escape (section 6).
- **Compact layout.** Fields reordered to remove padding unless `@repr(C)`;
  enums use spare bit patterns for the tag (an optional pointer is one word,
  as in Rust).
- **8-byte object header** on shared class instances only: 32-bit count +
  32-bit type/flags (today's `Rc<RefCell>` costs 16 bytes of counts plus an
  8-byte borrow flag). Owned values have no header.
- **Count elision.** The borrow checker already knows moves and borrows: a move
  costs no increment/decrement, a borrowed parameter costs nothing.
- **Value types stay inline** on the stack or in their container.
- **Small allocator on OS pages** (`VirtualAlloc`/`mmap`), size classes, empty
  pages returned to the OS.
- **Memory returns immediately:** every free happens where the value dies, so
  peak memory is the live data, with no garbage waiting for a collection.

**Targets and measurements** (hello world, Windows 11 x86-64; details in
`JUX-NATIVE-PHASE1.md` §8):

| | Target | Native (phase 1) | Rust backend `--release` |
|---|---|---|---|
| Executable size | <= 8 KB | **1,536 bytes** | 176,128 bytes |
| Peak private memory | <= 512 KB | **~456 KB** | ~736–792 KB |
| Peak working set | not a target | ~3.2 MB | ~4.3–4.8 MB |

The first draft targeted a working set of 1 MB. That cannot be met by any
Windows process: the working set includes the shared pages of `ntdll` and
`kernel32` and the console attachment, about 3 MB. Private memory is the part
the program controls, so it is the target.

## 7a. Targets: any desktop platform, any chip

**Why "any" is reachable.** CPU cores are few; chips are many. Every STM32,
nRF52, RP2040, SAM, LPC, GD32 and Kinetis runs an ARM Cortex-M core; every
ESP32-C3/C6, CH32V and GD32V a RISC-V core. What differs between chips is the
memory map, the interrupt table and the peripheral registers: **data, not
compiler code.** So the compiler grows by CPU core, and chips are added as
descriptions:

- **Chip descriptions are generated, not written.** Vendors publish CMSIS-SVD
  files (and RISC-V equivalents) for nearly every ARM and RISC-V chip: memory
  ranges, interrupt names, every peripheral register and bit field. A new
  `juxc-bindgen` ingest turns an SVD file into a chip preset (memory map,
  vector table) plus typed Jux register declarations (volatile `pointer<T>`
  accessors). Adding a chip is running one command.
- **CPU descriptions are tables where possible.** Registers, calling
  convention, and instruction formats per core live in one table-driven
  description per architecture, so a new core is an encoder plus its tables,
  not a new back end.

**Three tiers:**

| Tier | How | Covers |
|---|---|---|
| 1. Own native encoders | written in `juxc`, self-contained | x86-64, AArch64, ARM Thumb-2 (Cortex-M, also 32-bit Cortex-A), RISC-V RV32/RV64: all desktops, servers, phones, and most modern microcontrollers |
| 2. More own encoders | same, added by demand | Xtensa (ESP32, ESP32-S3), AVR (Arduino), MSP430, WebAssembly (browsers and WASI), x86 32-bit, LoongArch, PowerPC |
| 3. Portable C output | `juxc` emits C99 for the chip vendor's C compiler | any other chip with a C compiler (8051, PIC, RL78, DSPs...): the fallback that makes "any chip" true from day one, until a native encoder exists |

Tier 3 breaks "no C compiler" only for chips that have no tier 1 or 2
encoder, and only by choice of target. The C it emits has no runtime either.

**Operating systems:** Windows, Linux, macOS, FreeBSD first; then Android and
iOS (AArch64 + their loaders), other BSDs, and bare metal. Each is an OS layer
(`juxc-sys` shims) plus an output format: PE, ELF, Mach-O.

A target is four pieces; everything above them (front end, HIR, LIR, passes)
is shared.

| Piece | Operating systems | Chips (bare metal) |
|---|---|---|
| CPU encoder | x86-64 (done), AArch64 | ARM Cortex-M (Thumb-2: STM32, nRF52, RP2040/RP2350), RISC-V RV32 (ESP32-C3/C6, CH32V, GD32V); later Xtensa (classic ESP32, S3), AVR (Arduino Uno, 8-bit, 16-bit pointers) |
| Calling convention | Microsoft x64 (done), System V x86-64, AAPCS64 | AAPCS (Cortex-M), RISC-V ILP32 |
| Output format | PE (done), ELF, Mach-O (signed on Apple Silicon) | ELF (for debuggers), raw `.bin`, Intel `.hex`, UF2 |
| OS layer | `juxc-sys` OS calls | board support: vector table, reset handler (copy `.data`, zero `.bss`, call `main`), memory map (flash and RAM ranges from a chip preset or `jux.toml`) |

**Language pieces chips need** (all useful on desktops too):

- Unsigned and exact-width integers: `ubyte`, `ushort`, `uint`, `ulong`.
- Volatile access through `pointer<T>` at a fixed address, never removed or
  reordered by the optimizer: hardware registers.
- `@interrupt("NAME")` places a function in the vector table.
- `@section("name")` places code or data.
- No heap unless asked for: ownership frees to the stack and static memory; an
  opt-in heap has a fixed size.
- Inline assembly for instructions with no Jux form.
- A size report after every build: flash and RAM used out of the chip's total.

**Testing without hardware:** QEMU runs Cortex-M and RISC-V images. Flashing
real boards: UF2 and `.bin` written directly; probe-rs for debug probes.

**References:** Rust embedded (`cortex-m-rt`), Zig, TinyGo. Rux has no chip
targets.

## 8. Phases

1. **Done.** **Hello world, Windows x86-64:** LIR, x86-64 codegen, COFF/PE writer,
   `juxc-sys` entry point and console write. Behind `--backend native`.
   Measure size and working set against today's rustc output.
2. **Core language:** ~~unsigned integers and `char`~~ (done: the full
   integer family, pointer-sized `int`, Jux's panic wording, all checked by
   parity tests against the default build); ~~constants~~ (done, folded at
   compile time); ~~structs and records~~ (done: value semantics, methods,
   all constructor forms, `with`, `==`, printing); ~~classes and virtual
   calls~~ (done: single inheritance, abstract methods, `super`, type tests;
   dispatch by class-id range instead of tables, see `JUX-NATIVE-PHASE1.md`
   §2; objects not freed until ownership drops land); interfaces; static
   fields; enums and `match`, generics,
   annotations (section 6a); ownership drops; RC with count elision;
   `pointer<T>` with volatile access; register allocation.
3. **Runtime and std:** allocator, strings, collections, I/O, all in Jux.
4. **Closures, exceptions, pointers:** environments, outcome lowering, owned
   buffers and `adopt`, escape analysis.
5. **Foreign input:** COFF + `.lib` reader first (C, Rust staticlibs, C++
   `extern "C"` on Windows), then C++ classes via libclang, then template shims.
6. **More OS targets:** Linux x86-64 (System V, ELF) first, being cheap: it
   reuses the x86-64 encoder; then AArch64, Mach-O, FreeBSD.
7. **Chips:** RISC-V RV32 and Cortex-M encoders, board support, `.bin`/`.hex`/
   UF2 output, `@interrupt`, size report, SVD ingest for chip presets and
   register declarations. First milestone: a blinking LED, tested in QEMU.
   Unsigned integers and volatile pointers land early, in phase 2.
8. **Any chip:** the portable C99 back end (tier 3), then tier 2 encoders by
   demand.

## 9. Open decisions

1. ~~Port Rux's code into Rust crates (section 3)~~: confirmed; the native
   backend follows Rux's architecture in Rust crates inside `juxc`.
2. Jux std moves off Rust's std onto `juxc-sys` + a Jux std; Rust std stays
   reachable through the shim. Supersedes the "Rust std is Jux std" rule once
   confirmed. **Direction (2026-12-13):** the native std is **ported from
   Rux's packages** (`ref-only/Rux-main/Packages`: 39 packages, about 457
   `.rux` files: Core, Allocator, Collections, Text, Format, Io, FileSystem,
   Net, Thread, Sync, Time, Json, Regex, Crypto, and the Windows, Linux,
   macOS and FreeBSD OS layers), **rewritten in Jux** (MIT, credited in
   `NOTICE`), keeping Jux's std API names so programs do not change. `juxc`
   does not compile Rux source, so the packages are ported, not used as
   they are; existing Rux code stays reachable through Rux objects
   (section 5). The rejected alternative, a second front end for the Rux
   language, would mean maintaining two languages. Needs classes and
   generics (phase 2); work is phase 3.

   **Shape of the native std.** The API is Jux's own (the
   `JUX-CORE-LIB-ADDENDUM.md` surface, Java/C#-flavored); the
   implementations are ported from Rux. Layers:

   | Layer | Contents | From Rux | Runs on |
   |---|---|---|---|
   | `juxc-sys` | per-OS calls, entry, panic | Windows, Linux, macOS, FreeBSD | each OS; empty on bare metal |
   | `jux.core` | String, StringBuilder, List/Map/Set, Optional/Result, math, formatting, Unicode, hashing, sorting | Core, Collections, Text, Format, Hash, Algorithms, Unicode, Math, Allocator | everything, chips included (allocator optional) |
   | `jux.io`, `jux.fs`, `jux.net`, `jux.thread`, `jux.time`, ... | files, paths, processes, threads, sync, sockets, clocks, env | Io, FileSystem, Path, Process, Thread, Sync, Time, Net | desktops and servers |
   | optional packages | json, toml, regex, crypto, compress, uuid | Json, Toml, Regex, Crypto, Compress, Uuid | where used |

   The linker prunes what a program does not use, so a large std costs a
   small program nothing. `rust.std` and crates stay an opt-in package
   (cargo needed only then). First slice: String, StringBuilder, List, Map,
   console and file I/O.
3. clang and cargo as optional build-time tools, needed only for C++ templates
   and Rust crates.
4. Size and memory targets in section 7.
