//! `juxc-native` — the Jux native backend.
//!
//! Turns a program the front end accepted into a Windows x86-64 executable
//! with no Rust, no C compiler, no assembler and no external linker:
//!
//! ```text
//! checked AST --lower--> LIR --prune/verify--> juxc-codegen --> Object --> juxc-link --> .exe
//!                         ^ juxc-sys shims (entry, print, panic) join here
//! ```
//!
//! Selected with `juxc --backend native` (Rust remains the default backend).
//! See `Architecture/JUX-NATIVE-PHASE1.md`.

pub mod lower;

use juxc_ast::CompilationUnit;
use juxc_diagnostics::{code::Code, Diagnostic};
use juxc_source::SourceFile;

/// What one native compile produced.
pub struct NativeOutput {
    /// The executable image.
    pub image: Vec<u8>,
    /// The program's LIR after pruning, in text form (for `--emit-lir`).
    pub lir: String,
    /// Size in bytes of the machine code and of the read-only data.
    pub text_size: usize,
    pub rdata_size: usize,
}

/// Compile the user units `units[user_start..]` (earlier units are the
/// standard library the front end loaded; phase 1 lowers none of it). On
/// failure the diagnostics say why; each is an error.
pub fn compile(units: &[CompilationUnit], user_start: usize, sources: &[SourceFile]) -> Result<NativeOutput, Vec<Diagnostic>> {
    if !cfg!(all(windows, target_arch = "x86_64")) {
        return Err(vec![Diagnostic::error(
            Code::E0909_NativeUnsupported,
            "the native backend produces windows-x86_64 executables only in phase 1",
        )
        .with_help("build without `--backend native` on this host")]);
    }
    let lowered = lower::lower_program(units, user_start, sources);
    if !lowered.diagnostics.is_empty() {
        return Err(lowered.diagnostics);
    }
    let mut module = lowered.module;
    module.prune();
    let problems = module.verify();
    if !problems.is_empty() {
        // A verifier failure is a bug in the lowering, not in the program.
        return Err(vec![Diagnostic::error(
            Code::E0900_BackendEmittedInvalidRust,
            format!("internal compiler error: the native backend produced invalid LIR: {}", problems.join("; ")),
        )]);
    }
    let lir = module.to_string();
    let object = juxc_codegen::generate(&module);
    let (text_size, rdata_size) = (object.text.len(), object.rdata.len());
    let opts = juxc_link::PeOptions { entry: module.entry.clone(), ..Default::default() };
    let image = juxc_link::link_pe(&[object], &opts).map_err(|e| {
        vec![Diagnostic::error(Code::E0906_LinkFailed, format!("the native linker failed: {e}"))]
    })?;
    Ok(NativeOutput { image, lir, text_size, rdata_size })
}
