//! Driver — phase orchestration.
//!
//! The driver is `juxc`'s top-level entry point as a library: feed it a
//! source file and out comes either a generated Rust crate ready to compile,
//! or a collection of diagnostics. This corresponds to
//! `JUX-COMPILER-PIPELINE-ADDENDUM.md` §C.11.1.
//!
//! ## Pipeline
//!
//! Per the phase table in `JUX-COMPILER-PIPELINE-ADDENDUM.md` §C.1.2:
//!
//! 1. [`juxc_lex::lex`]              — bytes → tokens
//! 2. [`juxc_parse::parse`]          — tokens → AST
//! 3. [`juxc_resolve::resolve`]      — bind names against module scope
//! 4. [`juxc_tycheck::typecheck`]    — verify types, resolve overloads
//! 5. [`juxc_backend_rust::lower_with_symbols`] — emit Rust source, fed
//!    tycheck's [`juxc_tycheck::SymbolTable`] (Phase 1 strategy)
//!
//! Additional phases (MIR build, borrow inference, async lowering,
//! monomorph, DCE, …) land between (4) and (5) as they're implemented.
//!
//! ## Build orchestration
//!
//! Beyond [`compile`], the driver also offers [`build`]: write a generated
//! [`juxc_backend_rust::RustCrate`] to disk and invoke `cargo build` on it.
//! This is the bridge from "compile produced source" to "produce an
//! executable", which is the Phase 1 strategy's final step.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use juxc_backend_rust::{RustCrate, CRATE_NAME};
use juxc_diagnostics::{Diagnostic, Severity};
use juxc_source::SourceFile;

/// Re-export the legacy default crate name so binaries that link
/// against `juxc-driver` (but not `juxc-backend-rust` directly)
/// can still pass it to [`build`]. New code should prefer a
/// caller-derived name (e.g. from the input file's stem).
pub const DEFAULT_CRATE_NAME: &str = CRATE_NAME;

/// A Cargo-safe crate name derived from an input path's stem (or a directory's
/// own name). Shared so `jux` and `juxc` derive the SAME name for the same
/// input - and so every emitted crate has a name of its own, which is what lets
/// a whole corpus share one `CARGO_TARGET_DIR` without the binaries colliding.
pub fn crate_name_for_input(input: &Path) -> String {
    let raw = if input.is_dir() {
        input.file_name().and_then(|s| s.to_str())
    } else {
        input.file_stem().and_then(|s| s.to_str())
    }
    .unwrap_or_default();
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        return CRATE_NAME.to_string();
    }
    if out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

/// Where cargo will put the build output for a crate rooted at `crate_dir`.
///
/// Cargo honours `CARGO_TARGET_DIR`, and [`spawn_toolchain`] does not clear the
/// environment, so it always has - but this path was computed as
/// `crate_dir/target` regardless. Anyone with that variable set globally got a
/// successful build followed by "binary not found". Reading the same variable
/// cargo reads keeps the two in agreement, and lets a caller point a whole
/// corpus at one shared directory so the dependency tree compiles once.
fn cargo_target_dir(crate_dir: &Path) -> PathBuf {
    match std::env::var_os("CARGO_TARGET_DIR") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => crate_dir.join("target"),
    }
}

/// True when [`cargo_target_dir`] is shared with other programs: a
/// `CARGO_TARGET_DIR` that is not this crate's own `target/`.
///
/// Sharing is what makes a corpus cheap (the dependency tree compiles once),
/// and it is common among Rust users who set the variable globally. It has one
/// cost: cargo copies every build's executable to `<target>/<profile>/<bin>`,
/// so two programs with the same `[[bin]]` name write the same file. Cargo's
/// lock covers the build and not the run after it, so when two such programs
/// were built at once, each could start the other's binary.
fn target_dir_is_shared(crate_dir: &Path) -> bool {
    match std::env::var_os("CARGO_TARGET_DIR") {
        Some(d) if !d.is_empty() => {
            let canonical = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            canonical(Path::new(&d)) != canonical(&crate_dir.join("target"))
        }
        _ => false,
    }
}

/// The `[[bin]]` name cargo builds for a program the user named `name`.
///
/// `name` itself when the target dir is the crate's own. In a shared one, the
/// name gets a suffix identifying the PROGRAM: `Main` becomes `Main-3fa2c1d0`.
/// [`publish_binary`] then copies the result back under `name`, so what the
/// user sees is still what they asked for.
///
/// The identity is the program's source files, read from the `// JUX:file:…`
/// markers the backend puts in the emitted Rust and made absolute. That keeps
/// the suffix the same for one program wherever it is emitted and whichever
/// directory it was named from (so the lowering stays deterministic, and cargo
/// keeps reusing its cache across edits), and different for two programs that
/// merely share a file name. A crate with no markers falls back to its emit
/// directory, which is distinct per program too.
fn cargo_bin_name(crate_: &RustCrate, crate_dir: &Path, name: &str) -> String {
    if !target_dir_is_shared(crate_dir) {
        return name.to_string();
    }
    let mut files: Vec<String> = crate_
        .sources
        .iter()
        .flat_map(|(_, text)| text.lines())
        .filter_map(|line| line.trim_start().strip_prefix("// JUX:"))
        .filter_map(|marker| {
            // `path:line:col`, where the path itself may hold a drive colon.
            let mut parts = marker.rsplitn(3, ':');
            let (_col, _line) = (parts.next()?, parts.next()?);
            parts.next().map(str::to_string)
        })
        .collect();
    files.sort();
    files.dedup();
    let identity = if files.is_empty() {
        fs::canonicalize(crate_dir)
            .unwrap_or_else(|_| crate_dir.to_path_buf())
            .to_string_lossy()
            .into_owned()
    } else {
        files
            .iter()
            .map(|f| {
                fs::canonicalize(f)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| f.clone())
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!("{name}-{:08x}", content_hash(&identity) as u32)
}

/// `cargo_toml` with its `[[bin]] name` changed from `name` to `bin`. The
/// package keeps `name`: only the executable's file name has to be unique.
fn with_bin_name(cargo_toml: String, name: &str, bin: &str) -> String {
    if name == bin {
        return cargo_toml;
    }
    let from = format!("[[bin]]\nname = \"{name}\"");
    debug_assert!(cargo_toml.contains(&from), "no [[bin]] named {name} in the emitted Cargo.toml");
    cargo_toml.replacen(&from, &format!("[[bin]]\nname = \"{bin}\""), 1)
}

/// Copy a uniquely named binary built in a shared target dir to
/// `<crate_dir>/target/[<triple>/]<profile>/<name><exe>`, and return that path.
///
/// Each program's emit dir is its own, so this copy cannot be overwritten by
/// another program's build the way the shared `<target>/<profile>/<name>` was.
/// Written to a temporary file and renamed into place, and skipped when the
/// copy already matches, so an unchanged program is not rewritten every run.
fn publish_binary(built: &Path, crate_dir: &Path, profile_dir: &str, name: &str) -> Result<PathBuf> {
    let mut dir = crate_dir.join("target");
    if let Some(triple) = cross_target() {
        dir = dir.join(triple);
    }
    let dir = dir.join(profile_dir);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let dest = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    let fresh = |p: &Path| fs::metadata(p).ok().map(|m| (m.len(), m.modified().ok()));
    let (built_meta, dest_meta) = (fresh(built), fresh(&dest));
    let up_to_date = match (built_meta, dest_meta) {
        (Some((len, Some(built_at))), Some((dest_len, Some(dest_at)))) => len == dest_len && dest_at >= built_at,
        _ => false,
    };
    if !up_to_date {
        let staging = dir.join(format!("{name}.publishing{}", std::env::consts::EXE_SUFFIX));
        fs::copy(built, &staging)
            .with_context(|| format!("copying {} to {}", built.display(), staging.display()))?;
        fs::rename(&staging, &dest)
            .with_context(|| format!("moving {} into place", dest.display()))?;
    }
    Ok(dest)
}

/// The cross-compilation target triple, when one was requested.
///
/// Carried in the `JUX_TARGET` environment variable (set by the `jux`
/// CLI from `--target` or `jux.toml [build] target`) rather than
/// threaded through every build signature — both `cargo build` sites
/// and both artifact-path computations consult it. Apps must build for
/// any platform rustc supports; this is the passthrough that makes
/// `jux build --target aarch64-unknown-linux-gnu` work.
pub(crate) fn cross_target() -> Option<String> {
    match std::env::var("JUX_TARGET") {
        Ok(t) if !t.trim().is_empty() => Some(t),
        _ => None,
    }
}

/// How to ask cargo for the build profile, and where cargo puts its output.
///
/// `jux build --profile <name>` (§B.9) selects a named `[profile.<name>]`;
/// the CLI records it in `JUX_PROFILE`, read here the same way `--target` is
/// read through `JUX_TARGET`. Without one, `release` picks between Cargo's two
/// built-ins as before. Returns the extra `cargo build` arguments and the
/// profile's output directory under `target/[<triple>/]`, which follows
/// Cargo's rule: `dev` and `test` land in `debug/`, `release` and `bench` in
/// `release/`, and a custom profile in a directory of its own name.
pub fn cargo_profile_args(release: bool) -> (Vec<String>, String) {
    let named = std::env::var("JUX_PROFILE").ok().filter(|p| !p.trim().is_empty());
    match named.as_deref() {
        None if release => (vec!["--release".into()], "release".into()),
        None | Some("dev") => (Vec::new(), "debug".into()),
        Some("release") => (vec!["--release".into()], "release".into()),
        Some(name @ "test") => (vec!["--profile".into(), name.into()], "debug".into()),
        Some(name @ "bench") => (vec!["--profile".into(), name.into()], "release".into()),
        Some(name) => (vec!["--profile".into(), name.into()], name.into()),
    }
}

pub mod annotations;
mod anon_structs;
mod anon_lift;
mod private_dispatch;
pub mod big_stack;
mod borrow_selfcheck;
pub mod build_failure;
pub mod cfg;
pub mod diagnostic_order;
pub mod docgen;
pub mod explain;
pub mod git_deps;
pub mod grammar_export;
pub mod ice;
pub mod lints;
pub mod manifest;
pub mod manifest_check;
mod package_check;
mod safety_lint;
mod self_heal;
pub mod project;
pub mod render;
mod source_map;
mod stability;
mod stdlib;
mod stdlib_embedded;
pub mod stubs;
pub mod workspace;

pub use build_failure::BuildFailure;
pub use cfg::CfgFacts;
/// The test hook's break kinds (`JUX_TEST_BREAK_FAST=<kind>:<function>`,
/// GAPS.md gap 34, sweep C), for the tests that drive it.
pub use juxc_backend_rust::BreakKind;
pub use juxc_tycheck::Profile;
pub use manifest::{Manifest, ManifestError};
pub use project::{ensure_project_stubs, StubSyncReport};

/// Top-level compile result.
///
/// On success, `crate_` is populated and ready to hand to [`build`].
/// On failure (any error-severity diagnostic), `crate_` is `None` and
/// `diagnostics` explains why.
pub struct CompileResult {
    /// Generated Rust crate, or `None` if compilation produced any errors.
    pub crate_: Option<RustCrate>,
    /// All diagnostics from every phase, in pipeline order. Each diagnostic's
    /// `file` field (when set) indexes into [`CompileResult::sources`].
    pub diagnostics: Vec<Diagnostic>,
    /// The full workspace source list (stdlib units first, then user units),
    /// in the same order the diagnostics' `file` indices reference. Consumers
    /// map `diagnostic.file` → `sources[i].path()` + `line_col`.
    pub sources: Vec<SourceFile>,
}

/// Compile a workspace of one-or-more source files together.
///
/// Each file is lexed, parsed, and resolved independently, then the
/// per-unit symbol tables are merged into a single workspace
/// SymbolTable that all units share for tycheck. The backend emits a
/// single Rust crate containing every unit's lowered output —
/// cross-file `import`s and package-private access checks resolve
/// against the merged view.
///
/// `sources` must be non-empty. Passing exactly one source produces
/// the same result as the legacy [`compile`] entry point.
/// Phases 1–3 for a whole workspace: lex + parse every source, then
/// resolve each unit against the [`juxc_resolve::PackageExports`] table
/// built from ALL parsed units (user sources, the embedded stdlib, and
/// the `rust.std.*` stubs). Building the table first is what lets a
/// wildcard import — `import jux.std.testing.*;` (§TS.3) — bring a
/// package's free functions into scope; per-unit resolution alone can't
/// see across files.
///
/// Diagnostics are tagged with their source's index (the same
/// length-delta idiom the former inline loops used) so consumers map
/// each one back to the file that produced it. Shared by the compile,
/// test, and check/LSP pipelines.
fn lex_parse_resolve(
    sources: &[SourceFile],
    diagnostics: &mut Vec<Diagnostic>,
    cfg: &cfg::CfgFacts,
) -> Vec<juxc_ast::CompilationUnit> {
    let mut units: Vec<juxc_ast::CompilationUnit> = Vec::with_capacity(sources.len());
    // A `.jux.d` declaration stub is parsed and resolved in "foreign" mode: it
    // surfaces a real Rust API verbatim, so keyword-spelled member names are
    // accepted (parser) and the Rust-keyword reservation is skipped (resolver).
    let foreign: Vec<bool> = sources.iter().map(|s| stubs::is_stub_path(s.path())).collect();
    let lexed: Vec<juxc_lex::LexResult> = sources.iter().map(juxc_lex::lex).collect();
    // Array-type aliases of every user file, so a `{a, b}` initializer under
    // an alias declared in another file takes the alias's shape (B13).
    let mut array_aliases = std::collections::HashMap::new();
    for (idx, lex_result) in lexed.iter().enumerate() {
        if !foreign[idx] {
            for (name, target) in juxc_parse::array_aliases_in(&lex_result.tokens) {
                array_aliases.entry(name).or_insert(target);
            }
        }
    }
    for (idx, lex_result) in lexed.into_iter().enumerate() {
        let before = diagnostics.len();
        diagnostics.extend(lex_result.diagnostics);
        let parsed = if foreign[idx] {
            juxc_parse::parse_foreign(&lex_result.tokens)
        } else {
            juxc_parse::parse_with_array_aliases(&lex_result.tokens, &array_aliases)
        };
        diagnostics.extend(parsed.diagnostics);
        let mut ast = parsed.ast;
        if foreign[idx] {
            // A stub has signatures only. Text the parser read as statements
            // is a stub that stopped parsing as declarations, and must not
            // become a `main` of the program's (Bindgen G.12, E0907).
            diagnostics.extend(stubs::reject_stub_bodies(&mut ast, &sources[idx]));
        }
        for d in &mut diagnostics[before..] {
            d.file = Some(idx);
        }
        units.push(ast);
    }
    // Conditional compilation (§C.2.5): what this build leaves out is gone
    // before any name is resolved, so it is never checked against APIs the
    // target does not have.
    cfg::apply(&mut units, sources, cfg, diagnostics);
    // Anonymous structs: one declaration per shape, and each contextual
    // `{ x: 1 }` given the type its place expects, before names resolve.
    anon_structs::apply(&mut units, diagnostics);
    let exports = juxc_resolve::PackageExports::collect(&units);
    for (idx, unit) in units.iter().enumerate() {
        let before = diagnostics.len();
        let resolved = juxc_resolve::resolve_with_exports_opts(unit, &exports, foreign[idx]);
        diagnostics.extend(resolved.diagnostics);
        for d in &mut diagnostics[before..] {
            d.file = Some(idx);
        }
    }
    units
}

pub fn compile_workspace(sources: Vec<SourceFile>) -> Result<CompileResult> {
    compile_workspace_as(sources, juxc_backend_rust::lower_workspace, juxc_tycheck::Profile::Full)
}

/// [`compile_workspace`] under an explicit language [`Profile`] (async addendum
/// §18.1.11) — used by the CLI / project tool once the manifest's `[build]
/// profile` is known, so `jux-core` rejects `async` (E0701).
pub fn compile_workspace_with(
    sources: Vec<SourceFile>,
    profile: juxc_tycheck::Profile,
) -> Result<CompileResult> {
    compile_workspace_as(sources, juxc_backend_rust::lower_workspace, profile)
}

/// Generic core of [`compile_workspace`]: runs the full front end over
/// `sources` (with the stdlib auto-prepended) and, on success, lowers the
/// typed units to a [`RustCrate`] using the caller-supplied `lower`
/// function.
///
/// This lets the project/workspace build path choose between
/// [`juxc_backend_rust::lower_workspace`] (binary crate) and
/// [`juxc_backend_rust::lower_workspace_lib`] (library crate) without
/// duplicating the lex/parse/resolve/tycheck plumbing.
pub fn compile_workspace_as<F>(
    sources: Vec<SourceFile>,
    lower: F,
    profile: juxc_tycheck::Profile,
) -> Result<CompileResult>
where
    F: Fn(
            &[juxc_ast::CompilationUnit],
            &juxc_tycheck::SymbolTable,
            &std::collections::HashMap<juxc_source::Span, juxc_tycheck::Ty>,
            &[SourceFile],
        ) -> RustCrate
        + 'static,
{
    compile_workspace_as_cfg(sources, lower, &cfg::CfgFacts::new(false, profile))
}

/// [`compile_workspace`] for the build described by `cfg`: its target, its
/// optimization, its profile and its enabled features decide every
/// `@cfg(...)` and `if cfg(...)` (JUX-LANG-V1 §11).
pub fn compile_workspace_cfg(sources: Vec<SourceFile>, cfg: &cfg::CfgFacts) -> Result<CompileResult> {
    compile_workspace_as_cfg(sources, juxc_backend_rust::lower_workspace, cfg)
}

/// [`compile_workspace_as`] for the build described by `cfg`.
pub fn compile_workspace_as_cfg<F>(
    sources: Vec<SourceFile>,
    lower: F,
    cfg: &cfg::CfgFacts,
) -> Result<CompileResult>
where
    F: Fn(
            &[juxc_ast::CompilationUnit],
            &juxc_tycheck::SymbolTable,
            &std::collections::HashMap<juxc_source::Span, juxc_tycheck::Ty>,
            &[SourceFile],
        ) -> RustCrate
        + 'static,
{
    let Some(a) = analyze_workspace(sources, cfg) else {
        return Ok(CompileResult { crate_: None, diagnostics: Vec::new(), sources: Vec::new() });
    };
    let crate_ = if a.has_errors {
        None
    } else {
        // Backend: emit one Rust crate with each unit's output
        // wrapped in its package modules. The first source file's
        // path drives source-map markers for the `main` unit; the
        // others get their own markers via per-unit source refs.
        // The crate keeps the checked program, so the build can lower a
        // function again at the safe level if rustc refuses it (gap 34).
        Some(self_heal::lower_healable(a.units, a.typed.symbols, a.typed.expr_types, &a.sources, lower))
    };
    Ok(CompileResult { crate_, diagnostics: a.diagnostics, sources: a.sources })
}

/// The front end's finished work over one workspace, shared by the Rust and
/// the native backend.
struct Analyzed {
    units: Vec<juxc_ast::CompilationUnit>,
    typed: juxc_tycheck::TypeCheckResult,
    diagnostics: Vec<Diagnostic>,
    sources: Vec<SourceFile>,
    /// Index of the first of the user's own units (the rest are the stdlib,
    /// the `rust.std` stubs and generated units).
    user_start: usize,
    has_errors: bool,
}

/// Lex, parse, resolve and check `sources` with the stdlib prepended. `None`
/// when there are no sources.
fn analyze_workspace(sources: Vec<SourceFile>, cfg: &cfg::CfgFacts) -> Option<Analyzed> {
    let profile = cfg.profile();
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    if sources.is_empty() {
        return None;
    }

    // Auto-prepend `jux.std/*` sources so user code sees the
    // stdlib's `Map`/`List`/`Throwable`/etc. types without having
    // to import them by full path. Mirrors Java's implicit
    // `java.lang.*` rule. Stdlib sources go first so their
    // package modules exist by the time user units reference
    // their types.
    let mut all_sources = stdlib::load_std_sources();
    // Auto-load the default `rust.std.*` declaration stubs (`.jux.d`) so Rust
    // std types autocomplete in Jux syntax with no opt-in (JUX-BINDGEN-ADDENDUM
    // §G.3). These units are flagged `external` below so the backend never
    // lowers them — the real Rust std provides the bodies at link time.
    all_sources.extend(stubs::load_std_stub_sources());
    // The compile-time annotation registry (§A.8). Generated from the USER's
    // sources -- annotations are applied in user code -- and appended before
    // anything is lexed, because every token carries its file's index and a
    // source added later would be stamped wrong. A program with no runtime
    // annotations gets an empty registry, which costs a few bytes and lets
    // `Registry.annotated(...)` always resolve.
    // Pushed with the other GENERATED units, ahead of the user's own, so the
    // user's sources stay last in the list. The CLI and the LSP rely on that
    // ordering to map a diagnostic's file index back to the file a person
    // actually opened.
    all_sources.push(crate::annotations::synthesize_registry(&sources, cfg));
    all_sources.push(anon_structs::home_source());
    // Where the user's own files start in the list: only they are linted.
    let user_start = all_sources.len();
    all_sources.extend(sources);
    // Stamp each file with its position in this list. Every token lexed from it
    // carries that index in its span, which is what keeps the analysis maps —
    // all keyed by span — from confusing two files' expressions at the same
    // byte offset. The order is the same one diagnostics report `file` with.
    let sources: Vec<SourceFile> = all_sources
        .into_iter()
        .enumerate()
        .map(|(i, mut src)| {
            src.set_index(i as u32);
            src
        })
        .collect();

    // Phase 1+2 per source, then phase 3 against the workspace's wildcard
    // export table — see [`lex_parse_resolve`].
    let mut units = lex_parse_resolve(&sources, &mut diagnostics, cfg);
    // Flag `.jux.d` units external (§G.9.1) so the lowering step skips them.
    stubs::mark_external_units(&mut units, &sources);
    // An import alias is written back as the type it names (gap 37).
    juxc_tycheck::aliases::expand_import_aliases(&mut units);
    // `Result.from(...)` takes the error type its written target spells
    // (EXCEPTIONS §X.5.4).
    juxc_tycheck::result_from::fill_error_types(&mut units);
    diagnostics.extend(juxc_tycheck::type_aliases::expand_type_aliases(&mut units));

    // Enforce the source-layout rule (§B.1): a file's `package` must match its
    // path under `src/`. Catching a stale layout here turns what would be a
    // cryptic post-codegen `rustc` E0432 into a precise Jux E0301.
    diagnostics.extend(package_check::check_package_paths(&units, &sources, cfg.bin_entries()));
    // §3.1: one public type per file, named like the file.
    diagnostics.extend(package_check::check_public_type_file_names(&units, &sources));

    // Profile rule (§18.1.11): the `jux-core` profile has no async runtime, so
    // an `async` declaration is E0701.
    diagnostics.extend(juxc_tycheck::check_async_profile(&units, profile));

    // Phase 6+ — tycheck against the merged workspace. We build one
    // SymbolTable that contains every class/record/enum/interface/
    // function from every unit, then run the per-expression type
    // walker against each unit using that shared table. tycheck tags its
    // own diagnostics with the matching unit/source index.
    let mut typed = juxc_tycheck::typecheck_workspace(&units);
    // Anonymous classes that have to be found by name are lifted to named
    // ones, and the program is checked again (ERRATA E137).
    let clean = anon_lift::no_user_errors(&typed.diagnostics, &units);
    if clean && anon_lift::apply(&mut units, &typed.anon_lifts) {
        typed = juxc_tycheck::typecheck_workspace(&units);
    }
    // A field whose initializer runs against the finished object and whose
    // type has no stand-in value gets a nullable slot, and the program is
    // checked again (ERRATA E139).
    if anon_lift::no_user_errors(&typed.diagnostics, &units) && juxc_tycheck::late_fields::apply(&mut units, &typed) {
        typed = juxc_tycheck::typecheck_workspace(&units);
    }
    // A private member reached through a class's dispatch value gets a hidden
    // stand-in there, and the program is checked again (ERRATA E139).
    if anon_lift::no_user_errors(&typed.diagnostics, &units) {
        let accesses = juxc_tycheck::private_dispatch::rename_accesses(&mut units, &typed);
        if !accesses.is_empty() {
            private_dispatch::apply(&mut units, &accesses);
            typed = juxc_tycheck::typecheck_workspace(&units);
        }
    }
    diagnostics.append(&mut typed.diagnostics);
    // Rewrite named-argument / default-parameter call sugar into plain
    // positional calls (per the checker's recorded plans) so the
    // backend and its analyses never see the sugar.
    juxc_tycheck::expand::apply_call_expansions(&mut units, &typed.call_expansions);
    // `task.await()` is `await task` from here on (ASYNC §18.1.4).
    juxc_tycheck::expand::apply_task_awaits(&mut units, &typed.symbols.task_await_calls);
    juxc_tycheck::expand::apply_component_names(&mut units, &typed.component_names);
    // A supertype written by its qualified name reaches the backend as one
    // name it can look up (gap 37).
    juxc_tycheck::aliases::pack_qualified_supertypes(&mut units, &mut typed.symbols);

    // `.jux.d` declaration stubs are trusted, signature-only views of foreign
    // APIs — never validated. Drop any diagnostic they produced so the build
    // isn't blocked (and the user isn't spammed) by complaints about std/crate
    // stubs that the real crate already compiles cleanly.
    stubs::drop_external_diagnostics(&mut diagnostics, &sources);

    // W0820 and the lint levels, which have to be settled before anything
    // asks whether there were errors (DIAGNOSTICS §D.5.4).
    finish_lints(&mut diagnostics, &sources, &units, user_start, cfg);
    // A binary with nothing to run (E0327), said before anything is built.
    diagnostics.extend(build_failure::missing_entry_point(&units, &sources, user_start, &diagnostics, cfg));

    anon_structs::humanize(&mut diagnostics);
    let has_errors = diagnostics
        .iter()
        .any(|d| matches!(d.severity, Severity::Error));

    Some(Analyzed { units, typed, diagnostics, sources, user_start, has_errors })
}

/// Result of a native-backend compile (`juxc --backend native`).
pub struct NativeCompileResult {
    /// The executable, or `None` when any diagnostic is an error.
    pub output: Option<juxc_native::NativeOutput>,
    /// Front-end diagnostics, then the native backend's own (`E0909`).
    pub diagnostics: Vec<Diagnostic>,
    pub sources: Vec<SourceFile>,
}

/// Run the full front end, then the native backend instead of the Rust one
/// (JUX-NATIVE-PHASE1.md). No Rust is generated and no tool is invoked.
pub fn compile_native_cfg(sources: Vec<SourceFile>, cfg: &cfg::CfgFacts) -> NativeCompileResult {
    let Some(mut a) = analyze_workspace(sources, cfg) else {
        return NativeCompileResult { output: None, diagnostics: Vec::new(), sources: Vec::new() };
    };
    if a.has_errors {
        return NativeCompileResult { output: None, diagnostics: a.diagnostics, sources: a.sources };
    }
    let output = match juxc_native::compile(&a.units, a.user_start, &a.sources) {
        Ok(out) => Some(out),
        Err(diags) => {
            let mut diags = diags;
            anon_structs::humanize(&mut diags);
            a.diagnostics.extend(diags);
            None
        }
    };
    NativeCompileResult { output, diagnostics: a.diagnostics, sources: a.sources }
}

/// `compile_workspace` variant that emits a `jux test` binary
/// instead of a regular `void main()` shim. The produced crate's
/// `fn main` is the test runner — it discovers every `@Test`-
/// annotated free function, runs each one inside
/// `std::panic::catch_unwind`, and exits non-zero if any test
/// fails. Same lex/parse/resolve/tycheck pipeline as
/// [`compile_workspace`]; only the backend emit differs.
pub fn compile_workspace_test(sources: Vec<SourceFile>) -> Result<CompileResult> {
    compile_workspace_test_cfg(sources, &cfg::CfgFacts::default())
}

/// [`compile_workspace_test`] for the build described by `cfg`.
pub fn compile_workspace_test_cfg(sources: Vec<SourceFile>, cfg: &cfg::CfgFacts) -> Result<CompileResult> {
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    if sources.is_empty() {
        return Ok(CompileResult { crate_: None, diagnostics, sources: Vec::new() });
    }
    // Stdlib auto-prepend (see `compile_workspace` for the
    // rationale) — same shape for the test runner so `@Test`
    // bodies can use `Map`, `Throwable`, etc.
    let mut all_sources = stdlib::load_std_sources();
    all_sources.extend(stubs::load_std_stub_sources());
    // The compile-time annotation registry (§A.8). Generated from the USER's
    // sources -- annotations are applied in user code -- and appended before
    // anything is lexed, because every token carries its file's index and a
    // source added later would be stamped wrong. A program with no runtime
    // annotations gets an empty registry, which costs a few bytes and lets
    // `Registry.annotated(...)` always resolve.
    // Pushed with the other GENERATED units, ahead of the user's own, so the
    // user's sources stay last in the list. The CLI and the LSP rely on that
    // ordering to map a diagnostic's file index back to the file a person
    // actually opened.
    all_sources.push(crate::annotations::synthesize_registry(&sources, cfg));
    all_sources.push(anon_structs::home_source());
    // Where the user's own files start in the list: only they are linted.
    let user_start = all_sources.len();
    all_sources.extend(sources);
    // Stamp each file with its position in this list. Every token lexed from it
    // carries that index in its span, which is what keeps the analysis maps —
    // all keyed by span — from confusing two files' expressions at the same
    // byte offset. The order is the same one diagnostics report `file` with.
    let sources: Vec<SourceFile> = all_sources
        .into_iter()
        .enumerate()
        .map(|(i, mut src)| {
            src.set_index(i as u32);
            src
        })
        .collect();
    let mut units = lex_parse_resolve(&sources, &mut diagnostics, cfg);
    stubs::mark_external_units(&mut units, &sources);
    // An import alias is written back as the type it names (gap 37).
    juxc_tycheck::aliases::expand_import_aliases(&mut units);
    // `Result.from(...)` takes the error type its written target spells
    // (EXCEPTIONS §X.5.4).
    juxc_tycheck::result_from::fill_error_types(&mut units);
    diagnostics.extend(juxc_tycheck::type_aliases::expand_type_aliases(&mut units));
    // Source-layout rule (§B.1), same as the main compile path.
    diagnostics.extend(package_check::check_package_paths(&units, &sources, cfg.bin_entries()));
    // §3.1: one public type per file, named like the file.
    diagnostics.extend(package_check::check_public_type_file_names(&units, &sources));
    let mut typed = juxc_tycheck::typecheck_workspace(&units);
    // Anonymous classes that have to be found by name are lifted to named
    // ones, and the program is checked again (ERRATA E137).
    let clean = anon_lift::no_user_errors(&typed.diagnostics, &units);
    if clean && anon_lift::apply(&mut units, &typed.anon_lifts) {
        typed = juxc_tycheck::typecheck_workspace(&units);
    }
    // A field whose initializer runs against the finished object and whose
    // type has no stand-in value gets a nullable slot, and the program is
    // checked again (ERRATA E139).
    if anon_lift::no_user_errors(&typed.diagnostics, &units) && juxc_tycheck::late_fields::apply(&mut units, &typed) {
        typed = juxc_tycheck::typecheck_workspace(&units);
    }
    // A private member reached through a class's dispatch value gets a hidden
    // stand-in there, and the program is checked again (ERRATA E139).
    if anon_lift::no_user_errors(&typed.diagnostics, &units) {
        let accesses = juxc_tycheck::private_dispatch::rename_accesses(&mut units, &typed);
        if !accesses.is_empty() {
            private_dispatch::apply(&mut units, &accesses);
            typed = juxc_tycheck::typecheck_workspace(&units);
        }
    }
    diagnostics.append(&mut typed.diagnostics);
    // Rewrite named-argument / default-parameter call sugar into plain
    // positional calls (per the checker's recorded plans) so the
    // backend and its analyses never see the sugar.
    juxc_tycheck::expand::apply_call_expansions(&mut units, &typed.call_expansions);
    // `task.await()` is `await task` from here on (ASYNC §18.1.4).
    juxc_tycheck::expand::apply_task_awaits(&mut units, &typed.symbols.task_await_calls);
    juxc_tycheck::expand::apply_component_names(&mut units, &typed.component_names);
    // A supertype written by its qualified name reaches the backend as one
    // name it can look up (gap 37).
    juxc_tycheck::aliases::pack_qualified_supertypes(&mut units, &mut typed.symbols);
    // Trusted foreign-API stubs are never validated — drop their diagnostics.
    stubs::drop_external_diagnostics(&mut diagnostics, &sources);
    // W0820 and the lint levels, as in the main compile path.
    finish_lints(&mut diagnostics, &sources, &units, user_start, cfg);
    let has_errors = diagnostics
        .iter()
        .any(|d| matches!(d.severity, Severity::Error));
    let crate_ = if has_errors {
        None
    } else {
        Some(self_heal::lower_healable(
            units,
            typed.symbols,
            typed.expr_types,
            &sources,
            juxc_backend_rust::lower_workspace_test,
        ))
    };
    let mut diagnostics = diagnostics;
    anon_structs::humanize(&mut diagnostics);
    Ok(CompileResult { crate_, diagnostics, sources })
}

/// Compile a single source file through every phase that's currently
/// wired up. Returns a [`CompileResult`].
///
/// Returns `Err` only for genuinely fatal conditions (e.g. an internal
/// invariant violation). User-facing errors are reported via
/// [`CompileResult::diagnostics`], not via `Result::Err`.
pub fn compile(source: SourceFile) -> Result<CompileResult> {
    // Route single-source compile through the workspace path so
    // the stdlib auto-loader fires uniformly. The historical
    // single-file shape stays callable but every user now gets
    // `jux.std.*` types in scope without any explicit imports.
    compile_workspace(vec![source])
}

// ============================================================================
// Check-only analysis (tooling / LSP)
// ============================================================================

/// Result of a backend-free [`check`] pass.
///
/// This is what editor tooling (`juxc-lsp`, per `JUX-LSP-SERVER-ADDENDUM.md`)
/// consumes: it stops after type checking, so no Rust source is generated and
/// no `cargo` is invoked. Alongside the diagnostics it returns the merged
/// [`SymbolTable`](juxc_tycheck::SymbolTable) and the per-expression type map,
/// which the language server uses to answer hover / completion / goto-def.
pub struct CheckResult {
    /// Diagnostics from lex, parse, resolve, and tycheck — in pipeline order.
    /// Each diagnostic's `file` field (when set) indexes into
    /// [`CheckResult::sources`].
    pub diagnostics: Vec<Diagnostic>,
    /// Merged workspace symbol table (includes the auto-loaded stdlib).
    pub symbols: juxc_tycheck::SymbolTable,
    /// Per-expression inferred type, keyed by the expression's source span.
    pub expr_types: std::collections::HashMap<juxc_source::Span, juxc_tycheck::Ty>,
    /// The full workspace source list (stdlib units first, then user units),
    /// in the same order the diagnostics' `file` indices reference. The LSP
    /// maps `diagnostic.file` → `sources[i].path()` → `Url` to publish
    /// per-file diagnostics, and resolves spans against the right file's text.
    pub sources: Vec<SourceFile>,
}

/// Run the front end (lex → parse → resolve → tycheck) over `sources`
/// **without** lowering to Rust. Intended for interactive tooling that
/// re-analyses on every edit and must not pay for codegen or `cargo`.
///
/// Like [`compile_workspace`], this auto-prepends the `jux.std.*` sources so
/// user code sees `Map` / `List` / `String` / `Throwable` in scope without an
/// explicit import. Because the stdlib is error-free by construction, every
/// diagnostic returned here originates in `sources`; the language server can
/// therefore attribute them to the open document(s).
///
/// `sources` may be empty, in which case only the stdlib is analysed (and the
/// diagnostics should be empty).
pub fn check_workspace(sources: Vec<SourceFile>) -> CheckResult {
    check_workspace_with(sources, juxc_tycheck::Profile::Full)
}

/// [`check_workspace`] under an explicit language [`Profile`] — the editor /
/// tooling path. Lets the LSP enforce the manifest's `[build] profile` (e.g.
/// `jux-core` async rejection, E0701) live, in the same pass that produces the
/// other diagnostics.
pub fn check_workspace_with(sources: Vec<SourceFile>, profile: juxc_tycheck::Profile) -> CheckResult {
    check_workspace_cfg(sources, &cfg::CfgFacts::new(false, profile))
}

/// [`check_workspace`] for the build described by `cfg` -- the editor's view
/// of a project, with the project's own features.
pub fn check_workspace_cfg(sources: Vec<SourceFile>, cfg: &cfg::CfgFacts) -> CheckResult {
    let profile = cfg.profile();
    let mut diagnostics: Vec<Diagnostic> = Vec::new();

    // Same stdlib auto-prepend as the compile path: stdlib units go
    // first so their package modules exist when user units reference
    // their types.
    let mut all_sources = stdlib::load_std_sources();
    // Same `rust.std.*` stub auto-load as the compile path — so the LSP
    // (which routes through `check_workspace`) surfaces Rust std types and
    // methods in completion/hover, in Jux syntax (§G.10).
    all_sources.extend(stubs::load_std_stub_sources());
    // The compile-time annotation registry (§A.8). Generated from the USER's
    // sources -- annotations are applied in user code -- and appended before
    // anything is lexed, because every token carries its file's index and a
    // source added later would be stamped wrong. A program with no runtime
    // annotations gets an empty registry, which costs a few bytes and lets
    // `Registry.annotated(...)` always resolve.
    // Pushed with the other GENERATED units, ahead of the user's own, so the
    // user's sources stay last in the list. The CLI and the LSP rely on that
    // ordering to map a diagnostic's file index back to the file a person
    // actually opened.
    all_sources.push(crate::annotations::synthesize_registry(&sources, cfg));
    all_sources.push(anon_structs::home_source());
    // Where the user's own files start in the list: only they are linted.
    let user_start = all_sources.len();
    all_sources.extend(sources);
    // Stamp each file with its position in this list. Every token lexed from it
    // carries that index in its span, which is what keeps the analysis maps —
    // all keyed by span — from confusing two files' expressions at the same
    // byte offset. The order is the same one diagnostics report `file` with.
    let sources: Vec<SourceFile> = all_sources
        .into_iter()
        .enumerate()
        .map(|(i, mut src)| {
            src.set_index(i as u32);
            src
        })
        .collect();

    // Lex + parse each unit, then resolve against the workspace export
    // table — see [`lex_parse_resolve`]. Each source's diagnostics are
    // tagged with its index so the LSP publishes against the right Url.
    let mut units = lex_parse_resolve(&sources, &mut diagnostics, cfg);
    stubs::mark_external_units(&mut units, &sources);
    // An import alias is written back as the type it names (gap 37).
    juxc_tycheck::aliases::expand_import_aliases(&mut units);
    // `Result.from(...)` takes the error type its written target spells
    // (EXCEPTIONS §X.5.4).
    juxc_tycheck::result_from::fill_error_types(&mut units);
    diagnostics.extend(juxc_tycheck::type_aliases::expand_type_aliases(&mut units));

    // Source-layout rule (§B.1): surface a package/path mismatch as a precise
    // E0301 in the editor too, pointing at the offending `package` line.
    diagnostics.extend(package_check::check_package_paths(&units, &sources, cfg.bin_entries()));
    // §3.1: one public type per file, named like the file.
    diagnostics.extend(package_check::check_public_type_file_names(&units, &sources));

    // Profile rule (§18.1.11): surface `async`-in-core (E0701) in the editor.
    diagnostics.extend(juxc_tycheck::check_async_profile(&units, profile));

    // Tycheck against the merged workspace. We keep `symbols` and
    // `expr_types` so the LSP can serve hover/completion/goto without
    // re-running the front end. tycheck tags its own diagnostics with the
    // matching unit/source index.
    let mut typed = juxc_tycheck::typecheck_workspace(&units);
    // Anonymous classes that have to be found by name are lifted to named
    // ones, and the program is checked again (ERRATA E137).
    let clean = anon_lift::no_user_errors(&typed.diagnostics, &units);
    if clean && anon_lift::apply(&mut units, &typed.anon_lifts) {
        typed = juxc_tycheck::typecheck_workspace(&units);
    }
    diagnostics.append(&mut typed.diagnostics);
    // Rewrite named-argument / default-parameter call sugar into plain
    // positional calls (per the checker's recorded plans) so the
    // backend and its analyses never see the sugar.
    juxc_tycheck::expand::apply_call_expansions(&mut units, &typed.call_expansions);
    // `task.await()` is `await task` from here on (ASYNC §18.1.4).
    juxc_tycheck::expand::apply_task_awaits(&mut units, &typed.symbols.task_await_calls);
    juxc_tycheck::expand::apply_component_names(&mut units, &typed.component_names);

    // Trusted foreign-API stubs are never validated (see
    // `stubs::drop_external_diagnostics`): the LSP must not surface false errors
    // about std/crate stubs, while still serving completion/hover from them.
    stubs::drop_external_diagnostics(&mut diagnostics, &sources);

    // W0820 and the lint levels. This is the checking path, so the review
    // lint always runs, whatever `cfg` says; the editor shows a denied warning
    // as the error the build will report.
    let checking = cfg.clone().with_checking(true);
    finish_lints(&mut diagnostics, &sources, &units, user_start, &checking);
    // A binary with nothing to run is E0327 here too, the rule the build
    // applies (a library member stays valid: the facts say which it is).
    diagnostics.extend(build_failure::missing_entry_point(&units, &sources, user_start, &diagnostics, cfg));
    anon_structs::humanize(&mut diagnostics);

    CheckResult {
        diagnostics,
        symbols: typed.symbols,
        expr_types: typed.expr_types,
        sources,
    }
}

/// The last step of every front-end entry point: raise the review lints this
/// run is for, then apply the lint levels (`lints::apply`).
///
/// W0820 (§L.5.5), an `unsafe` block without a `// SAFETY:` comment, is a
/// review lint. A check raises it (`juxc --check`, `jux check`, the editor)
/// and a build does not, the way Rust keeps its equivalent out of `cargo
/// build` -- unless the package's `[lints]` names it, because a table saying
/// `unsafe-without-justification = "deny"` is asking for the build to enforce
/// it (DIAGNOSTICS §D.5.4).
fn finish_lints(
    diagnostics: &mut Vec<Diagnostic>,
    sources: &[SourceFile],
    units: &[juxc_ast::CompilationUnit],
    user_start: usize,
    cfg: &cfg::CfgFacts,
) {
    for source in sources.iter().skip(user_start) {
        let named = cfg.lints_for(source.path()).is_some_and(|l| l.names("W0820"));
        if cfg.checking() || named {
            diagnostics.extend(safety_lint::check_safety_comments(source));
        }
    }
    lints::apply(diagnostics, sources, units, cfg);
}

/// Single-document convenience wrapper over [`check_workspace`].
pub fn check(source: SourceFile) -> CheckResult {
    check_workspace(vec![source])
}

// ============================================================================
// Build orchestration
// ============================================================================

/// Result of [`build`]: where the emitted crate lives and where its binary
/// landed after `cargo build`.
pub struct BuildArtifact {
    /// Directory containing the emitted `Cargo.toml` + `src/`.
    pub crate_dir: PathBuf,
    /// Filesystem path to the compiled native binary. On Windows this
    /// ends in `.exe`; elsewhere it's the bare name.
    pub binary_path: PathBuf,
}

/// Materialize a [`RustCrate`] to disk under `crate_dir` and run
/// `cargo build` on it. Returns the path to the resulting binary.
///
/// `crate_dir` is created (with any missing parents) if it doesn't exist.
/// Existing files in `crate_dir` are overwritten — the driver assumes
/// it owns this directory.
///
/// When `release` is `true`, the inner `cargo build` is invoked with
/// `--release`, and the returned `binary_path` points at
/// `target/release/{name}` instead of `target/debug/{name}`.
///
/// On `cargo build` failure, returns `Err` with the captured stderr from
/// cargo so callers can surface it to the user. The juxc-emitted Rust
/// should always compile cleanly; if it doesn't, that's a juxc bug, not
/// a user error.
pub fn build(
    crate_: &RustCrate,
    crate_dir: &Path,
    crate_name: &str,
    release: bool,
) -> Result<BuildArtifact> {
    // No-manifest convenience: same behavior as the historical `build`,
    // emitting the default Cargo.toml with no resource metadata.
    build_with_manifest(crate_, crate_dir, crate_name, release, None)
}

/// Metadata-aware variant of [`build`]. When `manifest` is `Some`, the
/// project's `[package]` metadata is woven into the emitted `Cargo.toml`
/// (version, authors, description, …) and — for the version-info / icon
/// subset — a `build.rs` is generated and the icon `.ico` copied into the
/// crate dir so the produced executable carries a Windows resource block.
///
/// When `manifest` is `None`, the emitted manifest is byte-identical to
/// the legacy template and no `build.rs` is written — exactly the path
/// loose `.jux` files and the example corpus take.
/// Spawn `cmd`, turning a missing-executable failure into an actionable error.
///
/// `cargo` is the single hardest dependency the product has -- Jux compiles to
/// Rust and hands it to rustc -- and the raw failure for a missing one is
/// `program not found`, which names neither the program nor the fix. Someone
/// who just downloaded a Jux binary and has never installed Rust hits this on
/// their very first build. `git_deps::run_git` already gets this right; this is
/// the same courtesy for the toolchain itself.
/// Run `cargo build` in an emitted crate, for the target `--target` named.
///
/// A failure comes back as a [`BuildFailure`] whenever rustc said anything
/// (ERRATA E116): cargo reports in JSON, and `build_failure` turns
/// each compiler error into a Jux diagnostic at the `.jux` line the `// JUX:`
/// markers in `rs_files` map it to. The markers are read from the ON-DISK,
/// post-rustfmt files so line numbers match what rustc saw. A failure rustc
/// had no part in (a registry out of reach) still passes cargo's own text
/// through, arrows rewritten.
///
/// Split in two for the self-healing build (gap 34, `self_heal.rs`): [`run_cargo`]
/// runs the build and hands back cargo's output when it fails, and
/// [`cargo_failure`] turns that output into what the user sees.
fn run_cargo(crate_dir: &Path, profile_args: &[String]) -> Result<Option<(String, String)>> {
    let triple = cross_target();
    if let Some(triple) = &triple {
        build_failure::preflight_target(triple, crate_dir)?;
    }
    let mut cmd = Command::new("cargo");
    cmd.arg("build").arg("--quiet").arg("--message-format=json");
    cmd.args(profile_args);
    if let Some(triple) = &triple {
        cmd.args(["--target", triple]);
    }
    cmd.current_dir(crate_dir);
    let output = spawn_toolchain(cmd, "building a Jux program needs it")?;
    if output.status.success() {
        return Ok(None);
    }
    Ok(Some((
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )))
}

/// The error a failed build of the emitted crate is reported as: `E0900`
/// and its kin when rustc said anything, `E0905` when it did not. `map`
/// traces rustc's spans back to the `.jux` lines.
fn cargo_failure(stdout: &str, stderr: &str, map: &source_map::SourceMap) -> anyhow::Error {
    if let Some(mut failure) = build_failure::from_messages(stdout, map) {
        failure.detail.push_str(stderr);
        return failure.into();
    }
    let rewritten = source_map::rewrite_rustc_output(stderr, map);
    dependency_failure(&rewritten).into()
}

/// `E0905`: the build of an accepted program failed and rustc said nothing,
/// so what failed is getting or building a dependency (a registry out of
/// reach, a version that does not exist, a dependency's own build step). It
/// used to pass the build tools' text through as it stood (GAPS.md gap 33).
/// The first line that says what went wrong is kept when it reads as Jux;
/// the whole report goes to `--verbose`.
fn dependency_failure(report: &str) -> BuildFailure {
    let mut d = Diagnostic::error(
        juxc_diagnostics::code::Code::E0905_DependencyUnavailable,
        "a dependency of the program could not be fetched or built",
    );
    let reason = report
        .lines()
        .map(str::trim)
        .find_map(|l| l.strip_prefix("error:").map(str::trim))
        .filter(|l| !l.is_empty() && juxc_diagnostics::leak::find_rust_leak(l).is_none());
    if let Some(reason) = reason {
        d.notes.push(format!("the build said: {reason}"));
    }
    let d = d.with_help(
        "check the network and the `[dependencies]` of jux.toml; `--verbose` shows the full report",
    );
    BuildFailure { diagnostics: vec![d], sources: Vec::new(), detail: report.to_string(), exit_code: 1 }
}

fn spawn_toolchain(
    mut cmd: Command,
    needed_for: &str,
) -> Result<std::process::Output> {
    cmd.output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            // Named by what it is for, not by the tool's own name (gap 33):
            // the fix is the same whatever the missing program is called.
            anyhow::anyhow!(
                "the toolchain Jux builds with is not installed or not on PATH ({needed_for}); \
                 install it as INSTALL.md describes, from https://rustup.rs",
            )
        } else {
            anyhow::anyhow!("the toolchain Jux builds with could not be started: {e}")
        }
    })
}

pub fn build_with_manifest(
    crate_: &RustCrate,
    crate_dir: &Path,
    crate_name: &str,
    release: bool,
    manifest: Option<&Manifest>,
) -> Result<BuildArtifact> {
    let bin = cargo_bin_name(crate_, crate_dir, crate_name);
    let (profile_args, _) = cargo_profile_args(release);
    // Built fast; a function rustc refuses is lowered again at the safe
    // level and the crate rebuilt (gap 34, `self_heal.rs`).
    self_heal::build(
        crate_,
        crate_dir,
        &mut |c| write_crate_with_manifest(c, crate_dir, crate_name, manifest),
        &mut || run_cargo(crate_dir, &profile_args),
        &cargo_failure,
    )?;
    cargo_build(crate_dir, crate_name, &bin, release)
}

/// Write the emitted crate to disk -- sources, `Cargo.toml`, any build script
/// and resources -- and format it, WITHOUT invoking cargo.
///
/// Split out of [`build_with_manifest`] so `juxc <file>` with neither
/// `--build` nor `--run` can do what it always claimed to: put the lowered
/// Rust somewhere you can read it. That path used to return before writing
/// anything, which also made `--emit-dir` silently ineffective on its own.
/// Returns every `.rs` file written, which the build path needs to map rustc
/// diagnostics back to `.jux` locations.
pub fn write_crate_with_manifest(
    crate_: &RustCrate,
    crate_dir: &Path,
    crate_name: &str,
    manifest: Option<&Manifest>,
) -> Result<Vec<std::path::PathBuf>> {
    // Ensure the destination directory and any intermediate `src/`
    // subdirectories exist before writing.
    fs::create_dir_all(crate_dir.join("src"))
        .with_context(|| format!("creating emitted crate dir {}", crate_dir.display()))?;

    // Regenerate Cargo.toml with the user-requested crate name.
    // The backend emits a default-named Cargo.toml during
    // `lower_workspace`; here we override with the CLI-chosen
    // (or auto-derived) name so `target/debug/{name}.exe` matches
    // the user's expectation.
    //
    // The emitted prelude unconditionally references
    // `futures::channel::oneshot` (for the `Task<T>` / `Worker`
    // helpers) and the async-runtime hooks (`block_on`, `join!`),
    // so the `futures` crate is a hard dependency of every
    // emitted Jux crate now — even ones that never touch async.
    // The compile overhead of `futures` on a fresh build is
    // ~3-4 seconds; subsequent builds reuse the cached artifact
    // and pay nothing. The simplification (no conditional dep
    // detection, no source-scanning) is worth the up-front cost.
    // Project the manifest's `[package]` metadata into the backend's
    // `CargoMeta` shape. No manifest → empty meta → legacy Cargo.toml.
    let mut cargo_meta = manifest
        .map(|m| m.to_cargo_meta())
        .unwrap_or_default();
    // `[ffi.*]` entries no `@extern` names are left out of the build script
    // (W0906), and a framework on a non-Apple target stops here (E0908).
    let ffi_warnings = build_failure::check_ffi_links(
        &mut cargo_meta.ffi,
        &crate_.sources,
        cross_target().as_deref(),
        &manifest.map(|m| m.lints.clone()).unwrap_or_default(),
    )?;
    build_failure::print_warnings(&ffi_warnings);
    let cargo_toml = with_bin_name(
        juxc_backend_rust::cargo_toml_for_with_meta(
            crate_name,
            true,
            &cargo_meta,
            &manifest.map(collect_registry_deps).unwrap_or_default(),
        ),
        crate_name,
        &cargo_bin_name(crate_, crate_dir, crate_name),
    );
    fs::write(crate_dir.join("Cargo.toml"), &cargo_toml)
        .with_context(|| format!("writing Cargo.toml to {}", crate_dir.display()))?;

    // When the metadata calls for a Windows-resource build script, write
    // `build.rs` and copy the icon (if any) next to it. This is a no-op
    // for the no-manifest path (and for manifests that carry only Cargo
    // keys with no resource fields), keeping those crates clean.
    if cargo_meta.needs_build_script() {
        let icon_in_crate = if let Some(m) = manifest {
            copy_icon_into_crate(m, crate_dir)?
        } else {
            None
        };
        let build_rs =
            generate_build_rs(&cargo_meta, crate_name, icon_in_crate.as_deref());
        fs::write(crate_dir.join("build.rs"), &build_rs)
            .with_context(|| format!("writing build.rs to {}", crate_dir.display()))?;
    } else {
        // Defensive: if a previous run for this emit dir wrote a
        // build.rs (e.g. the manifest used to have metadata), remove the
        // stale script so the now-clean crate doesn't try to compile it.
        let stale = crate_dir.join("build.rs");
        if stale.exists() {
            let _ = fs::remove_file(stale);
        }
    }

    // Libraries configured in `[ffi.*]` are linked entirely by the generated
    // build.rs, so drop the matching `@extern` block's `#[link(name = "…")]`
    // attribute from the emitted Rust (avoids double-linking / a dylib-vs-static
    // kind conflict). Unconfigured libs keep their `#[link]` (system libs).
    let ffi_libs: Vec<&str> = manifest
        .map(|m| m.ffi.iter().map(|b| b.lib.as_str()).collect())
        .unwrap_or_default();

    // Write each source file. The backend uses `src/main.rs` for the
    // single binary right now; future emissions may add library crates
    // and tests, so we handle arbitrary nested paths.
    let mut written_rs: Vec<PathBuf> = Vec::with_capacity(crate_.sources.len());
    for (rel_path, content) in &crate_.sources {
        let full = crate_dir.join(rel_path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating parent dir for {}", full.display()))?;
        }
        let to_write = if rel_path.ends_with(".rs") && !ffi_libs.is_empty() {
            strip_extern_link_attrs(content, &ffi_libs)
        } else {
            content.clone()
        };
        fs::write(&full, &to_write)
            .with_context(|| format!("writing source file {}", full.display()))?;
        if rel_path.ends_with(".rs") {
            written_rs.push(full);
        }
    }

    // Run `rustfmt` on every emitted `.rs` file (Fix 2). Failures here
    // are advisory — generated code already compiles; rustfmt is
    // purely a readability upgrade. We swallow the error and continue
    // so users without rustfmt on `PATH` aren't blocked.
    run_rustfmt(&written_rs);
    // Then the marker table a run-time borrow conflict reads its `.jux` line
    // from, against the formatted line numbers.
    source_map::write_line_table(crate_dir, &written_rs);
    // The borrow self-check (gap 29), before anything is built or run.
    borrow_selfcheck::check_rep_violations(&crate_.rep_violations)?;
    if borrow_selfcheck::enabled() {
        borrow_selfcheck::check_rep_fallbacks(&crate_.rep_fallbacks)?;
        borrow_selfcheck::check_crate(crate_dir, &written_rs)?;
    }
    Ok(written_rs)
}

/// Locate the binary `cargo build` produced in an already-built crate
/// directory (the build itself is [`self_heal::build`]'s).
fn cargo_build(crate_dir: &Path, crate_name: &str, bin: &str, release: bool) -> Result<BuildArtifact> {
    // `--release`, `--profile <name>`, or nothing for the dev profile.
    let (_, profile_dir) = cargo_profile_args(release);

    // Compute the binary path. Cargo's default target dir is
    // `target/debug/{name}{exe-suffix}` (or `target/release/...`
    // when `--release` was passed); a cross-compile target adds its
    // triple segment (`target/<triple>/<profile>/...`).
    let mut out_dir = cargo_target_dir(crate_dir);
    if let Some(triple) = cross_target() {
        out_dir = out_dir.join(triple);
    }
    let mut binary_path = out_dir
        .join(&profile_dir)
        .join(format!("{bin}{}", std::env::consts::EXE_SUFFIX));
    if bin != crate_name {
        binary_path = publish_binary(&binary_path, crate_dir, &profile_dir, crate_name)?;
    }

    Ok(BuildArtifact { crate_dir: crate_dir.to_path_buf(), binary_path })
}

/// Normalize an emitted relative path to forward slashes so the on-disk walk
/// (which yields OS separators) matches the keys in `RustCrate::sources`.
fn norm_rel(p: &str) -> String {
    p.replace('\\', "/")
}

/// Deterministic content hash for the emit cache. `DefaultHasher` uses a fixed
/// seed, so the value is stable across builds — a toolchain change at worst
/// invalidates the cache and forces a rewrite, which is safe.
fn content_hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Write `bytes` to `path` only if the file is absent or its current contents
/// differ. Returns `true` when a write happened. Skipping an identical write
/// preserves the file's mtime so `cargo` doesn't treat it as changed.
fn write_if_changed(path: &Path, bytes: &str) -> std::io::Result<bool> {
    if let Ok(existing) = fs::read_to_string(path) {
        if existing == bytes {
            return Ok(false);
        }
    }
    fs::write(path, bytes)?;
    Ok(true)
}

/// The driver's per-file emit cache: emitted-source-path → content hash of the
/// (pre-rustfmt) text that produced it. Lets a rebuild skip rewriting +
/// reformatting an emitted `.rs` whose source content is unchanged — which is
/// what keeps `cargo`'s incremental compilation from recompiling the world.
/// Stored as one `<hash> <path>` line per entry under the crate dir.
fn emit_cache_path(crate_dir: &Path) -> PathBuf {
    crate_dir.join(".jux-emit-cache")
}

fn load_emit_cache(crate_dir: &Path) -> std::collections::HashMap<String, u64> {
    let mut map = std::collections::HashMap::new();
    if let Ok(text) = fs::read_to_string(emit_cache_path(crate_dir)) {
        for line in text.lines() {
            if let Some((h, p)) = line.split_once(' ') {
                if let Ok(h) = h.parse::<u64>() {
                    map.insert(p.to_string(), h);
                }
            }
        }
    }
    map
}

fn save_emit_cache(crate_dir: &Path, cache: &std::collections::HashMap<String, u64>) {
    let mut lines: Vec<String> = cache.iter().map(|(p, h)| format!("{h} {p}")).collect();
    lines.sort(); // deterministic file for clean diffs / reproducibility
    let _ = fs::write(emit_cache_path(crate_dir), lines.join("\n"));
}

/// Delete emitted `.rs` files under `crate_dir/src` that are no longer part of
/// the current source set (their `.jux` was removed or renamed), then drop any
/// directories left empty. Safe because the whole `src/` tree is owned by the
/// emitter — the driver wrote every file there. `keep` holds the normalized
/// relative paths (`src/…/x.rs`) of the current emission.
fn prune_orphaned_sources(
    crate_dir: &Path,
    keep: &std::collections::HashSet<String>,
    cache: &mut std::collections::HashMap<String, u64>,
) {
    let src = crate_dir.join("src");
    if !src.is_dir() {
        return;
    }
    let mut stack = vec![src];
    let mut dirs: Vec<PathBuf> = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                dirs.push(p.clone());
                stack.push(p);
            } else if p.extension().and_then(|s| s.to_str()) == Some("rs") {
                if let Ok(rel) = p.strip_prefix(crate_dir) {
                    let rel = norm_rel(&rel.to_string_lossy());
                    if !keep.contains(&rel) {
                        let _ = fs::remove_file(&p);
                        cache.remove(&rel);
                    }
                }
            }
        }
    }
    // Remove now-empty dirs deepest-first (`remove_dir` only deletes empties).
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        let _ = fs::remove_dir(&d);
    }
}

/// Materialize and build a [`RustCrate`] for a specific
/// [`juxc_backend_rust::CrateTarget`] — the manifest-driven build path for
/// the multi-module project model.
///
/// Unlike [`build_with_manifest`] (which always emits a single binary named
/// `crate_name`), this:
///
/// - emits the `Cargo.toml` via
///   [`juxc_backend_rust::cargo_toml_for_target`], so a
///   [`CrateTarget::Bin`](juxc_backend_rust::CrateTarget::Bin) produces a
///   `[[bin]]` literally named from the target (Phase 1 proof: a
///   `[[bin]] name="myapp"` project produces `myapp(.exe)`), and a
///   [`CrateTarget::Lib`](juxc_backend_rust::CrateTarget::Lib) produces a
///   `[lib]` with the requested `crate-type` and **no** binary;
/// - threads `path_deps` into `[dependencies]` so an emitted crate can
///   path-depend on a sibling emitted crate (workspace linking seam);
/// - sets `in_workspace` to omit the per-crate `[workspace]` opt-out when
///   the crate is a member of an emitted Cargo workspace.
///
/// The returned [`BuildArtifact::binary_path`] points at the produced
/// executable for a `Bin` target; for a `Lib` target it points at the
/// emitted crate dir's expected library artifact under `target/<profile>/`
/// (the file name follows Cargo's `lib<name>` convention, but callers
/// usually only need to know the build succeeded).
pub fn build_emitted_crate(
    crate_: &RustCrate,
    crate_dir: &Path,
    target: &juxc_backend_rust::CrateTarget,
    release: bool,
    manifest: Option<&Manifest>,
    path_deps: &[juxc_backend_rust::PathDep],
    in_workspace: bool,
) -> Result<BuildArtifact> {
    // Built fast; a function rustc refuses is lowered again at the safe
    // level and the crate rebuilt (gap 34, `self_heal.rs`).
    let (profile_args, profile_dir) = cargo_profile_args(release);
    self_heal::build(
        crate_,
        crate_dir,
        &mut |c| write_emitted_crate(c, crate_dir, target, manifest, path_deps, in_workspace),
        &mut || run_cargo(crate_dir, &profile_args),
        &cargo_failure,
    )?;

    // Compute the produced-artifact path (cross targets add their
    // triple segment: `target/<triple>/<profile>/...`).
    let mut out_dir = cargo_target_dir(crate_dir);
    if let Some(triple) = cross_target() {
        out_dir = out_dir.join(triple);
    }
    let out_dir = out_dir.join(&profile_dir);
    let binary_path = match target {
        juxc_backend_rust::CrateTarget::Bin { name } => {
            let bin = cargo_bin_name(crate_, crate_dir, name);
            let built = out_dir.join(format!("{bin}{}", std::env::consts::EXE_SUFFIX));
            if &bin == name {
                built
            } else {
                publish_binary(&built, crate_dir, &profile_dir, name)?
            }
        }
        juxc_backend_rust::CrateTarget::Lib { name, .. } => {
            // Best-effort: the rlib Cargo produces is `lib<name>.rlib`.
            // Callers usually only check that the build succeeded.
            out_dir.join(format!("lib{}.rlib", sanitize_crate(name)))
        }
    };

    Ok(BuildArtifact { crate_dir: crate_dir.to_path_buf(), binary_path })
}

/// Write one lowering of the crate [`build_emitted_crate`] builds, run the
/// pre-build checks on it, and return every emitted `.rs` file.
fn write_emitted_crate(
    crate_: &RustCrate,
    crate_dir: &Path,
    target: &juxc_backend_rust::CrateTarget,
    manifest: Option<&Manifest>,
    path_deps: &[juxc_backend_rust::PathDep],
    in_workspace: bool,
) -> Result<Vec<PathBuf>> {
    fs::create_dir_all(crate_dir.join("src"))
        .with_context(|| format!("creating emitted crate dir {}", crate_dir.display()))?;

    // The emitted prelude unconditionally references
    // `futures::channel::oneshot` (for the `Task<T>` / `Worker` helpers),
    // so `futures` is a hard dependency of every emitted Jux crate — even
    // ones that never use async. This mirrors the legacy
    // `build_with_manifest`, which passes `uses_async = true` to the
    // Cargo.toml emitter unconditionally. The ~3-4s one-time `futures`
    // compile is cached across builds.
    let uses_async = true;

    let mut cargo_meta = manifest
        .map(|m| m.to_cargo_meta())
        .unwrap_or_default();
    // `[ffi.*]` entries no `@extern` names are left out of the build script
    // (W0906), and a framework on a non-Apple target stops here (E0908).
    let ffi_warnings = build_failure::check_ffi_links(
        &mut cargo_meta.ffi,
        &crate_.sources,
        cross_target().as_deref(),
        &manifest.map(|m| m.lints.clone()).unwrap_or_default(),
    )?;
    build_failure::print_warnings(&ffi_warnings);
    // Foreign (`rust.<crate>`) `[dependencies]` become registry deps in the
    // emitted Cargo.toml so the bound crate is actually linked into the binary
    // (the `.jux.d` stub only put its API in scope at type-check time).
    let registry_deps = manifest
        .map(collect_registry_deps)
        .unwrap_or_default();
    let cargo_toml = juxc_backend_rust::cargo_toml_for_target(
        target,
        uses_async,
        &cargo_meta,
        path_deps,
        &registry_deps,
        in_workspace,
    );
    let cargo_toml = match target {
        juxc_backend_rust::CrateTarget::Bin { name } => {
            with_bin_name(cargo_toml, name, &cargo_bin_name(crate_, crate_dir, name))
        }
        juxc_backend_rust::CrateTarget::Lib { .. } => cargo_toml,
    };
    // Only rewrite Cargo.toml when it actually changed — an identical rewrite
    // would bump its mtime and make cargo re-fingerprint the whole package.
    write_if_changed(&crate_dir.join("Cargo.toml"), &cargo_toml)
        .with_context(|| format!("writing Cargo.toml to {}", crate_dir.display()))?;

    // Windows-resource build script (icon / version-info) — same logic as
    // the legacy path. Only fires when the metadata calls for it.
    if cargo_meta.needs_build_script() {
        let icon_in_crate = if let Some(m) = manifest {
            copy_icon_into_crate(m, crate_dir)?
        } else {
            None
        };
        // ProductName for a lib falls back to the lib name; for a bin to
        // the binary name. Use the target's name.
        let target_name = match target {
            juxc_backend_rust::CrateTarget::Bin { name } => name.as_str(),
            juxc_backend_rust::CrateTarget::Lib { name, .. } => name.as_str(),
        };
        let build_rs = generate_build_rs(&cargo_meta, target_name, icon_in_crate.as_deref());
        write_if_changed(&crate_dir.join("build.rs"), &build_rs)
            .with_context(|| format!("writing build.rs to {}", crate_dir.display()))?;
    } else {
        let stale = crate_dir.join("build.rs");
        if stale.exists() {
            let _ = fs::remove_file(stale);
        }
    }

    // Libraries configured in `[ffi.*]` are linked by the generated build.rs,
    // so drop the matching `@extern` block's `#[link(name = "…")]` (§B.14).
    let ffi_libs: Vec<&str> = manifest
        .map(|m| m.ffi.iter().map(|b| b.lib.as_str()).collect())
        .unwrap_or_default();

    // Write each emitted source file — incrementally. A `.rs` whose source
    // content is unchanged (matched against the per-file emit cache) is left on
    // disk untouched, so its mtime stays put and cargo skips recompiling it; we
    // only reformat the files we actually rewrote. Sources whose `.jux` was
    // removed/renamed are pruned afterward so stale Rust can't get compiled.
    let prior_cache = load_emit_cache(crate_dir);
    let mut new_cache: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    let mut keep: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut written_rs: Vec<PathBuf> = Vec::with_capacity(crate_.sources.len());
    for (rel_path, content) in &crate_.sources {
        let full = crate_dir.join(rel_path);
        let to_write = if rel_path.ends_with(".rs") && !ffi_libs.is_empty() {
            strip_extern_link_attrs(content, &ffi_libs)
        } else {
            content.clone()
        };
        if rel_path.ends_with(".rs") {
            let rel = norm_rel(rel_path);
            let hash = content_hash(&to_write);
            keep.insert(rel.clone());
            new_cache.insert(rel.clone(), hash);
            // Unchanged source AND the formatted file still on disk → skip the
            // rewrite + reformat entirely (preserves mtime for cargo).
            if prior_cache.get(&rel) == Some(&hash) && full.is_file() {
                continue;
            }
        }
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating parent dir for {}", full.display()))?;
        }
        fs::write(&full, &to_write)
            .with_context(|| format!("writing source file {}", full.display()))?;
        if rel_path.ends_with(".rs") {
            written_rs.push(full);
        }
    }

    // Drop emitted `.rs` (and the now-empty dirs) for sources no longer present.
    prune_orphaned_sources(crate_dir, &keep, &mut new_cache);
    save_emit_cache(crate_dir, &new_cache);

    run_rustfmt(&written_rs);

    // Every emitted `.rs`, the full `keep` set rather than just the files
    // written this run: the incremental cache skips rewriting unchanged files,
    // but their on-disk (formatted) copy is still what rustc compiles. The
    // marker table a run-time borrow conflict reads is built from all of them,
    // and so is the map a build failure is traced back through.
    let all_rs: Vec<PathBuf> = keep
        .iter()
        .filter(|r| r.ends_with(".rs"))
        .map(|r| crate_dir.join(r))
        .collect();
    source_map::write_line_table(crate_dir, &all_rs);
    borrow_selfcheck::check_rep_violations(&crate_.rep_violations)?;
    if borrow_selfcheck::enabled() {
        borrow_selfcheck::check_rep_fallbacks(&crate_.rep_fallbacks)?;
        borrow_selfcheck::check_crate(crate_dir, &all_rs)?;
    }
    Ok(all_rs)
}

/// Sanitize a name for use in a Cargo library file-name lookup: Cargo
/// lower-cases nothing but replaces `-` with `_` in the produced rlib name.
fn sanitize_crate(name: &str) -> String {
    name.replace('-', "_")
}

/// Collect a package's foreign `rust.<crate>` `[dependencies]` as
/// dependencies of the emitted crate. Only `rust` foreign deps are linkable
/// in this phase; `c.*` / `cpp.*` need a native build seam and are skipped
/// here (their stubs still load for type-checking). An unspecified version
/// becomes `*`.
///
/// The dep's SOURCE comes along: a bound crate may live on crates.io, in a
/// directory on this machine, or in a git repository, and the emitted
/// `Cargo.toml` has to name the same one the stub was generated from.
fn collect_registry_deps(manifest: &Manifest) -> Vec<juxc_backend_rust::RegistryDep> {
    manifest
        .dependencies
        .iter()
        .filter_map(|dep| {
            let (kind, crate_name) = crate::stubs::foreign_dep_kind(&dep.name)?;
            if kind != "rust" {
                return None;
            }
            Some(juxc_backend_rust::RegistryDep {
                crate_name: crate_name.to_string(),
                version: dep.version.clone().unwrap_or_else(|| "*".to_string()),
                source: crate::stubs::crate_source_of(dep),
                package: dep.package.clone(),
                features: dep.features.clone(),
                default_features: dep.default_features,
            })
        })
        .collect()
}

/// Copy the manifest's `icon` (a `.ico` resolved against the project
/// root) into the emitted crate dir as `app.ico`, returning the
/// in-crate file name (`"app.ico"`) the generated `build.rs` should
/// reference. Returns `Ok(None)` when the manifest carries no icon.
///
/// A missing icon *file* (manifest names one but it isn't on disk) is a
/// soft failure: we warn and proceed without an icon rather than failing
/// the whole build over a resource asset. The build script gates its
/// `set_icon` on the file's presence too, so a stray reference can't
/// break compilation.
fn copy_icon_into_crate(manifest: &Manifest, crate_dir: &Path) -> Result<Option<String>> {
    let Some(src) = &manifest.package.icon else {
        return Ok(None);
    };
    if !src.is_file() {
        eprintln!(
            "juxc: warning: icon `{}` not found; building without an executable icon",
            src.display()
        );
        return Ok(None);
    }
    let dest_name = "app.ico";
    let dest = crate_dir.join(dest_name);
    fs::copy(src, &dest).with_context(|| {
        format!("copying icon {} -> {}", src.display(), dest.display())
    })?;
    Ok(Some(dest_name.to_string()))
}

/// Generate the contents of `build.rs` for the emitted crate.
///
/// The script is gated to Windows targets via `CARGO_CFG_TARGET_OS`, so
/// it's a complete no-op when cross-compiling (or building) for any other
/// platform — the `winresource` dependency is build-only and harmless
/// elsewhere. On Windows it builds a `WindowsResource`, sets the
/// version-info fields (CompanyName / FileDescription / ProductName /
/// LegalCopyright + File/Product version derived from the package
/// version), optionally attaches the copied icon, and `.compile()`s the
/// resource into the executable.
///
/// `company` defaults to the joined `authors` when not given explicitly,
/// matching the spec's "defaults to authors" note. All interpolated
/// strings are escaped for a Rust string literal so quotes/backslashes in
/// metadata can't break the generated source.
/// Remove the `#[link(name = "<lib>")]` attribute lines for `libs` from emitted
/// Rust source. Used when a library is configured in `[ffi.*]` (§B.14): the
/// generated `build.rs` links it, so the `@extern` block's own `#[link]` must be
/// dropped to avoid a duplicate / conflicting link request. The backend always
/// emits the attribute in the exact form `#[link(name = "<lib>")]` on its own
/// top-level line (see `emit_extern_block`), so a line-targeted strip is safe.
fn strip_extern_link_attrs(src: &str, libs: &[&str]) -> String {
    let mut out = src.to_string();
    for lib in libs {
        out = out.replace(&format!("#[link(name = \"{lib}\")]\n"), "");
    }
    out
}

fn generate_build_rs(
    meta: &juxc_backend_rust::CargoMeta,
    crate_name: &str,
    icon_in_crate: Option<&str>,
) -> String {
    // ProductName falls back to the crate name; CompanyName falls back to
    // the joined authors (per spec) and then to an empty string.
    let product_name = crate_name.to_string();
    let company = meta
        .company
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| meta.authors.join(", "));
    let description = meta.description.clone().unwrap_or_default();
    let copyright = meta.copyright.clone().unwrap_or_default();
    let version = meta.version.clone().unwrap_or_else(|| "0.0.0".to_string());

    // Build the chain of `.set(...)` calls. We only set fields that have
    // content so we don't stamp empty strings into the resource.
    let mut sets = String::new();
    if !company.is_empty() {
        sets.push_str(&format!(
            "        res.set(\"CompanyName\", \"{}\");\n",
            escape_rs(&company)
        ));
    }
    if !description.is_empty() {
        sets.push_str(&format!(
            "        res.set(\"FileDescription\", \"{}\");\n",
            escape_rs(&description)
        ));
    }
    sets.push_str(&format!(
        "        res.set(\"ProductName\", \"{}\");\n",
        escape_rs(&product_name)
    ));
    if !copyright.is_empty() {
        sets.push_str(&format!(
            "        res.set(\"LegalCopyright\", \"{}\");\n",
            escape_rs(&copyright)
        ));
    }
    // FileVersion / ProductVersion. winresource derives these from
    // CARGO_PKG_VERSION automatically, but we set them explicitly so the
    // produced resource is independent of how cargo is invoked.
    sets.push_str(&format!(
        "        res.set(\"FileVersion\", \"{v}\");\n        res.set(\"ProductVersion\", \"{v}\");\n",
        v = escape_rs(&version)
    ));

    // Icon block — only emitted when an icon was copied in. We re-check
    // the file at build time so a deleted asset degrades to no-icon
    // rather than a hard compile error.
    let icon_block = match icon_in_crate {
        Some(name) => format!(
            "        if std::path::Path::new(\"{n}\").exists() {{\n\
             \x20           res.set_icon(\"{n}\");\n\
             \x20       }}\n",
            n = escape_rs(name)
        ),
        None => String::new(),
    };

    // FFI native-library linkage (§B.14) — emitted on EVERY platform, before
    // the Windows-only resource block. For each `[ffi.*]` binding we add the
    // search directories, link the library (with its explicit kind for
    // static/framework), and link any transitive `extra_libs`. The matching
    // `@extern` block's `#[link]` attribute is stripped from the emitted source
    // (see `strip_extern_link_attrs`), so the build system owns linkage.
    let mut ffi = String::new();
    for link in &meta.ffi {
        for p in &link.search_paths {
            ffi.push_str(&format!(
                "    println!(\"cargo:rustc-link-search=native={}\");\n",
                escape_rs(p)
            ));
        }
        let kind = match link.kind.as_deref() {
            Some(k) => format!("{k}="),
            None => String::new(),
        };
        ffi.push_str(&format!(
            "    println!(\"cargo:rustc-link-lib={}{}\");\n",
            kind,
            escape_rs(&link.lib)
        ));
        for e in &link.extra_libs {
            ffi.push_str(&format!(
                "    println!(\"cargo:rustc-link-lib={}\");\n",
                escape_rs(e)
            ));
        }
    }

    // Assemble the full source. Note the doc comment marking this as
    // generated, and the Windows gate.
    format!(
        "// Generated by juxc -- do not edit.\n\
         //\n\
         // Embeds Windows version-info + icon resources into the produced\n\
         // executable from the project's `jux.toml` `[package]` metadata,\n\
         // and emits `[ffi.*]` native-library link directives (all platforms).\n\
         fn main() {{\n\
         {ffi}\
         \x20   if std::env::var(\"CARGO_CFG_TARGET_OS\").as_deref() == Ok(\"windows\") {{\n\
         \x20       let mut res = winresource::WindowsResource::new();\n\
         {sets}\
         {icon_block}\
         \x20       if let Err(e) = res.compile() {{\n\
         \x20           println!(\"cargo:warning=winresource compile failed: {{e}}\");\n\
         \x20       }}\n\
         \x20   }}\n\
         }}\n",
    )
}

/// Escape a string for inclusion inside a double-quoted Rust string
/// literal in generated `build.rs` source: backslashes and double-quotes.
fn escape_rs(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Invoke `rustfmt --edition=2021 <file>` on every emitted Rust file
/// for readability. Failures (rustfmt not on PATH, syntax that
/// rustfmt rejects, etc.) are silent and do NOT fail the build — the
/// generated source compiles the same either way, and what rustfmt says
/// is about a file the programmer never wrote.
///
/// Per `JUX-CODEGEN-FIXES.md` Fix 2: rustfmt runs once per emitted
/// file. We don't batch because rustfmt's `--check` mode behaves
/// per-file and we want one failure to be visible rather than
/// masked by another file's success.
fn run_rustfmt(files: &[PathBuf]) {
    if files.is_empty() {
        return;
    }
    // Debug escape hatch (Fix 2): set `JUX_NO_RUSTFMT=1` to leave the raw
    // emitter output unformatted, so codegen bugs are visible in the exact
    // shape the backend produced rather than after rustfmt has reflowed them.
    if std::env::var_os("JUX_NO_RUSTFMT").is_some() {
        return;
    }
    for path in files {
        // Formatting only makes the emitted crate readable; the build is the
        // same either way. So its output is CAPTURED and dropped, never shown:
        // a formatter that rejected the file printed its own parse errors,
        // with the generated file's path and lines, straight to the terminal
        // before any Jux diagnostic (gap 35). Whatever made it fail, the build
        // that follows reports in Jux terms.
        match Command::new("rustfmt").arg("--edition=2021").arg("--quiet").arg(path).output() {
            Ok(_) => {}
            // Not installed: the whole batch would fail the same way.
            Err(_) => return,
        }
    }
}

// ============================================================================
// `.jux.d` stub tests (JUX-BINDGEN-ADDENDUM.md §G)
// ============================================================================

#[cfg(test)]
mod stub_tests {
    use juxc_diagnostics::Severity;
    use juxc_source::SourceFile;

    /// Serializes tests that mutate the process-global `JUX_STUBS_DIR` env var:
    /// Rust runs tests in parallel threads in one process, so two tests touching
    /// the same env var would otherwise race (one's `set_var` leaking into the
    /// other's stub loading). Each such test holds this lock for its duration.
    static STUB_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A signature-only `.jux.d` declaration stub: a `Widget` class whose
    /// methods/ctor end in `;` (no bodies). This is exactly what
    /// `juxc bindgen` emits and what the resolver must ingest as `external`.
    const WIDGET_STUB: &str = "package rust.demo;\n\
        public class Widget {\n\
            public Widget(int w, int h);\n\
            public int area();\n\
        }\n";

    /// User code that imports and constructs the stubbed `Widget` and calls a
    /// method on it. After Phase 5 this must type-check with zero diagnostics
    /// — no \"missing body\", no \"unresolved\".
    const USER_MAIN: &str = "import rust.demo.Widget;\n\
        public void main() {\n\
            var w = new Widget(2, 3);\n\
            print(w.area());\n\
        }\n";

    /// `.jux.d` units type-check as `external`: the stub's bodyless methods /
    /// constructor don't trip a missing-body error, and user code that imports
    /// + uses the stub resolves cleanly.
    #[test]
    fn external_stub_resolves_with_no_diagnostics() {
        let stub = SourceFile::new("rust/demo.jux.d", WIDGET_STUB);
        let main = SourceFile::new("main.jux", USER_MAIN);
        let result = crate::check_workspace(vec![stub, main]);
        let errors: Vec<_> = result
            .diagnostics
            .iter()
            .filter(|d| matches!(d.severity, Severity::Error))
            .collect();
        assert!(
            errors.is_empty(),
            "expected zero errors resolving a `.jux.d` stub, got: {:?}",
            errors.iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }

    /// Codegen must NOT emit a `Widget` struct from the stub — the real Rust
    /// crate provides it. We compile the same workspace and assert the emitted
    /// Rust never declares a `Widget` type (the stub is `external`, skipped at
    /// lowering), while the user's `main` IS emitted.
    #[test]
    fn external_stub_is_not_lowered_to_codegen() {
        let stub = SourceFile::new("rust/demo.jux.d", WIDGET_STUB);
        let main = SourceFile::new("main.jux", USER_MAIN);
        let result = crate::compile_workspace(vec![stub, main]).expect("compile");
        let crate_ = result.crate_.expect("workspace should compile to a crate");
        let all_rust: String = crate_
            .sources
            .iter()
            .map(|(_, c)| c.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        // No `Widget` struct/impl emitted from the stub.
        assert!(
            !all_rust.contains("struct Widget") && !all_rust.contains("impl Widget"),
            "stub Widget must not be lowered into the emitted Rust:\n{all_rust}"
        );
        // The user's main WAS emitted (sanity: lowering happened for non-stub).
        assert!(all_rust.contains("fn main"), "user main should still be emitted");
    }

    /// A `.jux.d` std stub supplied via `$JUX_STUBS_DIR` is loaded verbatim,
    /// contributes its types to the symbol table, and resolves in Jux syntax —
    /// while its own (signature-only) declarations never raise errors. This is
    /// the override hook the test harness and `vendoring` use; the production
    /// path instead *generates* `rust.std` from the installed toolchain (see
    /// [`stubs::load_std_stub_sources`]), which a separate, toolchain-gated test
    /// exercises.
    #[test]
    fn std_stub_dir_loads_clean_and_resolves() {
        let _env = STUB_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // A minimal hand-rolled stub standing in for generated `rust.std`.
        let dir = std::env::temp_dir().join(format!(
            "juxc-stubdir-{}-{}",
            std::process::id(),
            "vec"
        ));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(
            dir.join("std.jux.d"),
            "package rust.std;\n\
             public class Vec<T> {\n\
                 public Vec();\n\
                 public void push(T value);\n\
                 public int len();\n\
             }\n",
        )
        .unwrap();
        std::env::set_var("JUX_STUBS_DIR", &dir);

        let main = SourceFile::new(
            "main.jux",
            "import rust.std.Vec;\n\
             public void main() {\n\
                 var v = new Vec();\n\
                 v.push(1);\n\
                 print(v.len());\n\
             }\n",
        );
        let result = crate::check_workspace(vec![main]);
        std::env::remove_var("JUX_STUBS_DIR");
        let _ = std::fs::remove_dir_all(&dir);

        let errors: Vec<_> = result
            .diagnostics
            .iter()
            .filter(|d| matches!(d.severity, Severity::Error))
            .collect();
        assert!(
            errors.is_empty(),
            "std stub must load clean and resolve `Vec`, got: {:?}",
            errors.iter().map(|d| &d.message).collect::<Vec<_>>()
        );
        assert!(
            result.symbols.classes.contains_key("rust.std.Vec"),
            "rust.std.Vec should be in the symbol table"
        );
    }

    /// Production path: `rust.std` is generated from the **installed toolchain's**
    /// pre-built rustdoc JSON (no curated `.jux.d` in the repo). Gated on the
    /// `rust-docs-json` component being present — skipped otherwise so CI without
    /// it stays green. Proves the headline collections (`Vec`, `HashMap`,
    /// `String`) surface in Jux syntax and that the generated stub is error-free.
    #[test]
    fn generated_rust_std_from_toolchain_resolves_collections() {
        let _env = STUB_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Make sure no override is active; force regeneration into a temp cache.
        std::env::remove_var("JUX_STUBS_DIR");
        let stub = crate::stubs::load_std_stub_sources();
        let Some(stub) = stub.into_iter().next() else {
            eprintln!("rust-docs-json not installed -- skipping generated-std test");
            return;
        };
        let text = stub.contents();
        for ty in ["class Vec", "class HashMap", "class String"] {
            assert!(text.contains(ty), "generated rust.std missing `{ty}`");
        }

        let main = SourceFile::new(
            "main.jux",
            "import rust.std.HashMap;\n\
             public void main() {\n\
                 var m = new HashMap();\n\
                 m.insert(\"k\", 1);\n\
             }\n",
        );
        let result = crate::check_workspace(vec![main]);
        let errors: Vec<_> = result
            .diagnostics
            .iter()
            .filter(|d| matches!(d.severity, Severity::Error))
            .collect();
        assert!(
            errors.is_empty(),
            "generated rust.std must resolve cleanly, got: {:?}",
            errors.iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }
}
