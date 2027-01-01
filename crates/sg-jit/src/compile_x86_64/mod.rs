//! Bytecode-to-x86-64 compiler for Striped Gorilla (`sg-bytecode::Function` -> native AMD64).
//!
//! Register allocation inside compiled functions (System V AMD64 callee-saved):
//! - `RBX`: `ctx: *mut JitCtx`
//! - `RBP`: `frame_regs` pointer (`ctx.regs_base + ctx.frame_base * 8`)
//! - `R12`: `T_INT32_TAG` (`0xFFF1_0000_0000_0000`)
//! - `R13`: `T_OBJECT_TAG` (`0xFFFD_0000_0000_0000`)
//! - `R14`: `ic_ptr: *const PropIcSlot`
//! - `R15`: `fuel: u32` (low 32 bits)
//!
//! Stack frame (16-byte aligned before every `call`):
//! - 6 callee-saved pushes (`RBX, RBP, R12, R13, R14, R15` = 48 bytes) + `sub rsp, 24` = 72 bytes
//!   (+ 8-byte return address = 80 bytes, `80 % 16 == 0`).
//! - `[RSP + 0]` holds the 7th integer argument for `set_prop_slow` / `set_elem_slow`.

mod arith;
mod call;
mod control;
mod prop;

use crate::compile::{
    is_fast_callable, CLASS_HTML_DDA, OFF_CLASS_BYTE, OFF_STRING_LEN, T_BOOL_FALSE, T_BOOL_TRUE,
    T_HOLE, T_INT32_TAG, T_OBJECT_TAG, T_STRING_HI16, T_SYMBOL_HI16,
};
use crate::x86_64::*;
use crate::{CompiledFn, JitArena, JitCtx, JitHelpers, EXIT_BAILOUT, EXIT_THROW};
use sg_bytecode::{Function, Op};
use std::mem::offset_of;

/// Maximum bytecode instructions in a single function eligible for JIT compilation.
const MAX_CODE_LEN: usize = 16_384;
/// What a compiled x86-64 function takes on the native stack: 8-byte return address pushed by
/// `call` + 6 callee-saved pushes (48 bytes) + `sub rsp, 24` = 80 bytes (`80 % 16 == 0`).
/// Nothing else moves `RSP` except the `SaveArea` of a direct call (`crate::frames`).
pub(crate) const FRAME_BYTES: usize = 80;

pub(super) const OFF_REGS_BASE: i32 = offset_of!(JitCtx, regs_base) as i32;
pub(super) const OFF_REGS_LEN: i32 = offset_of!(JitCtx, regs_len) as i32;
pub(super) const OFF_HELPERS: i32 = offset_of!(JitCtx, helpers) as i32;
pub(super) const OFF_IC_PTR: i32 = offset_of!(JitCtx, ic_ptr) as i32;
pub(super) const OFF_CALL_IC_PTR: i32 = offset_of!(JitCtx, call_ic_ptr) as i32;
pub(super) const OFF_LOADED_ID: i32 = offset_of!(JitCtx, loaded_id) as i32;
pub(super) const OFF_CONSTRUCTING: i32 = offset_of!(JitCtx, constructing) as i32;
pub(super) const OFF_FUEL: i32 = offset_of!(JitCtx, fuel) as i32;
pub(super) const OFF_EXPECTED_FN_TAG: i32 = offset_of!(JitCtx, expected_fn_tag) as i32;
pub(super) const OFF_DEPTH: i32 = offset_of!(JitCtx, depth) as i32;
pub(super) const OFF_DEPTH_LIMIT: i32 = offset_of!(JitCtx, depth_limit) as i32;
pub(super) const OFF_ENTRY_SP: i32 = offset_of!(JitCtx, entry_sp) as i32;
pub(super) const OFF_REMAINING: i32 = offset_of!(JitCtx, remaining) as i32;
pub(super) const OFF_LOOP_LIMIT: i32 = offset_of!(JitCtx, loop_limit) as i32;
pub(super) const OFF_REFUELS: i32 = offset_of!(JitCtx, refuels) as i32;
pub(super) const OFF_CALLS: i32 = offset_of!(JitCtx, calls) as i32;
pub(super) const OFF_NURSERY_START: i32 = offset_of!(JitCtx, nursery_start) as i32;
pub(super) const OFF_NURSERY_END: i32 = offset_of!(JitCtx, nursery_end) as i32;
pub(super) const OFF_STRING_PROTO: i32 = offset_of!(JitCtx, string_proto) as i32;
pub(super) const OFF_EXIT_KIND: i32 = offset_of!(JitCtx, exit_kind) as i32;
pub(super) const OFF_EXIT_PC: i32 = offset_of!(JitCtx, exit_pc) as i32;
pub(super) const OFF_RETURN_VALUE: i32 = offset_of!(JitCtx, return_value) as i32;
pub(super) const OFF_FRAME_BASE: i32 = offset_of!(JitCtx, frame_base) as i32;
pub(super) const OFF_FRAME_TOP: i32 = offset_of!(JitCtx, frame_top) as i32;

pub fn is_eligible(func: &Function) -> bool {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return false;
    }
    if func.code.is_empty() || func.code.len() > MAX_CODE_LEN {
        return false;
    }
    if func.flags.generator || func.flags.async_fn || !func.eval_sites.is_empty() || func.not_built.is_some() {
        return false;
    }
    true
}

pub fn compile_function(arena: &mut JitArena, func: &Function) -> Option<CompiledFn> {
    if !is_eligible(func) {
        return None;
    }
    let n = func.code.len();
    let mut a = Asm::new();
    let pc_labels: Vec<Label> = (0..n).map(|_| a.label()).collect();
    let epilogue = a.label();

    // `execute` enters here (with 8-byte return address pushed by `call`), recording the 16-byte-aligned
    // pre-call stack pointer `RSP + 8` into `ctx.entry_sp` so `frames::Stack` can walk `SaveArea`s at
    // `entry_sp - k * (FRAME_BYTES + size_of::<SaveArea>())`. Direct JIT-to-JIT calls enter at `direct_entry`.
    a.lea_mem(RAX, RSP, 8);
    a.store64(RDI, OFF_ENTRY_SP, RAX);
    let direct_entry = a.byte_pos();

    // ---- Prologue (System V AMD64: RDI = ctx, RSI = entry_off_bytes) ----
    a.push(RBX);
    a.push(RBP);
    a.push(R12);
    a.push(R13);
    a.push(R14);
    a.push(R15);
    a.sub64_imm(RSP, 24);

    a.mov64(RBX, RDI);
    a.load64(RAX, RBX, OFF_REGS_BASE);
    a.load32(RCX, RBX, OFF_FRAME_BASE);
    a.lea_sib8(RBP, RAX, RCX, 0);
    a.mov_imm64(R12, T_INT32_TAG);
    a.mov_imm64(R13, T_OBJECT_TAG);
    a.load64(R14, RBX, OFF_IC_PTR);
    a.load32(R15, RBX, OFF_FUEL);

    // OSR dispatch: RSI is byte offset relative to `pc_labels[0]`.
    let osr_dispatch = a.label();
    a.bind(osr_dispatch);
    a.test64(RSI, RSI);
    a.jcc(Cond::E, pc_labels[0]);
    a.lea_label(RAX, pc_labels[0]);
    a.add64(RAX, RSI);
    a.jmp_reg(RAX);

    let pc0_byte_pos = a.byte_pos();
    let mut pc_offsets = vec![u32::MAX; n];

    for (pc, &op) in func.code.iter().enumerate() {
        a.bind(pc_labels[pc]);
        pc_offsets[pc] = (a.byte_pos() - pc0_byte_pos) as u32;
        emit_op(&mut a, func, pc, op, &pc_labels, epilogue);
    }

    // ---- Shared Epilogue (EAX = exit_kind) ----
    a.bind(epilogue);
    if !func.handlers.is_empty() {
        let real_epilogue = a.label();
        let uncaught = a.label();
        a.load32(RAX, RBX, OFF_EXIT_KIND);
        a.cmp32_imm(RAX, EXIT_THROW as i32);
        a.jcc(Cond::Ne, real_epilogue);
        a.store32(RBX, OFF_FUEL, R15);
        a.mov64(RDI, RBX);
        a.load64(RAX, RBX, OFF_HELPERS);
        a.call_mem(RAX, offset_of!(JitHelpers, catch_throw) as i32);
        a.load32(R15, RBX, OFF_FUEL);
        a.test64(RAX, RAX);
        a.jcc(Cond::E, uncaught);
        a.lea_mem(RSI, RAX, -1);
        a.jmp(osr_dispatch);
        a.bind(uncaught);
        // Still EXIT_THROW, or EXIT_PANIC if the look-up itself panicked.
        a.load32(RAX, RBX, OFF_EXIT_KIND);
        a.bind(real_epilogue);
    }
    a.store32(RBX, OFF_FUEL, R15);
    a.add64_imm(RSP, 24);
    a.pop(R15);
    a.pop(R14);
    a.pop(R13);
    a.pop(R12);
    a.pop(RBP);
    a.pop(RBX);
    a.ret();

    let code_bytes = a.finish().ok()?;
    let code = arena.emit_bytes(&code_bytes).ok()?;
    Some(CompiledFn {
        entry: code.start().wrapping_add(direct_entry),
        code,
        feedback: usize::from(func.feedback),
        pc_offsets: pc_offsets.into_boxed_slice(),
        fast_callable: is_fast_callable(func),
        has_finally: func.handlers.iter().any(|h| h.is_finally),
        needs_this_obj: func.flags.this && !func.flags.strict && !func.flags.arrow,
        params: u16::from(func.params),
        frame_size: func.frame_size() as u16,
    })
}

fn emit_op(a: &mut Asm, func: &Function, pc: usize, op: Op, pc_labels: &[Label], epilogue: Label) {
    if arith::try_emit(a, func, pc, op, epilogue) {
        return;
    }
    if control::try_emit(a, pc, op, pc_labels, epilogue) {
        return;
    }
    if prop::try_emit(a, func, pc, op, epilogue) {
        return;
    }
    if call::try_emit(a, func, pc, op, epilogue) {
        return;
    }
    match op {
        Op::Throw { .. } | Op::ThrowConst { .. } | Op::DeleteSuper {} => {
            emit_exec_op_fallback(a, pc, epilogue);
        }
        Op::CheckHole { a: ra, .. } => {
            let ok = a.label();
            a.load64(RAX, RBP, i32::from(ra) * 8);
            a.mov_imm64(RCX, T_HOLE);
            a.cmp64(RAX, RCX);
            a.jcc(Cond::Ne, ok);
            emit_exec_op_fallback(a, pc, epilogue);
            a.bind(ok);
        }
        Op::ReturnDerived { .. }
        | Op::DirectEval { .. }
        | Op::DirectEvalList { .. }
        | Op::Generator { .. }
        | Op::Suspend { .. }
        | Op::Resumed { .. }
        | Op::Async { .. }
        | Op::Await { .. }
        | Op::AsyncSettle { .. } => emit_bailout(a, pc, epilogue),
        Op::Debugger {} => {}
        _ => emit_exec_op_fallback(a, pc, epilogue),
    }
}

pub(super) fn emit_sync_fuel_and_call(a: &mut Asm, helper_off: usize, check_exit: bool, epilogue: Label) {
    a.store32(RBX, OFF_FUEL, R15);
    a.load64(RAX, RBX, OFF_HELPERS);
    a.call_mem(RAX, helper_off as i32);
    a.load32(R15, RBX, OFF_FUEL);
    if check_exit {
        a.test32(RAX, RAX);
        a.jcc(Cond::Ne, epilogue);
    }
}

pub(super) fn emit_exec_op_fallback(a: &mut Asm, pc: usize, epilogue: Label) {
    a.mov64(RDI, RBX);
    a.mov_imm32(RSI, pc as u32);
    emit_sync_fuel_and_call(a, offset_of!(JitHelpers, exec_op), true, epilogue);
}

pub(super) fn emit_bailout(a: &mut Asm, pc: usize, epilogue: Label) {
    a.mov_imm32(RAX, EXIT_BAILOUT);
    a.store32(RBX, OFF_EXIT_KIND, RAX);
    a.store32_imm(RBX, OFF_EXIT_PC, pc as u32);
    a.jmp(epilogue);
}

/// Checks that `reg_a` and `reg_b` are both NaN-boxed int32 (`top 32 bits == T_INT32_TAG >> 32`).
/// Clobbers `R10`, `R11`.
pub(super) fn emit_check_both_int32(a: &mut Asm, reg_a: Reg, reg_b: Reg, not_both_int: Label) {
    a.mov64(R10, reg_a);
    a.xor64(R10, R12);
    a.mov64(R11, reg_b);
    a.xor64(R11, R12);
    a.or64(R10, R11);
    a.shr64_imm(R10, 32);
    a.jcc(Cond::Ne, not_both_int);
}

/// Checks that `src` is a NaN-boxed int32. Clobbers `R10`.
pub(super) fn emit_check_int32(a: &mut Asm, src: Reg, not_int: Label) {
    a.mov64(R10, src);
    a.xor64(R10, R12);
    a.shr64_imm(R10, 32);
    a.jcc(Cond::Ne, not_int);
}

/// Checks that `src` is a NaN-boxed Object (`T_OBJECT_TAG`), writing its 48-bit pointer into `ptr_dst`.
/// Clobbers `R10` (must not alias `ptr_dst`).
pub(super) fn emit_unbox_object(a: &mut Asm, src: Reg, ptr_dst: Reg, not_obj: Label) {
    debug_assert!(ptr_dst != R10);
    a.mov64(ptr_dst, src);
    a.xor64(ptr_dst, R13);
    a.mov64(R10, ptr_dst);
    a.shr64_imm(R10, 48);
    a.jcc(Cond::Ne, not_obj);
}

/// Checks that `src` is a NaN-boxed String (`T_STRING_HI16 << 48`), writing its 48-bit pointer into `ptr_dst`.
/// Clobbers `R10` (must not alias `ptr_dst`).
pub(super) fn emit_unbox_string(a: &mut Asm, src: Reg, ptr_dst: Reg, not_str: Label) {
    debug_assert!(ptr_dst != R10);
    a.mov_imm64(R10, u64::from(T_STRING_HI16) << 48);
    a.mov64(ptr_dst, src);
    a.xor64(ptr_dst, R10);
    a.mov64(R10, ptr_dst);
    a.shr64_imm(R10, 48);
    a.jcc(Cond::Ne, not_str);
}

/// Converts NaN-boxed number `src` (double or int32) into `f64` in `dst`, or jumps to `not_num`.
/// Clobbers `R10`.
pub(super) fn emit_as_f64(a: &mut Asm, src: Reg, dst: Xmm, not_num: Label) {
    let is_int = a.label();
    let ready = a.label();
    a.cmp64(src, R12);
    a.jcc(Cond::Ae, is_int);
    a.movq_xmm_from_r64(dst, src);
    a.jmp(ready);
    a.bind(is_int);
    emit_check_int32(a, src, not_num);
    a.cvtsi2sd_r32(dst, src);
    a.bind(ready);
}

/// Stores `val_reg` (`RCX`) into `obj_addr_reg` (`R9`) at `slot_reg` (`RAX`, zero-extended u32)
/// with generational write barrier (`obj_val_reg` in `R8`).
///
/// Register contract avoids register-shuffling conflicts on the slow barrier call:
/// - `R8`: NaN-boxed object `Value`
/// - `R9`: raw 48-bit object address
/// - `RAX`: slot index (`u32`, zero-extended)
/// - `RCX`: NaN-boxed `Value` being stored
/// Clobbers `RDI, RSI, RDX, R10, R11` (and caller-saved regs if barrier fires).
pub(super) fn emit_store_slot_with_wb(a: &mut Asm, epilogue: Label) {
    let do_direct = a.label();
    let call_wb = a.label();
    let done = a.label();

    // Fast skip for non-heap values (`tag < 0xFFFA`).
    a.mov64(R10, RCX);
    a.shr64_imm(R10, 48);
    a.cmp32_imm(R10, 0xFFFA);
    a.jcc(Cond::B, do_direct);

    // Check whether stored payload lies in `[nursery_start, nursery_end)`.
    a.mov64(R10, RCX);
    a.shl64_imm(R10, 16);
    a.shr64_imm(R10, 16);
    a.load64(R11, RBX, OFF_NURSERY_START);
    a.load64(RDX, RBX, OFF_NURSERY_END);
    a.cmp64(R10, R11);
    a.jcc(Cond::B, do_direct);
    a.cmp64(R10, RDX);
    a.jcc(Cond::Ae, do_direct);

    // Stored value is young; if container (`R9`) is old (outside nursery), invoke write barrier.
    a.cmp64(R9, R11);
    a.jcc(Cond::B, call_wb);
    a.cmp64(R9, RDX);
    a.jcc(Cond::Ae, call_wb);

    a.bind(do_direct);
    // HEADER_WORDS = 2 -> +16 bytes.
    a.store64_sib8(R9, RAX, 16, RCX);
    a.jmp(done);

    a.bind(call_wb);
    // write_barrier(ctx: RDI, obj_bits: RSI, slot: EDX, val_bits: RCX) -> u32 (0 or EXIT_PANIC)
    a.mov64(RDI, RBX);
    a.mov64(RSI, R8);
    a.mov32(RDX, RAX);
    // RCX already holds `val_bits`.
    a.load64(RAX, RBX, OFF_HELPERS);
    a.call_mem(RAX, offset_of!(JitHelpers, write_barrier) as i32);
    a.test32(RAX, RAX);
    a.jcc(Cond::Ne, epilogue);

    a.bind(done);
}

/// Evaluates JS `ToBoolean(val)` where `val` is in `RAX`, branching to `on_true` or `on_false`.
/// Clobbers `RAX, RCX, RDX, RDI, RSI, R8, R9, R10, R11, XMM0, XMM1`.
pub(super) fn emit_branch_truthy(a: &mut Asm, on_true: Label, on_false: Label, epilogue: Label) {
    let check_int = a.label();
    let check_bool = a.label();
    let check_nullish = a.label();
    let slow_truthy = a.label();

    // Double: `val < T_INT32_TAG` -> false iff NaN or +/-0.0.
    a.cmp64(RAX, R12);
    a.jcc(Cond::Ae, check_int);
    a.movq_xmm_from_r64(XMM0, RAX);
    a.xorpd(XMM1, XMM1);
    a.ucomisd(XMM0, XMM1);
    a.jcc(Cond::P, on_false); // NaN -> false
    a.jcc(Cond::E, on_false); // +/-0.0 -> false
    a.jmp(on_true);

    a.bind(check_int);
    emit_check_int32(a, RAX, check_bool);
    a.test32(RAX, RAX);
    a.jcc(Cond::E, on_false);
    a.jmp(on_true);

    a.bind(check_bool);
    a.mov_imm64(RCX, T_BOOL_FALSE);
    a.cmp64(RAX, RCX);
    a.jcc(Cond::E, on_false);
    a.mov_imm64(RCX, T_BOOL_TRUE);
    a.cmp64(RAX, RCX);
    a.jcc(Cond::E, on_true);

    a.bind(check_nullish);
    // Undefined (0xFFF2), Null (0xFFF3), Hole (0xFFF5) are all <= 0xFFF5 -> false.
    a.mov64(RCX, RAX);
    a.shr64_imm(RCX, 48);
    a.cmp32_imm(RCX, 0xFFF5);
    a.jcc(Cond::Be, on_false);

    // Inline Object truthiness: all objects are truthy except Class::HtmlDda (`document.all`).
    let check_string = a.label();
    a.mov64(RDX, RAX);
    a.xor64(RDX, R13);
    a.mov64(R10, RDX);
    a.shr64_imm(R10, 48);
    a.jcc(Cond::Ne, check_string);
    a.load8(R10, RDX, OFF_CLASS_BYTE as i32);
    a.shr64_imm(R10, 1);
    a.cmp32_imm(R10, i32::from(CLASS_HTML_DDA));
    a.jcc(Cond::E, on_false);
    a.jmp(on_true);

    // Inline String & Symbol truthiness: non-empty string is truthy, every symbol is truthy.
    a.bind(check_string);
    a.cmp32_imm(RCX, i32::from(T_STRING_HI16));
    a.jcc(Cond::Ne, slow_truthy);
    a.mov64(RDX, RAX);
    a.shl64_imm(RDX, 16);
    a.shr64_imm(RDX, 16);
    a.load32(R10, RDX, OFF_STRING_LEN as i32);
    a.test32(R10, R10);
    a.jcc(Cond::E, on_false);
    a.jmp(on_true);

    a.bind(slow_truthy);
    a.cmp32_imm(RCX, i32::from(T_SYMBOL_HI16));
    a.jcc(Cond::E, on_true);
    a.mov64(RSI, RAX);
    a.mov64(RDI, RBX);
    a.load64(RAX, RBX, OFF_HELPERS);
    a.call_mem(RAX, offset_of!(JitHelpers, truthy) as i32);
    a.test32(RAX, RAX);
    a.jcc(Cond::E, on_false);
    a.cmp32_imm(RAX, 1);
    a.jcc(Cond::E, on_true);
    emit_exit_kind(a, epilogue);
}

/// Leaves the frame for the reason a helper wrote into the context.
pub(super) fn emit_exit_kind(a: &mut Asm, epilogue: Label) {
    a.load32(RAX, RBX, OFF_EXIT_KIND);
    a.jmp(epilogue);
}
