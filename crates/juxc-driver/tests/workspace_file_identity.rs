//! Integration tests for workspace-aware checking + per-diagnostic file
//! identity (the fix for the false `[E0413]` the single-file LSP path used to
//! report on cross-file imported types).
//!
//! Scenario mirrors the bug report: `Follow.jux` declares
//! `class Follow { void printVal() }` in package `xss.it.follow`; `main.jux`
//! imports it and calls `f.printVal()`. Checking `main.jux` ALONE resolves
//! `Follow` by name but sees an empty method table → false E0413. Checking the
//! two together (as the workspace path does) makes the error disappear.

use juxc_diagnostics::code::Code;
use juxc_source::SourceFile;

const FOLLOW: &str =
    "package xss.it.follow; public class Follow { public void printVal(){ print(1); } }";
const MAIN: &str =
    "import xss.it.follow.Follow; public static void main(){ var f = new Follow(); f.printVal(); }";

/// The whole point: checking `Follow` + `main` together yields NO diagnostics
/// at all — the `f.printVal()` call resolves against `Follow`'s real method
/// table, so the false `[E0413] no method printVal` is gone.
#[test]
fn workspace_check_has_no_false_e0413() {
    let sources = vec![
        SourceFile::new("Follow.jux", FOLLOW),
        SourceFile::new("main.jux", MAIN),
    ];
    let result = juxc_driver::check_workspace(sources);

    let e0413: Vec<_> = result
        .diagnostics
        .iter()
        .filter(|d| matches!(d.code, Code::E0413_UnresolvedMethod))
        .collect();
    assert!(
        e0413.is_empty(),
        "expected no E0413 across the workspace, got: {:?}",
        e0413
            .iter()
            .map(|d| (d.code.as_str(), &d.message, d.file))
            .collect::<Vec<_>>()
    );

    // Sanity: there should be no error-severity diagnostics whatsoever.
    let errors: Vec<_> = result
        .diagnostics
        .iter()
        .filter(|d| matches!(d.severity, juxc_diagnostics::Severity::Error))
        .collect();
    assert!(
        errors.is_empty(),
        "expected a clean workspace, got errors: {:?}",
        errors.iter().map(|d| (d.code.as_str(), &d.message)).collect::<Vec<_>>()
    );
}

/// File identity: an error placed in `Follow.jux` is tagged with `Follow.jux`'s
/// source index — NOT `main.jux`'s. The index points into `result.sources`,
/// and that entry's path is `Follow.jux`.
#[test]
fn diagnostic_file_index_points_at_the_right_source() {
    // `boom()` calls a method that doesn't exist → a real E0413 in Follow.jux.
    let follow_with_error = "package xss.it.follow; public class Follow { \
         public void printVal(){ print(1); } public void boom(){ this.nope(); } }";
    let sources = vec![
        SourceFile::new("Follow.jux", follow_with_error),
        SourceFile::new("main.jux", MAIN),
    ];
    let result = juxc_driver::check_workspace(sources);

    let e0413: Vec<_> = result
        .diagnostics
        .iter()
        .filter(|d| matches!(d.code, Code::E0413_UnresolvedMethod))
        .collect();
    assert_eq!(e0413.len(), 1, "expected exactly one E0413 (the `nope()` call)");

    let d = e0413[0];
    let idx = d.file.expect("diagnostic must carry a file index");
    let src = &result.sources[idx];
    assert!(
        src.path().ends_with("Follow.jux"),
        "E0413 should be attributed to Follow.jux, but file index {idx} is {}",
        src.path().display()
    );

    // And the message is about the missing `nope`, confirming it's the real one.
    assert!(d.message.contains("nope"), "unexpected message: {}", d.message);
}

/// The stdlib units are auto-prepended ahead of the user sources, so the user
/// indices are NOT 0/1 — `file` indexing must account for that offset. This
/// pins the contract that `file` indexes into `result.sources` (the full list
/// including stdlib), which is exactly what the CLI/LSP rely on.
#[test]
fn file_index_accounts_for_prepended_stdlib() {
    let sources = vec![SourceFile::new("main.jux", MAIN)];
    let result = juxc_driver::check_workspace(sources);
    // Whatever the count, the LAST source must be our user file.
    let last = result.sources.last().expect("at least the user source");
    assert!(last.path().ends_with("main.jux"));
    // The stdlib prepend means there's more than one source in the list.
    assert!(
        result.sources.len() > 1,
        "expected stdlib units prepended ahead of the user source"
    );
}

/// An anonymous struct is its shape: the same `{ int x, int y }` written in
/// two packages is one type, so a value made in one passes to the other.
#[test]
fn an_anonymous_struct_is_one_type_across_packages() {
    let geo = "package geo;\npublic class Geo {\n    public static { int x, int y } origin() { return { x: 1, y: 2 }; }\n    \
               public static int sum({ int x, int y } p) { return p.x + p.y; }\n}\n";
    let main = "package app;\nimport geo.Geo;\npublic void main() {\n    { int x, int y } p = Geo.origin();\n    \
                print(Geo.sum(p));\n    print(Geo.sum({ x: 5, y: 6 }));\n}\n";
    let result = juxc_driver::check_workspace(vec![
        SourceFile::new("geo/Geo.jux", geo),
        SourceFile::new("app/Main.jux", main),
    ]);
    let errors: Vec<_> = result
        .diagnostics
        .iter()
        .filter(|d| matches!(d.severity, juxc_diagnostics::Severity::Error))
        .map(|d| (d.code.as_str(), d.message.clone()))
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
}

/// Messages show an anonymous struct as written, never its generated name.
#[test]
fn anonymous_struct_messages_show_the_shape() {
    let src = "public void main() {\n    var p = { int x = 1, int y = 2 };\n    String s = p;\n    \
               var q = { a: 1 };\n    var r = { int x, int x };\n}\n";
    let result = juxc_driver::check_workspace(vec![SourceFile::new("main.jux", src)]);
    let text: Vec<String> =
        result.diagnostics.iter().map(|d| format!("{} {}", d.code.as_str(), d.message)).collect();
    assert!(text.iter().all(|m| !m.contains("__JuxAnon")), "{text:?}");
    assert!(text.iter().any(|m| m.starts_with("E0205 duplicate field `x`")), "{text:?}");
}

#[test]
fn a_struct_value_by_names_needs_a_type() {
    let src = "public void main() {\n    var q = { a: 1 };\n    String s = { int x = 1 };\n}\n";
    let result = juxc_driver::check_workspace(vec![SourceFile::new("main.jux", src)]);
    let text: Vec<String> =
        result.diagnostics.iter().map(|d| format!("{} {}", d.code.as_str(), d.message)).collect();
    assert!(text.iter().any(|m| m.starts_with("E0306 ")), "{text:?}");
    assert!(text.iter().any(|m| m.contains("expected String, found { int x }")), "{text:?}");
}
