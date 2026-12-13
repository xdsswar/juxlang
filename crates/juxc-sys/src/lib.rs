//! `juxc-sys` — the OS shims of the Jux native backend. **Not a runtime.**
//!
//! Nothing here runs unless the program calls it. Each shim is an ordinary
//! LIR function added to the program's module, compiled by the same code
//! generator, and dropped by [`juxc_lir::Module::prune`] when unused: a
//! program that never prints carries no print code. The shims call the OS
//! directly (`kernel32.dll` on Windows); no C runtime is linked.
//!
//! | Symbol | Does |
//! |---|---|
//! | `__jux_start` | OS entry: calls the program's `main`, exits with its result (or 0) |
//! | `__jux_write(fd, ptr, len)` | write bytes to stdout (`fd` -11) or stderr (-12) |
//! | `__jux_write_str(s)` | write a Jux string to stdout |
//! | `__jux_write_i64(v)` | write a signed integer in decimal to stdout |
//! | `__jux_write_bool(b)` | write `true` / `false` to stdout |
//! | `__jux_panic(msg)` | write `panic: <msg>` to stderr, exit 101 |
//!
//! See `Architecture/JUX-NATIVE-PHASE1.md` §7.

use juxc_lir::{BinOp, Callee, CmpOp, FunctionBuilder, Module, Term, Ty, STRING_HEADER};

pub const START: &str = "__jux_start";
pub const WRITE: &str = "__jux_write";
pub const WRITE_STR: &str = "__jux_write_str";
pub const WRITE_I64: &str = "__jux_write_i64";
pub const WRITE_BOOL: &str = "__jux_write_bool";
pub const PANIC: &str = "__jux_panic";

/// `STD_OUTPUT_HANDLE` / `STD_ERROR_HANDLE` as `GetStdHandle` takes them.
pub const STDOUT: i64 = -11;
pub const STDERR: i64 = -12;

/// Exit code of a program stopped by a panic (the same as Rust's).
pub const PANIC_EXIT: i64 = 101;

fn k32(name: &str) -> Callee {
    Callee::Import { dll: "kernel32.dll".into(), name: name.into() }
}

/// A new module whose entry is `__jux_start` and whose checked operations
/// report through `__jux_panic`.
pub fn new_module() -> Module {
    Module::new(START, PANIC)
}

/// Add every shim to `module`. `main` is the symbol of the program's main
/// function and `main_returns` whether it returns an exit code.
pub fn add_shims(module: &mut Module, main: &str, main_returns: bool) {
    module.functions.push(start(main, main_returns));
    module.functions.push(write());
    module.functions.push(write_str());
    module.functions.push(write_i64());
    let (t, f) = (module.intern_str("true"), module.intern_str("false"));
    let mut b = FunctionBuilder::new(WRITE_BOOL, vec![Ty::I8], None);
    let (yes, no) = (b.new_block(), b.new_block());
    let v = b.param(0);
    b.terminate(Term::Branch { cond: v, then: yes, other: no });
    for (block, data) in [(yes, t), (no, f)] {
        b.switch_to(block);
        let s = b.data_addr(data);
        b.call(Callee::Func(WRITE_STR.into()), vec![s], None);
        b.terminate(Term::Ret(None));
    }
    module.functions.push(b.finish());

    let prefix = module.add_data(b"panic: ".to_vec());
    let nl = module.add_data(b"\n".to_vec());
    let mut b = FunctionBuilder::new(PANIC, vec![Ty::Ptr], None);
    let msg = b.param(0);
    let err = b.konst(STDERR);
    let p = b.data_addr(prefix);
    let n = b.konst(7);
    b.call(Callee::Func(WRITE.into()), vec![err, p, n], None);
    let (ptr, len) = str_parts(&mut b, msg);
    b.call(Callee::Func(WRITE.into()), vec![err, ptr, len], None);
    let p = b.data_addr(nl);
    let one = b.konst(1);
    b.call(Callee::Func(WRITE.into()), vec![err, p, one], None);
    let code = b.konst(PANIC_EXIT);
    b.call(k32("ExitProcess"), vec![code], None);
    b.terminate(Term::Unreachable);
    module.functions.push(b.finish());
}

/// Bytes pointer and length of the Jux string at `s`.
fn str_parts(b: &mut FunctionBuilder, s: juxc_lir::Reg) -> (juxc_lir::Reg, juxc_lir::Reg) {
    let len = b.load(Ty::I64, s);
    let off = b.konst(STRING_HEADER);
    let ptr = b.bin(BinOp::Add, Ty::Ptr, s, off, None);
    (ptr, len)
}

fn start(main: &str, main_returns: bool) -> juxc_lir::Function {
    let mut b = FunctionBuilder::new(START, vec![], None);
    let code = match b.call(Callee::Func(main.into()), vec![], main_returns.then_some(Ty::I32)) {
        Some(r) => r,
        None => b.konst(0),
    };
    b.call(k32("ExitProcess"), vec![code], None);
    b.terminate(Term::Unreachable);
    b.finish()
}

fn write() -> juxc_lir::Function {
    let mut b = FunctionBuilder::new(WRITE, vec![Ty::I64, Ty::Ptr, Ty::I64], None);
    let (fd, ptr, len) = (b.param(0), b.param(1), b.param(2));
    let h = b.call(k32("GetStdHandle"), vec![fd], Some(Ty::Ptr)).unwrap();
    let written = b.alloca(4);
    let zero = b.konst(0);
    b.call(k32("WriteFile"), vec![h, ptr, len, written, zero], Some(Ty::I32));
    b.terminate(Term::Ret(None));
    b.finish()
}

fn write_str() -> juxc_lir::Function {
    let mut b = FunctionBuilder::new(WRITE_STR, vec![Ty::Ptr], None);
    let s = b.param(0);
    let (ptr, len) = str_parts(&mut b, s);
    let out = b.konst(STDOUT);
    b.call(Callee::Func(WRITE.into()), vec![out, ptr, len], None);
    b.terminate(Term::Ret(None));
    b.finish()
}

/// Decimal digits right to left into a 24-byte stack buffer, then one write.
/// Works on the magnitude as an unsigned value, so `i64::MIN` prints right.
fn write_i64() -> juxc_lir::Function {
    let mut b = FunctionBuilder::new(WRITE_I64, vec![Ty::I64], None);
    let v = b.param(0);
    let buf = b.alloca(24);
    let pos = b.alloca(8);
    let mag = b.alloca(8);
    let zero = b.konst(0);
    let ten = b.konst(10);
    let one = b.konst(1);
    let size = b.konst(24);
    let neg = b.cmp(CmpOp::Lt, v, zero);
    // mag = neg ? -v : v, without a branch: (v ^ m) - m with m = -neg.
    let m = b.bin(BinOp::Sub, Ty::I64, zero, neg, None);
    let x = b.bin(BinOp::Xor, Ty::I64, v, m, None);
    let abs = b.bin(BinOp::Sub, Ty::I64, x, m, None);
    b.store(Ty::I64, mag, abs);
    b.store(Ty::I64, pos, size);
    let (body, sign, done) = (b.new_block(), b.new_block(), b.new_block());
    b.switch_to(body);
    let p0 = b.load(Ty::I64, pos);
    let p = b.bin(BinOp::Sub, Ty::I64, p0, one, None);
    b.store(Ty::I64, pos, p);
    let u = b.load(Ty::I64, mag);
    let d = b.bin(BinOp::URem, Ty::I64, u, ten, None);
    let zero_char = b.konst(b'0' as i64);
    let c = b.bin(BinOp::Add, Ty::I64, d, zero_char, None);
    let at = b.bin(BinOp::Add, Ty::Ptr, buf, p, None);
    b.store(Ty::I8, at, c);
    let q = b.bin(BinOp::UDiv, Ty::I64, u, ten, None);
    b.store(Ty::I64, mag, q);
    let more = b.cmp(CmpOp::Ne, q, zero);
    b.terminate(Term::Branch { cond: more, then: body, other: sign });
    b.switch_to(sign);
    let minus = b.new_block();
    b.terminate(Term::Branch { cond: neg, then: minus, other: done });
    b.switch_to(minus);
    let p0 = b.load(Ty::I64, pos);
    let p = b.bin(BinOp::Sub, Ty::I64, p0, one, None);
    b.store(Ty::I64, pos, p);
    let at = b.bin(BinOp::Add, Ty::Ptr, buf, p, None);
    let dash = b.konst(b'-' as i64);
    b.store(Ty::I8, at, dash);
    b.switch_to(done);
    let p = b.load(Ty::I64, pos);
    let start = b.bin(BinOp::Add, Ty::Ptr, buf, p, None);
    let len = b.bin(BinOp::Sub, Ty::I64, size, p, None);
    let out = b.konst(STDOUT);
    b.call(Callee::Func(WRITE.into()), vec![out, start, len], None);
    b.terminate(Term::Ret(None));
    b.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shims_verify_and_prune_to_what_main_uses() {
        let mut m = new_module();
        let mut b = FunctionBuilder::new("main", vec![], None);
        b.terminate(Term::Ret(None));
        m.functions.push(b.finish());
        add_shims(&mut m, "main", false);
        assert!(m.verify().is_empty(), "{:?}", m.verify());
        m.prune();
        let names: Vec<&str> = m.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["main", START]);
    }
}
