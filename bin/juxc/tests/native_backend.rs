//! End-to-end tests of the native backend (`juxc --backend native`,
//! Architecture/JUX-NATIVE-PHASE1.md).
//!
//! **Parity.** Every `examples/native/<name>.jux` is compiled natively, run,
//! and compared with golden files recorded from the default (Rust) backend:
//! `<name>.stdout`, `<name>.stderr` when the program writes any, and exit
//! code 101 when it writes a `panic:`. Matching them means the native
//! backend gives Jux's semantics, not its own. To re-record after changing
//! an example, run it with `juxc --run` from `examples/native/` and save
//! stdout and the program's stderr (without juxc's `juxc: built` line).

#![cfg(all(windows, target_arch = "x86_64"))]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().and_then(Path::parent).unwrap().to_path_buf()
}

/// Compile `file` (relative to `dir`, so panic sites name it the way the
/// golden files do) into its own folder; return juxc's output and the exe.
fn compile_in(dir: &Path, file: &str, tag: &str) -> (Output, PathBuf) {
    let out_dir = root().join("target").join("it-native").join(tag);
    let out = Command::new(env!("CARGO_BIN_EXE_juxc"))
        .current_dir(dir)
        .args(["--backend", "native", "--emit-lir", "--color", "never", "--emit-dir"])
        .arg(&out_dir)
        .arg(file)
        .output()
        .expect("spawn juxc");
    let stem = Path::new(file).file_stem().unwrap().to_string_lossy().to_string();
    (out, out_dir.join(format!("{stem}.exe")))
}

fn examples() -> PathBuf {
    root().join("examples").join("native")
}

/// Compile and run one example; check it against its golden files.
fn parity(name: &str) -> PathBuf {
    let (out, exe) = compile_in(&examples(), &format!("{name}.jux"), name);
    assert!(out.status.success(), "juxc failed on {name}:\n{}", String::from_utf8_lossy(&out.stderr));
    let run = Command::new(&exe).output().expect("run the native executable");
    let golden = |ext: &str| std::fs::read_to_string(examples().join(format!("{name}.{ext}"))).unwrap_or_default();
    let norm = |s: &[u8]| String::from_utf8_lossy(s).replace("\r\n", "\n");
    let (want_out, want_err) = (golden("stdout").replace("\r\n", "\n"), golden("stderr").replace("\r\n", "\n"));
    assert_eq!(norm(&run.stdout), want_out, "{name}: stdout differs from the default backend");
    assert_eq!(norm(&run.stderr), want_err, "{name}: stderr differs from the default backend");
    let want_code = if want_err.starts_with("panic:") { 101 } else { 0 };
    assert_eq!(run.status.code(), Some(want_code), "{name}: exit code");
    exe
}

#[test]
fn hello_world_matches_and_is_tiny() {
    let exe = parity("hello");
    let size = std::fs::metadata(&exe).unwrap().len();
    assert!(size <= 2048, "hello.exe grew to {size} bytes");
}

#[test]
fn basics_match_the_default_backend() {
    parity("basics");
}

#[test]
fn integers_and_char_match_the_default_backend() {
    parity("integers");
}

#[test]
fn overflow_panics_like_the_default_backend() {
    parity("overflow");
}

#[test]
fn constants_match_the_default_backend() {
    parity("constants");
}

/// An interpolated `const String` folds to its text (the default backend
/// cannot build this one yet, so the expected output is written here).
#[test]
fn interpolated_string_constant_folds() {
    let src = "const int MAJOR = 2;\nconst String NAME = \"Jux\";\nconst String BANNER = $\"${NAME} v${MAJOR}.${MAJOR * 5}\";\n\
               public void main() {\n    print(BANNER);\n    String b = BANNER;\n    print(b);\n}\n";
    let (out, exe) = scratch("interpconst", src);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let run = Command::new(&exe).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n"), "Jux v2.10\nJux v2.10\n");
}

#[test]
fn structs_and_records_match_the_default_backend() {
    parity("structs");
}

/// Passing `this` by value copies the receiver (the default backend cannot
/// build this one yet, so the expected output is written here).
#[test]
fn this_passed_by_value_is_a_copy() {
    let src = "struct V {\n    int x;\n    int y;\n    int dot(V o) { return x * o.x + y * o.y; }\n\
               int len2() { return dot(this); }\n    V twice() { V c = this; c.x = c.x * 2; return c; }\n}\n\
               public void main() {\n    var v = new V(3, 4);\n    print(v.len2());\n    print(v.twice());\n    print(v);\n}\n";
    let (out, exe) = scratch("thiscopy", src);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let run = Command::new(&exe).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n"), "25\nV(x: 6, y: 4)\nV(x: 3, y: 4)\n");
}

#[test]
fn a_panic_in_a_method_names_its_line() {
    let src = "struct Acc {\n    int total;\n    void add(int v) {\n        total = total + v;\n    }\n}\n\
               public void main() {\n    var a = new Acc(9223372036854775807);\n    a.add(1);\n}\n";
    let (out, exe) = scratch("methodpanic", src);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let run = Command::new(&exe).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stderr), "panic: integer overflow in addition\n    at methodpanic.jux:4:9\n");
    assert_eq!(run.status.code(), Some(101));
}

/// Write `src` as `<tag>.jux` in a scratch folder and compile it there.
fn scratch(tag: &str, src: &str) -> (Output, PathBuf) {
    let dir = root().join("target").join("it-native").join(format!("{tag}-src"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{tag}.jux")), src).unwrap();
    compile_in(&dir, &format!("{tag}.jux"), tag)
}

#[test]
fn division_by_zero_panics_with_its_site() {
    let (out, exe) = scratch("divzero", "int d(int a, int b) {\n    return a / b;\n}\npublic void main() { print(d(1, 0)); }\n");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let run = Command::new(&exe).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stderr), "panic: / by zero\n    at divzero.jux:2:5\n");
    assert_eq!(run.status.code(), Some(101));
}

#[test]
fn unsupported_constructs_are_e0909() {
    let (out, exe) =
        scratch("unsupported", "enum Color { RED, GREEN }\npublic void main() {\n    double d = 1.5;\n    print(d);\n}\n");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1));
    assert!(err.contains("[E0909] error: the native backend does not support enums yet"), "{err}");
    assert!(err.contains("the type `double`"), "{err}");
    assert!(!exe.exists());
}

#[test]
fn anonymous_structs_match_the_default_backend() {
    parity("anon");
}

#[test]
fn classes_match_the_default_backend() {
    parity("classes");
}

#[test]
fn statics_match_the_default_backend() {
    parity("statics");
}

#[test]
fn interfaces_match_the_default_backend() {
    parity("interfaces");
}

#[test]
fn interface_type_tests_match_the_default_backend() {
    parity("iface_tests");
}

/// Type tests the default build cannot compile or gets wrong, checked
/// against the spec instead: `=>` across an interface hierarchy, and
/// `null`, which is an instance of nothing (JUX-LANG-V1 §7.12).
#[test]
fn type_tests_across_interface_hierarchies() {
    let src = "interface Named { String name(); }\n\
               interface Shape extends Named { int area(); }\n\
               interface Scalable { void scale(int k); }\n\
               class Rect implements Shape, Scalable {\n\
                   public String name() { return \"rect\"; }\n\
                   public int area() { return 1; }\n\
                   public void scale(int k) { }\n\
               }\n\
               class Square extends Rect { }\n\
               class Label implements Named { public String name() { return \"l\"; } }\n\
               String kind(Named n) {\n\
                   if (n => Square) { return \"square\"; }\n\
                   if (n => Shape) { return \"shape\"; }\n\
                   return \"named\";\n\
               }\n\
               public void main() {\n\
                   print(kind(new Square()));\n\
                   print(kind(new Rect()));\n\
                   print(kind(new Label()));\n\
                   Shape s = new Square();\n\
                   print(s => Scalable);\n\
                   Named? none = null;\n\
                   print(none => Named);\n\
                   Rect? r = null;\n\
                   print(r => Rect);\n\
               }\n";
    let (out, exe) = scratch("ifacetests", src);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let run = Command::new(&exe).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n"), "square\nshape\nnamed\ntrue\nfalse\nfalse\n");
}
