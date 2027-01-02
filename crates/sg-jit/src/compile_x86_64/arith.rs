//! Constants, register moves, arithmetic, bitwise, and unary op codegen for x86-64 JIT.

use super::{
    emit_as_f64, emit_branch_truthy, emit_check_both_int32, emit_check_int32, emit_exec_op_fallback,
    emit_exit_kind, OFF_HELPERS,
};
use crate::compile::{CANON_NAN, T_BOOL_FALSE, T_BOOL_TRUE, T_HOLE, T_NULL, T_UNDEFINED};
use crate::x86_64::*;
use crate::JitHelpers;
use sg_bytecode::{Const, Function, Imm, Op};
use sg_value::Value;
use std::mem::offset_of;

pub(super) fn try_emit(a: &mut Asm, func: &Function, pc: usize, op: Op, epilogue: Label) -> bool {
    if try_emit_moves(a, func, op, epilogue) {
        return true;
    }
    if try_emit_binary_arith(a, pc, op, epilogue) {
        return true;
    }
    if try_emit_imm_and_unary(a, pc, op, epilogue) {
        return true;
    }
    try_emit_bitwise(a, pc, op, epilogue)
}

/// Fast `ToInt32` for int32 or double with exponent < 1085 (`|x| < 2^62`).
/// Writes 32-bit int result into `dst`, or jumps to `slow`. Clobbers `R10`, `XMM0`.
fn emit_to_int32_fast(a: &mut Asm, src: Reg, dst: Reg, slow: Label) {
    let is_double = a.label();
    let ready = a.label();
    emit_check_int32(a, src, is_double);
    a.mov32(dst, src);
    a.jmp(ready);

    a.bind(is_double);
    a.cmp64(src, R12);
    a.jcc(Cond::Ae, slow);
    a.movq_xmm_from_r64(XMM0, src);
    a.mov64(R10, src);
    a.shr64_imm(R10, 52);
    a.and32_imm(R10, 0x7FF);
    a.cmp32_imm(R10, 1085);
    a.jcc(Cond::Ae, slow);
    a.cvttsd2si_r64(dst, XMM0);
    a.mov32(dst, dst);
    a.bind(ready);
}

/// Canonicalizes NaN and stores `XMM0` into frame register `d`. Clobbers `RAX`.
fn emit_store_f64(a: &mut Asm, d: u8) {
    let not_nan = a.label();
    let store = a.label();
    a.ucomisd(XMM0, XMM0);
    a.jcc(Cond::Np, not_nan);
    a.mov_imm64(RAX, CANON_NAN);
    a.jmp(store);
    a.bind(not_nan);
    a.movq_r64_from_xmm(RAX, XMM0);
    a.bind(store);
    a.store64(RBP, i32::from(d) * 8, RAX);
}

fn try_emit_moves(a: &mut Asm, func: &Function, op: Op, epilogue: Label) -> bool {
    match op {
        Op::LoadInt { d, i } => {
            a.mov_imm64(RAX, Value::int32(i).bits());
            a.store64(RBP, i32::from(d) * 8, RAX);
        }
        Op::LoadImm { d, v } => {
            let bits = match v {
                Imm::Undefined => T_UNDEFINED,
                Imm::Null => T_NULL,
                Imm::True => T_BOOL_TRUE,
                Imm::False => T_BOOL_FALSE,
                Imm::Hole => T_HOLE,
            };
            a.mov_imm64(RAX, bits);
            a.store64(RBP, i32::from(d) * 8, RAX);
        }
        Op::LoadConst { d, k } => match func.consts[usize::from(k)] {
            Const::Double(n) => {
                a.mov_imm64(RAX, Value::from_f64(n).bits());
                a.store64(RBP, i32::from(d) * 8, RAX);
            }
            Const::Str(_) | Const::BigInt(_) => {
                a.mov64(RDI, RBX);
                a.mov_imm32(RSI, u32::from(k));
                a.load64(RAX, RBX, OFF_HELPERS);
                a.call_mem(RAX, offset_of!(JitHelpers, load_const_atom) as i32);
                let ok = a.label();
                a.test64(RAX, RAX);
                a.jcc(Cond::Ne, ok);
                emit_exit_kind(a, epilogue);
                a.bind(ok);
                a.store64(RBP, i32::from(d) * 8, RAX);
            }
        },
        Op::Move { d, a: src } => {
            if d != src {
                a.load64(RAX, RBP, i32::from(src) * 8);
                a.store64(RBP, i32::from(d) * 8, RAX);
            }
        }
        Op::LoadFar { d, r } => {
            let disp = (i32::from(func.near) + i32::from(r)) * 8;
            a.load64(RAX, RBP, disp);
            a.store64(RBP, i32::from(d) * 8, RAX);
        }
        Op::StoreFar { r, a: src } => {
            let disp = (i32::from(func.near) + i32::from(r)) * 8;
            a.load64(RAX, RBP, i32::from(src) * 8);
            a.store64(RBP, disp, RAX);
        }
        _ => return false,
    }
    true
}

fn try_emit_binary_arith(a: &mut Asm, pc: usize, op: Op, epilogue: Label) -> bool {
    match op {
        Op::Add { d, a: ra, b: rb, .. } | Op::Sub { d, a: ra, b: rb, .. } => {
            let is_add = matches!(op, Op::Add { .. });
            let try_f64 = a.label();
            let slow = a.label();
            let done = a.label();
            a.load64(RAX, RBP, i32::from(ra) * 8);
            a.load64(RCX, RBP, i32::from(rb) * 8);
            emit_check_both_int32(a, RAX, RCX, try_f64);
            a.mov32(RDX, RAX);
            if is_add { a.add32(RDX, RCX); } else { a.sub32(RDX, RCX); }
            a.jcc(Cond::O, try_f64);
            a.or64(RDX, R12);
            a.store64(RBP, i32::from(d) * 8, RDX);
            a.jmp(done);

            a.bind(try_f64);
            emit_as_f64(a, RAX, XMM0, slow);
            emit_as_f64(a, RCX, XMM1, slow);
            if is_add { a.addsd(XMM0, XMM1); } else { a.subsd(XMM0, XMM1); }
            emit_store_f64(a, d);
            a.jmp(done);

            a.bind(slow);
            emit_exec_op_fallback(a, pc, epilogue);
            a.bind(done);
        }
        Op::Mul { d, a: ra, b: rb, .. } => {
            let try_f64 = a.label();
            let slow = a.label();
            let done = a.label();
            a.load64(RAX, RBP, i32::from(ra) * 8);
            a.load64(RCX, RBP, i32::from(rb) * 8);
            emit_check_both_int32(a, RAX, RCX, try_f64);
            a.movsxd(RDX, RAX);
            a.movsxd(R8, RCX);
            a.imul64(RDX, R8);
            a.movsxd(R9, RDX);
            a.cmp64(RDX, R9);
            a.jcc(Cond::Ne, try_f64);
            // Zero product goes to f64 so `0 * -1` produces `-0.0`.
            a.test32(RDX, RDX);
            a.jcc(Cond::E, try_f64);
            a.mov32(RDX, RDX); // zero-extend low 32 bits before tagging
            a.or64(RDX, R12);
            a.store64(RBP, i32::from(d) * 8, RDX);
            a.jmp(done);

            a.bind(try_f64);
            emit_as_f64(a, RAX, XMM0, slow);
            emit_as_f64(a, RCX, XMM1, slow);
            a.mulsd(XMM0, XMM1);
            emit_store_f64(a, d);
            a.jmp(done);

            a.bind(slow);
            emit_exec_op_fallback(a, pc, epilogue);
            a.bind(done);
        }
        Op::Div { d, a: ra, b: rb, .. } => {
            let try_f64 = a.label();
            let slow = a.label();
            let done = a.label();
            a.load64(R8, RBP, i32::from(ra) * 8);
            a.load64(RCX, RBP, i32::from(rb) * 8);
            emit_check_both_int32(a, R8, RCX, try_f64);
            // Avoid `0 / neg` (-0.0), division by 0, and `i32::MIN / -1` (SIGFPE).
            a.test32(R8, R8);
            a.jcc(Cond::E, try_f64);
            a.test32(RCX, RCX);
            a.jcc(Cond::E, try_f64);
            let ok_div = a.label();
            a.cmp32_imm(R8, i32::MIN);
            a.jcc(Cond::Ne, ok_div);
            a.cmp32_imm(RCX, -1);
            a.jcc(Cond::E, try_f64);
            a.bind(ok_div);
            a.mov32(RAX, R8);
            a.cdq();
            a.idiv32(RCX); // EAX = quot, EDX = rem
            a.test32(RDX, RDX);
            a.jcc(Cond::Ne, try_f64);
            a.mov32(RAX, RAX); // zero-extend low 32 bits before tagging
            a.or64(RAX, R12);
            a.store64(RBP, i32::from(d) * 8, RAX);
            a.jmp(done);

            a.bind(try_f64);
            emit_as_f64(a, R8, XMM0, slow);
            emit_as_f64(a, RCX, XMM1, slow);
            a.divsd(XMM0, XMM1);
            emit_store_f64(a, d);
            a.jmp(done);

            a.bind(slow);
            emit_exec_op_fallback(a, pc, epilogue);
            a.bind(done);
        }
        Op::Mod { d, a: ra, b: rb, .. } => {
            let slow = a.label();
            let done = a.label();
            a.load64(RAX, RBP, i32::from(ra) * 8);
            a.load64(RCX, RBP, i32::from(rb) * 8);
            emit_check_both_int32(a, RAX, RCX, slow);
            a.cmp32_imm(RAX, 0);
            a.jcc(Cond::L, slow);
            a.cmp32_imm(RCX, 0);
            a.jcc(Cond::Le, slow);
            a.cdq();
            a.idiv32(RCX); // EDX = rem (non-negative)
            a.mov32(RDX, RDX);
            a.or64(RDX, R12);
            a.store64(RBP, i32::from(d) * 8, RDX);
            a.jmp(done);

            a.bind(slow);
            emit_exec_op_fallback(a, pc, epilogue);
            a.bind(done);
        }
        _ => return false,
    }
    true
}

fn try_emit_imm_and_unary(a: &mut Asm, pc: usize, op: Op, epilogue: Label) -> bool {
    match op {
        Op::AddInt { d, a: ra, i, .. } | Op::SubInt { d, a: ra, i, .. } => {
            let delta = if matches!(op, Op::AddInt { .. }) { i32::from(i) } else { -i32::from(i) };
            let slow = a.label();
            let done = a.label();
            a.load64(RAX, RBP, i32::from(ra) * 8);
            emit_check_int32(a, RAX, slow);
            a.mov32(RDX, RAX);
            a.add32_imm(RDX, delta);
            a.jcc(Cond::O, slow);
            a.or64(RDX, R12);
            a.store64(RBP, i32::from(d) * 8, RDX);
            a.jmp(done);

            a.bind(slow);
            emit_exec_op_fallback(a, pc, epilogue);
            a.bind(done);
        }
        Op::Inc { d, a: ra, .. } | Op::Dec { d, a: ra, .. } => {
            let delta = if matches!(op, Op::Inc { .. }) { 1 } else { -1 };
            let slow = a.label();
            let done = a.label();
            a.load64(RAX, RBP, i32::from(ra) * 8);
            emit_check_int32(a, RAX, slow);
            a.mov32(RDX, RAX);
            a.add32_imm(RDX, delta);
            a.jcc(Cond::O, slow);
            a.or64(RDX, R12);
            a.store64(RBP, i32::from(d) * 8, RDX);
            a.jmp(done);

            a.bind(slow);
            emit_exec_op_fallback(a, pc, epilogue);
            a.bind(done);
        }
        Op::Neg { d, a: ra, .. } => {
            let try_f64 = a.label();
            let slow = a.label();
            let done = a.label();
            a.load64(RAX, RBP, i32::from(ra) * 8);
            emit_check_int32(a, RAX, try_f64);
            // `-0` must become `-0.0` (f64), and `-i32::MIN` overflows to `2147483648.0`.
            a.test32(RAX, RAX);
            a.jcc(Cond::E, try_f64);
            a.mov32(RDX, RAX);
            a.neg32(RDX);
            a.jcc(Cond::O, try_f64);
            a.or64(RDX, R12);
            a.store64(RBP, i32::from(d) * 8, RDX);
            a.jmp(done);

            a.bind(try_f64);
            emit_as_f64(a, RAX, XMM0, slow);
            a.mov_imm64(RCX, 0x8000_0000_0000_0000);
            a.movq_xmm_from_r64(XMM1, RCX);
            a.xorpd(XMM0, XMM1);
            emit_store_f64(a, d);
            a.jmp(done);

            a.bind(slow);
            emit_exec_op_fallback(a, pc, epilogue);
            a.bind(done);
        }
        Op::ToNumber { d, a: ra } | Op::ToNumeric { d, a: ra } => {
            let slow = a.label();
            let is_num = a.label();
            let done = a.label();
            a.load64(RAX, RBP, i32::from(ra) * 8);
            a.cmp64(RAX, R12);
            a.jcc(Cond::B, is_num);
            emit_check_int32(a, RAX, slow);
            a.bind(is_num);
            a.store64(RBP, i32::from(d) * 8, RAX);
            a.jmp(done);

            a.bind(slow);
            emit_exec_op_fallback(a, pc, epilogue);
            a.bind(done);
        }
        Op::Not { d, a: ra } => {
            let is_true = a.label();
            let is_false = a.label();
            let done = a.label();
            a.load64(RAX, RBP, i32::from(ra) * 8);
            emit_branch_truthy(a, is_true, is_false, epilogue);
            a.bind(is_true);
            a.mov_imm64(RAX, T_BOOL_FALSE);
            a.store64(RBP, i32::from(d) * 8, RAX);
            a.jmp(done);
            a.bind(is_false);
            a.mov_imm64(RAX, T_BOOL_TRUE);
            a.store64(RBP, i32::from(d) * 8, RAX);
            a.bind(done);
        }
        _ => return false,
    }
    true
}

fn try_emit_bitwise(a: &mut Asm, pc: usize, op: Op, epilogue: Label) -> bool {
    match op {
        Op::BitAnd { d, a: ra, b: rb, .. }
        | Op::BitOr { d, a: ra, b: rb, .. }
        | Op::BitXor { d, a: ra, b: rb, .. }
        | Op::Shl { d, a: ra, b: rb, .. }
        | Op::Shr { d, a: ra, b: rb, .. }
        | Op::Ushr { d, a: ra, b: rb, .. } => {
            let try_num = a.label();
            let do_op = a.label();
            let slow = a.label();
            let done = a.label();
            a.load64(RAX, RBP, i32::from(ra) * 8);
            a.load64(RCX, RBP, i32::from(rb) * 8);
            emit_check_both_int32(a, RAX, RCX, try_num);
            a.mov32(RAX, RAX);
            a.jmp(do_op);

            a.bind(try_num);
            emit_to_int32_fast(a, RAX, RAX, slow);
            emit_to_int32_fast(a, RCX, RCX, slow);

            a.bind(do_op);
            match op {
                Op::BitAnd { .. } => a.and32(RAX, RCX),
                Op::BitOr { .. } => a.or32(RAX, RCX),
                Op::BitXor { .. } => a.xor32(RAX, RCX),
                Op::Shl { .. } => a.shl32_cl(RAX),
                Op::Shr { .. } => a.sar32_cl(RAX),
                Op::Ushr { .. } => {
                    a.shr32_cl(RAX);
                    let as_int = a.label();
                    a.cmp32_imm(RAX, 0);
                    a.jcc(Cond::Ge, as_int);
                    // Unsigned 32-bit value >= 2^31: zero-extended in RAX, convert i64 -> f64.
                    a.mov32(RAX, RAX);
                    a.cvtsi2sd_r64(XMM0, RAX);
                    a.movq_r64_from_xmm(RAX, XMM0);
                    a.store64(RBP, i32::from(d) * 8, RAX);
                    a.jmp(done);
                    a.bind(as_int);
                }
                _ => unreachable!(),
            }
            a.or64(RAX, R12);
            a.store64(RBP, i32::from(d) * 8, RAX);
            a.jmp(done);

            a.bind(slow);
            emit_exec_op_fallback(a, pc, epilogue);
            a.bind(done);
        }
        Op::BitNot { d, a: ra, .. } => {
            let slow = a.label();
            let done = a.label();
            a.load64(RAX, RBP, i32::from(ra) * 8);
            emit_to_int32_fast(a, RAX, RAX, slow);
            a.not32(RAX);
            a.or64(RAX, R12);
            a.store64(RBP, i32::from(d) * 8, RAX);
            a.jmp(done);

            a.bind(slow);
            emit_exec_op_fallback(a, pc, epilogue);
            a.bind(done);
        }
        _ => return false,
    }
    true
}
