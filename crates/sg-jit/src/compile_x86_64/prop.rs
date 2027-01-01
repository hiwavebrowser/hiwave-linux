//! Polymorphic property ICs, dense/string-keyed element ICs, globals, and closure environment codegen for x86-64 JIT.

use super::{
    emit_check_int32, emit_store_slot_with_wb, emit_sync_fuel_and_call, emit_unbox_object,
    emit_unbox_string, OFF_HELPERS, OFF_STRING_PROTO,
};
use crate::compile::{
    ENV_KIND, OBJECT_KIND, OFF_ARRAY_LEN, OFF_ELEMENTS, OFF_ELEMS_LEN, OFF_ENV_OUTER, OFF_FN_ENV,
    OFF_OVERFLOW, OFF_PAIR_GETTER, OFF_PAIR_SETTER, OFF_PROTO, OFF_SHAPE_ID, OFF_STRING_LEN,
    T_HOLE, T_UNDEFINED,
};
use crate::x86_64::*;
use crate::{
    JitHelpers, PropIc, PropIcSlot, IC_ARRAY_LENGTH, IC_ELEM_DENSE, IC_ELEM_TYPED, IC_FLAG_OVERFLOW,
    IC_FLAG_WRITABLE, IC_KEYED_OWN_INLINE, IC_KEYED_OWN_OVERFLOW, IC_OWN_INLINE, IC_OWN_OVERFLOW,
    IC_PROTO_DATA, IC_PROTO_GETTER, IC_PROTO_MISSING, IC_PROTO_SETTER, IC_STRING_PROTO_DATA,
    IC_TRANSITION_INLINE, IC_TRANSITION_OVERFLOW, IC_WAYS,
};
use sg_bytecode::{Const, Function, Op};
use std::mem::offset_of;

const LENGTH_UTF16: &[u16] = &[b'l' as u16, b'e' as u16, b'n' as u16, b'g' as u16, b't' as u16, b'h' as u16];

const PROP_IC_SIZE: i32 = std::mem::size_of::<PropIc>() as i32;
const PROP_IC_SLOT_SIZE: i32 = std::mem::size_of::<PropIcSlot>() as i32;
const OFF_IC_SHAPE: i32 = offset_of!(PropIc, shape) as i32;
const OFF_IC_P1_SHAPE: i32 = offset_of!(PropIc, p1_shape) as i32;
const OFF_IC_TO_SHAPE: i32 = offset_of!(PropIc, to_shape) as i32;
const OFF_IC_SLOT: i32 = offset_of!(PropIc, slot) as i32;
const OFF_IC_KIND: i32 = offset_of!(PropIc, kind) as i32;
const OFF_IC_FLAGS: i32 = offset_of!(PropIc, flags) as i32;
const OFF_IC_HOPS: i32 = offset_of!(PropIc, hops) as i32;

pub(super) fn try_emit(a: &mut Asm, func: &Function, pc: usize, op: Op, epilogue: Label) -> bool {
    match op {
        Op::GetProp { d, o, name, fb } => {
            let is_length =
                matches!(func.consts.get(usize::from(name)), Some(Const::Str(s)) if s.as_ref() == LENGTH_UTF16);
            emit_get_prop(a, pc, d, o, name, fb, is_length, epilogue);
        }
        Op::SetProp { o, name, a: ra, fb } | Op::SetPropStrict { o, name, a: ra, fb } => {
            let strict = func.flags.strict || matches!(op, Op::SetPropStrict { .. });
            emit_set_prop(a, pc, o, name, ra, fb, strict, epilogue);
        }
        Op::DefineProp { o, name, a: ra, fb } => emit_define_prop(a, pc, o, name, ra, fb, epilogue),
        Op::NewObject { d } => {
            a.mov64(RDI, RBX);
            a.mov_imm32(RSI, pc as u32);
            a.mov_imm32(RDX, u32::from(d));
            emit_sync_fuel_and_call(a, offset_of!(JitHelpers, new_object), true, epilogue);
        }
        Op::NewArray { d } => {
            a.mov64(RDI, RBX);
            a.mov_imm32(RSI, pc as u32);
            a.mov_imm32(RDX, u32::from(d));
            emit_sync_fuel_and_call(a, offset_of!(JitHelpers, new_array), true, epilogue);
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
        Op::LoadEnv { d, env, depth, slot } => emit_load_env(a, d, env, depth, slot, epilogue),
        Op::StoreEnv { env, depth, slot, a: ra } => emit_store_env(a, env, depth, slot, ra, epilogue),
        _ => return false,
    }
    true
}

/// Probes the 4-way `PropIcSlot` at `R14 + fb * sizeof(PropIcSlot)` against object shape at `[R9 + OFF_SHAPE_ID]`
/// and optional `p1_shape` against `object[OFF_PROTO].shape`.
/// On match: `RSI` points to matching `PropIc`. Clobbers `RAX, RCX, RDX, R10, R11`. Preserves `R8` and `R9`.
fn emit_probe_prop_ic(a: &mut Asm, fb: u16, matched: Label, slow: Label) {
    let probe = a.label();
    let next_way = a.label();
    let check_p1 = a.label();
    a.lea_mem(RSI, R14, i32::from(fb) * PROP_IC_SLOT_SIZE);
    a.load32(RDX, R9, OFF_SHAPE_ID as i32);
    a.mov_imm32(R11, IC_WAYS as u32);

    a.bind(probe);
    a.load32(RAX, RSI, OFF_IC_SHAPE);
    a.test32(RAX, RAX);
    a.jcc(Cond::E, slow);
    a.cmp32(RDX, RAX);
    a.jcc(Cond::Ne, next_way);
    // When `p1_shape != 0`, verify `object[OFF_PROTO].shape == p1_shape`.
    a.load32(RCX, RSI, OFF_IC_P1_SHAPE);
    a.test32(RCX, RCX);
    a.jcc(Cond::Ne, check_p1);
    a.jmp(matched);

    a.bind(check_p1);
    a.load64(RAX, R9, OFF_PROTO as i32);
    emit_unbox_object(a, RAX, RAX, next_way);
    a.load32(RAX, RAX, OFF_SHAPE_ID as i32);
    a.cmp32(RAX, RCX);
    a.jcc(Cond::E, matched);

    a.bind(next_way);
    a.sub32_imm(R11, 1);
    a.jcc(Cond::E, slow);
    a.add64_imm(RSI, PROP_IC_SIZE);
    a.jmp(probe);
}

/// Walks `ic.hops` (`0..=15`) prototype links from receiver ptr `R9` (with `RSI = PropIc*`, `RAX = slot`),
/// then loads the inline or overflow slot value into `RAX`. Preserves `RDI`, `RSI`, `R8`, `R9`.
fn emit_proto_walk_and_load(a: &mut Asm, slow: Label) {
    let proto_loop = a.label();
    let proto_holder_ready = a.label();
    let proto_inline = a.label();
    a.mov64(RCX, R9);
    a.load8(RDX, RSI, OFF_IC_HOPS);
    a.test32(RDX, RDX);
    a.jcc(Cond::E, proto_holder_ready);

    a.bind(proto_loop);
    a.load64(RCX, RCX, OFF_PROTO as i32);
    emit_unbox_object(a, RCX, RCX, slow);
    a.sub32_imm(RDX, 1);
    a.jcc(Cond::Ne, proto_loop);

    a.bind(proto_holder_ready);
    a.load8(R11, RSI, OFF_IC_FLAGS);
    a.cmp32_imm(R11, i32::from(IC_FLAG_OVERFLOW));
    a.jcc(Cond::Ne, proto_inline);
    a.load64(RCX, RCX, OFF_OVERFLOW as i32);
    a.shl64_imm(RCX, 16);
    a.shr64_imm(RCX, 16);

    a.bind(proto_inline);
    a.load64_sib8(RAX, RCX, RAX, 16);
}

#[allow(clippy::too_many_arguments)]
fn emit_get_prop(a: &mut Asm, pc: usize, d: u8, o: u8, name: u16, fb: u16, is_length: bool, epilogue: Label) {
    let slow = a.label();
    let matched = a.label();
    let check_other = a.label();
    let check_ov = a.label();
    let check_proto = a.label();
    let done = a.label();

    let check_str = a.label();
    a.load64(R8, RBP, i32::from(o) * 8);
    emit_unbox_object(a, R8, R9, check_str);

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
    let walk_proto = a.label();
    a.cmp32_imm(RDI, i32::from(IC_PROTO_DATA));
    a.jcc(Cond::E, walk_proto);
    a.cmp32_imm(RDI, i32::from(IC_PROTO_GETTER));
    a.jcc(Cond::E, walk_proto);
    a.cmp32_imm(RDI, i32::from(IC_PROTO_MISSING));
    a.jcc(Cond::Ne, slow);

    // `IC_PROTO_MISSING` always has `p1_shape != 0`, already verified by `emit_probe_prop_ic`.
    a.mov_imm64(RAX, T_UNDEFINED);
    a.store64(RBP, i32::from(d) * 8, RAX);
    a.jmp(done);

    a.bind(walk_proto);
    emit_proto_walk_and_load(a, slow);
    let is_getter = a.label();
    a.cmp32_imm(RDI, i32::from(IC_PROTO_GETTER));
    a.jcc(Cond::E, is_getter);
    a.store64(RBP, i32::from(d) * 8, RAX);
    a.jmp(done);

    a.bind(is_getter);
    // `RAX` holds the `PAIR_KIND` accessor pair; slot 0 (`OFF_PAIR_GETTER`) is the getter function.
    emit_unbox_object(a, RAX, RCX, slow);
    a.load64(R8, RCX, OFF_PAIR_GETTER as i32);
    a.mov_imm64(RDX, T_UNDEFINED);
    let call_getter = a.label();
    a.cmp64(R8, RDX);
    a.jcc(Cond::Ne, call_getter);
    a.store64(RBP, i32::from(d) * 8, RDX);
    a.jmp(done);

    a.bind(call_getter);
    a.mov64(RDI, RBX);
    a.mov_imm32(RSI, pc as u32);
    a.mov_imm32(RDX, u32::from(d));
    a.mov_imm32(RCX, u32::from(o));
    // R8 already holds `getter_bits`.
    emit_sync_fuel_and_call(a, offset_of!(JitHelpers, call_getter), true, epilogue);
    a.jmp(done);

    a.bind(check_str);
    emit_unbox_string(a, R8, R9, slow);
    if is_length {
        a.load32(RAX, R9, OFF_STRING_LEN as i32);
        a.or64(RAX, R12);
        a.store64(RBP, i32::from(d) * 8, RAX);
        a.jmp(done);
    } else {
        a.load64(R9, RBX, OFF_STRING_PROTO);
        emit_unbox_object(a, R9, R9, slow);
        let str_matched = a.label();
        emit_probe_prop_ic(a, fb, str_matched, slow);
        a.bind(str_matched);
        a.load8(RDI, RSI, OFF_IC_KIND);
        a.cmp32_imm(RDI, i32::from(IC_STRING_PROTO_DATA));
        a.jcc(Cond::Ne, slow);
        a.load32(RAX, RSI, OFF_IC_SLOT);
        emit_proto_walk_and_load(a, slow);
        a.store64(RBP, i32::from(d) * 8, RAX);
        a.jmp(done);
    }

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
    let check_setter = a.label();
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
    emit_store_slot_with_wb(a, epilogue);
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
    emit_store_slot_with_wb(a, epilogue);
    a.jmp(done);

    a.bind(check_trans);
    let do_trans = a.label();
    let do_trans_ov = a.label();
    a.cmp32_imm(RDI, i32::from(IC_TRANSITION_INLINE));
    a.jcc(Cond::E, do_trans);
    a.cmp32_imm(RDI, i32::from(IC_TRANSITION_OVERFLOW));
    a.jcc(Cond::Ne, check_setter);

    a.bind(do_trans);
    // Prototype objects (`PROTO_HOLDER`, header bit 15) must take the slow path to bump `shape_epoch`.
    a.load16(RDX, R9, 0);
    a.shr64_imm(RDX, 15);
    a.test32(RDX, RDX);
    a.jcc(Cond::Ne, slow);
    // If `p1_shape == 0`, verify `object[OFF_PROTO]` is non-object (`null`); non-zero `p1_shape` was
    // already verified by `emit_probe_prop_ic`.
    let proto_ok = a.label();
    a.load32(R11, RSI, OFF_IC_P1_SHAPE);
    a.test32(R11, R11);
    a.jcc(Cond::Ne, proto_ok);
    a.load64(RDX, R9, OFF_PROTO as i32);
    a.mov64(R10, RDX);
    a.xor64(R10, R13);
    a.shr64_imm(R10, 48);
    a.jcc(Cond::E, slow);
    a.bind(proto_ok);
    a.cmp32_imm(RDI, i32::from(IC_TRANSITION_OVERFLOW));
    a.jcc(Cond::E, do_trans_ov);
    a.load32(RDX, RSI, OFF_IC_TO_SHAPE);
    a.store32(R9, OFF_SHAPE_ID as i32, RDX);
    emit_store_slot_with_wb(a, epilogue);
    a.jmp(done);

    a.bind(do_trans_ov);
    // Verify overflow array exists and has capacity > RAX before updating shape.
    a.load64(R11, R9, OFF_OVERFLOW as i32);
    emit_unbox_object(a, R11, RDX, slow);
    a.load32(R10, RDX, 4);
    a.cmp32(RAX, R10);
    a.jcc(Cond::Ae, slow);
    a.load32(R10, RSI, OFF_IC_TO_SHAPE);
    a.store32(R9, OFF_SHAPE_ID as i32, R10);
    a.mov64(R8, R11);
    a.mov64(R9, RDX);
    emit_store_slot_with_wb(a, epilogue);
    a.jmp(done);

    a.bind(check_setter);
    a.cmp32_imm(RDI, i32::from(IC_PROTO_SETTER));
    a.jcc(Cond::Ne, slow);
    emit_proto_walk_and_load(a, slow);
    // `RAX` holds the `PAIR_KIND` accessor pair; slot 1 (`OFF_PAIR_SETTER`) is the setter function.
    emit_unbox_object(a, RAX, RCX, slow);
    a.load64(R8, RCX, OFF_PAIR_SETTER as i32);
    a.mov_imm64(RDX, T_UNDEFINED);
    a.cmp64(R8, RDX);
    a.jcc(Cond::E, if strict { slow } else { done });
    a.mov64(RDI, RBX);
    a.mov_imm32(RSI, pc as u32);
    a.mov_imm32(RDX, u32::from(o));
    a.mov_imm32(RCX, u32::from(ra));
    // R8 already holds `setter_bits`.
    emit_sync_fuel_and_call(a, offset_of!(JitHelpers, call_setter), true, epilogue);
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

#[allow(clippy::too_many_arguments)]
fn emit_define_prop(a: &mut Asm, pc: usize, o: u8, name: u16, ra: u8, fb: u16, epilogue: Label) {
    let slow = a.label();
    let matched = a.label();
    let check_ov = a.label();
    let check_trans = a.label();
    let do_trans_ov = a.label();
    let done = a.label();

    a.load64(R8, RBP, i32::from(o) * 8);
    emit_unbox_object(a, R8, R9, slow);

    emit_probe_prop_ic(a, fb, matched, slow);

    a.bind(matched);
    a.load8(RDI, RSI, OFF_IC_KIND);
    a.load32(RAX, RSI, OFF_IC_SLOT);
    a.load64(RCX, RBP, i32::from(ra) * 8);

    a.cmp32_imm(RDI, i32::from(IC_TRANSITION_INLINE));
    a.jcc(Cond::Ne, check_trans);
    // Prototype objects (`PROTO_HOLDER`, header bit 15) must take the slow path to bump `shape_epoch`.
    a.load16(RDX, R9, 0);
    a.shr64_imm(RDX, 15);
    a.test32(RDX, RDX);
    a.jcc(Cond::Ne, slow);
    a.load32(RDX, RSI, OFF_IC_TO_SHAPE);
    a.store32(R9, OFF_SHAPE_ID as i32, RDX);
    emit_store_slot_with_wb(a, epilogue);
    a.jmp(done);

    a.bind(check_trans);
    a.cmp32_imm(RDI, i32::from(IC_TRANSITION_OVERFLOW));
    a.jcc(Cond::E, do_trans_ov);
    a.cmp32_imm(RDI, i32::from(IC_OWN_INLINE));
    a.jcc(Cond::Ne, check_ov);
    emit_store_slot_with_wb(a, epilogue);
    a.jmp(done);

    a.bind(check_ov);
    a.cmp32_imm(RDI, i32::from(IC_OWN_OVERFLOW));
    a.jcc(Cond::Ne, slow);
    a.load64(R8, R9, OFF_OVERFLOW as i32);
    a.mov64(R9, R8);
    a.shl64_imm(R9, 16);
    a.shr64_imm(R9, 16);
    emit_store_slot_with_wb(a, epilogue);
    a.jmp(done);

    a.bind(do_trans_ov);
    a.load16(RDX, R9, 0);
    a.shr64_imm(RDX, 15);
    a.test32(RDX, RDX);
    a.jcc(Cond::Ne, slow);
    a.load64(R11, R9, OFF_OVERFLOW as i32);
    emit_unbox_object(a, R11, RDX, slow);
    a.load32(R10, RDX, 4);
    a.cmp32(RAX, R10);
    a.jcc(Cond::Ae, slow);
    a.load32(R10, RSI, OFF_IC_TO_SHAPE);
    a.store32(R9, OFF_SHAPE_ID as i32, R10);
    a.mov64(R8, R11);
    a.mov64(R9, RDX);
    emit_store_slot_with_wb(a, epilogue);
    a.jmp(done);

    a.bind(slow);
    a.mov64(RDI, RBX);
    a.mov_imm32(RSI, pc as u32);
    a.mov_imm32(RDX, u32::from(o));
    a.mov_imm32(RCX, u32::from(name));
    a.mov_imm32(R8, u32::from(ra));
    a.mov_imm32(R9, u32::from(fb));
    emit_sync_fuel_and_call(a, offset_of!(JitHelpers, define_prop_slow), true, epilogue);

    a.bind(done);
}

fn emit_get_elem(a: &mut Asm, pc: usize, d: u8, o: u8, k: u8, fb: u16, epilogue: Label) {
    let slow = a.label();
    let check_str = a.label();
    let dense_probe = a.label();
    let dense_next = a.label();
    let dense_hit = a.label();
    let typed_hit = a.label();
    let str_probe = a.label();
    let str_next = a.label();
    let str_hit = a.label();
    let str_check_ov = a.label();
    let done = a.label();

    a.load64(R8, RBP, i32::from(o) * 8);
    a.load64(RCX, RBP, i32::from(k) * 8);
    emit_unbox_object(a, R8, R9, slow);

    // Fast path 1: non-negative Int32 index against 4-way dense element IC.
    emit_check_int32(a, RCX, check_str);
    a.cmp32_imm(RCX, 0);
    a.jcc(Cond::L, slow);
    a.mov32(RCX, RCX); // zero-extend non-negative index

    a.lea_mem(RSI, R14, i32::from(fb) * PROP_IC_SLOT_SIZE);
    a.load32(RDX, R9, OFF_SHAPE_ID as i32);
    a.mov_imm32(R11, IC_WAYS as u32);
    a.bind(dense_probe);
    a.load8(RDI, RSI, OFF_IC_KIND);
    a.test32(RDI, RDI);
    a.jcc(Cond::E, slow);
    a.load32(RAX, RSI, OFF_IC_SHAPE);
    a.cmp32(RDX, RAX);
    a.jcc(Cond::Ne, dense_next);
    a.cmp32_imm(RDI, i32::from(IC_ELEM_DENSE));
    a.jcc(Cond::E, dense_hit);
    a.cmp32_imm(RDI, i32::from(IC_ELEM_TYPED));
    a.jcc(Cond::E, typed_hit);
    a.bind(dense_next);
    a.sub32_imm(R11, 1);
    a.jcc(Cond::E, slow);
    a.add64_imm(RSI, PROP_IC_SIZE);
    a.jmp(dense_probe);

    a.bind(typed_hit);
    a.mov64(RDI, RBX);
    a.mov64(RSI, R8);
    a.mov32(RDX, RCX);
    a.load64(RAX, RBX, OFF_HELPERS);
    a.call_mem(RAX, offset_of!(JitHelpers, get_typed_elem) as i32);
    a.mov_imm64(RDX, T_HOLE);
    a.cmp64(RAX, RDX);
    a.jcc(Cond::E, slow);
    a.store64(RBP, i32::from(d) * 8, RAX);
    a.jmp(done);

    a.bind(dense_hit);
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

    // Fast path 2: String key with cached `(atom_id, (atom_epoch << 2) | 1)` in its shape word.
    a.bind(check_str);
    emit_unbox_string(a, RCX, R11, slow);
    a.load32(RDX, R11, OFF_SHAPE_ID as i32); // atom_id
    a.load32(RDI, R11, (OFF_SHAPE_ID + 4) as i32); // (atom_epoch << 2) | 1
    a.test32(RDI, RDI);
    a.jcc(Cond::E, slow);

    a.lea_mem(RSI, R14, i32::from(fb) * PROP_IC_SLOT_SIZE);
    a.load32(RCX, R9, OFF_SHAPE_ID as i32); // receiver shape
    a.mov_imm32(R11, IC_WAYS as u32);
    a.bind(str_probe);
    a.load8(R10, RSI, OFF_IC_KIND);
    a.test32(R10, R10);
    a.jcc(Cond::E, slow);
    a.load32(RAX, RSI, OFF_IC_SHAPE);
    a.cmp32(RCX, RAX);
    a.jcc(Cond::Ne, str_next);
    a.load32(RAX, RSI, OFF_IC_TO_SHAPE);
    a.cmp32(RDX, RAX);
    a.jcc(Cond::Ne, str_next);
    a.load32(RAX, RSI, OFF_IC_P1_SHAPE);
    a.cmp32(RDI, RAX);
    a.jcc(Cond::E, str_hit);
    a.bind(str_next);
    a.sub32_imm(R11, 1);
    a.jcc(Cond::E, slow);
    a.add64_imm(RSI, PROP_IC_SIZE);
    a.jmp(str_probe);

    a.bind(str_hit);
    a.load32(RAX, RSI, OFF_IC_SLOT);
    a.cmp32_imm(R10, i32::from(IC_KEYED_OWN_INLINE));
    a.jcc(Cond::Ne, str_check_ov);
    a.load64_sib8(RAX, R9, RAX, 16);
    a.store64(RBP, i32::from(d) * 8, RAX);
    a.jmp(done);

    a.bind(str_check_ov);
    a.cmp32_imm(R10, i32::from(IC_KEYED_OWN_OVERFLOW));
    a.jcc(Cond::Ne, slow);
    a.load64(RCX, R9, OFF_OVERFLOW as i32);
    a.shl64_imm(RCX, 16);
    a.shr64_imm(RCX, 16);
    a.load64_sib8(RAX, RCX, RAX, 16);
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
    let check_str = a.label();
    let dense_probe = a.label();
    let dense_next = a.label();
    let dense_hit = a.label();
    let typed_hit = a.label();
    let str_probe = a.label();
    let str_next = a.label();
    let str_hit = a.label();
    let str_set_ov = a.label();
    let done = a.label();

    a.load64(R8, RBP, i32::from(o) * 8);
    a.load64(RCX, RBP, i32::from(k) * 8);
    emit_unbox_object(a, R8, R9, slow);

    // Fast path 1: non-negative Int32 index against 4-way dense element IC.
    emit_check_int32(a, RCX, check_str);
    a.cmp32_imm(RCX, 0);
    a.jcc(Cond::L, slow);
    a.mov32(RCX, RCX); // zero-extend index

    a.lea_mem(RSI, R14, i32::from(fb) * PROP_IC_SLOT_SIZE);
    a.load32(RDX, R9, OFF_SHAPE_ID as i32);
    a.mov_imm32(R11, IC_WAYS as u32);
    a.bind(dense_probe);
    a.load8(RDI, RSI, OFF_IC_KIND);
    a.test32(RDI, RDI);
    a.jcc(Cond::E, slow);
    a.load32(RAX, RSI, OFF_IC_SHAPE);
    a.cmp32(RDX, RAX);
    a.jcc(Cond::Ne, dense_next);
    a.cmp32_imm(RDI, i32::from(IC_ELEM_DENSE));
    a.jcc(Cond::E, dense_hit);
    a.cmp32_imm(RDI, i32::from(IC_ELEM_TYPED));
    a.jcc(Cond::E, typed_hit);
    a.bind(dense_next);
    a.sub32_imm(R11, 1);
    a.jcc(Cond::E, slow);
    a.add64_imm(RSI, PROP_IC_SIZE);
    a.jmp(dense_probe);

    a.bind(typed_hit);
    a.mov64(RDI, RBX);
    a.mov64(RSI, R8);
    a.mov32(RDX, RCX);
    a.load64(RCX, RBP, i32::from(ra) * 8);
    a.load64(RAX, RBX, OFF_HELPERS);
    a.call_mem(RAX, offset_of!(JitHelpers, set_typed_elem) as i32);
    a.test32(RAX, RAX);
    a.jcc(Cond::Ne, slow);
    a.jmp(done);

    a.bind(dense_hit);
    a.mov32(RAX, RCX); // RAX = index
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

    // Slot index inside elements heap object is `index + 2`.
    a.add32_imm(RAX, 2);
    a.load64(RCX, RBP, i32::from(ra) * 8);
    emit_store_slot_with_wb(a, epilogue);
    a.jmp(done);

    // Fast path 2: String key overwriting an existing writable own data property.
    a.bind(check_str);
    emit_unbox_string(a, RCX, R11, slow);
    a.load32(RDX, R11, OFF_SHAPE_ID as i32); // atom_id
    a.load32(RDI, R11, (OFF_SHAPE_ID + 4) as i32); // (atom_epoch << 2) | 1
    a.test32(RDI, RDI);
    a.jcc(Cond::E, slow);

    a.lea_mem(RSI, R14, i32::from(fb) * PROP_IC_SLOT_SIZE);
    a.load32(RCX, R9, OFF_SHAPE_ID as i32); // receiver shape
    a.mov_imm32(R11, IC_WAYS as u32);
    a.bind(str_probe);
    a.load8(R10, RSI, OFF_IC_KIND);
    a.test32(R10, R10);
    a.jcc(Cond::E, slow);
    a.load32(RAX, RSI, OFF_IC_SHAPE);
    a.cmp32(RCX, RAX);
    a.jcc(Cond::Ne, str_next);
    a.load32(RAX, RSI, OFF_IC_TO_SHAPE);
    a.cmp32(RDX, RAX);
    a.jcc(Cond::Ne, str_next);
    a.load32(RAX, RSI, OFF_IC_P1_SHAPE);
    a.cmp32(RDI, RAX);
    a.jcc(Cond::E, str_hit);
    a.bind(str_next);
    a.sub32_imm(R11, 1);
    a.jcc(Cond::E, slow);
    a.add64_imm(RSI, PROP_IC_SIZE);
    a.jmp(str_probe);

    a.bind(str_hit);
    a.load8(RDX, RSI, OFF_IC_FLAGS);
    a.cmp32_imm(RDX, i32::from(IC_FLAG_WRITABLE));
    a.jcc(Cond::Ne, slow);
    a.load32(RAX, RSI, OFF_IC_SLOT);
    a.load64(RCX, RBP, i32::from(ra) * 8);
    a.cmp32_imm(R10, i32::from(IC_KEYED_OWN_INLINE));
    a.jcc(Cond::Ne, str_set_ov);
    emit_store_slot_with_wb(a, epilogue);
    a.jmp(done);

    a.bind(str_set_ov);
    a.cmp32_imm(R10, i32::from(IC_KEYED_OWN_OVERFLOW));
    a.jcc(Cond::Ne, slow);
    a.load64(R8, R9, OFF_OVERFLOW as i32);
    a.mov64(R9, R8);
    a.shl64_imm(R9, 16);
    a.shr64_imm(R9, 16);
    emit_store_slot_with_wb(a, epilogue);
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

fn emit_load_env(a: &mut Asm, d: u8, env: u8, depth: u8, slot: u16, epilogue: Label) {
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
    a.test32(RAX, RAX);
    a.jcc(Cond::Ne, epilogue);
    a.bind(done);
}

fn emit_store_env(a: &mut Asm, env: u8, depth: u8, slot: u16, ra: u8, epilogue: Label) {
    let slow = a.label();
    let done = a.label();
    emit_walk_env(a, env, depth, slow);
    a.load64(RCX, RBP, i32::from(ra) * 8);
    a.mov_imm32(RAX, 1 + u32::from(slot));
    emit_store_slot_with_wb(a, epilogue);
    a.jmp(done);

    a.bind(slow);
    a.mov64(RDI, RBX);
    a.mov_imm32(RSI, u32::from(env));
    a.mov_imm32(RDX, u32::from(depth));
    a.mov_imm32(RCX, u32::from(slot));
    a.mov_imm32(R8, u32::from(ra));
    a.load64(RAX, RBX, OFF_HELPERS);
    a.call_mem(RAX, offset_of!(JitHelpers, store_env) as i32);
    a.test32(RAX, RAX);
    a.jcc(Cond::Ne, epilogue);
    a.bind(done);
}
