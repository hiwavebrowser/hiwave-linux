//! Direct 4-way polymorphic `CallIcSlot`, slow `Call`/`Construct`, and `Return` codegen for x86-64 JIT.

use super::{
    emit_check_int32, emit_sync_fuel_and_call, emit_unbox_object, OFF_CALLS, OFF_CALL_IC_PTR,
    OFF_CONSTRUCTING, OFF_DEPTH, OFF_DEPTH_LIMIT, OFF_EXIT_KIND, OFF_EXIT_PC, OFF_EXPECTED_FN_TAG,
    OFF_FRAME_BASE, OFF_FRAME_TOP, OFF_FUEL, OFF_IC_PTR, OFF_LOADED_ID, OFF_LOOP_LIMIT, OFF_REFUELS,
    OFF_REGS_LEN, OFF_REMAINING, OFF_RETURN_VALUE,
};
use crate::compile::{FUEL_RELOAD, OBJECT_KIND, OFF_FN_CODE, OFF_TAG, RESERVE, T_UNDEFINED};
use crate::frames::SaveArea;
use crate::x86_64::*;
use crate::{CallIc, CallIcSlot, JitHelpers, CALL_IC_LEXICAL, CALL_IC_WAYS, EXIT_RETURN};
use sg_bytecode::{Function, Op};
use std::mem::{offset_of, size_of};

const CALL_IC_SIZE: i32 = std::mem::size_of::<CallIc>() as i32;
const CALL_IC_SLOT_SIZE: i32 = std::mem::size_of::<CallIcSlot>() as i32;
const OFF_CIC_CODE_ID: i32 = offset_of!(CallIc, code_id) as i32;
const OFF_CIC_FRAME_SIZE: i32 = offset_of!(CallIc, frame_size) as i32;
const OFF_CIC_PARAMS: i32 = offset_of!(CallIc, params) as i32;
const OFF_CIC_FLAGS: i32 = offset_of!(CallIc, flags) as i32;
const OFF_CIC_ENTRY: i32 = offset_of!(CallIc, entry) as i32;
const OFF_CIC_IC_PTR: i32 = offset_of!(CallIc, ic_ptr) as i32;
const OFF_CIC_CALL_IC_PTR: i32 = offset_of!(CallIc, call_ic_ptr) as i32;

pub(super) fn try_emit(a: &mut Asm, func: &Function, pc: usize, op: Op, epilogue: Label) -> bool {
    match op {
        Op::Call { d, w, argc, fb } => emit_call(a, func, pc, d, w, argc, fb, epilogue),
        Op::Construct { d, w, argc, fb } | Op::ConstructAs { d, w, argc, fb } => {
            let kind: u32 = if matches!(op, Op::Construct { .. }) { 1 } else { 2 };
            a.inc64_mem(RBX, OFF_CALLS);
            a.mov64(RDI, RBX);
            a.mov_imm32(RSI, pc as u32);
            a.mov_imm32(RDX, u32::from(d) | (u32::from(w) << 8));
            a.mov_imm32(RCX, u32::from(argc) | (kind << 8));
            a.mov_imm32(R8, u32::from(fb));
            a.mov_imm32(R9, 0);
            emit_sync_fuel_and_call(a, offset_of!(JitHelpers, call_op), true, epilogue);
        }
        Op::Return { a: ra } => {
            a.load64(RAX, RBP, i32::from(ra) * 8);
            let store_ret = a.label();
            a.load32(RCX, RBX, OFF_CONSTRUCTING);
            a.test32(RCX, RCX);
            a.jcc(Cond::E, store_ret);
            a.mov64(R10, RAX);
            a.xor64(R10, R13);
            a.shr64_imm(R10, 48);
            a.jcc(Cond::E, store_ret);
            a.load64(RAX, RBP, 8);
            a.bind(store_ret);
            a.store64(RBX, OFF_RETURN_VALUE, RAX);
            a.mov_imm32(RAX, EXIT_RETURN);
            a.store32(RBX, OFF_EXIT_KIND, RAX);
            a.jmp(epilogue);
        }
        Op::ReturnUndefined {} => {
            let is_ctor = a.label();
            let store_ret = a.label();
            a.load32(RCX, RBX, OFF_CONSTRUCTING);
            a.test32(RCX, RCX);
            a.jcc(Cond::Ne, is_ctor);
            a.mov_imm64(RAX, T_UNDEFINED);
            a.jmp(store_ret);
            a.bind(is_ctor);
            a.load64(RAX, RBP, 8);
            a.bind(store_ret);
            a.store64(RBX, OFF_RETURN_VALUE, RAX);
            a.mov_imm32(RAX, EXIT_RETURN);
            a.store32(RBX, OFF_EXIT_KIND, RAX);
            a.jmp(epilogue);
        }
        _ => return false,
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn emit_call(a: &mut Asm, func: &Function, pc: usize, d: u8, w: u8, argc: u8, fb: u16, epilogue: Label) {
    let slow_call = a.label();
    let do_refuel = a.label();
    let after_refuel = a.label();
    let done = a.label();

    a.inc64_mem(RBX, OFF_CALLS);
    a.sub32_imm(R15, 1);
    a.jcc(Cond::E, do_refuel);
    a.jmp(after_refuel);

    a.bind(do_refuel);
    a.mov_imm32(R15, FUEL_RELOAD);
    a.inc64_mem(RBX, OFF_REFUELS);
    a.mov64(RDI, RBX);
    a.mov_imm32(RSI, pc as u32);
    emit_sync_fuel_and_call(a, offset_of!(JitHelpers, refuel), true, epilogue);

    a.bind(after_refuel);
    if func.far == 0 {
        emit_direct_call_fast(a, pc, d, w, argc, fb, slow_call, done, epilogue);
    }

    a.bind(slow_call);
    a.mov64(RDI, RBX);
    a.mov_imm32(RSI, pc as u32);
    a.mov_imm32(RDX, u32::from(d) | (u32::from(w) << 8));
    a.mov_imm32(RCX, u32::from(argc));
    a.mov_imm32(R8, u32::from(fb));
    a.mov_imm32(R9, 0);
    emit_sync_fuel_and_call(a, offset_of!(JitHelpers, call_op), true, epilogue);

    a.bind(done);
}

/// Probes the 4-way `CallIcSlot` at `ctx.call_ic_ptr + fb * sizeof(CallIcSlot)` against `code_id` in `ESI`.
/// On match: `R8` = matching `CallIc*`, `R11` = native `entry`. Preserves `R9` (`callee_ptr`), `RDI` (`delta`), `RSI`.
fn emit_probe_call_ic(a: &mut Asm, fb: u16, matched: Label, slow_call: Label) {
    let probe = a.label();
    a.load64(R8, RBX, OFF_CALL_IC_PTR);
    a.add64_imm(R8, i32::from(fb) * CALL_IC_SLOT_SIZE);
    a.mov_imm32(RCX, CALL_IC_WAYS as u32);

    a.bind(probe);
    a.load64(R11, R8, OFF_CIC_ENTRY);
    a.test64(R11, R11);
    a.jcc(Cond::E, slow_call);
    a.load32(RAX, R8, OFF_CIC_CODE_ID);
    a.cmp32(RSI, RAX);
    a.jcc(Cond::E, matched);
    a.sub32_imm(RCX, 1);
    a.jcc(Cond::E, slow_call);
    a.add64_imm(R8, CALL_IC_SIZE);
    a.jmp(probe);
}

#[allow(clippy::too_many_arguments)]
fn emit_direct_call_fast(
    a: &mut Asm,
    pc: usize,
    d: u8,
    w: u8,
    argc: u8,
    fb: u16,
    slow_call: Label,
    done: Label,
    epilogue: Label,
) {
    // Check callee in `r[w]` is an Object with `OBJECT_KIND`.
    a.load64(RAX, RBP, i32::from(w) * 8);
    emit_unbox_object(a, RAX, R9, slow_call);
    a.load16(RCX, R9, 2);
    a.cmp32_imm(RCX, i32::from(OBJECT_KIND));
    a.jcc(Cond::Ne, slow_call);

    // Verify `OFF_TAG` is an int32 matching active realm's `SCRIPT` (delta 0) or `SCRIPT_WITH_THIS` (delta 1).
    a.load64(RAX, R9, OFF_TAG as i32);
    emit_check_int32(a, RAX, slow_call);
    a.load32(RCX, RBX, OFF_EXPECTED_FN_TAG);
    a.sub32(RAX, RCX);
    a.cmp32_imm(RAX, 1);
    a.jcc(Cond::A, slow_call);
    a.mov32(RDI, RAX); // RDI = delta (0 = regular, 1 = lexical `this`)

    // Load callee `code_id` into `ESI` and probe the 4-way `CallIcSlot`.
    a.load32(RSI, R9, OFF_FN_CODE as i32);
    let matched = a.label();
    emit_probe_call_ic(a, fb, matched, slow_call);

    a.bind(matched);
    // Verify `delta == (ic.flags & CALL_IC_LEXICAL)`.
    a.load8(RAX, R8, OFF_CIC_FLAGS);
    a.mov32(RCX, RAX);
    a.and32_imm(RCX, i32::from(CALL_IC_LEXICAL));
    a.cmp32(RDI, RCX);
    a.jcc(Cond::Ne, slow_call);

    // If `CALL_IC_NEEDS_THIS_OBJ` (bit 1) is set, require `r[w + 1]` to already be an Object.
    let this_ok = a.label();
    a.shr64_imm(RAX, 1);
    a.test32(RAX, RAX);
    a.jcc(Cond::E, this_ok);
    a.load64(RAX, RBP, (i32::from(w) + 1) * 8);
    a.mov64(R10, RAX);
    a.xor64(R10, R13);
    a.shr64_imm(R10, 48);
    a.jcc(Cond::Ne, slow_call);
    a.bind(this_ok);

    // Too many frames, or past the VM's share of the native stack: the host makes the call, which ends in a RangeError.
    a.load32(RCX, RBX, OFF_DEPTH);
    a.load32(RAX, RBX, OFF_DEPTH_LIMIT);
    a.cmp32(RCX, RAX);
    a.jcc(Cond::Ae, slow_call);

    // Register stack capacity check: `max(new_base + frame_size, new_base + 256) + RESERVE <= regs_len`.
    a.load32(RSI, RBX, OFF_FRAME_BASE);
    a.add32_imm(RSI, i32::from(w)); // RSI = new_base (zero-extended)
    a.load16(RDX, R8, OFF_CIC_FRAME_SIZE); // RDX = frame_size
    a.mov64(R10, RSI);
    a.add64(R10, RDX); // R10 = new_end = new_base + frame_size

    a.lea_mem(RAX, RSI, 256);
    let use_end = a.label();
    let check_len = a.label();
    a.cmp64(R10, RAX);
    a.jcc(Cond::Ae, use_end);
    a.jmp(check_len);
    a.bind(use_end);
    a.mov64(RAX, R10);
    a.bind(check_len);
    a.add64_imm(RAX, RESERVE as i32);
    a.load64(RCX, RBX, OFF_REGS_LEN);
    a.cmp64(RAX, RCX);
    a.jcc(Cond::A, slow_call);

    // All guards passed. If lexical `this` (delta == 1), load receiver from `[callee + OFF_FN_CODE + 16]` into `r[w + 1]`.
    let ready = a.label();
    a.test32(RDI, RDI);
    a.jcc(Cond::E, ready);
    a.load64(RAX, R9, (OFF_FN_CODE + 16) as i32);
    a.store64(RBP, (i32::from(w) + 1) * 8, RAX);
    a.bind(ready);

    // Move `new_end` to `R9` (`callee_ptr` is no longer needed), then fill `T_UNDEFINED` into
    // `r[w + min(argc, params) + 2 .. w + frame_size]`.
    a.mov64(R9, R10);
    a.load8(RCX, R8, OFF_CIC_PARAMS); // RCX = params (u8)
    a.lea_mem(R10, RBP, i32::from(w) * 8);
    a.mov_imm32(RAX, u32::from(argc));
    let use_argc = a.label();
    a.cmp32(RAX, RCX);
    a.jcc(Cond::B, use_argc);
    a.mov32(RAX, RCX);
    a.bind(use_argc);
    a.add32_imm(RAX, 2);
    let fill_loop = a.label();
    let fill_done = a.label();
    a.mov_imm64(RCX, T_UNDEFINED);
    a.bind(fill_loop);
    a.cmp32(RAX, RDX);
    a.jcc(Cond::Ae, fill_done);
    a.store64_sib8(R10, RAX, 0, RCX);
    a.add32_imm(RAX, 1);
    a.jmp(fill_loop);
    a.bind(fill_done);

    // Save caller metadata on stack in the exact `SaveArea` layout (48 bytes = 16-byte aligned)
    // so `frames::Stack` can walk compiled callers from `ctx.entry_sp`. Caller's `remaining` is
    // stored in `SaveArea`'s final 8-byte slot (`offset 40`, unused by `frames::Stack`).
    a.sub64_imm(RSP, size_of::<SaveArea>() as i32);
    a.load32(RDI, RBX, OFF_DEPTH);
    a.load32(RAX, RBX, OFF_FRAME_BASE);
    a.load32(RCX, RBX, OFF_FRAME_TOP);
    a.load32(RDX, RBX, OFF_LOADED_ID);
    a.load32(R10, RBX, OFF_CONSTRUCTING);
    a.store32(RSP, offset_of!(SaveArea, base) as i32, RAX);
    a.store32(RSP, offset_of!(SaveArea, top) as i32, RCX);
    a.store32(RSP, offset_of!(SaveArea, loaded_id) as i32, RDX);
    a.store32(RSP, offset_of!(SaveArea, constructing) as i32, R10);
    a.store64(RSP, offset_of!(SaveArea, ic_ptr) as i32, R14);
    a.load64(RAX, RBX, OFF_CALL_IC_PTR);
    a.store64(RSP, offset_of!(SaveArea, call_ic_ptr) as i32, RAX);
    a.store32(RSP, offset_of!(SaveArea, depth) as i32, RDI);
    a.store32_imm(RSP, offset_of!(SaveArea, pc) as i32, pc as u32);
    a.load64(RAX, RBX, OFF_REMAINING);
    a.store64(RSP, 40, RAX);

    // Install callee metadata into `ctx`.
    let top_ok = a.label();
    a.cmp32(RCX, R9);
    a.jcc(Cond::Ae, top_ok);
    a.mov32(RCX, R9);
    a.bind(top_ok);
    a.store32(RBX, OFF_FRAME_BASE, RSI);
    a.store32(RBX, OFF_FRAME_TOP, RCX);
    a.load32(RAX, R8, OFF_CIC_CODE_ID);
    a.store32(RBX, OFF_LOADED_ID, RAX);
    a.store32_imm(RBX, OFF_CONSTRUCTING, 0);
    a.add32_imm(RDI, 1);
    a.store32(RBX, OFF_DEPTH, RDI);
    a.load64(RAX, R8, OFF_CIC_IC_PTR);
    a.store64(RBX, OFF_IC_PTR, RAX);
    a.load64(RAX, R8, OFF_CIC_CALL_IC_PTR);
    a.store64(RBX, OFF_CALL_IC_PTR, RAX);
    a.store32(RBX, OFF_FUEL, R15);
    // Every frame counts its loops from `loop_limit`; caller's `remaining` is saved at `[RSP + 40]`.
    a.load64(RAX, RBX, OFF_LOOP_LIMIT);
    a.store64(RBX, OFF_REMAINING, RAX);

    // Direct native JIT-to-JIT call: `callee(ctx: RDI = RBX, entry_off: RSI = 0) -> EAX`.
    a.mov64(RDI, RBX);
    a.xor32(RSI, RSI);
    a.call_reg(R11);

    // Reload fuel and restore caller metadata (preserving callee's `EAX` status).
    a.load32(R15, RBX, OFF_FUEL);
    a.load32(RCX, RSP, offset_of!(SaveArea, base) as i32);
    a.load32(RDX, RSP, offset_of!(SaveArea, top) as i32);
    a.load32(R8, RSP, offset_of!(SaveArea, loaded_id) as i32);
    a.load32(R9, RSP, offset_of!(SaveArea, constructing) as i32);
    a.load64(R14, RSP, offset_of!(SaveArea, ic_ptr) as i32);
    a.load64(R10, RSP, offset_of!(SaveArea, call_ic_ptr) as i32);
    a.load32(R11, RSP, offset_of!(SaveArea, depth) as i32);
    a.load64(RSI, RSP, 40);
    a.add64_imm(RSP, size_of::<SaveArea>() as i32);

    a.store32(RBX, OFF_FRAME_BASE, RCX);
    a.store32(RBX, OFF_FRAME_TOP, RDX);
    a.store32(RBX, OFF_LOADED_ID, R8);
    a.store32(RBX, OFF_CONSTRUCTING, R9);
    a.store64(RBX, OFF_IC_PTR, R14);
    a.store64(RBX, OFF_CALL_IC_PTR, R10);
    a.store32(RBX, OFF_DEPTH, R11);
    a.store64(RBX, OFF_REMAINING, RSI);

    let call_ok = a.label();
    a.test32(RAX, RAX);
    a.jcc(Cond::E, call_ok);
    a.store32_imm(RBX, OFF_EXIT_PC, pc as u32);
    a.jmp(epilogue);

    a.bind(call_ok);
    a.load64(RAX, RBX, OFF_RETURN_VALUE);
    a.store64(RBP, i32::from(d) * 8, RAX);
    a.jmp(done);
}
