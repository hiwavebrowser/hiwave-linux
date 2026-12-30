//! Differential verification of the guarded TypedArray element IC (`IC_ELEM_TYPED`).
//!
//! Every scenario runs 5 ways on fresh `HeapStore` VMs:
//! 1. Original generic path (`set_typed_elem_ic_enabled(false)`) + Interpreter
//! 2. Original generic path (`set_typed_elem_ic_enabled(false)`) + JIT
//! 3. Optimized `IC_ELEM_TYPED` + Interpreter
//! 4. Optimized `IC_ELEM_TYPED` + JIT
//! 5. Optimized `IC_ELEM_TYPED` + JIT + GC stress (`stress = 31`)
//!
//! Also verifies externally `BORROWED` spans (`BorrowedSpan` / `BorrowedGuard`) and
//! measures generic slow-path dispatch counts (`get_elem_slow` / `set_elem_slow`)
//! before and after enabling `IC_ELEM_TYPED`.

use sg_bytecode::{compile, compile_script};
use sg_store::{BorrowedSpan, HeapStore};
use sg_vm::{set_typed_elem_ic_enabled, Attrs, ElemDispatchCounts, Halt, Vm};

struct TypedIcGuard(bool);

impl TypedIcGuard {
    fn set(enabled: bool) -> Self {
        Self(set_typed_elem_ic_enabled(enabled))
    }
}

impl Drop for TypedIcGuard {
    fn drop(&mut self) {
        set_typed_elem_ic_enabled(self.0);
    }
}

fn run_mode(source: &str, typed_ic: bool, jit: bool, gc_stress: u32) -> (Vec<String>, Result<(), String>, ElemDispatchCounts) {
    let _guard = TypedIcGuard::set(typed_ic);
    let main = compile(source, 1 << 20).expect("program compiles");
    let vm = Vm::new(HeapStore::new(1 << 16, gc_stress)).expect("vm");
    vm.set_jit_enabled(jit);
    sg_builtins::install(&vm).expect("builtins");
    let id = vm.load(&main).expect("verifies");
    let end = match vm.run(id) {
        Ok(_) => Ok(()),
        Err(Halt::Throw) => Err(vm.thrown_name().unwrap_or_else(|| "Uncaught".into())),
        Err(Halt::Interrupted) => Err("Interrupted".into()),
        Err(Halt::Unsupported(m)) => Err(format!("Unsupported:{m}")),
    };
    (vm.output(), end, vm.elem_dispatch_counts())
}

fn assert_5way(name: &str, source: &str) {
    let (ref_interp_out, ref_interp_end, _) = run_mode(source, false, false, 0);
    let (ref_jit_out, ref_jit_end, _) = run_mode(source, false, true, 0);
    let (ic_interp_out, ic_interp_end, _) = run_mode(source, true, false, 0);
    let (ic_jit_out, ic_jit_end, _) = run_mode(source, true, true, 0);
    let (ic_stress_out, ic_stress_end, _) = run_mode(source, true, true, 31);

    assert_eq!(
        (&ref_jit_out, &ref_jit_end),
        (&ref_interp_out, &ref_interp_end),
        "generic JIT diverged from generic interp on `{name}`"
    );
    assert_eq!(
        (&ic_interp_out, &ic_interp_end),
        (&ref_interp_out, &ref_interp_end),
        "IC interp diverged from generic reference on `{name}`"
    );
    assert_eq!(
        (&ic_jit_out, &ic_jit_end),
        (&ref_interp_out, &ref_interp_end),
        "IC JIT diverged from generic reference on `{name}`"
    );
    assert_eq!(
        (&ic_stress_out, &ic_stress_end),
        (&ref_interp_out, &ref_interp_end),
        "IC JIT+GC-stress diverged from generic reference on `{name}`"
    );
}

#[test]
fn typed_array_ic_all_numeric_types_conversions_and_nan_negzero() {
    assert_5way(
        "all_numeric_types_conversions",
        r#"
        function exerciseTypes(round) {
            var i8 = new Int8Array(12);
            var u8 = new Uint8Array(12);
            var u8c = new Uint8ClampedArray(12);
            var i16 = new Int16Array(12);
            var u16 = new Uint16Array(12);
            var i32 = new Int32Array(12);
            var u32 = new Uint32Array(12);
            var f16 = new Float16Array(12);
            var f32 = new Float32Array(12);
            var f64 = new Float64Array(12);
            var bi64 = new BigInt64Array(4);
            var bu64 = new BigUint64Array(4);

            var inputs = [
                0, -0, 1, -1, 127, 128, 255, 256,
                -32769, 65536, 2147483648, 4294967295
            ];
            for (var i = 0; i < inputs.length; i++) {
                var v = inputs[i];
                i8[i] = v;
                u8[i] = v;
                u8c[i] = v;
                i16[i] = v;
                u16[i] = v;
                i32[i] = v;
                u32[i] = v;
                f16[i] = v;
                f32[i] = v;
                f64[i] = v;
            }

            // Clamped round-to-even, NaN, Infinity, bool/null/undefined/string conversions.
            var clampVals = [-100, -0.5, 0.5, 1.5, 2.5, 3.5, 254.5, 255.5, NaN, Infinity, -Infinity, undefined];
            var clampOut = [];
            for (var i = 0; i < clampVals.length; i++) {
                u8c[i] = clampVals[i];
                clampOut.push(u8c[i]);
            }

            // Primitive non-number writes (bool, null, undefined, string).
            var prims = [true, false, null, undefined, "42", "-7", "0x10", ""];
            var primOut = [];
            for (var i = 0; i < prims.length; i++) {
                i32[i] = prims[i];
                f64[i] = prims[i];
                primOut.push(i32[i], Number.isNaN(f64[i]) ? "NaN" : f64[i]);
            }

            // Negative zero and non-canonical NaN payload canonicalization.
            var rawBuf = new ArrayBuffer(16);
            var rawU32 = new Uint32Array(rawBuf);
            var rawU16 = new Uint16Array(rawBuf);
            var aliasF32 = new Float32Array(rawBuf);
            var aliasF64 = new Float64Array(rawBuf);
            var aliasF16 = new Float16Array(rawBuf);

            // Signaling/payload NaNs in F64, F32, F16.
            rawU32[0] = 0x12345678;
            rawU32[1] = 0xFFF80001;
            var rF64 = aliasF64[0];
            rawU32[2] = 0x7FC01234;
            var rF32 = aliasF32[2];
            rawU16[6] = 0x7E55;
            var rF16 = aliasF16[6];

            f16[0] = -0;
            f32[0] = -0;
            f64[0] = -0;

            // BigInt TypedArrays stay on generic path.
            bi64[0] = -1n;
            bi64[1] = 9007199254740993n;
            bu64[0] = -1n;
            bu64[1] = 42n;

            if (round === 0 || round === 8 || round === 15) {
                var row = [];
                for (var i = 0; i < 12; i++) {
                    row.push(i8[i], u8[i], i16[i], u16[i], u32[i]);
                }
                print(
                    round,
                    row.join(","),
                    clampOut.join(","),
                    primOut.join(","),
                    Number.isNaN(rF64), Number.isNaN(rF32), Number.isNaN(rF16),
                    Object.is(f16[0], -0), Object.is(f32[0], -0), Object.is(f64[0], -0),
                    String(bi64[0]), String(bi64[1]), String(bu64[0]), String(bu64[1])
                );
            }
        }
        // Cross JIT tier-up threshold cleanly.
        for (var r = 0; r < 16; r++) exerciseTypes(r);
        "#,
    );
}

#[test]
fn typed_array_ic_noncanonical_keys_oob_prototypes_and_shapes() {
    assert_5way(
        "noncanonical_oob_proto_shapes",
        r#"
        "use strict";
        var getterHits = 0;
        var setterHits = 0;
        Object.defineProperty(Object.prototype, 5, {
            get() { getterHits++; return 555; },
            set(v) { setterHits++; },
            configurable: true
        });
        Object.prototype[10] = 999;
        Object.prototype["01"] = "leading_zero_proto";
        Object.prototype["-0"] = "neg_zero_proto";
        Object.prototype["1.5"] = "frac_proto";
        Uint8Array.prototype[6] = 666;

        class SubF64 extends Float64Array {}

        function readAt(ta, k) { return ta[k]; }
        function writeAtStrict(ta, k, v) { ta[k] = v; }

        var ta = new Uint8Array([10, 20, 30, 40]);
        var sub = new SubF64([1.25, -2.5, 3.75]);

        // Warm up IC then probe OOB, noncanonical, prototype, and dictionary shapes.
        var out = [];
        for (var r = 0; r < 16; r++) {
            if (r === 10) {
                // Mutate shape (inline properties -> overflow -> delete to dictionary).
                ta.a = 1; ta.b = 2; ta.c = 3; ta.d = 4; ta.e = 5;
                delete ta.b;
            }
            var v0 = readAt(ta, 0);
            var v5 = readAt(ta, 5);
            var v6 = readAt(ta, 6);
            var v10 = readAt(ta, 10);
            var vNeg = readAt(ta, -1);
            var vNegZero = readAt(ta, -0);
            var vFrac = readAt(ta, 1.5);
            var vNaN = readAt(ta, NaN);
            var vInf = readAt(ta, Infinity);
            var vStr01 = readAt(ta, "01");
            var vStrNeg0 = readAt(ta, "-0");
            var vStrFrac = readAt(ta, "1.5");
            var s1 = readAt(sub, 1);
            var s5 = readAt(sub, 5);

            // Strict OOB writes must be silent no-ops and NOT trigger prototype setter.
            writeAtStrict(ta, 5, 123);
            writeAtStrict(ta, 10, 456);
            writeAtStrict(ta, -1, 789);
            writeAtStrict(ta, 1.5, 111);
            writeAtStrict(ta, 0, (10 + r) & 255);
            writeAtStrict(sub, 5, 99.5);
            writeAtStrict(sub, 0, 1.25 + r);

            if (r === 0 || r === 9 || r === 15) {
                out.push([
                    r, v0, v5, v6, v10, vNeg, vNegZero, vFrac, vNaN, vInf,
                    vStr01, vStrNeg0, vStrFrac, s1, s5, ta[0], sub[0],
                    getterHits, setterHits
                ].join("|"));
            }
        }
        delete Object.prototype[5];
        delete Object.prototype[10];
        delete Object.prototype["01"];
        delete Object.prototype["-0"];
        delete Object.prototype["1.5"];
        delete Uint8Array.prototype[6];
        print(out.join("\n"));
        "#,
    );
}

#[test]
fn typed_array_ic_detach_resize_subarray_and_shared_buffer() {
    assert_5way(
        "detach_resize_subarray_sab",
        r#"
        "use strict";
        function getI(a, i) { return a[i]; }
        function setI(a, i, v) { a[i] = v; }

        // 1. Subarray with non-zero byteOffset (inline small buffer AND large external block).
        var smallBuf = new ArrayBuffer(64);
        var smallSub = new Int32Array(smallBuf, 16, 8);
        var bigBuf = new ArrayBuffer(16384);
        var bigSub = new Float64Array(bigBuf, 128, 64);

        for (var r = 0; r < 20; r++) {
            for (var i = 0; i < 8; i++) {
                setI(smallSub, i, r * 10 + i);
                setI(bigSub, i, r * 0.5 + i);
            }
        }
        print("sub:", getI(smallSub, 3), getI(smallSub, 8), getI(bigSub, 7), getI(bigSub, 64));

        // 2. Detachment mid-loop via ArrayBuffer.prototype.transfer().
        var dBuf = new ArrayBuffer(32);
        var dView = new Int32Array(dBuf);
        for (var i = 0; i < 8; i++) dView[i] = i + 100;
        var detachLog = [];
        for (var r = 0; r < 16; r++) {
            if (r === 12) dBuf.transfer();
            setI(dView, 2, 999 + r);
            detachLog.push(getI(dView, 2));
        }
        print("detach:", detachLog.join(","));

        // 3. Resizable ArrayBuffer: fixed-length vs length-tracking views.
        var rab = new ArrayBuffer(32, { maxByteLength: 64 });
        var fixed = new Int32Array(rab, 8, 4); // bytes 8..24
        var track = new Int32Array(rab, 8);    // tracks rab.byteLength
        for (var r = 0; r < 16; r++) {
            setI(fixed, 3, r + 1);
            setI(track, 3, r + 10);
        }
        var rBefore = [getI(fixed, 0), getI(fixed, 3), getI(track, 3), getI(track, 6)];
        // Shrink below fixed view's end (byteLength = 16 -> only 2 ints from offset 8).
        rab.resize(16);
        setI(fixed, 0, 777); // fixed view is out-of-bounds -> must be no-op!
        setI(track, 1, 888); // tracking view has length 2 -> in-bounds!
        var rShrunk = [getI(fixed, 0), getI(fixed, 1), getI(track, 0), getI(track, 1), getI(track, 2)];
        // Regrow to 48 bytes -> fixed view becomes valid again, tracking view grows to 10 ints!
        rab.resize(48);
        setI(fixed, 0, 333);
        setI(track, 8, 444);
        var rGrown = [getI(fixed, 0), getI(fixed, 3), getI(track, 1), getI(track, 8), getI(track, 10)];
        print("rab:", rBefore.join(","), "|", rShrunk.join(","), "|", rGrown.join(","));

        // 4. SharedArrayBuffer (fixed and growable).
        if (typeof SharedArrayBuffer === "function") {
            var sab = new SharedArrayBuffer(16, { maxByteLength: 48 });
            var sTrack = new Int32Array(sab);
            for (var r = 0; r < 16; r++) {
                setI(sTrack, 0, r * 3);
                setI(sTrack, 3, r * 5);
            }
            var sBefore = [getI(sTrack, 0), getI(sTrack, 3), getI(sTrack, 5)];
            sab.grow(32);
            setI(sTrack, 5, 12345);
            var sAfter = [getI(sTrack, 0), getI(sTrack, 5), getI(sTrack, 8)];
            print("sab:", sBefore.join(","), "|", sAfter.join(","));
        }
        "#,
    );
}

#[test]
fn typed_array_ic_side_effects_exceptions_gc_and_polymorphism() {
    assert_5way(
        "side_effects_exceptions_gc_poly",
        r#"
        "use strict";
        function setElem(ta, idx, val) { ta[idx] = val; }
        function getElem(ta, idx) { return ta[idx]; }

        // 1. valueOf() side effects and detaching buffer during SetElem (even OOB/detached).
        var log = [];
        var buf = new ArrayBuffer(16);
        var ta = new Int32Array(buf);
        for (var r = 0; r < 16; r++) {
            setElem(ta, 0, r);
            getElem(ta, 0);
        }
        // valueOf detaches buffer mid-write; write must not crash and must not store after detach.
        setElem(ta, 1, {
            valueOf() {
                log.push("detach_in_valueOf");
                buf.transfer();
                return 42;
            }
        });
        log.push("after_detach_read=" + getElem(ta, 1));
        // Even on an already-detached buffer or OOB index, ToNumber(val) MUST still run!
        setElem(ta, 100, {
            valueOf() {
                log.push("oob_detached_valueOf");
                return 99;
            }
        });

        // 2. Symbol and BigInt writes MUST throw TypeError even OOB/detached (and catch cleanly in JIT).
        var ta2 = new Float64Array(4);
        for (var r = 0; r < 16; r++) setElem(ta2, 0, r * 1.5);
        for (var test of [
            [ta2, 0, Symbol("s")],
            [ta2, 99, Symbol("oob")],
            [ta2, 0, 1n],
            [ta2, 99, 2n],
            [ta, 0, Symbol("detached")],
        ]) {
            try {
                setElem(test[0], test[1], test[2]);
                log.push("no_throw");
            } catch (e) {
                log.push(e.name);
            }
        }

        // 3. Polymorphic 5-way site (4 TypedArray classes + dense plain Array) + GC pressure on inline Bytes.
        var poly = [
            new Float64Array([1.5, 2.5, 3.5, 4.5]),
            new Int32Array([10, -20, 30, -40]),
            new Uint8Array([1, 2, 3, 4]),
            new Uint8ClampedArray([250, 255, 0, 128]),
            [100, 200, 300, 400],
        ];
        var sum = 0;
        var junk = [];
        for (var r = 0; r < 32; r++) {
            for (var p = 0; p < poly.length; p++) {
                var target = poly[p];
                var v = getElem(target, r & 3);
                setElem(target, r & 3, v + 1);
                sum += getElem(target, r & 3);
            }
            // Allocate nursery garbage between TypedArray accesses to move inline Bytes objects.
            junk.push({ x: r, y: "s" + r });
            if (junk.length > 16) junk.length = 0;
        }
        print(log.join(","), "poly_sum=" + sum);
        "#,
    );
}

#[test]
fn typed_array_ic_borrowed_bytes_fallback_and_detach() {
    for jit in [false, true] {
        let _guard = TypedIcGuard::set(true);
        let vm = Vm::new(HeapStore::new(1 << 16, 0)).expect("vm");
        vm.set_jit_enabled(jit);
        sg_builtins::install(&vm).expect("builtins");

        let mut backing = vec![10u8, 20, 30, 40, 50, 60, 70, 80];
        let (span, guard) = unsafe { BorrowedSpan::new(backing.as_mut_ptr(), backing.len()) };

        let setup = compile(
            r#"
            globalThis.readLoop = function(ta) {
                var s = 0;
                for (var i = 0; i < 4; i++) s += ta[i];
                return s;
            };
            globalThis.writeLoop = function(ta, base) {
                for (var i = 0; i < 4; i++) ta[i] = base + i;
            };
            // Warm up readLoop / writeLoop with an ordinary Uint8Array so IC_ELEM_TYPED is populated!
            var normal = new Uint8Array([1, 2, 3, 4]);
            for (var r = 0; r < 20; r++) {
                globalThis.writeLoop(normal, r);
                globalThis.readLoop(normal);
            }
            "#,
            1 << 20,
        )
        .expect("compiles");
        let setup_id = vm.load(&setup).expect("loads");
        vm.run(setup_id).expect("setup runs");

        // Install a Uint8Array backed by the borrowed span onto globalThis.borrowed.
        let install_borrowed = compile(
            r#"
            globalThis.makeView = function(ab) { return new Uint8Array(ab); };
            "#,
            1 << 20,
        )
        .expect("compiles");
        let id2 = vm.load(&install_borrowed).expect("loads");
        vm.run(id2).expect("runs");

        // Create ArrayBuffer backed by BorrowedSpan and expose it as `globalThis.borrowedAb`.
        let ab = vm
            .run(vm.load(&compile_script("new ArrayBuffer(0)", 1 << 20).expect("compiles")).expect("loads"))
            .expect("ab");
        {
            let cx = vm.scope();
            let ab_local = cx.root_value(ab).expect("root ab");
            let bytes = HeapStore::borrow_bytes(&cx, span).expect("borrowed bytes");
            cx.set_slot(ab_local, 0, bytes);
            let global = cx.at(sg_vm::intrinsic::GLOBAL);
            cx.define(global, cx.key("borrowedAb").expect("key"), ab_local, Attrs::DATA).expect("define borrowedAb");
        }
        let make_ab_script = compile(
            r#"
            globalThis.borrowedTa = globalThis.makeView(globalThis.borrowedAb);
            var s1 = globalThis.readLoop(globalThis.borrowedTa);
            globalThis.writeLoop(globalThis.borrowedTa, 100);
            var s2 = globalThis.readLoop(globalThis.borrowedTa);
            print("live:", s1, s2);
            "#,
            1 << 20,
        )
        .expect("compiles");
        let id3 = vm.load(&make_ab_script).expect("loads");
        vm.run(id3).expect("live borrowed runs");
        assert_eq!(&backing[..4], &[100, 101, 102, 103], "borrowed writes reached Rust backing (jit={jit})");

        // Detach guard -> subsequent reads MUST return undefined and writes MUST be no-ops without touching backing!
        guard.detach();
        let after_detach = compile(
            r#"
            globalThis.writeLoop(globalThis.borrowedTa, 200);
            print("detached:", globalThis.borrowedTa[0], globalThis.borrowedTa[1], globalThis.readLoop(globalThis.borrowedTa));
            "#,
            1 << 20,
        )
        .expect("compiles");
        let id4 = vm.load(&after_detach).expect("loads");
        vm.run(id4).expect("detached borrowed runs");
        assert_eq!(&backing[..4], &[100, 101, 102, 103], "detached borrowed write must not mutate backing (jit={jit})");
        assert_eq!(
            vm.output(),
            vec!["live: 100 406".to_string(), "detached: undefined undefined NaN".to_string()],
            "borrowed span output mismatch (jit={jit})"
        );
    }
}

#[test]
fn typed_array_ic_eliminates_generic_slow_dispatches() {
    let fixture = include_str!("../../../tools/sg-bench/fixtures/typed_array_elem.js");
    let setup_src = format!("{fixture}\nglobalThis.__bench = new Benchmark();\n");
    let iter_src = "print(globalThis.__bench.runIteration());";

    for jit in [false, true] {
        let measure = |typed_ic: bool| -> (Vec<String>, ElemDispatchCounts, ElemDispatchCounts) {
            let _guard = TypedIcGuard::set(typed_ic);
            let vm = Vm::new(HeapStore::new(1 << 16, 0)).expect("vm");
            vm.set_jit_enabled(jit);
            sg_builtins::install(&vm).expect("builtins");
            let setup_id = vm.load(&compile(&setup_src, 1 << 20).expect("setup compiles")).expect("load");
            vm.run(setup_id).expect("setup runs");
            let iter_id = vm.load(&compile(iter_src, 1 << 20).expect("iter compiles")).expect("load");
            // Warmup iteration (populates JIT ICs when jit=true).
            vm.run(iter_id).expect("warmup iter runs");
            let total_with_warmup = vm.elem_dispatch_counts();
            // Steady-state iteration.
            vm.reset_elem_dispatch_counts();
            vm.run(iter_id).expect("steady iter runs");
            let steady = vm.elem_dispatch_counts();
            (vm.output(), total_with_warmup, steady)
        };

        let (out_off, warm_off, steady_off) = measure(false);
        let (out_on, warm_on, steady_on) = measure(true);
        assert_eq!(out_on, out_off, "fixture checksum diverged (jit={jit})");

        let steady_total_off = steady_off.get_elem_slow + steady_off.set_elem_slow;
        let steady_total_on = steady_on.get_elem_slow + steady_on.set_elem_slow;
        eprintln!(
            "[typed_array_elem jit={jit}] warmup+setup: OFF (get={}, set={}) -> ON (get={}, set={}) | steady 1-iter: OFF (get={}, set={}, total={}) -> ON (get={}, set={}, total={})",
            warm_off.get_elem_slow,
            warm_off.set_elem_slow,
            warm_on.get_elem_slow,
            warm_on.set_elem_slow,
            steady_off.get_elem_slow,
            steady_off.set_elem_slow,
            steady_total_off,
            steady_on.get_elem_slow,
            steady_on.set_elem_slow,
            steady_total_on,
        );
        assert!(
            steady_total_off > 1_000_000,
            "expected >1M steady generic dispatches without TypedArray IC (jit={jit}), got {steady_total_off}"
        );
        if !jit {
            assert_eq!(
                steady_total_on, 0,
                "expected 0 steady-state generic dispatches with TypedArray IC in interpreter, got {steady_total_on}"
            );
        } else {
            // `sumPoly` intentionally exercises 5 distinct receiver shapes across a 4-way PropIcSlot,
            // leaving only ~20 polymorphic rotation misses out of 1.46M accesses (>99.998% eliminated).
            assert!(
                steady_total_on <= 32,
                "expected <=32 steady-state generic dispatches with TypedArray IC in JIT, got {steady_total_on}"
            );
        }
    }
}

#[test]
fn typed_array_ic_populates_chained_aliased_dest_reg_get_elem() {
    // Regression test for `jit_get_elem_slow` writing `r[d]` before planning the IC when `d == o`
    // (chained `matrix[i][j]` indexing of TypedArrays inside an Array, as in Speedometer Perf-Dashboard).
    let src = r#"
        var matrix = new Array(64);
        for (var i = 0; i < 64; i++) {
            var row = new Float32Array(32);
            for (var j = 0; j < 32; j++) row[j] = (i + j) * 0.5;
            matrix[i] = row;
        }
        function scanChained(m) {
            var s = 0;
            for (var i = 0; i < 64; i++) {
                for (var j = 0; j < 32; j++) {
                    s += m[i][j];
                }
            }
            return s;
        }
        globalThis.__scanChained = scanChained;
        globalThis.__matrix = matrix;
    "#;
    let iter = "print(globalThis.__scanChained(globalThis.__matrix));";

    let _guard = TypedIcGuard::set(true);
    let vm = Vm::new(HeapStore::new(1 << 16, 0)).expect("vm");
    vm.set_jit_enabled(true);
    sg_builtins::install(&vm).expect("builtins");
    let setup_id = vm.load(&compile(src, 1 << 20).expect("compiles")).expect("loads");
    vm.run(setup_id).expect("setup runs");
    let iter_id = vm.load(&compile(iter, 1 << 20).expect("compiles")).expect("loads");
    // Run enough iterations to tier up to JIT and warm ICs.
    for _ in 0..12 {
        vm.run(iter_id).expect("warmup runs");
    }
    vm.reset_elem_dispatch_counts();
    vm.run(iter_id).expect("steady runs");
    let steady = vm.elem_dispatch_counts();
    assert_eq!(
        steady.get_elem_slow + steady.set_elem_slow,
        0,
        "chained m[i][j] TypedArray access must hit IC_ELEM_TYPED in steady state, got {steady:?}"
    );
}
