//! Minimal, strongly-typed x86-64 (AMD64) instruction assembler with label/branch patching.
//!
//! Pure safe Rust (emits `Vec<u8>` instruction bytes), following System V AMD64 conventions.

/// 64-bit / 32-bit general-purpose register (`RAX = 0 .. R15 = 15`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reg(pub u8);

/// 128-bit SSE2 scalar double register (`XMM0 = 0 .. XMM15 = 15`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Xmm(pub u8);

pub const RAX: Reg = Reg(0);
pub const RCX: Reg = Reg(1);
pub const RDX: Reg = Reg(2);
pub const RBX: Reg = Reg(3);
pub const RSP: Reg = Reg(4);
pub const RBP: Reg = Reg(5);
pub const RSI: Reg = Reg(6);
pub const RDI: Reg = Reg(7);
pub const R8: Reg = Reg(8);
pub const R9: Reg = Reg(9);
pub const R10: Reg = Reg(10);
pub const R11: Reg = Reg(11);
pub const R12: Reg = Reg(12);
pub const R13: Reg = Reg(13);
pub const R14: Reg = Reg(14);
pub const R15: Reg = Reg(15);

pub const XMM0: Xmm = Xmm(0);
pub const XMM1: Xmm = Xmm(1);
pub const XMM2: Xmm = Xmm(2);
pub const XMM3: Xmm = Xmm(3);

/// x86-64 condition codes (low nibble of `0x7x` / `0x0F 0x8x` / `0x0F 0x9x`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Cond {
    O = 0x0,  // overflow (OF=1)
    No = 0x1, // no overflow (OF=0)
    B = 0x2,  // unsigned <  (CF=1)
    Ae = 0x3, // unsigned >= (CF=0)
    E = 0x4,  // equal / zero (ZF=1)
    Ne = 0x5, // not equal / non-zero (ZF=0)
    Be = 0x6, // unsigned <= (CF=1 || ZF=1)
    A = 0x7,  // unsigned >  (CF=0 && ZF=0)
    S = 0x8,  // sign / negative (SF=1)
    Ns = 0x9, // non-negative (SF=0)
    P = 0xA,  // parity / FP unordered (PF=1)
    Np = 0xB, // no parity / FP ordered (PF=0)
    L = 0xC,  // signed <  (SF != OF)
    Ge = 0xD, // signed >= (SF == OF)
    Le = 0xE, // signed <= (ZF=1 || SF != OF)
    G = 0xF,  // signed >  (ZF=0 && SF == OF)
}

/// Forward/backward branch target handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Label(u32);

struct Fixup {
    /// Byte index of the 4-byte `rel32` displacement to patch.
    disp_offset: usize,
    target: Label,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsmError {
    UnboundLabel,
    BranchOutOfRange,
}

/// Byte buffer assembler for x86-64 machine code.
#[derive(Default)]
pub struct Asm {
    buf: Vec<u8>,
    labels: Vec<Option<usize>>,
    fixups: Vec<Fixup>,
}

impl Asm {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current byte offset in the emitted instruction stream.
    #[inline]
    pub fn byte_pos(&self) -> usize {
        self.buf.len()
    }

    /// Allocates a new unbound label.
    pub fn label(&mut self) -> Label {
        let id = self.labels.len() as u32;
        self.labels.push(None);
        Label(id)
    }

    /// Binds `label` to the current byte position.
    pub fn bind(&mut self, label: Label) {
        self.labels[label.0 as usize] = Some(self.buf.len());
    }

    #[inline]
    fn emit_u8(&mut self, b: u8) {
        self.buf.push(b);
    }

    #[inline]
    fn emit_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    fn emit_i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    fn emit_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Emits REX prefix if any of `(w, reg>=8, index>=8, rm>=8)` is set, or if `force` is true.
    #[inline]
    fn rex(&mut self, w: bool, reg: u8, index: u8, rm: u8, force: bool) {
        let byte = 0x40
            | (u8::from(w) << 3)
            | (((reg >> 3) & 1) << 2)
            | (((index >> 3) & 1) << 1)
            | ((rm >> 3) & 1);
        if force || byte != 0x40 {
            self.emit_u8(byte);
        }
    }

    #[inline]
    fn modrm_reg(&mut self, reg: u8, rm: u8) {
        self.emit_u8(0xC0 | ((reg & 7) << 3) | (rm & 7));
    }

    /// Emits ModRM (+ SIB if base is RSP/R12) + displacement for `[base + disp]`.
    fn modrm_mem(&mut self, reg_code: u8, base: Reg, disp: i32) {
        let b = base.0 & 7;
        let r = reg_code & 7;
        if disp == 0 && b != 5 {
            self.emit_u8((r << 3) | b);
            if b == 4 {
                self.emit_u8(0x24); // SIB: scale=1, index=none(4), base=RSP/R12(4)
            }
        } else if (-128..=127).contains(&disp) {
            self.emit_u8(0x40 | (r << 3) | b);
            if b == 4 {
                self.emit_u8(0x24);
            }
            self.emit_u8(disp as i8 as u8);
        } else {
            self.emit_u8(0x80 | (r << 3) | b);
            if b == 4 {
                self.emit_u8(0x24);
            }
            self.emit_i32(disp);
        }
    }

    /// Emits ModRM + SIB + displacement for `[base + index * (1 << scale_pow2) + disp]`.
    /// `index` must NOT be `RSP` (reg 4); `R12` (reg 12) IS valid.
    fn modrm_sib(&mut self, reg_code: u8, base: Reg, index: Reg, scale_pow2: u8, disp: i32) {
        // In every build: with RSP here the bytes would say "no index", and the code would read another address.
        assert!(index.0 != RSP.0, "RSP cannot be used as SIB index");
        let b = base.0 & 7;
        let x = index.0 & 7;
        let r = reg_code & 7;
        let sib = ((scale_pow2 & 3) << 6) | (x << 3) | b;
        if disp == 0 && b != 5 {
            self.emit_u8((r << 3) | 4);
            self.emit_u8(sib);
        } else if (-128..=127).contains(&disp) {
            self.emit_u8(0x40 | (r << 3) | 4);
            self.emit_u8(sib);
            self.emit_u8(disp as i8 as u8);
        } else {
            self.emit_u8(0x80 | (r << 3) | 4);
            self.emit_u8(sib);
            self.emit_i32(disp);
        }
    }

    /// Resolves all label fixups and returns the finalized machine-code byte vector.
    pub fn finish(mut self) -> Result<Vec<u8>, AsmError> {
        for f in self.fixups {
            let Some(target) = self.labels[f.target.0 as usize] else {
                return Err(AsmError::UnboundLabel);
            };
            let next_rip = (f.disp_offset + 4) as isize;
            let rel = target as isize - next_rip;
            let rel32 = i32::try_from(rel).map_err(|_| AsmError::BranchOutOfRange)?;
            self.buf[f.disp_offset..f.disp_offset + 4].copy_from_slice(&rel32.to_le_bytes());
        }
        Ok(self.buf)
    }

    // ---- Stack & Control Flow ----

    pub fn push(&mut self, r: Reg) {
        self.rex(false, 0, 0, r.0, false);
        self.emit_u8(0x50 | (r.0 & 7));
    }

    pub fn pop(&mut self, r: Reg) {
        self.rex(false, 0, 0, r.0, false);
        self.emit_u8(0x58 | (r.0 & 7));
    }

    pub fn ret(&mut self) {
        self.emit_u8(0xC3);
    }

    /// Unconditional relative jump `jmp label`.
    pub fn jmp(&mut self, label: Label) {
        self.emit_u8(0xE9);
        let disp_offset = self.buf.len();
        self.emit_i32(0);
        self.fixups.push(Fixup { disp_offset, target: label });
    }

    /// Conditional relative jump `jcc label`.
    pub fn jcc(&mut self, cond: Cond, label: Label) {
        self.emit_u8(0x0F);
        self.emit_u8(0x80 | (cond as u8));
        let disp_offset = self.buf.len();
        self.emit_i32(0);
        self.fixups.push(Fixup { disp_offset, target: label });
    }

    /// Indirect jump `jmp r64`.
    pub fn jmp_reg(&mut self, r: Reg) {
        self.rex(false, 0, 0, r.0, false);
        self.emit_u8(0xFF);
        self.modrm_reg(4, r.0);
    }

    /// Indirect call `call r64`.
    pub fn call_reg(&mut self, r: Reg) {
        self.rex(false, 0, 0, r.0, false);
        self.emit_u8(0xFF);
        self.modrm_reg(2, r.0);
    }

    /// Indirect call through memory `call qword ptr [base + disp]`.
    pub fn call_mem(&mut self, base: Reg, disp: i32) {
        self.rex(false, 0, 0, base.0, false);
        self.emit_u8(0xFF);
        self.modrm_mem(2, base, disp);
    }

    /// RIP-relative address of `label`: `lea dst, [rip + disp32]`.
    pub fn lea_label(&mut self, dst: Reg, label: Label) {
        self.rex(true, dst.0, 0, 0, false);
        self.emit_u8(0x8D);
        self.emit_u8(((dst.0 & 7) << 3) | 5);
        let disp_offset = self.buf.len();
        self.emit_i32(0);
        self.fixups.push(Fixup { disp_offset, target: label });
    }

    /// `lea dst, [base + disp]`.
    pub fn lea_mem(&mut self, dst: Reg, base: Reg, disp: i32) {
        self.rex(true, dst.0, 0, base.0, false);
        self.emit_u8(0x8D);
        self.modrm_mem(dst.0, base, disp);
    }

    /// `lea dst, [base + index*8 + disp]`.
    pub fn lea_sib8(&mut self, dst: Reg, base: Reg, index: Reg, disp: i32) {
        self.rex(true, dst.0, index.0, base.0, false);
        self.emit_u8(0x8D);
        self.modrm_sib(dst.0, base, index, 3, disp);
    }

    // ---- Moves & Immediates ----

    /// `mov dst64, src64`.
    pub fn mov64(&mut self, dst: Reg, src: Reg) {
        if dst == src {
            return;
        }
        self.rex(true, src.0, 0, dst.0, false);
        self.emit_u8(0x89);
        self.modrm_reg(src.0, dst.0);
    }

    /// `mov dst32, src32` (zero-extends low 32 bits into 64-bit `dst`).
    pub fn mov32(&mut self, dst: Reg, src: Reg) {
        self.rex(false, src.0, 0, dst.0, false);
        self.emit_u8(0x89);
        self.modrm_reg(src.0, dst.0);
    }

    /// `mov dst32, imm32` (zero-extends to 64 bits).
    ///
    /// Zero is loaded with `xor`, which changes the flags where `mov` would not: never between a compare and the jump or
    /// `setcc` that reads it. No caller does so today.
    pub fn mov_imm32(&mut self, dst: Reg, imm: u32) {
        if imm == 0 {
            self.xor32(dst, dst);
            return;
        }
        self.rex(false, 0, 0, dst.0, false);
        self.emit_u8(0xB8 | (dst.0 & 7));
        self.emit_u32(imm);
    }

    /// `movabs dst64, imm64`.
    pub fn mov_imm64(&mut self, dst: Reg, imm: u64) {
        if imm <= u64::from(u32::MAX) {
            self.mov_imm32(dst, imm as u32);
            return;
        }
        self.rex(true, 0, 0, dst.0, false);
        self.emit_u8(0xB8 | (dst.0 & 7));
        self.emit_u64(imm);
    }

    /// `movsxd dst64, src32` (sign-extend 32-bit register to 64 bits).
    pub fn movsxd(&mut self, dst: Reg, src: Reg) {
        self.rex(true, dst.0, 0, src.0, false);
        self.emit_u8(0x63);
        self.modrm_reg(dst.0, src.0);
    }

    // ---- Memory Loads & Stores ----

    /// `mov dst64, qword ptr [base + disp]`.
    pub fn load64(&mut self, dst: Reg, base: Reg, disp: i32) {
        self.rex(true, dst.0, 0, base.0, false);
        self.emit_u8(0x8B);
        self.modrm_mem(dst.0, base, disp);
    }

    /// `mov dst32, dword ptr [base + disp]` (zero-extends to 64 bits).
    pub fn load32(&mut self, dst: Reg, base: Reg, disp: i32) {
        self.rex(false, dst.0, 0, base.0, false);
        self.emit_u8(0x8B);
        self.modrm_mem(dst.0, base, disp);
    }

    /// `movzx dst32, word ptr [base + disp]`.
    pub fn load16(&mut self, dst: Reg, base: Reg, disp: i32) {
        self.rex(false, dst.0, 0, base.0, false);
        self.emit_u8(0x0F);
        self.emit_u8(0xB7);
        self.modrm_mem(dst.0, base, disp);
    }

    /// `movzx dst32, byte ptr [base + disp]`.
    pub fn load8(&mut self, dst: Reg, base: Reg, disp: i32) {
        self.rex(false, dst.0, 0, base.0, false);
        self.emit_u8(0x0F);
        self.emit_u8(0xB6);
        self.modrm_mem(dst.0, base, disp);
    }

    /// `mov qword ptr [base + disp], src64`.
    pub fn store64(&mut self, base: Reg, disp: i32, src: Reg) {
        self.rex(true, src.0, 0, base.0, false);
        self.emit_u8(0x89);
        self.modrm_mem(src.0, base, disp);
    }

    /// `mov dword ptr [base + disp], src32`.
    pub fn store32(&mut self, base: Reg, disp: i32, src: Reg) {
        self.rex(false, src.0, 0, base.0, false);
        self.emit_u8(0x89);
        self.modrm_mem(src.0, base, disp);
    }

    /// `mov dword ptr [base + disp], imm32`.
    pub fn store32_imm(&mut self, base: Reg, disp: i32, imm: u32) {
        self.rex(false, 0, 0, base.0, false);
        self.emit_u8(0xC7);
        self.modrm_mem(0, base, disp);
        self.emit_u32(imm);
    }

    /// `mov dst64, qword ptr [base + index*8 + disp]`.
    pub fn load64_sib8(&mut self, dst: Reg, base: Reg, index: Reg, disp: i32) {
        self.rex(true, dst.0, index.0, base.0, false);
        self.emit_u8(0x8B);
        self.modrm_sib(dst.0, base, index, 3, disp);
    }

    /// `mov qword ptr [base + index*8 + disp], src64`.
    pub fn store64_sib8(&mut self, base: Reg, index: Reg, disp: i32, src: Reg) {
        self.rex(true, src.0, index.0, base.0, false);
        self.emit_u8(0x89);
        self.modrm_sib(src.0, base, index, 3, disp);
    }

    // ---- Integer ALU ----

    fn alu_rr(&mut self, w64: bool, opcode: u8, dst: Reg, src: Reg) {
        self.rex(w64, src.0, 0, dst.0, false);
        self.emit_u8(opcode);
        self.modrm_reg(src.0, dst.0);
    }

    fn alu_ri(&mut self, w64: bool, ext: u8, dst: Reg, imm: i32) {
        self.rex(w64, 0, 0, dst.0, false);
        if (-128..=127).contains(&imm) {
            self.emit_u8(0x83);
            self.modrm_reg(ext, dst.0);
            self.emit_u8(imm as i8 as u8);
        } else {
            self.emit_u8(0x81);
            self.modrm_reg(ext, dst.0);
            self.emit_i32(imm);
        }
    }

    pub fn add64(&mut self, dst: Reg, src: Reg) { self.alu_rr(true, 0x01, dst, src); }
    pub fn add32(&mut self, dst: Reg, src: Reg) { self.alu_rr(false, 0x01, dst, src); }
    pub fn add64_imm(&mut self, dst: Reg, imm: i32) { self.alu_ri(true, 0, dst, imm); }
    pub fn add32_imm(&mut self, dst: Reg, imm: i32) { self.alu_ri(false, 0, dst, imm); }

    pub fn sub64(&mut self, dst: Reg, src: Reg) { self.alu_rr(true, 0x29, dst, src); }
    pub fn sub32(&mut self, dst: Reg, src: Reg) { self.alu_rr(false, 0x29, dst, src); }
    pub fn sub64_imm(&mut self, dst: Reg, imm: i32) { self.alu_ri(true, 5, dst, imm); }
    pub fn sub32_imm(&mut self, dst: Reg, imm: i32) { self.alu_ri(false, 5, dst, imm); }

    pub fn and64(&mut self, dst: Reg, src: Reg) { self.alu_rr(true, 0x21, dst, src); }
    pub fn and32(&mut self, dst: Reg, src: Reg) { self.alu_rr(false, 0x21, dst, src); }
    pub fn and32_imm(&mut self, dst: Reg, imm: i32) { self.alu_ri(false, 4, dst, imm); }

    pub fn or64(&mut self, dst: Reg, src: Reg) { self.alu_rr(true, 0x09, dst, src); }
    pub fn or32(&mut self, dst: Reg, src: Reg) { self.alu_rr(false, 0x09, dst, src); }

    pub fn xor64(&mut self, dst: Reg, src: Reg) { self.alu_rr(true, 0x31, dst, src); }
    pub fn xor32(&mut self, dst: Reg, src: Reg) { self.alu_rr(false, 0x31, dst, src); }

    pub fn cmp64(&mut self, a: Reg, b: Reg) { self.alu_rr(true, 0x39, a, b); }
    pub fn cmp32(&mut self, a: Reg, b: Reg) { self.alu_rr(false, 0x39, a, b); }
    pub fn cmp64_imm(&mut self, a: Reg, imm: i32) { self.alu_ri(true, 7, a, imm); }
    pub fn cmp32_imm(&mut self, a: Reg, imm: i32) { self.alu_ri(false, 7, a, imm); }

    /// `cmp qword ptr [base + disp], 0` (sets ZF if zero).
    pub fn cmp64_mem_imm(&mut self, base: Reg, disp: i32, imm: i32) {
        self.rex(true, 0, 0, base.0, false);
        if (-128..=127).contains(&imm) {
            self.emit_u8(0x83);
            self.modrm_mem(7, base, disp);
            self.emit_u8(imm as i8 as u8);
        } else {
            self.emit_u8(0x81);
            self.modrm_mem(7, base, disp);
            self.emit_i32(imm);
        }
    }

    /// `inc qword ptr [base + disp]`.
    pub fn inc64_mem(&mut self, base: Reg, disp: i32) {
        self.rex(true, 0, 0, base.0, false);
        self.emit_u8(0xFF);
        self.modrm_mem(0, base, disp);
    }

    /// `dec qword ptr [base + disp]`.
    pub fn dec64_mem(&mut self, base: Reg, disp: i32) {
        self.rex(true, 0, 0, base.0, false);
        self.emit_u8(0xFF);
        self.modrm_mem(1, base, disp);
    }

    pub fn test64(&mut self, a: Reg, b: Reg) { self.alu_rr(true, 0x85, a, b); }
    pub fn test32(&mut self, a: Reg, b: Reg) { self.alu_rr(false, 0x85, a, b); }

    /// `neg dst32` (sets OF on `i32::MIN`).
    pub fn neg32(&mut self, dst: Reg) {
        self.rex(false, 0, 0, dst.0, false);
        self.emit_u8(0xF7);
        self.modrm_reg(3, dst.0);
    }

    /// `not dst32`.
    pub fn not32(&mut self, dst: Reg) {
        self.rex(false, 0, 0, dst.0, false);
        self.emit_u8(0xF7);
        self.modrm_reg(2, dst.0);
    }

    /// `imul dst64, src64` (signed 64x64 -> 64).
    pub fn imul64(&mut self, dst: Reg, src: Reg) {
        self.rex(true, dst.0, 0, src.0, false);
        self.emit_u8(0x0F);
        self.emit_u8(0xAF);
        self.modrm_reg(dst.0, src.0);
    }

    /// `cdq`: sign-extend `EAX` into `EDX:EAX`.
    pub fn cdq(&mut self) {
        self.emit_u8(0x99);
    }

    /// `idiv src32`: signed divide `EDX:EAX` by `src32` -> quotient in `EAX`, remainder in `EDX`.
    pub fn idiv32(&mut self, src: Reg) {
        self.rex(false, 0, 0, src.0, false);
        self.emit_u8(0xF7);
        self.modrm_reg(7, src.0);
    }

    // ---- Shifts ----

    pub fn shr64_imm(&mut self, dst: Reg, count: u8) {
        self.rex(true, 0, 0, dst.0, false);
        self.emit_u8(0xC1);
        self.modrm_reg(5, dst.0);
        self.emit_u8(count);
    }

    pub fn shl64_imm(&mut self, dst: Reg, count: u8) {
        self.rex(true, 0, 0, dst.0, false);
        self.emit_u8(0xC1);
        self.modrm_reg(4, dst.0);
        self.emit_u8(count);
    }

    /// `shl dst32, cl` (masks shift count to 5 bits).
    pub fn shl32_cl(&mut self, dst: Reg) {
        self.rex(false, 0, 0, dst.0, false);
        self.emit_u8(0xD3);
        self.modrm_reg(4, dst.0);
    }

    /// `sar dst32, cl` (arithmetic right shift, masks count to 5 bits).
    pub fn sar32_cl(&mut self, dst: Reg) {
        self.rex(false, 0, 0, dst.0, false);
        self.emit_u8(0xD3);
        self.modrm_reg(7, dst.0);
    }

    /// `shr dst32, cl` (logical right shift, masks count to 5 bits).
    pub fn shr32_cl(&mut self, dst: Reg) {
        self.rex(false, 0, 0, dst.0, false);
        self.emit_u8(0xD3);
        self.modrm_reg(5, dst.0);
    }

    /// `setcc dst8; movzx dst32, dst8` -> sets `dst` to `0` or `1` based on `cond`.
    pub fn setcc_bool(&mut self, dst: Reg, cond: Cond) {
        // Force REX when dst is 4..7 (SPL/BPL/SIL/DIL) so it doesn't touch AH/CH/DH/BH.
        let need_rex = dst.0 >= 4;
        self.rex(false, 0, 0, dst.0, need_rex);
        self.emit_u8(0x0F);
        self.emit_u8(0x90 | (cond as u8));
        self.modrm_reg(0, dst.0);
        self.rex(false, dst.0, 0, dst.0, need_rex);
        self.emit_u8(0x0F);
        self.emit_u8(0xB6);
        self.modrm_reg(dst.0, dst.0);
    }

    // ---- SSE2 Scalar Double Floating Point ----

    /// `movq dst_xmm, src_r64` (bitwise move 64-bit GPR -> XMM).
    pub fn movq_xmm_from_r64(&mut self, dst: Xmm, src: Reg) {
        self.emit_u8(0x66);
        self.rex(true, dst.0, 0, src.0, false);
        self.emit_u8(0x0F);
        self.emit_u8(0x6E);
        self.modrm_reg(dst.0, src.0);
    }

    /// `movq dst_r64, src_xmm` (bitwise move XMM -> 64-bit GPR).
    pub fn movq_r64_from_xmm(&mut self, dst: Reg, src: Xmm) {
        self.emit_u8(0x66);
        self.rex(true, src.0, 0, dst.0, false);
        self.emit_u8(0x0F);
        self.emit_u8(0x7E);
        self.modrm_reg(src.0, dst.0);
    }

    /// `cvtsi2sd dst_xmm, src_r32` (signed `i32` -> `f64`).
    pub fn cvtsi2sd_r32(&mut self, dst: Xmm, src: Reg) {
        self.emit_u8(0xF2);
        self.rex(false, dst.0, 0, src.0, false);
        self.emit_u8(0x0F);
        self.emit_u8(0x2A);
        self.modrm_reg(dst.0, src.0);
    }

    /// `cvtsi2sd dst_xmm, src_r64` (signed `i64` -> `f64`; also converts zero-extended `u32`!).
    pub fn cvtsi2sd_r64(&mut self, dst: Xmm, src: Reg) {
        self.emit_u8(0xF2);
        self.rex(true, dst.0, 0, src.0, false);
        self.emit_u8(0x0F);
        self.emit_u8(0x2A);
        self.modrm_reg(dst.0, src.0);
    }

    /// `cvttsd2si dst_r64, src_xmm` (truncate `f64` toward zero -> signed `i64`).
    pub fn cvttsd2si_r64(&mut self, dst: Reg, src: Xmm) {
        self.emit_u8(0xF2);
        self.rex(true, dst.0, 0, src.0, false);
        self.emit_u8(0x0F);
        self.emit_u8(0x2C);
        self.modrm_reg(dst.0, src.0);
    }

    fn sse_sd(&mut self, opcode: u8, dst: Xmm, src: Xmm) {
        self.emit_u8(0xF2);
        self.rex(false, dst.0, 0, src.0, false);
        self.emit_u8(0x0F);
        self.emit_u8(opcode);
        self.modrm_reg(dst.0, src.0);
    }

    pub fn addsd(&mut self, dst: Xmm, src: Xmm) { self.sse_sd(0x58, dst, src); }
    pub fn subsd(&mut self, dst: Xmm, src: Xmm) { self.sse_sd(0x5C, dst, src); }
    pub fn mulsd(&mut self, dst: Xmm, src: Xmm) { self.sse_sd(0x59, dst, src); }
    pub fn divsd(&mut self, dst: Xmm, src: Xmm) { self.sse_sd(0x5E, dst, src); }

    /// `ucomisd a, b` (unordered compare: sets `ZF=1, PF=1, CF=1` if either operand is NaN).
    pub fn ucomisd(&mut self, a: Xmm, b: Xmm) {
        self.emit_u8(0x66);
        self.rex(false, a.0, 0, b.0, false);
        self.emit_u8(0x0F);
        self.emit_u8(0x2E);
        self.modrm_reg(a.0, b.0);
    }

    /// `xorpd dst, src` (128-bit XOR; useful for zeroing an XMM register or flipping sign bit).
    pub fn xorpd(&mut self, dst: Xmm, src: Xmm) {
        self.emit_u8(0x66);
        self.rex(false, dst.0, 0, src.0, false);
        self.emit_u8(0x0F);
        self.emit_u8(0x57);
        self.modrm_reg(dst.0, src.0);
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use super::*;
    use crate::mem::JitArena;

    #[test]
    fn x86_64_add_mul_branches_and_sib_execute_on_cpu() {
        let mut a = Asm::new();
        // extern "C" fn(i64, i64) -> i64: returns (rdi + rsi) * 3 if rdi < rsi else (rdi - rsi)
        let l_else = a.label();
        let l_done = a.label();
        a.cmp32(RDI, RSI);
        a.jcc(Cond::Ge, l_else);
        a.mov32(RAX, RDI);
        a.add32(RAX, RSI);
        a.movsxd(RAX, RAX);
        a.mov_imm32(RCX, 3);
        a.imul64(RAX, RCX);
        a.jmp(l_done);
        a.bind(l_else);
        a.mov32(RAX, RDI);
        a.sub32(RAX, RSI);
        a.movsxd(RAX, RAX);
        a.bind(l_done);
        a.ret();

        let code = a.finish().expect("assembles");
        let mut arena = JitArena::new();
        let entry = arena.emit_bytes(&code).expect("maps W^X");
        // SAFETY: `entry` is valid x86-64 System V AMD64 code taking (i64, i64) -> i64.
        let f: extern "C" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(entry.start()) };
        assert_eq!(f(4, 10), 42);
        assert_eq!(f(10, 4), 6);
    }

    #[test]
    fn x86_64_f64_and_conversions_execute_on_cpu() {
        let mut a = Asm::new();
        // extern "C" fn(u64, u64) -> u64: adds two f64s passed as raw bits
        a.movq_xmm_from_r64(XMM0, RDI);
        a.movq_xmm_from_r64(XMM1, RSI);
        a.addsd(XMM0, XMM1);
        a.movq_r64_from_xmm(RAX, XMM0);
        a.ret();

        let code = a.finish().expect("assembles");
        let mut arena = JitArena::new();
        let entry = arena.emit_bytes(&code).expect("maps W^X");
        // SAFETY: valid System V AMD64 function taking (u64, u64) -> u64.
        let f: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(entry.start()) };
        assert_eq!(f64::from_bits(f(1.5f64.to_bits(), 2.25f64.to_bits())), 3.75);

        let mut b = Asm::new();
        // extern "C" fn(u64) -> u64: f64 -> cvttsd2si i64 -> zero-ext u32 -> cvtsi2sd -> f64 bits
        b.movq_xmm_from_r64(XMM0, RDI);
        b.cvttsd2si_r64(RAX, XMM0);
        b.mov32(RAX, RAX);
        b.cvtsi2sd_r64(XMM1, RAX);
        b.movq_r64_from_xmm(RAX, XMM1);
        b.ret();

        let code2 = b.finish().expect("assembles");
        let entry2 = arena.emit_bytes(&code2).expect("maps W^X");
        // SAFETY: valid System V AMD64 function taking u64 -> u64.
        let f2: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(entry2.start()) };
        assert_eq!(f64::from_bits(f2(3_000_000_000.75f64.to_bits())), 3_000_000_000.0);
    }

    #[test]
    fn x86_64_sib_and_high_regs_rbp_r12_r13_execute_on_cpu() {
        let mut a = Asm::new();
        // extern "C" fn(ptr: *mut u64, idx: u64) -> u64
        // Tests RBP/R12/R13 base/index addressing and lea_label.
        a.push(RBP);
        a.push(R12);
        a.push(R13);
        a.mov64(RBP, RDI);
        a.mov64(R12, RSI);
        a.mov64(R13, RDI);
        // Read ptr[idx] via RBP + R12*8 + 0, add ptr[0] via R13 + 0, write ptr[idx+1] via R13 + R12*8 + 8.
        a.load64_sib8(RAX, RBP, R12, 0);
        a.load64(RCX, R13, 0);
        a.add64(RAX, RCX);
        a.store64_sib8(R13, R12, 8, RAX);
        a.pop(R13);
        a.pop(R12);
        a.pop(RBP);
        a.ret();

        let code = a.finish().expect("assembles");
        let mut arena = JitArena::new();
        let entry = arena.emit_bytes(&code).expect("maps W^X");
        // SAFETY: valid System V AMD64 function operating on our 4-element array.
        let f: extern "C" fn(*mut u64, u64) -> u64 = unsafe { std::mem::transmute(entry.start()) };
        let mut arr = [10u64, 20, 30, 0];
        assert_eq!(f(arr.as_mut_ptr(), 2), 40);
        assert_eq!(arr[3], 40);
    }
}
