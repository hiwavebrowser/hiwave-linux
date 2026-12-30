//! `extern "C"` slow-path trampolines bridged from JIT code to safe [`JitHost`] methods.
//!
//! Host callbacks invoked from JIT code may legitimately panic (e.g., Wasm host import panics
//! tested by `catch_unwind`). Unwinding across `extern "C"` boundaries aborts the process and
//! unwinding across raw JIT frames without unwind tables is undefined behavior; therefore every
//! trampoline that may invoke host or user JS code catches panics, stashes the payload in
//! `ctx.panic_slot`, exits the JIT cleanly with [`EXIT_PANIC`], and [`crate::execute`] resumes
//! unwinding on the Rust side.

use crate::{JitCtx, JitHelpers, JitHost, EXIT_INTERRUPTED, EXIT_PANIC, EXIT_THROW};
use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};

#[inline(always)]
fn sync_after_gc<H: JitHost>(ctx: &mut JitCtx, host: &H) {
    let (ns, ne) = host.jit_nursery_range();
    ctx.nursery_start = ns;
    ctx.nursery_end = ne;
}

#[cold]
fn stash_panic(ctx: &mut JitCtx, pc: u32, payload: Box<dyn Any + Send>) {
    if !ctx.panic_slot.is_null() {
        // SAFETY: `ctx.panic_slot` points to `execute()`'s stack-local `Option<Box<dyn Any + Send>>`.
        unsafe {
            let slot = &mut *ctx.panic_slot.cast::<Option<Box<dyn Any + Send>>>();
            if slot.is_none() {
                *slot = Some(payload);
            }
        }
    }
    ctx.exit_kind = EXIT_PANIC;
    ctx.exit_pc = pc;
}

#[inline(always)]
fn call_exit_trampoline<H: JitHost, F: FnOnce(&mut JitCtx, &H) -> u32>(
    ctx: *mut JitCtx,
    pc: u32,
    sync_gc: bool,
    f: F,
) -> u32 {
    // SAFETY: `ctx` and `ctx.host` are live for the duration of `execute`.
    let ctx = unsafe { &mut *ctx };
    let host = unsafe { &*(ctx.host.cast::<H>()) };
    match catch_unwind(AssertUnwindSafe(|| {
        let rc = f(ctx, host);
        if sync_gc {
            sync_after_gc(ctx, host);
        }
        if rc != 0 {
            ctx.exit_kind = rc;
            ctx.exit_pc = pc;
        }
        rc
    })) {
        Ok(rc) => rc,
        Err(payload) => {
            stash_panic(ctx, pc, payload);
            EXIT_PANIC
        }
    }
}

#[inline(always)]
fn call_private_status_trampoline<H: JitHost, F: FnOnce(&mut JitCtx, &H) -> u32>(
    ctx: *mut JitCtx,
    pc: u32,
    f: F,
) -> u32 {
    // SAFETY: `ctx` and `ctx.host` are live for the duration of `execute`.
    let ctx = unsafe { &mut *ctx };
    let host = unsafe { &*(ctx.host.cast::<H>()) };
    match catch_unwind(AssertUnwindSafe(|| {
        let rc = f(ctx, host);
        sync_after_gc(ctx, host);
        if rc >= 2 {
            ctx.exit_kind = if rc == 3 { EXIT_INTERRUPTED } else { EXIT_THROW };
            ctx.exit_pc = pc;
        }
        rc
    })) {
        Ok(rc) => rc,
        Err(payload) => {
            stash_panic(ctx, pc, payload);
            // Return status 3 (>= 2) so JIT reloads `ctx.exit_kind` (`EXIT_PANIC`) and exits cleanly.
            3
        }
    }
}

extern "C" fn h_refuel<H: JitHost>(ctx: *mut JitCtx, pc: u32) -> u32 {
    call_exit_trampoline::<H, _>(ctx, pc, false, |_, host| host.jit_refuel())
}

extern "C" fn h_exec_op<H: JitHost>(ctx: *mut JitCtx, pc: u32) -> u32 {
    call_exit_trampoline::<H, _>(ctx, pc, true, |ctx, host| {
        host.jit_exec_op(ctx.loaded_id, pc, ctx.frame_base, ctx.frame_top)
    })
}

extern "C" fn h_get_prop_slow<H: JitHost>(ctx: *mut JitCtx, pc: u32, d: u32, o: u32, name: u32, fb: u32) -> u32 {
    call_exit_trampoline::<H, _>(ctx, pc, true, |ctx, host| {
        host.jit_get_prop_slow(
            ctx.loaded_id,
            pc,
            ctx.frame_base,
            ctx.frame_top,
            d as u8,
            o as u8,
            name as u16,
            fb as u16,
        )
    })
}

extern "C" fn h_set_prop_slow<H: JitHost>(
    ctx: *mut JitCtx,
    pc: u32,
    o: u32,
    name: u32,
    a: u32,
    fb: u32,
    strict: u32,
) -> u32 {
    call_exit_trampoline::<H, _>(ctx, pc, true, |ctx, host| {
        host.jit_set_prop_slow(
            ctx.loaded_id,
            pc,
            ctx.frame_base,
            ctx.frame_top,
            o as u8,
            name as u16,
            a as u8,
            fb as u16,
            strict != 0,
        )
    })
}

extern "C" fn h_get_elem_slow<H: JitHost>(ctx: *mut JitCtx, pc: u32, d: u32, o: u32, k: u32, fb: u32) -> u32 {
    call_exit_trampoline::<H, _>(ctx, pc, true, |ctx, host| {
        host.jit_get_elem_slow(
            ctx.loaded_id,
            pc,
            ctx.frame_base,
            ctx.frame_top,
            d as u8,
            o as u8,
            k as u8,
            fb as u16,
        )
    })
}

extern "C" fn h_set_elem_slow<H: JitHost>(
    ctx: *mut JitCtx,
    pc: u32,
    o: u32,
    k: u32,
    a: u32,
    fb: u32,
    strict: u32,
) -> u32 {
    call_exit_trampoline::<H, _>(ctx, pc, true, |ctx, host| {
        host.jit_set_elem_slow(
            ctx.loaded_id,
            pc,
            ctx.frame_base,
            ctx.frame_top,
            o as u8,
            k as u8,
            a as u8,
            fb as u16,
            strict != 0,
        )
    })
}

extern "C" fn h_get_typed_elem<H: JitHost>(ctx: *mut JitCtx, obj_bits: u64, index: u32) -> u64 {
    // SAFETY: `ctx` and `ctx.host` are live for the duration of `execute`.
    let ctx = unsafe { &*ctx };
    let host = unsafe { &*(ctx.host.cast::<H>()) };
    host.jit_get_typed_elem(obj_bits, index)
}

extern "C" fn h_set_typed_elem<H: JitHost>(ctx: *mut JitCtx, obj_bits: u64, index: u32, val_bits: u64) -> u32 {
    // SAFETY: `ctx` and `ctx.host` are live for the duration of `execute`.
    let ctx = unsafe { &*ctx };
    let host = unsafe { &*(ctx.host.cast::<H>()) };
    host.jit_set_typed_elem(obj_bits, index, val_bits)
}

extern "C" fn h_load_global<H: JitHost>(ctx: *mut JitCtx, pc: u32, d: u32, name: u32, or_undef: u32) -> u32 {
    call_exit_trampoline::<H, _>(ctx, pc, true, |ctx, host| {
        host.jit_load_global(
            ctx.loaded_id,
            pc,
            ctx.frame_base,
            ctx.frame_top,
            d as u8,
            name as u16,
            or_undef != 0,
        )
    })
}

extern "C" fn h_store_global<H: JitHost>(ctx: *mut JitCtx, pc: u32, name: u32, a: u32, strict: u32) -> u32 {
    call_exit_trampoline::<H, _>(ctx, pc, true, |ctx, host| {
        host.jit_store_global(
            ctx.loaded_id,
            pc,
            ctx.frame_base,
            ctx.frame_top,
            name as u16,
            a as u8,
            strict != 0,
        )
    })
}

extern "C" fn h_load_env<H: JitHost>(ctx: *mut JitCtx, d: u32, env: u32, depth: u32, slot: u32) {
    // SAFETY: `ctx` and `ctx.host` are live for the duration of `execute`.
    let ctx = unsafe { &*ctx };
    let host = unsafe { &*(ctx.host.cast::<H>()) };
    host.jit_load_env(ctx.frame_base, d as u8, env as u8, depth as u8, slot as u16);
}

extern "C" fn h_store_env<H: JitHost>(ctx: *mut JitCtx, env: u32, depth: u32, slot: u32, a: u32) {
    // SAFETY: `ctx` and `ctx.host` are live for the duration of `execute`.
    let ctx = unsafe { &*ctx };
    let host = unsafe { &*(ctx.host.cast::<H>()) };
    host.jit_store_env(ctx.frame_base, env as u8, depth as u8, slot as u16, a as u8);
}

extern "C" fn h_call_op<H: JitHost>(ctx: *mut JitCtx, pc: u32, d_w: u32, argc_kind: u32, fb: u32, _unused: u32) -> u32 {
    let d = (d_w & 0xFF) as u8;
    let w = ((d_w >> 8) & 0xFF) as u8;
    let argc = (argc_kind & 0xFF) as u8;
    let kind = ((argc_kind >> 8) & 0xFF) as u8;
    call_exit_trampoline::<H, _>(ctx, pc, true, |ctx, host| {
        host.jit_call_op(ctx.loaded_id, pc, ctx.frame_base, ctx.frame_top, d, w, argc, fb as u16, kind)
    })
}

extern "C" fn h_call_getter<H: JitHost>(
    ctx: *mut JitCtx,
    pc: u32,
    d: u32,
    o: u32,
    getter_bits: u64,
) -> u32 {
    call_exit_trampoline::<H, _>(ctx, pc, true, |ctx, host| {
        host.jit_call_getter(ctx.loaded_id, pc, ctx.frame_base, ctx.frame_top, d as u8, o as u8, getter_bits)
    })
}

extern "C" fn h_call_setter<H: JitHost>(
    ctx: *mut JitCtx,
    pc: u32,
    o: u32,
    a: u32,
    setter_bits: u64,
) -> u32 {
    call_exit_trampoline::<H, _>(ctx, pc, true, |ctx, host| {
        host.jit_call_setter(ctx.loaded_id, pc, ctx.frame_base, ctx.frame_top, o as u8, a as u8, setter_bits)
    })
}

extern "C" fn h_define_prop_slow<H: JitHost>(
    ctx: *mut JitCtx,
    pc: u32,
    o: u32,
    name: u32,
    a: u32,
    fb: u32,
) -> u32 {
    call_exit_trampoline::<H, _>(ctx, pc, true, |ctx, host| {
        host.jit_define_prop_slow(
            ctx.loaded_id,
            pc,
            ctx.frame_base,
            ctx.frame_top,
            o as u8,
            name as u16,
            a as u8,
            fb as u16,
        )
    })
}

extern "C" fn h_new_object<H: JitHost>(ctx: *mut JitCtx, pc: u32, d: u32) -> u32 {
    call_exit_trampoline::<H, _>(ctx, pc, true, |ctx, host| {
        host.jit_new_object(ctx.frame_base, ctx.frame_top, d as u8)
    })
}

extern "C" fn h_new_array<H: JitHost>(ctx: *mut JitCtx, pc: u32, d: u32) -> u32 {
    call_exit_trampoline::<H, _>(ctx, pc, true, |ctx, host| {
        host.jit_new_array(ctx.frame_base, ctx.frame_top, d as u8)
    })
}

extern "C" fn h_catch_throw<H: JitHost>(ctx: *mut JitCtx) -> u64 {
    // SAFETY: `ctx` and `ctx.host` are live for the duration of `execute`.
    let ctx = unsafe { &mut *ctx };
    let host = unsafe { &*(ctx.host.cast::<H>()) };
    let target_plus_one = host.jit_catch_throw(ctx.loaded_id, ctx.exit_pc, ctx.frame_base, ctx.frame_top);
    sync_after_gc(ctx, host);
    if target_plus_one != 0 {
        ctx.exit_kind = 0;
    }
    target_plus_one
}

extern "C" fn h_load_const_atom<H: JitHost>(ctx: *mut JitCtx, k: u32) -> u64 {
    // SAFETY: `ctx` and `ctx.host` are live for the duration of `execute`.
    let ctx = unsafe { &*ctx };
    let host = unsafe { &*(ctx.host.cast::<H>()) };
    host.jit_load_const_atom(ctx.loaded_id, k as u16)
}

extern "C" fn h_write_barrier<H: JitHost>(ctx: *mut JitCtx, obj_bits: u64, slot: u32, val_bits: u64) {
    // SAFETY: `ctx` and `ctx.host` are live for the duration of `execute`.
    let ctx = unsafe { &*ctx };
    let host = unsafe { &*(ctx.host.cast::<H>()) };
    host.jit_write_barrier(obj_bits, slot, val_bits);
}

extern "C" fn h_truthy<H: JitHost>(ctx: *mut JitCtx, val_bits: u64) -> u32 {
    // SAFETY: `ctx` and `ctx.host` are live for the duration of `execute`.
    let ctx = unsafe { &*ctx };
    let host = unsafe { &*(ctx.host.cast::<H>()) };
    u32::from(host.jit_truthy(val_bits))
}

extern "C" fn h_cmp_slow<H: JitHost>(ctx: *mut JitCtx, pc: u32) -> u32 {
    call_private_status_trampoline::<H, _>(ctx, pc, |ctx, host| {
        host.jit_cmp_slow(ctx.loaded_id, pc, ctx.frame_base, ctx.frame_top)
    })
}

extern "C" fn h_for_in_next<H: JitHost>(ctx: *mut JitCtx, pc: u32, d: u32, a: u32) -> u32 {
    call_private_status_trampoline::<H, _>(ctx, pc, |ctx, host| {
        host.jit_for_in_next(ctx.loaded_id, pc, ctx.frame_base, ctx.frame_top, d as u8, a as u8)
    })
}

extern "C" fn h_iterator_step<H: JitHost>(ctx: *mut JitCtx, pc: u32, d: u32, i: u32, n: u32) -> u32 {
    call_private_status_trampoline::<H, _>(ctx, pc, |ctx, host| {
        host.jit_iterator_step(ctx.loaded_id, pc, ctx.frame_base, ctx.frame_top, d as u8, i as u8, n as u8)
    })
}

pub(crate) fn make_helpers<H: JitHost>() -> JitHelpers {
    JitHelpers {
        refuel: h_refuel::<H>,
        exec_op: h_exec_op::<H>,
        get_prop_slow: h_get_prop_slow::<H>,
        set_prop_slow: h_set_prop_slow::<H>,
        get_elem_slow: h_get_elem_slow::<H>,
        set_elem_slow: h_set_elem_slow::<H>,
        get_typed_elem: h_get_typed_elem::<H>,
        set_typed_elem: h_set_typed_elem::<H>,
        load_global: h_load_global::<H>,
        store_global: h_store_global::<H>,
        load_env: h_load_env::<H>,
        store_env: h_store_env::<H>,
        call_op: h_call_op::<H>,
        call_getter: h_call_getter::<H>,
        call_setter: h_call_setter::<H>,
        define_prop_slow: h_define_prop_slow::<H>,
        new_object: h_new_object::<H>,
        new_array: h_new_array::<H>,
        catch_throw: h_catch_throw::<H>,
        load_const_atom: h_load_const_atom::<H>,
        write_barrier: h_write_barrier::<H>,
        truthy: h_truthy::<H>,
        cmp_slow: h_cmp_slow::<H>,
        for_in_next: h_for_in_next::<H>,
        iterator_step: h_iterator_step::<H>,
    }
}
