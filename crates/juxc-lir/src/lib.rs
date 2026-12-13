//! `juxc-lir` — the low-level IR of the Jux native backend.
//!
//! LIR is a language-neutral, register-based IR close to the machine, modeled
//! on Rux's LIR (`ref-only/Rux-main/Compiler/Ir/Lir/Lir.h`, MIT). A function is
//! a list of basic blocks; each block is a list of instructions ending in one
//! terminator. Values live in virtual registers (`Reg`), each written once by
//! the instruction that defines it. Mutable locals are `Alloca` slots read and
//! written with `Load`/`Store`, so phase 1 needs no `Phi`.
//!
//! **Value invariant.** Every register holds a 64-bit value. A narrower signed
//! integer is kept sign-extended to 64 bits, a narrower unsigned one
//! zero-extended, a `Bool` is 0 or 1. Every instruction that produces a narrow
//! value re-establishes this, so consumers never re-extend.
//!
//! See `Architecture/JUX-NATIVE-PHASE1.md` §3.

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};

/// The machine type of a value or memory access. Integer types carry their
/// signedness: it decides extension on load and truncation, and how checked
/// arithmetic detects overflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Ty {
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    U64,
    /// A pointer: 64 bits, never range-checked.
    Ptr,
}

impl Ty {
    /// Size in bytes of a value of this type in memory.
    pub fn size(self) -> u32 {
        match self {
            Ty::I8 | Ty::U8 => 1,
            Ty::I16 | Ty::U16 => 2,
            Ty::I32 | Ty::U32 => 4,
            Ty::I64 | Ty::U64 | Ty::Ptr => 8,
        }
    }

    pub fn is_signed(self) -> bool {
        matches!(self, Ty::I8 | Ty::I16 | Ty::I32 | Ty::I64)
    }

    fn name(self) -> &'static str {
        match self {
            Ty::I8 => "i8",
            Ty::I16 => "i16",
            Ty::I32 => "i32",
            Ty::I64 => "i64",
            Ty::U8 => "u8",
            Ty::U16 => "u16",
            Ty::U32 => "u32",
            Ty::U64 => "u64",
            Ty::Ptr => "ptr",
        }
    }
}

/// A virtual register. Registers `0..params.len()` hold the parameters on entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Reg(pub u32);

/// A basic block of one function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlockId(pub u32);

/// A read-only datum of the module (see [`Module::data`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DataId(pub u32);

/// A writable global of the module (see [`Module::globals`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GlobalId(pub u32);

/// Two-operand integer operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    /// Signed division. The divisor is never zero and never `MIN / -1` at
    /// width 64: lowering checks both before it emits the op.
    SDiv,
    SRem,
    /// Unsigned division of the 64-bit values.
    UDiv,
    URem,
    And,
    Or,
    Xor,
    Shl,
    /// Arithmetic right shift.
    Sar,
    /// Logical right shift of the 64-bit value.
    Shr,
}

/// Comparisons. Signed unless prefixed with `U`; the result is a `Bool`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    ULt,
    ULe,
    UGt,
    UGe,
}

/// One-operand integer operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    /// Bitwise complement.
    BitNot,
    /// Boolean negation of a `Bool`.
    Not,
}

/// What a call reaches.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Callee {
    /// A function of this module, by symbol name.
    Func(String),
    /// A function exported by a shared library, reached through the import
    /// table: `dll` is the library file name (`kernel32.dll`).
    Import { dll: String, name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inst {
    /// `dst = value`.
    Const { dst: Reg, value: i64 },
    /// `dst = address of data`.
    DataAddr { dst: Reg, data: DataId },
    /// `dst = address of a writable global`.
    GlobalAddr { dst: Reg, global: GlobalId },
    /// `dst = a op b` at width `ty`. When `check` is set (only for `Add`,
    /// `Sub`, `Mul`), a result that does not fit `ty` stops the program with
    /// that message (a [`DataId`] holding a Jux string).
    Bin { dst: Reg, op: BinOp, ty: Ty, a: Reg, b: Reg, check: Option<DataId> },
    /// `dst = a op b`, a `Bool`.
    Cmp { dst: Reg, op: CmpOp, a: Reg, b: Reg },
    /// `dst = op a` at width `ty`; `check` as for [`Inst::Bin`] (only `Neg`).
    Un { dst: Reg, op: UnOp, ty: Ty, a: Reg, check: Option<DataId> },
    /// `dst = a` truncated to `ty` and extended back by its signedness (a cast).
    Trunc { dst: Reg, ty: Ty, a: Reg },
    /// `dst = address of a fresh stack slot` of `size` bytes. The slot lives
    /// for the whole function.
    Alloca { dst: Reg, size: u32 },
    /// `dst = *(ty*)addr`, extended by the signedness of `ty`.
    Load { dst: Reg, ty: Ty, addr: Reg },
    /// `*(ty*)addr = val`.
    Store { ty: Ty, addr: Reg, val: Reg },
    /// `dst = callee(args...)`. `ret` is the type of the returned value, used
    /// to normalize what a foreign function returns.
    Call { dst: Option<Reg>, ret: Option<Ty>, callee: Callee, args: Vec<Reg> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Term {
    Jump(BlockId),
    Branch { cond: Reg, then: BlockId, other: BlockId },
    Ret(Option<Reg>),
    /// Control never reaches here (after a call that does not return).
    Unreachable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub insts: Vec<Inst>,
    pub term: Term,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Function {
    /// Symbol name.
    pub name: String,
    pub params: Vec<Ty>,
    pub ret: Option<Ty>,
    /// Block 0 is the entry.
    pub blocks: Vec<Block>,
    /// Number of registers used; registers are `0..reg_count`.
    pub reg_count: u32,
}

/// A whole program: functions, read-only data, and the entry symbol.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Module {
    pub functions: Vec<Function>,
    /// Read-only data, each item 8-byte aligned.
    pub data: Vec<Vec<u8>>,
    /// Writable globals, each item 8-byte aligned: their initial bytes,
    /// often all zero (static fields of classes).
    pub globals: Vec<Vec<u8>>,
    /// Symbol of the function the OS starts the program at.
    pub entry: String,
    /// Symbol the code generator calls when a checked operation fails, with
    /// the message as its one argument. Kept alive by [`Module::prune`]
    /// whenever a function contains a check.
    pub panic_symbol: String,
    /// Jux strings already interned, so equal literals share one datum.
    strings: HashMap<Vec<u8>, DataId>,
}

/// The layout of a Jux string datum: a little-endian `u64` byte length, then
/// the UTF-8 bytes. A Jux `String` value is a pointer to such a datum.
pub const STRING_HEADER: i64 = 8;

impl Module {
    pub fn new(entry: impl Into<String>, panic_symbol: impl Into<String>) -> Self {
        Module { entry: entry.into(), panic_symbol: panic_symbol.into(), ..Default::default() }
    }

    /// Add raw read-only bytes.
    pub fn add_data(&mut self, bytes: Vec<u8>) -> DataId {
        self.data.push(bytes);
        DataId(self.data.len() as u32 - 1)
    }

    /// Add a writable global holding `bytes` when the program starts.
    pub fn add_global(&mut self, bytes: Vec<u8>) -> GlobalId {
        self.globals.push(bytes);
        GlobalId(self.globals.len() as u32 - 1)
    }

    /// Intern a Jux string (length header + bytes), sharing equal ones.
    pub fn intern_str(&mut self, text: &str) -> DataId {
        if let Some(id) = self.strings.get(text.as_bytes()) {
            return *id;
        }
        let mut bytes = (text.len() as u64).to_le_bytes().to_vec();
        bytes.extend_from_slice(text.as_bytes());
        let id = self.add_data(bytes);
        self.strings.insert(text.as_bytes().to_vec(), id);
        id
    }

    pub fn function(&self, name: &str) -> Option<&Function> {
        self.functions.iter().find(|f| f.name == name)
    }

    /// Drop every function the entry point cannot reach. Data stays; unused
    /// data is dropped by the code generator, which only emits what code
    /// references.
    pub fn prune(&mut self) {
        let mut live: HashSet<String> = HashSet::new();
        let mut work = vec![self.entry.clone()];
        while let Some(name) = work.pop() {
            if !live.insert(name.clone()) {
                continue;
            }
            if let Some(f) = self.function(&name) {
                for callee in f.callees() {
                    work.push(callee.to_string());
                }
                if f.has_checks() {
                    work.push(self.panic_symbol.clone());
                }
            }
        }
        self.functions.retain(|f| live.contains(&f.name));
    }

    /// Check structural rules: every register below `reg_count`, every block
    /// target in range, every local callee defined, every register written at
    /// most once. Returns one message per violation.
    pub fn verify(&self) -> Vec<String> {
        let mut errors = Vec::new();
        let names: HashSet<&str> = self.functions.iter().map(|f| f.name.as_str()).collect();
        if !names.contains(self.entry.as_str()) {
            errors.push(format!("entry `{}` is not defined", self.entry));
        }
        for f in &self.functions {
            let mut written: HashSet<Reg> = (0..f.params.len() as u32).map(Reg).collect();
            let reg_ok = |r: Reg| r.0 < f.reg_count;
            let block_ok = |b: BlockId| (b.0 as usize) < f.blocks.len();
            if f.blocks.is_empty() {
                errors.push(format!("{}: no blocks", f.name));
            }
            for (bi, block) in f.blocks.iter().enumerate() {
                for inst in &block.insts {
                    for r in inst.uses() {
                        if !reg_ok(r) {
                            errors.push(format!("{}: b{bi}: register %{} out of range", f.name, r.0));
                        }
                    }
                    if let Some(d) = inst.def() {
                        if !reg_ok(d) {
                            errors.push(format!("{}: b{bi}: register %{} out of range", f.name, d.0));
                        }
                        if !written.insert(d) {
                            errors.push(format!("{}: b{bi}: register %{} written twice", f.name, d.0));
                        }
                    }
                    if let Inst::Call { callee: Callee::Func(name), .. } = inst {
                        if !names.contains(name.as_str()) {
                            errors.push(format!("{}: call to undefined `{name}`", f.name));
                        }
                    }
                    if let Inst::DataAddr { data, .. } = inst {
                        if data.0 as usize >= self.data.len() {
                            errors.push(format!("{}: data #{} out of range", f.name, data.0));
                        }
                    }
                    if let Inst::GlobalAddr { global, .. } = inst {
                        if global.0 as usize >= self.globals.len() {
                            errors.push(format!("{}: global #{} out of range", f.name, global.0));
                        }
                    }
                }
                match &block.term {
                    Term::Jump(t) if !block_ok(*t) => {
                        errors.push(format!("{}: b{bi}: jump to missing b{}", f.name, t.0))
                    }
                    Term::Branch { cond, then, other } => {
                        if !reg_ok(*cond) || !block_ok(*then) || !block_ok(*other) {
                            errors.push(format!("{}: b{bi}: bad branch", f.name));
                        }
                    }
                    Term::Ret(v) if v.is_some() != f.ret.is_some() => {
                        errors.push(format!("{}: b{bi}: return does not match signature", f.name));
                    }
                    _ => {}
                }
            }
        }
        errors
    }
}

impl Inst {
    /// The register this instruction writes, if any.
    pub fn def(&self) -> Option<Reg> {
        match self {
            Inst::Const { dst, .. }
            | Inst::DataAddr { dst, .. }
            | Inst::GlobalAddr { dst, .. }
            | Inst::Bin { dst, .. }
            | Inst::Cmp { dst, .. }
            | Inst::Un { dst, .. }
            | Inst::Trunc { dst, .. }
            | Inst::Alloca { dst, .. }
            | Inst::Load { dst, .. } => Some(*dst),
            Inst::Call { dst, .. } => *dst,
            Inst::Store { .. } => None,
        }
    }

    /// The registers this instruction reads.
    pub fn uses(&self) -> Vec<Reg> {
        match self {
            Inst::Const { .. } | Inst::DataAddr { .. } | Inst::GlobalAddr { .. } | Inst::Alloca { .. } => vec![],
            Inst::Bin { a, b, .. } | Inst::Cmp { a, b, .. } => vec![*a, *b],
            Inst::Un { a, .. } | Inst::Trunc { a, .. } => vec![*a],
            Inst::Load { addr, .. } => vec![*addr],
            Inst::Store { addr, val, .. } => vec![*addr, *val],
            Inst::Call { args, .. } => args.clone(),
        }
    }

    fn has_check(&self) -> bool {
        matches!(self, Inst::Bin { check: Some(_), .. } | Inst::Un { check: Some(_), .. })
    }
}

impl Function {
    /// Names of the module functions this function calls.
    pub fn callees(&self) -> impl Iterator<Item = &str> {
        self.blocks.iter().flat_map(|b| b.insts.iter()).filter_map(|i| match i {
            Inst::Call { callee: Callee::Func(n), .. } => Some(n.as_str()),
            _ => None,
        })
    }

    pub fn has_checks(&self) -> bool {
        self.blocks.iter().flat_map(|b| b.insts.iter()).any(Inst::has_check)
    }
}

/// Builds one [`Function`] block by block.
///
/// The builder always has a current block. Terminating it leaves the builder
/// without one; the next instruction then opens a fresh, unreachable block,
/// so code after `return` or `break` lowers without special cases.
pub struct FunctionBuilder {
    func: Function,
    current: Option<BlockId>,
    terms: Vec<Option<Term>>,
    insts: Vec<Vec<Inst>>,
}

impl FunctionBuilder {
    pub fn new(name: impl Into<String>, params: Vec<Ty>, ret: Option<Ty>) -> Self {
        let reg_count = params.len() as u32;
        let mut b = FunctionBuilder {
            func: Function { name: name.into(), params, ret, blocks: vec![], reg_count },
            current: None,
            terms: vec![],
            insts: vec![],
        };
        let entry = b.new_block();
        b.switch_to(entry);
        b
    }

    /// Register holding parameter `i` on entry.
    pub fn param(&self, i: usize) -> Reg {
        Reg(i as u32)
    }

    pub fn new_reg(&mut self) -> Reg {
        self.func.reg_count += 1;
        Reg(self.func.reg_count - 1)
    }

    pub fn new_block(&mut self) -> BlockId {
        self.terms.push(None);
        self.insts.push(vec![]);
        BlockId(self.terms.len() as u32 - 1)
    }

    /// Make `block` current. The previous current block, if unterminated,
    /// falls through to it.
    pub fn switch_to(&mut self, block: BlockId) {
        if self.current.is_some() {
            self.terminate(Term::Jump(block));
        }
        self.current = Some(block);
    }

    /// Whether the current block can still receive instructions.
    pub fn is_open(&self) -> bool {
        self.current.is_some()
    }

    pub fn push(&mut self, inst: Inst) {
        if self.current.is_none() {
            let dead = self.new_block();
            self.current = Some(dead);
        }
        let cur = self.current.unwrap();
        self.insts[cur.0 as usize].push(inst);
    }

    pub fn terminate(&mut self, term: Term) {
        if self.current.is_none() {
            let dead = self.new_block();
            self.current = Some(dead);
        }
        let cur = self.current.take().unwrap();
        self.terms[cur.0 as usize] = Some(term);
    }

    // Convenience emitters.

    pub fn konst(&mut self, value: i64) -> Reg {
        let dst = self.new_reg();
        self.push(Inst::Const { dst, value });
        dst
    }

    pub fn data_addr(&mut self, data: DataId) -> Reg {
        let dst = self.new_reg();
        self.push(Inst::DataAddr { dst, data });
        dst
    }

    pub fn global_addr(&mut self, global: GlobalId) -> Reg {
        let dst = self.new_reg();
        self.push(Inst::GlobalAddr { dst, global });
        dst
    }

    pub fn bin(&mut self, op: BinOp, ty: Ty, a: Reg, b: Reg, check: Option<DataId>) -> Reg {
        let dst = self.new_reg();
        self.push(Inst::Bin { dst, op, ty, a, b, check });
        dst
    }

    pub fn cmp(&mut self, op: CmpOp, a: Reg, b: Reg) -> Reg {
        let dst = self.new_reg();
        self.push(Inst::Cmp { dst, op, a, b });
        dst
    }

    pub fn un(&mut self, op: UnOp, ty: Ty, a: Reg, check: Option<DataId>) -> Reg {
        let dst = self.new_reg();
        self.push(Inst::Un { dst, op, ty, a, check });
        dst
    }

    pub fn trunc(&mut self, ty: Ty, a: Reg) -> Reg {
        let dst = self.new_reg();
        self.push(Inst::Trunc { dst, ty, a });
        dst
    }

    pub fn alloca(&mut self, size: u32) -> Reg {
        let dst = self.new_reg();
        self.push(Inst::Alloca { dst, size });
        dst
    }

    pub fn load(&mut self, ty: Ty, addr: Reg) -> Reg {
        let dst = self.new_reg();
        self.push(Inst::Load { dst, ty, addr });
        dst
    }

    pub fn store(&mut self, ty: Ty, addr: Reg, val: Reg) {
        self.push(Inst::Store { ty, addr, val });
    }

    pub fn call(&mut self, callee: Callee, args: Vec<Reg>, ret: Option<Ty>) -> Option<Reg> {
        let dst = ret.map(|_| self.new_reg());
        self.push(Inst::Call { dst, ret, callee, args });
        dst
    }

    pub fn finish(mut self) -> Function {
        if self.current.is_some() {
            let term = if self.func.ret.is_some() { Term::Unreachable } else { Term::Ret(None) };
            self.terminate(term);
        }
        let insts = std::mem::take(&mut self.insts);
        self.func.blocks = insts
            .into_iter()
            .zip(self.terms)
            .map(|(insts, term)| Block { insts, term: term.unwrap_or(Term::Unreachable) })
            .collect();
        self.func
    }
}

// ---------------------------------------------------------------------------
// Text form, for `--emit-lir` and tests.
// ---------------------------------------------------------------------------

impl fmt::Display for Module {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "; entry {}", self.entry)?;
        for (i, d) in self.data.iter().enumerate() {
            writeln!(f, "data #{i} = {}", escape(d))?;
        }
        for (i, g) in self.globals.iter().enumerate() {
            writeln!(f, "global #{i} = {}", escape(g))?;
        }
        for func in &self.functions {
            writeln!(f)?;
            write!(f, "func @{}(", func.name)?;
            for (i, p) in func.params.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                write!(f, "%{i}: {}", p.name())?;
            }
            write!(f, ")")?;
            if let Some(r) = func.ret {
                write!(f, " -> {}", r.name())?;
            }
            writeln!(f, " {{")?;
            for (bi, b) in func.blocks.iter().enumerate() {
                writeln!(f, "b{bi}:")?;
                for inst in &b.insts {
                    writeln!(f, "    {}", show_inst(inst))?;
                }
                writeln!(f, "    {}", show_term(&b.term))?;
            }
            writeln!(f, "}}")?;
        }
        Ok(())
    }
}

fn escape(bytes: &[u8]) -> String {
    let mut s = String::from("\"");
    for &b in bytes {
        if (0x20..0x7f).contains(&b) && b != b'"' && b != b'\\' {
            s.push(b as char);
        } else {
            let _ = write!(s, "\\x{b:02x}");
        }
    }
    s.push('"');
    s
}

fn show_inst(inst: &Inst) -> String {
    let chk = |c: &Option<DataId>| c.map(|d| format!(" check #{}", d.0)).unwrap_or_default();
    match inst {
        Inst::Const { dst, value } => format!("%{} = const {value}", dst.0),
        Inst::DataAddr { dst, data } => format!("%{} = data #{}", dst.0, data.0),
        Inst::GlobalAddr { dst, global } => format!("%{} = global #{}", dst.0, global.0),
        Inst::Bin { dst, op, ty, a, b, check } => {
            format!("%{} = {op:?} {} %{}, %{}{}", dst.0, ty.name(), a.0, b.0, chk(check))
        }
        Inst::Cmp { dst, op, a, b } => format!("%{} = cmp {op:?} %{}, %{}", dst.0, a.0, b.0),
        Inst::Un { dst, op, ty, a, check } => {
            format!("%{} = {op:?} {} %{}{}", dst.0, ty.name(), a.0, chk(check))
        }
        Inst::Trunc { dst, ty, a } => format!("%{} = trunc {} %{}", dst.0, ty.name(), a.0),
        Inst::Alloca { dst, size } => format!("%{} = alloca {size}", dst.0),
        Inst::Load { dst, ty, addr } => format!("%{} = load {} %{}", dst.0, ty.name(), addr.0),
        Inst::Store { ty, addr, val } => format!("store {} %{}, %{}", ty.name(), addr.0, val.0),
        Inst::Call { dst, callee, args, .. } => {
            let target = match callee {
                Callee::Func(n) => format!("@{n}"),
                Callee::Import { dll, name } => format!("{dll}!{name}"),
            };
            let args: Vec<String> = args.iter().map(|a| format!("%{}", a.0)).collect();
            match dst {
                Some(d) => format!("%{} = call {target}({})", d.0, args.join(", ")),
                None => format!("call {target}({})", args.join(", ")),
            }
        }
    }
}

fn show_term(t: &Term) -> String {
    match t {
        Term::Jump(b) => format!("jump b{}", b.0),
        Term::Branch { cond, then, other } => format!("branch %{}, b{}, b{}", cond.0, then.0, other.0),
        Term::Ret(Some(r)) => format!("ret %{}", r.0),
        Term::Ret(None) => "ret".into(),
        Term::Unreachable => "unreachable".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add_fn() -> Function {
        let mut b = FunctionBuilder::new("add", vec![Ty::I32, Ty::I32], Some(Ty::I32));
        let (x, y) = (b.param(0), b.param(1));
        let s = b.bin(BinOp::Add, Ty::I32, x, y, None);
        b.terminate(Term::Ret(Some(s)));
        b.finish()
    }

    #[test]
    fn builder_and_printer() {
        let mut m = Module::new("add", "panic");
        m.functions.push(add_fn());
        assert!(m.verify().is_empty(), "{:?}", m.verify());
        let text = m.to_string();
        assert!(text.contains("%2 = Add i32 %0, %1"), "{text}");
        assert!(text.contains("ret %2"));
    }

    #[test]
    fn interning_shares_equal_strings() {
        let mut m = Module::new("main", "panic");
        let a = m.intern_str("hi");
        let b = m.intern_str("hi");
        assert_eq!(a, b);
        assert_eq!(m.data[a.0 as usize], [2, 0, 0, 0, 0, 0, 0, 0, b'h', b'i']);
    }

    #[test]
    fn prune_drops_unreachable_functions() {
        let mut m = Module::new("main", "panic");
        let mut b = FunctionBuilder::new("main", vec![], None);
        b.call(Callee::Func("add".into()), vec![], None);
        m.functions.push(b.finish());
        m.functions.push(add_fn());
        m.functions.push(FunctionBuilder::new("unused", vec![], None).finish());
        m.prune();
        let names: Vec<&str> = m.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["main", "add"]);
    }

    #[test]
    fn code_after_terminator_goes_to_a_dead_block() {
        let mut b = FunctionBuilder::new("f", vec![], None);
        b.terminate(Term::Ret(None));
        b.konst(1);
        let f = b.finish();
        assert_eq!(f.blocks.len(), 2);
    }

    #[test]
    fn verify_catches_double_write() {
        let mut m = Module::new("f", "panic");
        m.functions.push(Function {
            name: "f".into(),
            params: vec![],
            ret: None,
            reg_count: 1,
            blocks: vec![Block {
                insts: vec![Inst::Const { dst: Reg(0), value: 1 }, Inst::Const { dst: Reg(0), value: 2 }],
                term: Term::Ret(None),
            }],
        });
        assert_eq!(m.verify().len(), 1);
    }
}
