//! Polymorphic property ICs, dense element ICs, globals, and closure environment codegen for x86-64 JIT.

use super::{
    emit_check_int32, emit_store_slot_with_wb, emit_sync_fuel_and_call, emit_unbox_object,
    OFF_HELPERS,
};
use crate::compile::{
    ENV_KIND, OBJECT_KIND, OFF_ARRAY_LEN, OFF_ELEMENTS, OFF_ELEMS_LEN, OFF_ENV_OUTER, OFF_FN_ENV,
    OFF_OVERFLOW, OFF_PROTO, OFF_SHAPE_ID, T_HOLE,
};
use crate::x86_64::*;
use crate::{
    JitHelpers, PropIc, PropIcSlot, IC_ARRAY_LENGTH, IC_FLAG_OVERFLOW, IC_FLAG_WRITABLE,
    IC_OWN_INLINE, IC_OWN_OVERFLOW, IC_PROTO_DATA, IC_TRANSITION_INLINE, IC_WAYS,
};
use sg_bytecode::{Function, Op};
use std::mem::offset_of;

const PROP_IC_SIZE: i32 = std::mem::size_of::<PropIc>() as i32;
const PROP_IC_SLOT_SIZE: i32 = std::mem::size_of::<PropIcSlot>() as i32;
const OFF_IC_SHAPE: i32 = offset_of!(PropIc, shape) as i32;
const OFF_IC_P1_SHAPE: i32 = offset_of!(PropIc, p1_shape) as i32;
const OFF_IC_P2_SHAPE: i32 = offset_of!(PropIc, p2_shape) as i32;
const OFF_IC_TO_SHAPE: i32 = offset_of!(PropIc, to_shape) as i32;
const OFF_IC_SLOT: i32 = offset_of!(PropIc, slot) as i32;
const OFF_IC_KIND: i32 = offset_of!(PropIc, kind) as i32;
const OFF_IC_FLAGS: i32 = offset_of!(PropIc, flags) as i32;

pub(super) fn try_emit(a: &mut Asm, func: &Function, pc: usize, op: Op, epilogue: Label) -> bool {
    match op {
        Op::GetProp { d, o, name, fb } => emit_get_prop(a, pc, d, o, name, fb, epilogue),
        Op::SetProp { o, name, a: ra, fb } | Op::SetPropStrict { o, name, a: ra, fb } => {
            let strict = func.flags.strict || matches!(op, Op::SetPropStrict { .. });
            emit_set_prop(a, pc, o, name, ra, fb, strict, epilogue);
        }
        Op::GetElem { d, o, k, fb } => emit_get_elem(a, pc, d, o, k, fb, epilogue),
        Op::SetElem { o, k, a: ra, fb } | Op::SetElemStrict { o, k, a: ra, fb } => {
            let strict = func.flags.strict || matches!(op, Op::SetElemStrict { .. });
            emit_set_elem(a, pc, o, k, ra, fb, strict, epilogue);
        }
        Op::LoadGlobal { d, name, .. } | Op::LoadGlobalOrUndefined { d, name, .. } => {
            let or_undef = matches!(op, Op::LoadGlobalOrUndefined { .. });
            a.mov64(RDI, RBX);
            a.mov_imm32(RSI, pc as u32);
            a.mov_imm32(RDX, u32::from(d));
            a.mov_imm32(RCX, u32::from(name));
            a.mov_imm32(R8, u32::from(or_undef));
            emit_sync_fuel_and_call(a, offset_of!(JitHelpers, load_global), true, epilogue);
        }
        Op::StoreGlobal { name, a: ra, .. } | Op::StoreGlobalStrict { name, a: ra, .. } => {
            let strict = func.flags.strict || matches!(op, Op::StoreGlobalStrict { .. });
            a.mov64(RDI, RBX);
            a.mov_imm32(RSI, pc as u32);
            a.mov_imm32(RDX, u32::from(name));
            a.mov_imm32(RCX, u32::from(ra));
            a.mov_imm32(R8, u32::from(strict));
            emit_sync_fuel_and_call(a, offset_of!(JitHelpers, store_global), true, epilogue);
        }
        Op::LoadEnv { d, env, depth, slot } => emit_load_env(a, d, env, depth, slot),
        Op::StoreEnv { env, depth, slot, a: ra } => emit_store_env(a, env, depth, slot, ra),
        _ => return false,
    }
    true
}

/// Probes the 4-way `PropIcSlot` at `R14 + fb * sizeof(PropIcSlot)` against object shape at `[R9 + OFF_SHAPE_ID]`.
/// On match: `RSI` points to matching `PropIc`. Clobbers `RAX, RDX, R11`. Preserves `R8` (obj Value) and `R9` (obj ptr).
fn emit_probe_prop_ic(a: &mut Asm, fb: u16, matched: Label, slow: Label) {
    let probe = a.label();
    a.lea_mem(RSI, R14, i32::from(fb) * PROP_IC_SLOT_SIZE);
    a.load32(RDX, R9, OFF_SHAPE_ID as i32);
    a.mov_imm32(R11, IC_WAYS as u32);

    a.bind(probe);
    a.load32(RAX, RSI, OFF_IC_SHAPE);
    a.test32(RAX, RAX);
    a.jcc(Cond::E, slow);
    a.cmp32(RDX, RAX);
    a.jcc(Cond::E, matched);
    a.sub32_imm(R11, 1);
    a.jcc(Cond::E, slow);
    a.add64_imm(RSI, PROP_IC_SIZE);
    a.jmp(probe);
}

fn emit_get_prop(a: &mut Asm, pc: usize, d: u8, o: u8, name: u16, fb: u16, epilogue: Label) {
    let slow = a.label();
    let matched = a.label();
    let check_other = a.label();
    let check_ov = a.label();
    let check_proto = a.label();
    let proto_holder_ready = a.label();
    let proto_inline = a.label();
    let done = a.label();

    a.load64(R8, RBP, i32::from(o) * 8);
    emit_unbox_object(a, R8, R9, slow);

    emit_probe_prop_ic(a, fb, matched, slow);

    a.bind(matched);
    a.load8(RDI, RSI, OFF_IC_KIND);
    a.load32(RAX, RSI, OFF_IC_SLOT);

    a.cmp32_imm(RDI, i32::from(IC_OWN_INLINE));
    a.jcc(Cond::Ne, check_other);
    a.load64_sib8(RAX, R9, RAX, 16);
    a.store64(RBP, i32::from(d) * 8, RAX);
    a.jmp(done);

    a.bind(check_other);
    a.cmp32_imm(RDI, i32::from(IC_ARRAY_LENGTH));
    a.jcc(Cond::Ne, check_ov);
    a.load64(RAX, R9, OFF_ARRAY_LEN as i32);
    a.store64(RBP, i32::from(d) * 8, RAX);
    a.jmp(done);

    a.bind(check_ov);
    a.cmp32_imm(RDI, i32::from(IC_OWN_OVERFLOW));
    a.jcc(Cond::Ne, check_proto);
    a.load64(RCX, R9, OFF_OVERFLOW as i32);
    a.shl64_imm(RCX, 16);
    a.shr64_imm(RCX, 16);
    a.load64_sib8(RAX, RCX, RAX, 16);
    a.store64(RBP, i32::from(d) * 8, RAX);
    a.jmp(done);

    a.bind(check_proto);
    a.cmp32_imm(RDI, i32::from(IC_PROTO_DATA));
    a.jcc(Cond::Ne, slow);
    a.load64(RCX, R9, OFF_PROTO as i32);
    emit_unbox_object(a, RCX, RCX, slow);
    a.load32(RDX, RCX, OFF_SHAPE_ID as i32);
    a.load32(R11, RSI, OFF_IC_P1_SHAPE);
    a.cmp32(RDX, R11);
    a.jcc(Cond::Ne, slow);
    a.load32(R11, RSI, OFF_IC_P2_SHAPE);
    a.test32(R11, R11);
    a.jcc(Cond::E, proto_holder_ready);
    a.load64(RCX, RCX, OFF_PROTO as i32);
    emit_unbox_object(a, RCX, RCX, slow);
    a.load32(RDX, RCX, OFF_SHAPE_ID as i32);
    a.cmp32(RDX, R11);
    a.jcc(Cond::Ne, slow);

    a.bind(proto_holder_ready);
    a.load8(R11, RSI, OFF_IC_FLAGS);
    a.cmp32_imm(R11, i32::from(IC_FLAG_OVERFLOW));
    a.jcc(Cond::Ne, proto_inline);
    a.load64(RCX, RCX, OFF_OVERFLOW as i32);
    a.shl64_imm(RCX, 16);
    a.shr64_imm(RCX, 16);
    a.bind(proto_inline);
    a.load64_sib8(RAX, RCX, RAX, 16);
    a.store64(RBP, i32::from(d) * 8, RAX);
    a.jmp(done);

    a.bind(slow);
    a.mov64(RDI, RBX);
    a.mov_imm32(RSI, pc as u32);
    a.mov_imm32(RDX, u32::from(d));
    a.mov_imm32(RCX, u32::from(o));
    a.mov_imm32(R8, u32::from(name));
    a.mov_imm32(R9, u32::from(fb));
    emit_sync_fuel_and_call(a, offset_of!(JitHelpers, get_prop_slow), true, epilogue);

    a.bind(done);
}

#[allow(clippy::too_many_arguments)]
fn emit_set_prop(a: &mut Asm, pc: usize, o: u8, name: u16, ra: u8, fb: u16, strict: bool, epilogue: Label) {
    let slow = a.label();
    let matched = a.label();
    let check_ov = a.label();
    let check_trans = a.label();
    let done = a.label();

    a.load64(R8, RBP, i32::from(o) * 8);
    emit_unbox_object(a, R8, R9, slow);

    emit_probe_prop_ic(a, fb, matched, slow);

    a.bind(matched);
    a.load8(RDI, RSI, OFF_IC_KIND);
    a.load32(RAX, RSI, OFF_IC_SLOT);
    a.load64(RCX, RBP, i32::from(ra) * 8);

    a.cmp32_imm(RDI, i32::from(IC_OWN_INLINE));
    a.jcc(Cond::Ne, check_ov);
    a.load8(R11, RSI, OFF_IC_FLAGS);
    a.cmp32_imm(R11, i32::from(IC_FLAG_WRITABLE));
    a.jcc(Cond::Ne, slow);
    emit_store_slot_with_wb(a);
    a.jmp(done);

    a.bind(check_ov);
    a.cmp32_imm(RDI, i32::from(IC_OWN_OVERFLOW));
    a.jcc(Cond::Ne, check_trans);
    a.load8(R11, RSI, OFF_IC_FLAGS);
    a.cmp32_imm(R11, i32::from(IC_FLAG_WRITABLE));
    a.jcc(Cond::Ne, slow);
    a.load64(R8, R9, OFF_OVERFLOW as i32);
    a.mov64(R9, R8);
    a.shl64_imm(R9, 16);
    a.shr64_imm(R9, 16);
    emit_store_slot_with_wb(a);
    a.jmp(done);

    a.bind(check_trans);
    a.cmp32_imm(RDI, i32::from(IC_TRANSITION_INLINE));
    a.jcc(Cond::Ne, slow);
    let do_trans = a.label();
    let check_p1_obj = a.label();
    let check_p2_obj = a.label();

    a.load64(RDI, R9, OFF_PROTO as i32);
    a.load32(R11, RSI, OFF_IC_P1_SHAPE);
    a.test32(R11, R11);
    a.jcc(Cond::Ne, check_p1_obj);
    a.mov64(R10, RDI);
    a.xor64(R10, R13);
    a.shr64_imm(R10, 48);
    a.jcc(Cond::E, slow);
    a.jmp(do_trans);

    a.bind(check_p1_obj);
    emit_unbox_object(a, RDI, RDI, slow);
    a.load32(RDX, RDI, OFF_SHAPE_ID as i32);
    a.cmp32(RDX, R11);
    a.jcc(Cond::Ne, slow);
    a.load64(RDI, RDI, OFF_PROTO as i32);
    a.load32(R11, RSI, OFF_IC_P2_SHAPE);
    a.test32(R11, R11);
    a.jcc(Cond::Ne, check_p2_obj);
    a.mov64(R10, RDI);
    a.xor64(R10, R13);
    a.shr64_imm(R10, 48);
    a.jcc(Cond::E, slow);
    a.jmp(do_trans);

    a.bind(check_p2_obj);
    emit_unbox_object(a, RDI, RDI, slow);
    a.load32(RDX, RDI, OFF_SHAPE_ID as i32);
    a.cmp32(RDX, R11);
    a.jcc(Cond::Ne, slow);
    a.load64(RDI, RDI, OFF_PROTO as i32);
    a.mov64(R10, RDI);
    a.xor64(R10, R13);
    a.shr64_imm(R10, 48);
    a.jcc(Cond::E, slow);

    a.bind(do_trans);
    a.load32(RDX, RSI, OFF_IC_TO_SHAPE);
    a.store32(R9, OFF_SHAPE_ID as i32, RDX);
    emit_store_slot_with_wb(a);
    a.jmp(done);

    a.bind(slow);
    // 7 arguments: RDI..R9 + [RSP+0] = strict
    a.mov64(RDI, RBX);
    a.mov_imm32(RSI, pc as u32);
    a.mov_imm32(RDX, u32::from(o));
    a.mov_imm32(RCX, u32::from(name));
    a.mov_imm32(R8, u32::from(ra));
    a.mov_imm32(R9, u32::from(fb));
    a.store32_imm(RSP, 0, u32::from(strict));
    emit_sync_fuel_and_call(a, offset_of!(JitHelpers, set_prop_slow), true, epilogue);

    a.bind(done);
}

fn emit_get_elem(a: &mut Asm, pc: usize, d: u8, o: u8, k: u8, fb: u16, epilogue: Label) {
    let slow = a.label();
    let done = a.label();

    a.load64(R8, RBP, i32::from(o) * 8);
    a.load64(RCX, RBP, i32::from(k) * 8);
    emit_unbox_object(a, R8, R9, slow);
    emit_check_int32(a, RCX, slow);
    a.cmp32_imm(RCX, 0);
    a.jcc(Cond::L, slow);
    a.mov32(RCX, RCX); // zero-extend non-negative index into RCX

    a.lea_mem(RSI, R14, i32::from(fb) * PROP_IC_SLOT_SIZE);
    a.load32(RAX, RSI, OFF_IC_SHAPE);
    a.test32(RAX, RAX);
    a.jcc(Cond::E, slow);
    a.load32(RDX, R9, OFF_SHAPE_ID as i32);
    a.cmp32(RDX, RAX);
    a.jcc(Cond::Ne, slow);

    a.load64(R11, R9, OFF_ELEMENTS as i32);
    emit_unbox_object(a, R11, R11, slow);
    a.load64(RDX, R11, OFF_ELEMS_LEN as i32);
    emit_check_int32(a, RDX, slow);
    a.cmp32(RCX, RDX);
    a.jcc(Cond::Ae, slow);

    // Elements live at word offset `4 + index` -> byte displacement `32 + index*8`.
    a.load64_sib8(RAX, R11, RCX, 32);
    a.mov_imm64(RDX, T_HOLE);
    a.cmp64(RAX, RDX);
    a.jcc(Cond::E, slow);
    a.store64(RBP, i32::from(d) * 8, RAX);
    a.jmp(done);

    a.bind(slow);
    a.mov64(RDI, RBX);
    a.mov_imm32(RSI, pc as u32);
    a.mov_imm32(RDX, u32::from(d));
    a.mov_imm32(RCX, u32::from(o));
    a.mov_imm32(R8, u32::from(k));
    a.mov_imm32(R9, u32::from(fb));
    emit_sync_fuel_and_call(a, offset_of!(JitHelpers, get_elem_slow), true, epilogue);

    a.bind(done);
}

#[allow(clippy::too_many_arguments)]
fn emit_set_elem(a: &mut Asm, pc: usize, o: u8, k: u8, ra: u8, fb: u16, strict: bool, epilogue: Label) {
    let slow = a.label();
    let done = a.label();

    a.load64(R8, RBP, i32::from(o) * 8);
    a.load64(RAX, RBP, i32::from(k) * 8);
    emit_unbox_object(a, R8, R9, slow);
    emit_check_int32(a, RAX, slow);
    a.cmp32_imm(RAX, 0);
    a.jcc(Cond::L, slow);
    a.mov32(RAX, RAX); // zero-extend index

    a.lea_mem(RSI, R14, i32::from(fb) * PROP_IC_SLOT_SIZE);
    a.load32(RDX, RSI, OFF_IC_SHAPE);
    a.test32(RDX, RDX);
    a.jcc(Cond::E, slow);
    a.load32(R11, R9, OFF_SHAPE_ID as i32);
    a.cmp32(R11, RDX);
    a.jcc(Cond::Ne, slow);

    a.load64(R8, R9, OFF_ELEMENTS as i32);
    emit_unbox_object(a, R8, R9, slow);
    a.load64(RDX, R9, OFF_ELEMS_LEN as i32);
    emit_check_int32(a, RDX, slow);
    a.cmp32(RAX, RDX);
    a.jcc(Cond::Ae, slow);

    // Check existing slot at `elements[4 + index]` (byte disp 32) is not T_HOLE.
    a.load64_sib8(RDX, R9, RAX, 32);
    a.mov_imm64(R11, T_HOLE);
    a.cmp64(RDX, R11);
    a.jcc(Cond::E, slow);

    // Slot index inside elements heap object is `index + 2` (since header is 2 words and payload starts at +32 = (2 + (index + 2))*8).
    a.add32_imm(RAX, 2);
    a.load64(RCX, RBP, i32::from(ra) * 8);
    emit_store_slot_with_wb(a);
    a.jmp(done);

    a.bind(slow);
    // 7 arguments: RDI..R9 + [RSP+0] = strict
    a.mov64(RDI, RBX);
    a.mov_imm32(RSI, pc as u32);
    a.mov_imm32(RDX, u32::from(o));
    a.mov_imm32(RCX, u32::from(k));
    a.mov_imm32(R8, u32::from(ra));
    a.mov_imm32(R9, u32::from(fb));
    a.store32_imm(RSP, 0, u32::from(strict));
    emit_sync_fuel_and_call(a, offset_of!(JitHelpers, set_elem_slow), true, epilogue);

    a.bind(done);
}

/// Walks closure environment chain starting from `r[env]` for `depth` hops.
/// On success: `R8` = env Value, `R9` = raw 48-bit env ptr.
fn emit_walk_env(a: &mut Asm, env: u8, depth: u8, slow: Label) {
    let is_env = a.label();
    a.load64(R8, RBP, i32::from(env) * 8);
    emit_unbox_object(a, R8, R9, slow);
    a.load16(RDX, R9, 2);
    a.cmp32_imm(RDX, i32::from(OBJECT_KIND));
    a.jcc(Cond::Ne, is_env);
    a.load64(R8, R9, OFF_FN_ENV as i32);
    emit_unbox_object(a, R8, R9, slow);
    a.load16(RDX, R9, 2);
    a.bind(is_env);
    a.cmp32_imm(RDX, i32::from(ENV_KIND));
    a.jcc(Cond::Ne, slow);
    for _ in 0..depth {
        a.load64(R8, R9, OFF_ENV_OUTER as i32);
        emit_unbox_object(a, R8, R9, slow);
    }
}

fn emit_load_env(a: &mut Asm, d: u8, env: u8, depth: u8, slot: u16) {
    let slow = a.label();
    let done = a.label();
    emit_walk_env(a, env, depth, slow);
    let byte_off = (3i32 + i32::from(slot)) * 8;
    a.load64(RAX, R9, byte_off);
    a.store64(RBP, i32::from(d) * 8, RAX);
    a.jmp(done);

    a.bind(slow);
    a.mov64(RDI, RBX);
    a.mov_imm32(RSI, u32::from(d));
    a.mov_imm32(RDX, u32::from(env));
    a.mov_imm32(RCX, u32::from(depth));
    a.mov_imm32(R8, u32::from(slot));
    a.load64(RAX, RBX, OFF_HELPERS);
    a.call_mem(RAX, offset_of!(JitHelpers, load_env) as i32);
    a.bind(done);
}

fn emit_store_env(a: &mut Asm, env: u8, depth: u8, slot: u16, ra: u8) {
    let slow = a.label();
    let done = a.label();
    emit_walk_env(a, env, depth, slow);
    a.load64(RCX, RBP, i32::from(ra) * 8);
    a.mov_imm32(RAX, 1 + u32::from(slot));
    emit_store_slot_with_wb(a);
    a.jmp(done);

    a.bind(slow);
    a.mov64(RDI, RBX);
    a.mov_imm32(RSI, u32::from(env));
    a.mov_imm32(RDX, u32::from(depth));
    a.mov_imm32(RCX, u32::from(slot));
    a.mov_imm32(R8, u32::from(ra));
    a.load64(RAX, RBX, OFF_HELPERS);
    a.call_mem(RAX, offset_of!(JitHelpers, store_env) as i32);
    a.bind(done);
}
