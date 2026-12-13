//! `juxc-codegen` — x86-64 code generation for the Jux native backend.
//!
//! Phase 1 is deliberately simple and correct first: every virtual register
//! has an 8-byte home in the stack frame, and each instruction loads its
//! operands into scratch registers (`rax`, `rcx`, `rdx`), computes, and stores
//! the result home. A register allocator (Rux's linear scan,
//! `ref-only/Rux-main/Compiler/CodeGen/LinearScan.h`) replaces the homes in
//! phase 2; the frame and call conventions here stay.
//!
//! Calling convention: Microsoft x64 (`windows-x86_64`). Arguments in `rcx`,
//! `rdx`, `r8`, `r9`, then the stack above a 32-byte shadow area; the result
//! in `rax`; `rsp` 16-byte aligned at every call.
//!
//! Frame (`rbp`-based, `F` a multiple of 16):
//!
//! ```text
//! [rbp + 16 + 8*i]   incoming argument i (homes of 0..3 are the shadow area)
//! [rbp + 8]          return address
//! [rbp]              saved rbp
//! [rbp - 8*(r+1)]    home of register r
//! ...                alloca slots
//! [rsp + 32 + 8*k]   outgoing stack argument k+4
//! [rsp .. rsp+32)    shadow area for callees
//! ```
//!
//! See `Architecture/JUX-NATIVE-PHASE1.md` §4.

pub mod encode;

use std::collections::HashMap;

use encode::{Asm, Cond, R8, R9, RAX, RBP, RCX, RDX, RSP};
use juxc_lir::{BinOp, BlockId, Callee, CmpOp, DataId, Function, GlobalId, Inst, Module, Reg, Term, Ty, UnOp};
use juxc_object::{Object, Section, Target};

const ARG_REGS: [u8; 4] = [RCX, RDX, R8, R9];

/// Generate one object holding every function of `module`. The module should
/// already be pruned ([`Module::prune`]) and verified.
pub fn generate(module: &Module) -> Object {
    let mut cx = ModuleCx { module, obj: Object::new(), asm: Asm::default(), data_syms: HashMap::new(), global_syms: HashMap::new() };
    for f in &module.functions {
        cx.function(f);
    }
    cx.obj.text = cx.asm.code;
    cx.obj
}

struct ModuleCx<'m> {
    module: &'m Module,
    obj: Object,
    asm: Asm,
    data_syms: HashMap<DataId, String>,
    global_syms: HashMap<GlobalId, String>,
}

/// A rel32 field waiting for a block or stub address inside one function.
enum Fixup {
    Block(u32, BlockId),
    Stub(u32, DataId),
}

struct Frame {
    allocas: HashMap<Reg, i32>,
}

fn home(r: Reg) -> i32 {
    -8 * (r.0 as i32 + 1)
}

fn align16(n: i32) -> i32 {
    (n + 15) & !15
}

impl<'m> ModuleCx<'m> {
    /// The symbol of a datum, emitting it to rdata on first use.
    fn data_symbol(&mut self, id: DataId) -> String {
        if let Some(s) = self.data_syms.get(&id) {
            return s.clone();
        }
        let name = format!("__jux_data{}", id.0);
        let off = self.obj.add_rdata(&self.module.data[id.0 as usize]);
        self.obj.define(name.clone(), Section::RData, off);
        self.data_syms.insert(id, name.clone());
        name
    }

    /// The symbol of a writable global, emitting it to data on first use.
    fn global_symbol(&mut self, id: GlobalId) -> String {
        if let Some(s) = self.global_syms.get(&id) {
            return s.clone();
        }
        let name = format!("__jux_global{}", id.0);
        let off = self.obj.add_data(&self.module.globals[id.0 as usize]);
        self.obj.define(name.clone(), Section::Data, off);
        self.global_syms.insert(id, name.clone());
        name
    }

    fn function(&mut self, f: &Function) {
        let start = self.asm.pos();
        self.obj.define(f.name.clone(), Section::Text, start);

        // Frame layout.
        let mut cursor = 8 * f.reg_count as i32;
        let mut allocas = HashMap::new();
        let mut max_args = 0usize;
        let mut calls = f.has_checks();
        for inst in f.blocks.iter().flat_map(|b| b.insts.iter()) {
            match inst {
                Inst::Alloca { dst, size } => {
                    cursor += (*size as i32 + 7) & !7;
                    allocas.insert(*dst, -cursor);
                }
                Inst::Call { args, .. } => {
                    calls = true;
                    max_args = max_args.max(args.len());
                }
                _ => {}
            }
        }
        let outgoing = if calls { align16(8 * max_args.max(4) as i32) } else { 0 };
        let frame_size = align16(cursor) + outgoing;
        let frame = Frame { allocas };

        // Prologue.
        let a = &mut self.asm;
        a.push_rbp();
        a.mov_rr(RBP, RSP);
        if frame_size > 0 {
            a.sub_rsp(frame_size);
        }
        for i in 0..f.params.len() {
            let r = Reg(i as u32);
            if let Some(&reg) = ARG_REGS.get(i) {
                a.store64(RBP, home(r), reg);
            } else {
                a.load64(RAX, RBP, 16 + 8 * i as i32);
                a.store64(RBP, home(r), RAX);
            }
        }

        // Body.
        let mut block_pos: Vec<u32> = vec![0; f.blocks.len()];
        let mut fixups: Vec<Fixup> = Vec::new();
        for (bi, block) in f.blocks.iter().enumerate() {
            block_pos[bi] = self.asm.pos();
            for inst in &block.insts {
                self.inst(inst, &frame, &mut fixups);
            }
            let next = BlockId(bi as u32 + 1);
            let a = &mut self.asm;
            match &block.term {
                Term::Jump(t) => {
                    if *t != next {
                        let at = a.jmp();
                        fixups.push(Fixup::Block(at, *t));
                    }
                }
                Term::Branch { cond, then, other } => {
                    a.load64(RAX, RBP, home(*cond));
                    a.alu(0x85, RAX, RAX); // test rax, rax
                    if *then == next {
                        let at = a.jcc(Cond::E);
                        fixups.push(Fixup::Block(at, *other));
                    } else {
                        let at = a.jcc(Cond::NE);
                        fixups.push(Fixup::Block(at, *then));
                        if *other != next {
                            let at = a.jmp();
                            fixups.push(Fixup::Block(at, *other));
                        }
                    }
                }
                Term::Ret(v) => {
                    if let Some(v) = v {
                        a.load64(RAX, RBP, home(*v));
                    }
                    a.leave_ret();
                }
                Term::Unreachable => a.ud2(),
            }
        }

        // Failure stubs: one per message, each a call to the panic symbol.
        let mut stubs: HashMap<DataId, u32> = HashMap::new();
        for fx in &fixups {
            if let Fixup::Stub(_, msg) = fx {
                if stubs.contains_key(msg) {
                    continue;
                }
                let pos = self.asm.pos();
                stubs.insert(*msg, pos);
                let sym = self.data_symbol(*msg);
                let at = self.asm.lea_rip(RCX);
                self.obj.reloc_text(at, Target::Symbol(sym));
                let at = self.asm.call_rel();
                self.obj.reloc_text(at, Target::Symbol(self.module.panic_symbol.clone()));
                self.asm.ud2();
            }
        }
        for fx in fixups {
            match fx {
                Fixup::Block(at, b) => self.asm.patch(at, block_pos[b.0 as usize]),
                Fixup::Stub(at, m) => self.asm.patch(at, stubs[&m]),
            }
        }
    }

    /// Extend `rax` from `ty` in place, keeping the value invariant.
    fn normalize(&mut self, ty: Ty) {
        self.asm.extend(RAX, RAX, ty);
    }

    /// After an operation left its result in `rax`: when checked, jump to the
    /// failure stub if the result overflowed `ty`; then keep the value
    /// invariant. At 64 bits the flags tell: overflow for signed, carry for
    /// unsigned. Narrower, the 64-bit result must equal its own extension.
    fn finish_checked(&mut self, ty: Ty, check: Option<DataId>, fixups: &mut Vec<Fixup>) {
        match (check, ty) {
            (Some(msg), Ty::I64 | Ty::U64) => {
                let at = self.asm.jcc(if ty == Ty::I64 { Cond::O } else { Cond::B });
                fixups.push(Fixup::Stub(at, msg));
            }
            (Some(msg), Ty::I8 | Ty::I16 | Ty::I32 | Ty::U8 | Ty::U16 | Ty::U32) => {
                self.asm.extend(RCX, RAX, ty);
                self.asm.alu(0x39, RAX, RCX); // cmp rax, rcx
                let at = self.asm.jcc(Cond::NE);
                fixups.push(Fixup::Stub(at, msg));
            }
            _ => self.normalize(ty),
        }
    }

    fn inst(&mut self, inst: &Inst, frame: &Frame, fixups: &mut Vec<Fixup>) {
        match inst {
            Inst::Const { dst, value } => {
                self.asm.mov_imm(RAX, *value);
                self.asm.store64(RBP, home(*dst), RAX);
            }
            Inst::DataAddr { dst, data } => {
                let sym = self.data_symbol(*data);
                let at = self.asm.lea_rip(RAX);
                self.obj.reloc_text(at, Target::Symbol(sym));
                self.asm.store64(RBP, home(*dst), RAX);
            }
            Inst::GlobalAddr { dst, global } => {
                let sym = self.global_symbol(*global);
                let at = self.asm.lea_rip(RAX);
                self.obj.reloc_text(at, Target::Symbol(sym));
                self.asm.store64(RBP, home(*dst), RAX);
            }
            Inst::Bin { dst, op, ty, a, b, check } => {
                self.asm.load64(RAX, RBP, home(*a));
                self.asm.load64(RCX, RBP, home(*b));
                let asm = &mut self.asm;
                match op {
                    BinOp::Add => asm.alu(0x01, RAX, RCX),
                    BinOp::Sub => asm.alu(0x29, RAX, RCX),
                    BinOp::And => asm.alu(0x21, RAX, RCX),
                    BinOp::Or => asm.alu(0x09, RAX, RCX),
                    BinOp::Xor => asm.alu(0x31, RAX, RCX),
                    // `mul` (rdx:rax) sets the carry an unsigned 64-bit
                    // overflow check reads; the low half equals `imul`'s.
                    BinOp::Mul if *ty == Ty::U64 && check.is_some() => asm.f7(4, RCX),
                    BinOp::Mul => asm.imul(RAX, RCX),
                    BinOp::SDiv | BinOp::SRem => {
                        asm.cqo();
                        asm.f7(7, RCX);
                        if *op == BinOp::SRem {
                            asm.mov_rr(RAX, RDX);
                        }
                    }
                    BinOp::UDiv | BinOp::URem => {
                        asm.mov_imm(RDX, 0);
                        asm.f7(6, RCX);
                        if *op == BinOp::URem {
                            asm.mov_rr(RAX, RDX);
                        }
                    }
                    BinOp::Shl => asm.shift_cl(4, RAX),
                    BinOp::Shr => asm.shift_cl(5, RAX),
                    BinOp::Sar => asm.shift_cl(7, RAX),
                }
                self.finish_checked(*ty, *check, fixups);
                self.asm.store64(RBP, home(*dst), RAX);
            }
            Inst::Cmp { dst, op, a, b } => {
                self.asm.load64(RAX, RBP, home(*a));
                self.asm.load64(RCX, RBP, home(*b));
                self.asm.alu(0x39, RAX, RCX);
                let cc = match op {
                    CmpOp::Eq => Cond::E,
                    CmpOp::Ne => Cond::NE,
                    CmpOp::Lt => Cond::L,
                    CmpOp::Le => Cond::LE,
                    CmpOp::Gt => Cond::G,
                    CmpOp::Ge => Cond::GE,
                    CmpOp::ULt => Cond::B,
                    CmpOp::ULe => Cond::BE,
                    CmpOp::UGt => Cond::A,
                    CmpOp::UGe => Cond::AE,
                };
                self.asm.setcc_rax(cc);
                self.asm.store64(RBP, home(*dst), RAX);
            }
            Inst::Un { dst, op, ty, a, check } => {
                self.asm.load64(RAX, RBP, home(*a));
                match op {
                    UnOp::Neg => {
                        self.asm.f7(3, RAX);
                        self.finish_checked(*ty, *check, fixups);
                    }
                    UnOp::BitNot => self.asm.f7(2, RAX),
                    UnOp::Not => self.asm.xor_eax_1(),
                }
                self.asm.store64(RBP, home(*dst), RAX);
            }
            Inst::Trunc { dst, ty, a } => {
                self.asm.load64(RAX, RBP, home(*a));
                self.normalize(*ty);
                self.asm.store64(RBP, home(*dst), RAX);
            }
            Inst::Alloca { dst, .. } => {
                self.asm.lea(RAX, RBP, frame.allocas[dst]);
                self.asm.store64(RBP, home(*dst), RAX);
            }
            Inst::Load { dst, ty, addr } => {
                self.asm.load64(RAX, RBP, home(*addr));
                self.asm.load_ext(RAX, RAX, 0, *ty);
                self.asm.store64(RBP, home(*dst), RAX);
            }
            Inst::Store { ty, addr, val } => {
                self.asm.load64(RAX, RBP, home(*addr));
                self.asm.load64(RCX, RBP, home(*val));
                self.asm.store_ty(RAX, 0, RCX, *ty);
            }
            Inst::Call { dst, ret, callee, args } => {
                for (i, arg) in args.iter().enumerate().skip(4) {
                    self.asm.load64(RAX, RBP, home(*arg));
                    self.asm.store64(RSP, 32 + 8 * (i as i32 - 4), RAX);
                }
                for (i, arg) in args.iter().enumerate().take(4) {
                    self.asm.load64(ARG_REGS[i], RBP, home(*arg));
                }
                match callee {
                    Callee::Func(name) => {
                        let at = self.asm.call_rel();
                        self.obj.reloc_text(at, Target::Symbol(name.clone()));
                    }
                    Callee::Import { dll, name } => {
                        let at = self.asm.call_rip();
                        self.obj.reloc_text(at, Target::Import { dll: dll.clone(), name: name.clone() });
                    }
                }
                if let Some(d) = dst {
                    self.normalize(ret.unwrap_or(Ty::I64));
                    self.asm.store64(RBP, home(*d), RAX);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use juxc_lir::FunctionBuilder;

    #[test]
    fn leaf_function_has_no_outgoing_area_and_defines_its_symbol() {
        let mut m = Module::new("f", "panic");
        let mut b = FunctionBuilder::new("f", vec![Ty::I64], Some(Ty::I64));
        let p = b.param(0);
        b.terminate(Term::Ret(Some(p)));
        m.functions.push(b.finish());
        let obj = generate(&m);
        assert_eq!(obj.symbol("f").unwrap().offset, 0);
        // push rbp; mov rbp,rsp; sub rsp,16; mov [rbp-8],rcx; mov rax,[rbp-8]; leave; ret
        assert_eq!(
            obj.text,
            [0x55, 0x48, 0x89, 0xE5, 0x48, 0x83, 0xEC, 0x10, 0x48, 0x89, 0x4D, 0xF8, 0x48, 0x8B, 0x45, 0xF8, 0xC9, 0xC3]
        );
    }

    #[test]
    fn checked_add_emits_one_stub_and_relocations() {
        let mut m = Module::new("f", "panic");
        let msg = m.intern_str("overflow");
        let mut b = FunctionBuilder::new("f", vec![Ty::I32, Ty::I32], Some(Ty::I32));
        let (x, y) = (b.param(0), b.param(1));
        let s = b.bin(BinOp::Add, Ty::I32, x, y, Some(msg));
        let t = b.bin(BinOp::Add, Ty::I32, s, y, Some(msg));
        b.terminate(Term::Ret(Some(t)));
        m.functions.push(b.finish());
        let obj = generate(&m);
        // One lea of the message and one call to the panic symbol.
        assert_eq!(obj.relocs.len(), 2);
        assert!(obj.symbol("__jux_data0").is_some());
        assert_eq!(&obj.rdata[8..], b"overflow");
    }
}
