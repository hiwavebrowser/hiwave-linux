//! Comparisons, jumps, loop back-edges, and fused compare-and-branch codegen for x86-64 JIT.

use super::{
    emit_as_f64, emit_branch_truthy, emit_check_both_int32, emit_exec_op_fallback,
    emit_sync_fuel_and_call, OFF_EXIT_KIND, OFF_EXIT_PC, OFF_REFUELS, OFF_REMAINING,
};
use crate::compile::{FUEL_RELOAD, T_BOOL_FALSE, T_BOOL_TRUE, T_NULL, T_UNDEFINED};
use crate::x86_64::*;
use crate::{JitHelpers, EXIT_INTERRUPTED};
use sg_bytecode::Op;
use std::mem::offset_of;

pub(super) fn try_emit(a: &mut Asm, pc: usize, op: Op, pc_labels: &[Label], epilogue: Label) -> bool {
    if try_emit_compare(a, pc, op, epilogue) {
        return true;
    }
    if try_emit_jump(a, pc, op, pc_labels, epilogue) {
        return true;
    }
    try_emit_jump_compare(a, pc, op, pc_labels, epilogue)
}

#[derive(Clone, Copy)]
enum FpCmp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    NotLt,
    NotLe,
    NotGt,
    NotGe,
}

/// Emits floating-point comparison of `XMM0` and `XMM1`, jumping to `target` if `kind` holds.
/// Correctly handles IEEE-754 NaN (unordered: `ZF=1, PF=1, CF=1` after `ucomisd`).
fn emit_fp_branch(a: &mut Asm, kind: FpCmp, target: Label) {
    match kind {
        // a < b  <=>  b > a (false on NaN because `ja` requires CF=0 && ZF=0)
        FpCmp::Lt => {
            a.ucomisd(XMM1, XMM0);
            a.jcc(Cond::A, target);
        }
        // a <= b <=> b >= a (false on NaN because `jae` requires CF=0)
        FpCmp::Le => {
            a.ucomisd(XMM1, XMM0);
            a.jcc(Cond::Ae, target);
        }
        // a > b (false on NaN)
        FpCmp::Gt => {
            a.ucomisd(XMM0, XMM1);
            a.jcc(Cond::A, target);
        }
        // a >= b (false on NaN)
        FpCmp::Ge => {
            a.ucomisd(XMM0, XMM1);
            a.jcc(Cond::Ae, target);
        }
        // !(a < b) <=> !(b > a): true when b <= a OR NaN (`jbe`: CF=1 || ZF=1)
        FpCmp::NotLt => {
            a.ucomisd(XMM1, XMM0);
            a.jcc(Cond::Be, target);
        }
        // !(a <= b) <=> !(b >= a): true when b < a OR NaN (`jb`: CF=1)
        FpCmp::NotLe => {
            a.ucomisd(XMM1, XMM0);
            a.jcc(Cond::B, target);
        }
        // !(a > b): true when a <= b OR NaN (`jbe`: CF=1 || ZF=1)
        FpCmp::NotGt => {
            a.ucomisd(XMM0, XMM1);
            a.jcc(Cond::Be, target);
        }
        // !(a >= b): true when a < b OR NaN (`jb`: CF=1)
        FpCmp::NotGe => {
            a.ucomisd(XMM0, XMM1);
            a.jcc(Cond::B, target);
        }
        // a == b: true iff ordered (PF=0) AND equal (ZF=1)
        FpCmp::Eq => {
            let not_eq = a.label();
            a.ucomisd(XMM0, XMM1);
            a.jcc(Cond::P, not_eq);
            a.jcc(Cond::E, target);
            a.bind(not_eq);
        }
        // a != b: true iff unordered (PF=1) OR not equal (ZF=0)
        FpCmp::Ne => {
            a.ucomisd(XMM0, XMM1);
            a.jcc(Cond::P, target);
            a.jcc(Cond::Ne, target);
        }
    }
}

fn try_emit_compare(a: &mut Asm, pc: usize, op: Op, epilogue: Label) -> bool {
    let (d, ra, rb, int_cond, fp_cmp, is_strict, is_ne) = match op {
        Op::Lt { d, a, b, .. } => (d, a, b, Cond::L, FpCmp::Lt, false, false),
        Op::Le { d, a, b, .. } => (d, a, b, Cond::Le, FpCmp::Le, false, false),
        Op::Gt { d, a, b, .. } => (d, a, b, Cond::G, FpCmp::Gt, false, false),
        Op::Ge { d, a, b, .. } => (d, a, b, Cond::Ge, FpCmp::Ge, false, false),
        Op::Eq { d, a, b, .. } => (d, a, b, Cond::E, FpCmp::Eq, false, false),
        Op::Ne { d, a, b, .. } => (d, a, b, Cond::Ne, FpCmp::Ne, false, true),
        Op::StrictEq { d, a, b, .. } => (d, a, b, Cond::E, FpCmp::Eq, true, false),
        Op::StrictNe { d, a, b, .. } => (d, a, b, Cond::Ne, FpCmp::Ne, true, true),
        _ => return false,
    };
    let try_f64 = a.label();
    let slow = a.label();
    let done = a.label();

    a.load64(RAX, RBP, i32::from(ra) * 8);
    a.load64(RCX, RBP, i32::from(rb) * 8);
    emit_check_both_int32(a, RAX, RCX, try_f64);
    a.cmp32(RAX, RCX);
    a.setcc_bool(RDX, int_cond);
    a.mov_imm64(R8, T_BOOL_FALSE);
    a.or64(RDX, R8);
    a.store64(RBP, i32::from(d) * 8, RDX);
    a.jmp(done);

    a.bind(try_f64);
    if is_strict {
        let not_same = a.label();
        a.cmp64(RAX, RCX);
        a.jcc(Cond::Ne, not_same);
        a.cmp64(RAX, R12);
        a.jcc(Cond::B, not_same);
        a.mov_imm64(RDX, if is_ne { T_BOOL_FALSE } else { T_BOOL_TRUE });
        a.store64(RBP, i32::from(d) * 8, RDX);
        a.jmp(done);
        a.bind(not_same);
    }
    emit_as_f64(a, RAX, XMM0, slow);
    emit_as_f64(a, RCX, XMM1, slow);
    let fp_true = a.label();
    emit_fp_branch(a, fp_cmp, fp_true);
    a.mov_imm64(RDX, T_BOOL_FALSE);
    a.store64(RBP, i32::from(d) * 8, RDX);
    a.jmp(done);
    a.bind(fp_true);
    a.mov_imm64(RDX, T_BOOL_TRUE);
    a.store64(RBP, i32::from(d) * 8, RDX);
    a.jmp(done);

    a.bind(slow);
    emit_exec_op_fallback(a, pc, epilogue);
    a.bind(done);
    true
}

fn try_emit_jump(a: &mut Asm, pc: usize, op: Op, pc_labels: &[Label], epilogue: Label) -> bool {
    match op {
        Op::Jump { to } => a.jmp(pc_labels[to as usize]),
        Op::Loop { to } => {
            let check_fuel = a.label();
            let do_refuel = a.label();
            a.cmp64_mem_imm(RBX, OFF_REMAINING, 0);
            a.jcc(Cond::Ne, check_fuel);
            a.mov_imm32(RAX, EXIT_INTERRUPTED);
            a.store32(RBX, OFF_EXIT_KIND, RAX);
            a.store32_imm(RBX, OFF_EXIT_PC, pc as u32);
            a.jmp(epilogue);

            a.bind(check_fuel);
            a.dec64_mem(RBX, OFF_REMAINING);
            a.sub32_imm(R15, 1);
            a.jcc(Cond::E, do_refuel);
            a.jmp(pc_labels[to as usize]);

            a.bind(do_refuel);
            a.mov_imm32(R15, FUEL_RELOAD);
            a.inc64_mem(RBX, OFF_REFUELS);
            a.mov64(RDI, RBX);
            a.mov_imm32(RSI, pc as u32);
            emit_sync_fuel_and_call(a, offset_of!(JitHelpers, refuel), true, epilogue);
            a.jmp(pc_labels[to as usize]);
        }
        Op::JumpTrue { a: ra, to } => {
            let fallthrough = a.label();
            a.load64(RAX, RBP, i32::from(ra) * 8);
            emit_branch_truthy(a, pc_labels[to as usize], fallthrough);
            a.bind(fallthrough);
        }
        Op::JumpFalse { a: ra, to } => {
            let fallthrough = a.label();
            a.load64(RAX, RBP, i32::from(ra) * 8);
            emit_branch_truthy(a, fallthrough, pc_labels[to as usize]);
            a.bind(fallthrough);
        }
        Op::JumpNullish { a: ra, to } => {
            a.load64(RAX, RBP, i32::from(ra) * 8);
            a.mov_imm64(RCX, T_UNDEFINED);
            a.cmp64(RAX, RCX);
            a.jcc(Cond::E, pc_labels[to as usize]);
            a.mov_imm64(RCX, T_NULL);
            a.cmp64(RAX, RCX);
            a.jcc(Cond::E, pc_labels[to as usize]);
        }
        Op::JumpNotNullish { a: ra, to } => {
            let fallthrough = a.label();
            a.load64(RAX, RBP, i32::from(ra) * 8);
            a.mov_imm64(RCX, T_UNDEFINED);
            a.cmp64(RAX, RCX);
            a.jcc(Cond::E, fallthrough);
            a.mov_imm64(RCX, T_NULL);
            a.cmp64(RAX, RCX);
            a.jcc(Cond::Ne, pc_labels[to as usize]);
            a.bind(fallthrough);
        }
        Op::JumpNotUndefined { a: ra, to } => {
            a.load64(RAX, RBP, i32::from(ra) * 8);
            a.mov_imm64(RCX, T_UNDEFINED);
            a.cmp64(RAX, RCX);
            a.jcc(Cond::Ne, pc_labels[to as usize]);
        }
        _ => return false,
    }
    true
}

fn try_emit_jump_compare(a: &mut Asm, pc: usize, op: Op, pc_labels: &[Label], epilogue: Label) -> bool {
    let (ra, rb, to, int_cond, fp_cmp, same_non_double_takes) = match op {
        Op::JumpEq { a, b, to, .. } => (a, b, to, Cond::E, FpCmp::Eq, Some(true)),
        Op::JumpNe { a, b, to, .. } => (a, b, to, Cond::Ne, FpCmp::Ne, Some(false)),
        Op::JumpStrictEq { a, b, to, .. } => (a, b, to, Cond::E, FpCmp::Eq, Some(true)),
        Op::JumpStrictNe { a, b, to, .. } => (a, b, to, Cond::Ne, FpCmp::Ne, Some(false)),
        Op::JumpLt { a, b, to, .. } => (a, b, to, Cond::L, FpCmp::Lt, None),
        Op::JumpNotLt { a, b, to, .. } => (a, b, to, Cond::Ge, FpCmp::NotLt, None),
        Op::JumpLe { a, b, to, .. } => (a, b, to, Cond::Le, FpCmp::Le, None),
        Op::JumpNotLe { a, b, to, .. } => (a, b, to, Cond::G, FpCmp::NotLe, None),
        Op::JumpGt { a, b, to, .. } => (a, b, to, Cond::G, FpCmp::Gt, None),
        Op::JumpNotGt { a, b, to, .. } => (a, b, to, Cond::Le, FpCmp::NotGt, None),
        Op::JumpGe { a, b, to, .. } => (a, b, to, Cond::Ge, FpCmp::Ge, None),
        Op::JumpNotGe { a, b, to, .. } => (a, b, to, Cond::L, FpCmp::NotGe, None),
        _ => return false,
    };
    let target = pc_labels[(pc as isize + 1 + isize::from(to)) as usize];
    let try_f64 = a.label();
    let slow = a.label();
    let done = a.label();

    a.load64(RAX, RBP, i32::from(ra) * 8);
    a.load64(RCX, RBP, i32::from(rb) * 8);
    emit_check_both_int32(a, RAX, RCX, try_f64);
    a.cmp32(RAX, RCX);
    a.jcc(int_cond, target);
    a.jmp(done);

    a.bind(try_f64);
    if let Some(takes_if_equal) = same_non_double_takes {
        let not_same = a.label();
        a.cmp64(RAX, RCX);
        a.jcc(Cond::Ne, not_same);
        a.cmp64(RAX, R12);
        a.jcc(Cond::B, not_same);
        a.jmp(if takes_if_equal { target } else { done });
        a.bind(not_same);
        if matches!(op, Op::JumpStrictEq { .. } | Op::JumpStrictNe { .. }) {
            let distinct_target = if matches!(op, Op::JumpStrictNe { .. }) { target } else { done };
            let check_second = a.label();
            a.mov64(R10, RAX);
            a.xor64(R10, R13);
            a.shr64_imm(R10, 48);
            a.jcc(Cond::Ne, check_second);
            a.jmp(distinct_target);
            a.bind(check_second);
            a.mov64(R10, RCX);
            a.xor64(R10, R13);
            a.shr64_imm(R10, 48);
            let not_obj = a.label();
            a.jcc(Cond::Ne, not_obj);
            a.jmp(distinct_target);
            a.bind(not_obj);
        }
    }
    emit_as_f64(a, RAX, XMM0, slow);
    emit_as_f64(a, RCX, XMM1, slow);
    emit_fp_branch(a, fp_cmp, target);
    a.jmp(done);

    a.bind(slow);
    a.mov64(RDI, RBX);
    a.mov_imm32(RSI, pc as u32);
    emit_sync_fuel_and_call(a, offset_of!(JitHelpers, cmp_slow), false, epilogue);
    a.cmp32_imm(RAX, 1);
    a.jcc(Cond::E, target);
    a.jcc(Cond::A, epilogue);

    a.bind(done);
    true
}
