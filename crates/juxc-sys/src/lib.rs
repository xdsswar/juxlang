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
//! | `__jux_write_u64(v)` | write an unsigned integer in decimal to stdout |
//! | `__jux_write_char(c)` | write a `char` as UTF-8 to stdout |
//! | `__jux_str_eq(a, b)` | two strings hold the same bytes |
//! | `__jux_write_bool(b)` | write `true` / `false` to stdout |
//! | `__jux_panic(msg)` | write `panic: <msg>` to stderr, exit 101 |
//! | `__jux_die(msg)` | write `<msg>` to stderr, exit 101 (an uncaught exception's report) |
//! | `__jux_alloc(size)` | zeroed heap memory from the process heap; stops the program when there is none |
//! | `__jux_write_hex(v)` | write `0x` and an unsigned value in lowercase hex to stdout |
//!
//! See `Architecture/JUX-NATIVE-PHASE1.md` §7.

use juxc_lir::{BinOp, Callee, CmpOp, FunctionBuilder, Module, Term, Ty, STRING_HEADER};

pub const START: &str = "__jux_start";
pub const WRITE: &str = "__jux_write";
pub const WRITE_STR: &str = "__jux_write_str";
pub const WRITE_I64: &str = "__jux_write_i64";
pub const WRITE_U64: &str = "__jux_write_u64";
pub const WRITE_CHAR: &str = "__jux_write_char";
pub const STR_EQ: &str = "__jux_str_eq";
pub const WRITE_BOOL: &str = "__jux_write_bool";
pub const PANIC: &str = "__jux_panic";
pub const DIE: &str = "__jux_die";
pub const ALLOC: &str = "__jux_alloc";
pub const WRITE_HEX: &str = "__jux_write_hex";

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
    let minus = module.intern_str("-");
    module.functions.push(write_i64(minus));
    module.functions.push(write_u64());
    module.functions.push(write_char());
    module.functions.push(str_eq());
    let oom = module.intern_str("out of memory");
    module.functions.push(alloc(oom));
    let hex = module.add_data(b"0x0123456789abcdef".to_vec());
    module.functions.push(write_hex(hex));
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

    let mut b = FunctionBuilder::new(DIE, vec![Ty::Ptr], None);
    let msg = b.param(0);
    let err = b.konst(STDERR);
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

/// Decimal digits of an unsigned value, right to left into a 24-byte stack
/// buffer, then one write.
fn write_u64() -> juxc_lir::Function {
    let mut b = FunctionBuilder::new(WRITE_U64, vec![Ty::U64], None);
    let v = b.param(0);
    let buf = b.alloca(24);
    let pos = b.alloca(8);
    let rest = b.alloca(8);
    let zero = b.konst(0);
    let ten = b.konst(10);
    let one = b.konst(1);
    let size = b.konst(24);
    b.store(Ty::U64, rest, v);
    b.store(Ty::U64, pos, size);
    let (body, done) = (b.new_block(), b.new_block());
    b.switch_to(body);
    let p0 = b.load(Ty::U64, pos);
    let p = b.bin(BinOp::Sub, Ty::U64, p0, one, None);
    b.store(Ty::U64, pos, p);
    let u = b.load(Ty::U64, rest);
    let d = b.bin(BinOp::URem, Ty::U64, u, ten, None);
    let zero_char = b.konst(b'0' as i64);
    let c = b.bin(BinOp::Add, Ty::U64, d, zero_char, None);
    let at = b.bin(BinOp::Add, Ty::Ptr, buf, p, None);
    b.store(Ty::U8, at, c);
    let q = b.bin(BinOp::UDiv, Ty::U64, u, ten, None);
    b.store(Ty::U64, rest, q);
    let more = b.cmp(CmpOp::Ne, q, zero);
    b.terminate(Term::Branch { cond: more, then: body, other: done });
    b.switch_to(done);
    let p = b.load(Ty::U64, pos);
    let start = b.bin(BinOp::Add, Ty::Ptr, buf, p, None);
    let len = b.bin(BinOp::Sub, Ty::U64, size, p, None);
    let out = b.konst(STDOUT);
    b.call(Callee::Func(WRITE.into()), vec![out, start, len], None);
    b.terminate(Term::Ret(None));
    b.finish()
}

/// A `-` for negative values, then the magnitude as unsigned, so `i64::MIN`
/// prints right.
fn write_i64(minus: juxc_lir::DataId) -> juxc_lir::Function {
    let mut b = FunctionBuilder::new(WRITE_I64, vec![Ty::I64], None);
    let v = b.param(0);
    let zero = b.konst(0);
    let neg = b.cmp(CmpOp::Lt, v, zero);
    let (sign, digits) = (b.new_block(), b.new_block());
    b.terminate(Term::Branch { cond: neg, then: sign, other: digits });
    b.switch_to(sign);
    let s = b.data_addr(minus);
    b.call(Callee::Func(WRITE_STR.into()), vec![s], None);
    b.switch_to(digits);
    // magnitude = (v ^ m) - m with m = -neg: no branch.
    let m = b.bin(BinOp::Sub, Ty::I64, zero, neg, None);
    let x = b.bin(BinOp::Xor, Ty::I64, v, m, None);
    let abs = b.bin(BinOp::Sub, Ty::U64, x, m, None);
    b.call(Callee::Func(WRITE_U64.into()), vec![abs], None);
    b.terminate(Term::Ret(None));
    b.finish()
}

/// `HeapAlloc(GetProcessHeap(), HEAP_ZERO_MEMORY, size)`; a null result
/// stops the program.
fn alloc(oom: juxc_lir::DataId) -> juxc_lir::Function {
    const HEAP_ZERO_MEMORY: i64 = 8;
    let mut b = FunctionBuilder::new(ALLOC, vec![Ty::U64], Some(Ty::Ptr));
    let size = b.param(0);
    let heap = b.call(k32("GetProcessHeap"), vec![], Some(Ty::Ptr)).unwrap();
    let flags = b.konst(HEAP_ZERO_MEMORY);
    let p = b.call(k32("HeapAlloc"), vec![heap, flags, size], Some(Ty::Ptr)).unwrap();
    let zero = b.konst(0);
    let null = b.cmp(CmpOp::Eq, p, zero);
    let (fail, ok) = (b.new_block(), b.new_block());
    b.terminate(Term::Branch { cond: null, then: fail, other: ok });
    b.switch_to(fail);
    let m = b.data_addr(oom);
    b.call(Callee::Func(PANIC.into()), vec![m], None);
    b.terminate(Term::Unreachable);
    b.switch_to(ok);
    b.terminate(Term::Ret(Some(p)));
    b.finish()
}

/// `0x` then the hex digits without leading zeros (at least one), right to
/// left into a stack buffer, then one write. `digits` holds the raw bytes `0x0123...f`.
fn write_hex(digits: juxc_lir::DataId) -> juxc_lir::Function {
    let mut b = FunctionBuilder::new(WRITE_HEX, vec![Ty::U64], None);
    let v = b.param(0);
    let buf = b.alloca(24);
    let pos = b.alloca(8);
    let rest = b.alloca(8);
    let table = b.data_addr(digits);
    let zero = b.konst(0);
    let four = b.konst(4);
    let mask = b.konst(15);
    let one = b.konst(1);
    let size = b.konst(24);
    b.store(Ty::U64, rest, v);
    b.store(Ty::U64, pos, size);
    let (body, done) = (b.new_block(), b.new_block());
    b.terminate(Term::Jump(body));
    b.switch_to(body);
    let p0 = b.load(Ty::U64, pos);
    let p = b.bin(BinOp::Sub, Ty::U64, p0, one, None);
    b.store(Ty::U64, pos, p);
    let u = b.load(Ty::U64, rest);
    let d = b.bin(BinOp::And, Ty::U64, u, mask, None);
    // Skip the `0x` at the start of the table.
    let skip = b.konst(2);
    let at_d = b.bin(BinOp::Add, Ty::Ptr, table, skip, None);
    let at_d = b.bin(BinOp::Add, Ty::Ptr, at_d, d, None);
    let c = b.load(Ty::U8, at_d);
    let at = b.bin(BinOp::Add, Ty::Ptr, buf, p, None);
    b.store(Ty::U8, at, c);
    let q = b.bin(BinOp::Shr, Ty::U64, u, four, None);
    b.store(Ty::U64, rest, q);
    let more = b.cmp(CmpOp::Ne, q, zero);
    b.terminate(Term::Branch { cond: more, then: body, other: done });
    b.switch_to(done);
    let out = b.konst(STDOUT);
    let two = b.konst(2);
    b.call(Callee::Func(WRITE.into()), vec![out, table, two], None);
    let p = b.load(Ty::U64, pos);
    let start = b.bin(BinOp::Add, Ty::Ptr, buf, p, None);
    let len = b.bin(BinOp::Sub, Ty::U64, size, p, None);
    b.call(Callee::Func(WRITE.into()), vec![out, start, len], None);
    b.terminate(Term::Ret(None));
    b.finish()
}

/// Same length, then the same bytes. The same datum is equal at once.
fn str_eq() -> juxc_lir::Function {
    let mut b = FunctionBuilder::new(STR_EQ, vec![Ty::Ptr, Ty::Ptr], Some(Ty::U8));
    let (x, y) = (b.param(0), b.param(1));
    let (yes, no) = (b.new_block(), b.new_block());
    let (len_check, start, head, body) = (b.new_block(), b.new_block(), b.new_block(), b.new_block());
    let same = b.cmp(CmpOp::Eq, x, y);
    b.terminate(Term::Branch { cond: same, then: yes, other: len_check });
    b.switch_to(len_check);
    let (lx, ly) = (b.load(Ty::U64, x), b.load(Ty::U64, y));
    let eq_len = b.cmp(CmpOp::Eq, lx, ly);
    b.terminate(Term::Branch { cond: eq_len, then: start, other: no });
    b.switch_to(start);
    let i = b.alloca(8);
    let zero = b.konst(0);
    b.store(Ty::U64, i, zero);
    b.terminate(Term::Jump(head));
    b.switch_to(head);
    let k = b.load(Ty::U64, i);
    let more = b.cmp(CmpOp::ULt, k, lx);
    b.terminate(Term::Branch { cond: more, then: body, other: yes });
    b.switch_to(body);
    let header = b.konst(juxc_lir::STRING_HEADER);
    let off = b.bin(BinOp::Add, Ty::U64, k, header, None);
    let (ax, ay) = (b.bin(BinOp::Add, Ty::Ptr, x, off, None), b.bin(BinOp::Add, Ty::Ptr, y, off, None));
    let (cx, cy) = (b.load(Ty::U8, ax), b.load(Ty::U8, ay));
    let one = b.konst(1);
    let next = b.bin(BinOp::Add, Ty::U64, k, one, None);
    b.store(Ty::U64, i, next);
    let eq = b.cmp(CmpOp::Eq, cx, cy);
    b.terminate(Term::Branch { cond: eq, then: head, other: no });
    b.switch_to(yes);
    let t = b.konst(1);
    b.terminate(Term::Ret(Some(t)));
    b.switch_to(no);
    let f = b.konst(0);
    b.terminate(Term::Ret(Some(f)));
    b.finish()
}

/// A `char` (a Unicode scalar value) as 1 to 4 UTF-8 bytes.
fn write_char() -> juxc_lir::Function {
    let mut b = FunctionBuilder::new(WRITE_CHAR, vec![Ty::U32], None);
    let c = b.param(0);
    let buf = b.alloca(8);
    let len = b.alloca(8);
    let k = |b: &mut FunctionBuilder, v: i64| b.konst(v);
    // Continuation byte `0x80 | (c >> shift) & 0x3F` at buf[at].
    let cont = |b: &mut FunctionBuilder, shift: i64, at: i64| {
        let sh = b.konst(shift);
        let x = b.bin(BinOp::Shr, Ty::U64, c, sh, None);
        let mask = b.konst(0x3F);
        let low = b.bin(BinOp::And, Ty::U64, x, mask, None);
        let tag = b.konst(0x80);
        let byte = b.bin(BinOp::Or, Ty::U64, low, tag, None);
        let off = b.konst(at);
        let addr = b.bin(BinOp::Add, Ty::Ptr, buf, off, None);
        b.store(Ty::U8, addr, byte);
    };
    // Lead byte `prefix | (c >> shift)` at buf[0].
    let lead = |b: &mut FunctionBuilder, prefix: i64, shift: i64| {
        let sh = b.konst(shift);
        let x = b.bin(BinOp::Shr, Ty::U64, c, sh, None);
        let p = b.konst(prefix);
        let byte = b.bin(BinOp::Or, Ty::U64, x, p, None);
        b.store(Ty::U8, buf, byte);
    };
    let (one, not1, two, not2, three, four, out) =
        (b.new_block(), b.new_block(), b.new_block(), b.new_block(), b.new_block(), b.new_block(), b.new_block());
    let lim = k(&mut b, 0x80);
    let lt = b.cmp(CmpOp::ULt, c, lim);
    b.terminate(Term::Branch { cond: lt, then: one, other: not1 });
    b.switch_to(one);
    b.store(Ty::U8, buf, c);
    let n = k(&mut b, 1);
    b.store(Ty::U64, len, n);
    b.terminate(Term::Jump(out));
    b.switch_to(not1);
    let lim = k(&mut b, 0x800);
    let lt = b.cmp(CmpOp::ULt, c, lim);
    b.terminate(Term::Branch { cond: lt, then: two, other: not2 });
    b.switch_to(two);
    lead(&mut b, 0xC0, 6);
    cont(&mut b, 0, 1);
    let n = k(&mut b, 2);
    b.store(Ty::U64, len, n);
    b.terminate(Term::Jump(out));
    b.switch_to(not2);
    let lim = k(&mut b, 0x10000);
    let lt = b.cmp(CmpOp::ULt, c, lim);
    b.terminate(Term::Branch { cond: lt, then: three, other: four });
    b.switch_to(three);
    lead(&mut b, 0xE0, 12);
    cont(&mut b, 6, 1);
    cont(&mut b, 0, 2);
    let n = k(&mut b, 3);
    b.store(Ty::U64, len, n);
    b.terminate(Term::Jump(out));
    b.switch_to(four);
    lead(&mut b, 0xF0, 18);
    cont(&mut b, 12, 1);
    cont(&mut b, 6, 2);
    cont(&mut b, 0, 3);
    let n = k(&mut b, 4);
    b.store(Ty::U64, len, n);
    b.switch_to(out);
    let l = b.load(Ty::U64, len);
    let fd = k(&mut b, STDOUT);
    b.call(Callee::Func(WRITE.into()), vec![fd, buf, l], None);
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
