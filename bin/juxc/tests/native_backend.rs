//! End-to-end tests of the native backend (`juxc --backend native`,
//! Architecture/JUX-NATIVE-PHASE1.md): each example under
//! `examples/native/` is compiled to an executable with no Rust and no
//! external tool, run, and its output compared.

#![cfg(all(windows, target_arch = "x86_64"))]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().and_then(Path::parent).unwrap().to_path_buf()
}

/// Compile `source` natively into its own folder and return (juxc output,
/// path of the executable).
fn compile(source: &Path, tag: &str) -> (Output, PathBuf) {
    let dir = root().join("target").join("it-native").join(tag);
    let out = Command::new(env!("CARGO_BIN_EXE_juxc"))
        .args(["--backend", "native", "--emit-lir", "--color", "never", "--emit-dir"])
        .arg(&dir)
        .arg(source)
        .output()
        .expect("spawn juxc");
    let stem = source.file_stem().unwrap().to_string_lossy().to_string();
    (out, dir.join(format!("{stem}.exe")))
}

fn run_example(name: &str) -> (Output, PathBuf) {
    let (out, exe) = compile(&root().join("examples").join("native").join(name), name);
    assert!(out.status.success(), "juxc failed:\n{}", String::from_utf8_lossy(&out.stderr));
    let run = Command::new(&exe).output().expect("run the native executable");
    (run, exe)
}

#[test]
fn hello_world_is_tiny() {
    let (run, exe) = run_example("hello.jux");
    assert_eq!(String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n"), "Hello, world!\n");
    assert_eq!(run.status.code(), Some(0));
    let size = std::fs::metadata(&exe).unwrap().len();
    assert!(size <= 2048, "hello.exe grew to {size} bytes");
}

#[test]
fn basics_print_what_jux_prints() {
    let (run, _) = run_example("basics.jux");
    let expected = "\
Hello, world!
Hello, world! . Loco this is nice
x = 42
fact(20) = 2432902008176640000
fib(20) = 6765
even? true false
sum6 = 21
twice int 42 long 10000000000
n = 13
min long = -9223372036854775808
(byte)300 = 44
wrap = -2147483648
-3
-2
1024
false
";
    assert_eq!(String::from_utf8_lossy(&run.stdout), expected);
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn overflow_panics_with_exit_101() {
    let (run, _) = run_example("overflow.jux");
    assert_eq!(String::from_utf8_lossy(&run.stdout), "before\n");
    assert_eq!(String::from_utf8_lossy(&run.stderr), "panic: attempt to add with overflow\n");
    assert_eq!(run.status.code(), Some(101));
}

#[test]
fn division_by_zero_panics() {
    let dir = root().join("target").join("it-native").join("divzero-src");
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("divzero.jux");
    std::fs::write(&src, "int d(int a, int b) { return a / b; }\npublic void main() { print(d(1, 0)); }\n").unwrap();
    let (out, exe) = compile(&src, "divzero");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let run = Command::new(&exe).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stderr), "panic: attempt to divide by zero\n");
    assert_eq!(run.status.code(), Some(101));
}

#[test]
fn unsupported_constructs_are_e0909() {
    let dir = root().join("target").join("it-native").join("unsupported-src");
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("unsupported.jux");
    std::fs::write(&src, "class Point { int x = 0; }\npublic void main() {\n    double d = 1.5;\n    print(d);\n}\n")
        .unwrap();
    let (out, exe) = compile(&src, "unsupported");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1));
    assert!(err.contains("[E0909] error: the native backend does not support classes yet"), "{err}");
    assert!(err.contains("the type `double`"), "{err}");
    assert!(!exe.exists());
}
