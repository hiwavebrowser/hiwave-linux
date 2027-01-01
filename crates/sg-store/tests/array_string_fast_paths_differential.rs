//! Differential tests (interpreter vs JIT vs GC-stress) for Phase 2 fast paths:
//! - Cached clean-prototype Array append (`a[i] = v`), `Array.prototype.push`, and `Array.prototype.pop`
//! - Primitive `String` property inline cache (`IC_STRING_PROTO_DATA` / `IC_STRING_LENGTH`)

use sg_bytecode::compile;
use sg_store::HeapStore;
use sg_vm::{Halt, Vm};

fn run_mode(source: &str, jit: bool, gc_stress: u32) -> (Vec<String>, Result<(), String>) {
    let main = compile(source, 1 << 20).expect("compile");
    let vm = Vm::new(HeapStore::new(1 << 16, gc_stress)).expect("vm");
    vm.set_jit_enabled(jit);
    sg_builtins::install(&vm).expect("builtins");
    let id = vm.load(&main).expect("load");
    let end = match vm.run(id) {
        Ok(_) => Ok(()),
        Err(Halt::Throw) => Err(vm.thrown_name().unwrap_or_else(|| "Uncaught".into())),
        Err(Halt::Interrupted) => Err("Interrupted".into()),
        Err(Halt::Unsupported(m)) => Err(format!("Unsupported:{m}")),
    };
    (vm.output(), end)
}

fn assert_same(source: &str) {
    let interp = run_mode(source, false, 0);
    assert!(interp.1.is_ok(), "unexpected error: {:?}", interp);
    let interp_gc = run_mode(source, false, 31);
    let jit = run_mode(source, true, 0);
    let jit_gc = run_mode(source, true, 31);
    assert_eq!(interp, interp_gc, "interpreter vs interpreter+GC-stress mismatch:\n{source}");
    assert_eq!(interp, jit, "interpreter vs JIT mismatch:\n{source}");
    assert_eq!(interp, jit_gc, "interpreter vs JIT+GC-stress mismatch:\n{source}");
}

#[test]
fn array_append_push_pop_hot_and_gc_stress() {
    assert_same(
        r#"
        function run(n) {
            var a = [];
            for (var i = 0; i < n; i++) a[i] = i * 2 + 1;
            var sum = 0;
            for (var i = 0; i < n; i++) sum += a[i];
            var b = [];
            for (var i = 0; i < n; i++) {
                var len = b.push({ v: i });
                if (len !== i + 1) throw new Error("bad push len");
            }
            var popped = 0;
            for (var i = n - 1; i >= 0; i--) {
                var x = b.pop();
                if (x.v !== i) throw new Error("bad pop " + x.v + " vs " + i);
                popped += x.v;
            }
            var emptyPop = b.pop();
            return sum + "|" + popped + "|" + b.length + "|" + String(emptyPop);
        }
        var out = [];
        for (var k = 0; k < 25; k++) out.push(run(120));
        print(out[0] + "::" + out[24]);
        "#,
    );
}

#[test]
fn array_append_push_invalidates_on_array_and_object_prototype_mutations() {
    assert_same(
        r#"
        function appendLoop(arr, start, end) {
            for (var i = start; i < end; i++) arr[i] = i + 10;
            return arr.length;
        }
        function pushLoop(arr, n) {
            for (var i = 0; i < n; i++) arr.push(i + 100);
            return arr.length;
        }
        var log = "";
        function note(s) { log += (log.length ? "," : "") + s; }
        // Warm both functions past JIT threshold.
        for (var w = 0; w < 30; w++) {
            appendLoop([], 0, 8);
            pushLoop([], 8);
        }
        // Install setter on Array.prototype[3]
        Object.defineProperty(Array.prototype, 3, {
            configurable: true,
            set: function(v) { note("ap3:" + v); }
        });
        var a1 = [];
        appendLoop(a1, 0, 5);
        var a2 = [];
        pushLoop(a2, 5);
        delete Array.prototype[3];

        // Install setter on Object.prototype[2]
        Object.defineProperty(Object.prototype, 2, {
            configurable: true,
            set: function(v) { note("op2:" + v); }
        });
        var a3 = [];
        appendLoop(a3, 0, 4);
        var a4 = [];
        pushLoop(a4, 4);
        delete Object.prototype[2];

        // Plain data element on Array.prototype[1] via SetElem
        Array.prototype[1] = 777;
        var a5 = [];
        a5.length = 2;
        var inherited = a5.pop();
        delete Array.prototype[1];

        // Custom prototype chain
        var cp = Object.create(Array.prototype);
        Object.defineProperty(cp, 1, { set: function(v) { note("cp1:" + v); } });
        var a6 = [];
        Object.setPrototypeOf(a6, cp);
        appendLoop(a6, 0, 3);
        pushLoop(a6, 2);

        print(log + "|" + inherited + "|" + a1.length + "," + a2.length + "," + a3.length + "," + a4.length);
        "#,
    );
}

#[test]
fn array_pop_and_push_respect_holes_nonwritable_length_seal_freeze_and_arraylikes() {
    assert_same(
        r#"
        function popOnce(a) { return a.pop(); }
        function pushOnce(a, v) { return a.push(v); }
        for (var w = 0; w < 30; w++) {
            var tmp = [1, 2];
            pushOnce(tmp, 3);
            popOnce(tmp);
        }
        var res = [];
        // Sparse hole at tail falls back to prototype
        Array.prototype[4] = "proto4";
        var sp = [1, 2];
        sp.length = 5;
        res.push(popOnce(sp) + ":" + sp.length);
        delete Array.prototype[4];

        // Non-writable length
        var nw = [10, 20];
        Object.defineProperty(nw, "length", { writable: false });
        try { popOnce(nw); res.push("no-throw-pop"); } catch (e) { res.push(e.name + ":" + nw.length); }
        try { pushOnce(nw, 30); res.push("no-throw-push"); } catch (e) { res.push(e.name + ":" + nw.length); }

        // Sealed array: pop must throw TypeError (element non-configurable)
        var sl = Object.seal([1, 2]);
        try { popOnce(sl); res.push("no-throw-seal-pop"); } catch (e) { res.push(e.name + ":" + sl.length); }
        try { pushOnce(sl, 3); res.push("no-throw-seal-push"); } catch (e) { res.push(e.name + ":" + sl.length); }

        // Frozen empty array: pop throws TypeError (length non-writable)
        var fr = Object.freeze([]);
        try { popOnce(fr); res.push("no-throw-fr-pop"); } catch (e) { res.push(e.name); }

        // Non-configurable last element only
        var nc = [1, 2];
        Object.defineProperty(nc, 1, { configurable: false });
        try { popOnce(nc); res.push("no-throw-nc"); } catch (e) { res.push(e.name + ":" + nc[1]); }

        // Array-like object
        var al = { 0: "a", 1: "b", length: 2 };
        res.push(Array.prototype.pop.call(al) + ":" + al.length);
        res.push(Array.prototype.push.call(al, "c") + ":" + al[1]);
        print(res.join("|"));
        "#,
    );
}

#[test]
fn string_method_ic_hot_mutations_getters_and_gc_stress() {
    assert_same(
        r#"
        function sumCodes(s) {
            var total = 0;
            for (var i = 0; i < s.length; i++) {
                total += s.charCodeAt(i);
            }
            return total;
        }
        function checkHasOwn(s) {
            return s.hasOwnProperty("0") + ":" + s.slice(1, 3);
        }
        var out = [];
        for (var k = 0; k < 35; k++) {
            var s = "hello_" + k;
            if (k === 0 || k === 34) out.push(sumCodes(s) + "/" + checkHasOwn(s));
            else { sumCodes(s); checkHasOwn(s); }
        }
        // Overwrite String.prototype.charCodeAt with a custom data function
        var orig = String.prototype.charCodeAt;
        String.prototype.charCodeAt = function(i) { return i + 1; };
        out.push("over:" + sumCodes("abcd"));

        // Reconfigure String.prototype.charCodeAt into an accessor getter
        var getterHits = 0;
        Object.defineProperty(String.prototype, "charCodeAt", {
            configurable: true,
            get: function() {
                getterHits++;
                return function(i) { return 100 + i; };
            }
        });
        out.push("get:" + sumCodes("ab") + ":" + getterHits);

        // Shadow Object.prototype.hasOwnProperty on String.prototype
        String.prototype.hasOwnProperty = function(k) { return "shadow:" + k; };
        out.push("shadow:" + checkHasOwn("xyz"));

        // Delete String.prototype.slice
        var origSlice = String.prototype.slice;
        delete String.prototype.slice;
        out.push("del:" + String("abc".slice));

        // Restore
        Object.defineProperty(String.prototype, "charCodeAt", {
            configurable: true, writable: true, value: orig
        });
        delete String.prototype.hasOwnProperty;
        String.prototype.slice = origSlice;
        out.push("restored:" + sumCodes("AZ") + "/" + checkHasOwn("hello"));
        print(out.join("|"));
        "#,
    );
}

#[test]
fn array_higher_order_sloppy_this_and_dense_answer_differential() {
    assert_same(
        r#"
        var globalTag = 7;
        function sloppyCb(x, i) {
            return (this === globalThis ? globalTag : (typeof this === "object" ? this.bias : -1)) + x + i;
        }
        function strictCb(x, i) {
            "use strict";
            return (this === undefined ? 100 : (this === null ? 200 : Number(this))) + x + i;
        }
        var data = [];
        for (var i = 0; i < 60; i++) data.push(i);

        // Warm up callbacks across JIT threshold with undefined, null, object, and primitive thisArg.
        var mUndef = data.map(sloppyCb);
        var mNull = data.map(sloppyCb, null);
        var mObj = data.map(sloppyCb, { bias: 50 });
        var mPrim = data.map(sloppyCb, 3);
        var mStrict = data.map(strictCb);
        var mStrictNull = data.map(strictCb, null);

        var filtered = data.filter(function(x) { return (x & 1) === 0; });
        var sliced = data.slice(10, 20);
        var concated = sliced.concat([99, 100]);
        var flat = [[1, 2], [3], [4, 5]].flat();
        var flatMapped = [1, 2, 3].flatMap(function(x) { return [x, x * 10]; });

        // Sparse array must preserve holes in map.
        var sparse = new Array(5);
        sparse[0] = 10;
        sparse[3] = 30;
        var mappedSparse = sparse.map(sloppyCb);

        // Custom Symbol.species must bypass plain Answer fast path.
        class SubArray extends Array {
            static get [Symbol.species]() { return Array; }
        }
        var sub = new SubArray(1, 2, 3);
        var subMapped = sub.map(function(x) { return x * 2; });

        var sum = 0;
        data.forEach(function(x) { sum += (this === globalThis ? x : 0); });

        print([
            mUndef[0], mUndef[59],
            mNull[0], mNull[59],
            mObj[0], mObj[59],
            mPrim[0], mPrim[59],
            mStrict[0], mStrictNull[0],
            filtered.length, filtered[0], filtered[filtered.length - 1],
            sliced.length, concated.length, concated[11],
            flat.join(","), flatMapped.join(","),
            mappedSparse.length, (1 in mappedSparse), mappedSparse[0], mappedSparse[3],
            subMapped.join(","), sum
        ].join("|"));
        "#,
    );
}
