//! x86-64 instruction encoding: the handful of forms the phase 1 code
//! generator emits. Register numbers are the hardware ones (`RAX = 0` ..
//! `R15 = 15`). Memory operands are always `[base + disp]`, encoded with an
//! 8-bit displacement when it fits.

use juxc_lir::Ty;

pub const RAX: u8 = 0;
pub const RCX: u8 = 1;
pub const RDX: u8 = 2;
pub const RSP: u8 = 4;
pub const RBP: u8 = 5;
pub const R8: u8 = 8;
pub const R9: u8 = 9;

/// Condition codes, the low nibble of `Jcc` / `SETcc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cond {
    O = 0x0,
    B = 0x2,
    AE = 0x3,
    E = 0x4,
    NE = 0x5,
    BE = 0x6,
    A = 0x7,
    L = 0xC,
    GE = 0xD,
    LE = 0xE,
    G = 0xF,
}

#[derive(Default)]
pub struct Asm {
    pub code: Vec<u8>,
}

fn rex(w: bool, reg: u8, base: u8) -> Option<u8> {
    let v = 0x40 | ((w as u8) << 3) | ((reg >> 3) << 2) | (base >> 3);
    (v != 0x40).then_some(v)
}

impl Asm {
    pub fn pos(&self) -> u32 {
        self.code.len() as u32
    }

    fn b(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    fn rex(&mut self, w: bool, reg: u8, base: u8) {
        if let Some(r) = rex(w, reg, base) {
            self.code.push(r);
        }
    }

    fn mem(&mut self, reg: u8, base: u8, disp: i32) {
        let rm = base & 7;
        let small = i8::try_from(disp).is_ok();
        let md = if small { 1 } else { 2 };
        self.code.push((md << 6) | ((reg & 7) << 3) | rm);
        if rm == 4 {
            self.code.push(0x24);
        }
        if small {
            self.code.push(disp as i8 as u8);
        } else {
            self.b(&disp.to_le_bytes());
        }
    }

    fn rr(&mut self, reg: u8, rm: u8) {
        self.code.push(0xC0 | ((reg & 7) << 3) | (rm & 7));
    }

    /// `mov dst, [base + disp]` (64-bit).
    pub fn load64(&mut self, dst: u8, base: u8, disp: i32) {
        self.rex(true, dst, base);
        self.code.push(0x8B);
        self.mem(dst, base, disp);
    }

    /// `mov [base + disp], src` (64-bit).
    pub fn store64(&mut self, base: u8, disp: i32, src: u8) {
        self.rex(true, src, base);
        self.code.push(0x89);
        self.mem(src, base, disp);
    }

    /// `lea dst, [base + disp]`.
    pub fn lea(&mut self, dst: u8, base: u8, disp: i32) {
        self.rex(true, dst, base);
        self.code.push(0x8D);
        self.mem(dst, base, disp);
    }

    /// Load `ty` from `[base + disp]` into `dst`, extended to 64 bits by the
    /// signedness of `ty` (a 32-bit destination zero-extends on its own).
    pub fn load_ext(&mut self, dst: u8, base: u8, disp: i32, ty: Ty) {
        match ty {
            Ty::I8 | Ty::I16 | Ty::I32 | Ty::I64 | Ty::U64 | Ty::Ptr => self.rex(true, dst, base),
            Ty::U8 | Ty::U16 | Ty::U32 => self.rex(false, dst, base),
        }
        match ty {
            Ty::I8 => self.b(&[0x0F, 0xBE]),
            Ty::I16 => self.b(&[0x0F, 0xBF]),
            Ty::I32 => self.code.push(0x63),
            Ty::U8 => self.b(&[0x0F, 0xB6]),
            Ty::U16 => self.b(&[0x0F, 0xB7]),
            Ty::U32 | Ty::I64 | Ty::U64 | Ty::Ptr => self.code.push(0x8B),
        }
        self.mem(dst, base, disp);
    }

    /// Store the low `ty` bits of `src` to `[base + disp]`.
    pub fn store_ty(&mut self, base: u8, disp: i32, src: u8, ty: Ty) {
        match ty.size() {
            1 => {
                self.rex(false, src, base);
                self.code.push(0x88);
            }
            2 => {
                self.code.push(0x66);
                self.rex(false, src, base);
                self.code.push(0x89);
            }
            4 => {
                self.rex(false, src, base);
                self.code.push(0x89);
            }
            _ => {
                self.rex(true, src, base);
                self.code.push(0x89);
            }
        }
        self.mem(src, base, disp);
    }

    /// `lea dst, [rip + disp32]`; returns the offset of the disp32 field.
    pub fn lea_rip(&mut self, dst: u8) -> u32 {
        self.rex(true, dst, 0);
        self.b(&[0x8D, ((dst & 7) << 3) | 0b101]);
        let at = self.pos();
        self.b(&[0; 4]);
        at
    }

    /// `call rel32`; returns the offset of the rel32 field.
    pub fn call_rel(&mut self) -> u32 {
        self.code.push(0xE8);
        let at = self.pos();
        self.b(&[0; 4]);
        at
    }

    /// `call [rip + disp32]`; returns the offset of the disp32 field.
    pub fn call_rip(&mut self) -> u32 {
        self.b(&[0xFF, 0x15]);
        let at = self.pos();
        self.b(&[0; 4]);
        at
    }

    /// `jmp rel32`; returns the offset of the rel32 field.
    pub fn jmp(&mut self) -> u32 {
        self.code.push(0xE9);
        let at = self.pos();
        self.b(&[0; 4]);
        at
    }

    /// `jcc rel32`; returns the offset of the rel32 field.
    pub fn jcc(&mut self, cc: Cond) -> u32 {
        self.b(&[0x0F, 0x80 | cc as u8]);
        let at = self.pos();
        self.b(&[0; 4]);
        at
    }

    /// Point the rel32 field at `field` to `target` (both text offsets).
    pub fn patch(&mut self, field: u32, target: u32) {
        let rel = target as i64 - (field as i64 + 4);
        self.code[field as usize..field as usize + 4].copy_from_slice(&(rel as i32).to_le_bytes());
    }

    /// 64-bit `op dst, src` for the classic ALU opcodes (`0x01` add, `0x29`
    /// sub, `0x21` and, `0x09` or, `0x31` xor, `0x39` cmp, `0x85` test,
    /// `0x89` mov).
    pub fn alu(&mut self, opcode: u8, dst: u8, src: u8) {
        self.rex(true, src, dst);
        self.code.push(opcode);
        self.rr(src, dst);
    }

    pub fn mov_rr(&mut self, dst: u8, src: u8) {
        self.alu(0x89, dst, src);
    }

    /// Load an immediate into `dst`, picking the shortest form.
    pub fn mov_imm(&mut self, dst: u8, v: i64) {
        if v == 0 {
            // xor r32, r32
            self.rex(false, dst, dst);
            self.code.push(0x31);
            self.rr(dst, dst);
        } else if (0..=u32::MAX as i64).contains(&v) {
            // mov r32, imm32 (zero-extends)
            self.rex(false, 0, dst);
            self.code.push(0xB8 + (dst & 7));
            self.b(&(v as u32).to_le_bytes());
        } else if let Ok(v32) = i32::try_from(v) {
            // mov r64, simm32
            self.rex(true, 0, dst);
            self.code.push(0xC7);
            self.rr(0, dst);
            self.b(&v32.to_le_bytes());
        } else {
            self.rex(true, 0, dst);
            self.code.push(0xB8 + (dst & 7));
            self.b(&v.to_le_bytes());
        }
    }

    /// `imul dst, src` (64-bit).
    pub fn imul(&mut self, dst: u8, src: u8) {
        self.rex(true, dst, src);
        self.b(&[0x0F, 0xAF]);
        self.rr(dst, src);
    }

    /// `F7 /ext r` (64-bit): 2 not, 3 neg, 6 div, 7 idiv.
    pub fn f7(&mut self, ext: u8, r: u8) {
        self.rex(true, 0, r);
        self.code.push(0xF7);
        self.rr(ext, r);
    }

    /// `D3 /ext r, cl` (64-bit): 4 shl, 5 shr, 7 sar.
    pub fn shift_cl(&mut self, ext: u8, r: u8) {
        self.rex(true, 0, r);
        self.code.push(0xD3);
        self.rr(ext, r);
    }

    pub fn cqo(&mut self) {
        self.b(&[0x48, 0x99]);
    }

    /// `dst = extend(low ty bits of src)`, sign- or zero-extending by the
    /// signedness of `ty`.
    pub fn extend(&mut self, dst: u8, src: u8, ty: Ty) {
        match ty {
            Ty::I8 => {
                self.rex(true, dst, src);
                self.b(&[0x0F, 0xBE]);
            }
            Ty::I16 => {
                self.rex(true, dst, src);
                self.b(&[0x0F, 0xBF]);
            }
            Ty::I32 => {
                self.rex(true, dst, src);
                self.code.push(0x63);
            }
            Ty::U8 => {
                self.rex(false, dst, src);
                self.b(&[0x0F, 0xB6]);
            }
            Ty::U16 => {
                self.rex(false, dst, src);
                self.b(&[0x0F, 0xB7]);
            }
            Ty::U32 => {
                // mov r32, r32 zero-extends.
                self.rex(false, src, dst);
                self.code.push(0x89);
                self.rr(src, dst);
                return;
            }
            Ty::I64 | Ty::U64 | Ty::Ptr => {
                if dst != src {
                    self.mov_rr(dst, src);
                }
                return;
            }
        }
        self.rr(dst, src);
    }

    /// `rax = cc ? 1 : 0` from the current flags.
    pub fn setcc_rax(&mut self, cc: Cond) {
        self.b(&[0x0F, 0x90 | cc as u8, 0xC0]); // setcc al
        self.b(&[0x0F, 0xB6, 0xC0]); // movzx eax, al
    }

    /// `xor eax, 1`.
    pub fn xor_eax_1(&mut self) {
        self.b(&[0x83, 0xF0, 0x01]);
    }

    pub fn push_rbp(&mut self) {
        self.code.push(0x55);
    }

    pub fn sub_rsp(&mut self, n: i32) {
        if let Ok(n8) = i8::try_from(n) {
            self.b(&[0x48, 0x83, 0xEC, n8 as u8]);
        } else {
            self.b(&[0x48, 0x81, 0xEC]);
            self.b(&n.to_le_bytes());
        }
    }

    /// `mov rsp, rbp; pop rbp; ret`.
    pub fn leave_ret(&mut self) {
        self.b(&[0xC9, 0xC3]); // leave; ret
    }

    pub fn ud2(&mut self) {
        self.b(&[0x0F, 0x0B]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(f: impl FnOnce(&mut Asm)) -> Vec<u8> {
        let mut a = Asm::default();
        f(&mut a);
        a.code
    }

    // Expected bytes cross-checked against an assembler listing.
    #[test]
    fn forms() {
        assert_eq!(enc(|a| a.load64(RAX, RBP, -8)), [0x48, 0x8B, 0x45, 0xF8]);
        assert_eq!(enc(|a| a.store64(RBP, -16, RCX)), [0x48, 0x89, 0x4D, 0xF0]);
        assert_eq!(enc(|a| a.store64(RSP, 32, RAX)), [0x48, 0x89, 0x44, 0x24, 0x20]);
        assert_eq!(enc(|a| a.load64(R8, RBP, -200)), [0x4C, 0x8B, 0x85, 0x38, 0xFF, 0xFF, 0xFF]);
        assert_eq!(enc(|a| a.alu(0x01, RAX, RCX)), [0x48, 0x01, 0xC8]); // add rax, rcx
        assert_eq!(enc(|a| a.alu(0x39, RAX, RCX)), [0x48, 0x39, 0xC8]); // cmp rax, rcx
        assert_eq!(enc(|a| a.imul(RAX, RCX)), [0x48, 0x0F, 0xAF, 0xC1]);
        assert_eq!(enc(|a| a.f7(7, RCX)), [0x48, 0xF7, 0xF9]); // idiv rcx
        assert_eq!(enc(|a| a.shift_cl(4, RAX)), [0x48, 0xD3, 0xE0]); // shl rax, cl
        assert_eq!(enc(|a| a.extend(RCX, RAX, Ty::I32)), [0x48, 0x63, 0xC8]); // movsxd rcx, eax
        assert_eq!(enc(|a| a.extend(RAX, RAX, Ty::I8)), [0x48, 0x0F, 0xBE, 0xC0]);
        assert_eq!(enc(|a| a.extend(RCX, RAX, Ty::U8)), [0x0F, 0xB6, 0xC8]); // movzx ecx, al
        assert_eq!(enc(|a| a.extend(RCX, RAX, Ty::U32)), [0x89, 0xC1]); // mov ecx, eax
        assert_eq!(enc(|a| a.load_ext(RAX, RAX, 0, Ty::I16)), [0x48, 0x0F, 0xBF, 0x40, 0x00]);
        assert_eq!(enc(|a| a.load_ext(RAX, RAX, 0, Ty::U16)), [0x0F, 0xB7, 0x40, 0x00]);
        assert_eq!(enc(|a| a.load_ext(RAX, RAX, 0, Ty::U32)), [0x8B, 0x40, 0x00]);
        assert_eq!(enc(|a| a.store_ty(RAX, 0, RCX, Ty::I8)), [0x88, 0x48, 0x00]);
        assert_eq!(enc(|a| a.store_ty(RAX, 0, RCX, Ty::I16)), [0x66, 0x89, 0x48, 0x00]);
        assert_eq!(enc(|a| a.mov_imm(RAX, 0)), [0x31, 0xC0]);
        assert_eq!(enc(|a| a.mov_imm(RCX, 5)), [0xB9, 5, 0, 0, 0]);
        assert_eq!(enc(|a| a.mov_imm(RCX, -11)), [0x48, 0xC7, 0xC1, 0xF5, 0xFF, 0xFF, 0xFF]);
        assert_eq!(enc(|a| a.mov_imm(R9, 0)), [0x45, 0x31, 0xC9]);
        assert_eq!(enc(|a| { a.lea_rip(RCX); }), [0x48, 0x8D, 0x0D, 0, 0, 0, 0]);
        assert_eq!(enc(|a| { a.call_rip(); }), [0xFF, 0x15, 0, 0, 0, 0]);
        assert_eq!(enc(|a| a.sub_rsp(48)), [0x48, 0x83, 0xEC, 0x30]);
    }

    #[test]
    fn patch_is_relative_to_field_end() {
        let mut a = Asm::default();
        let f = a.jmp();
        a.patch(f, 0);
        assert_eq!(a.code, [0xE9, 0xFB, 0xFF, 0xFF, 0xFF]);
    }
}
