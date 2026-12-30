//! Differential tests for shape-guarded `for..in`, `Object.keys`, `Object.values`,
//! `Object.assign`, and `Object.defineProperty` / `ToPropertyDescriptor` fast paths.
//!
//! Every scenario runs five ways and must produce identical `print()` output and completion status:
//! 1. `Model` store (the reference generic path — none of the `HeapStore` fast paths are implemented).
//! 2. `HeapStore` with interpreter (`jit = false`, `gc_stress = 0`).
//! 3. `HeapStore` with JIT (`jit = true`, `gc_stress = 0`).
//! 4. `HeapStore` with interpreter under aggressive GC stress (`jit = false`, `gc_stress = 1`).
//! 5. `HeapStore` with JIT under GC stress (`jit = true`, `gc_stress = 17`).

use sg_bytecode::compile;
use sg_store::HeapStore;
use sg_vm::model::Model;
use sg_vm::{Halt, Store, Vm};

fn run_store<S: Store>(store: S, source: &str, jit: bool) -> (Vec<String>, Result<(), String>) {
    let main = compile(source, 1 << 20).expect("program compiles");
    let mut vm = Vm::new(store).expect("vm");
    vm.set_native_stack(1 << 20);
    vm.set_jit_enabled(jit);
    sg_builtins::install(&vm).expect("builtins");
    let id = vm.load(&main).expect("verifies");
    let end = match vm.run(id) {
        Ok(_) => Ok(()),
        Err(Halt::Throw) => Err(vm.thrown_name().unwrap_or_else(|| "Uncaught".into())),
        Err(Halt::Interrupted) => Err("Interrupted".into()),
        Err(Halt::Unsupported(m)) => Err(format!("Unsupported:{m}")),
    };
    (vm.output(), end)
}

fn assert_all_modes_match(name: &str, source: &str) {
    let reference = run_store(Model::new(1 << 16, 0), source, false);
    let interp = run_store(HeapStore::new(1 << 16, 0), source, false);
    assert_eq!(interp, reference, "HeapStore interp diverged from Model reference on `{name}`");

    let jit = run_store(HeapStore::new(1 << 16, 0), source, true);
    assert_eq!(jit, reference, "HeapStore JIT diverged from Model reference on `{name}`");

    let stress_interp = run_store(HeapStore::new(1 << 16, 1), source, false);
    assert_eq!(
        stress_interp, reference,
        "HeapStore interp (GC stress=1) diverged from Model reference on `{name}`"
    );

    let stress_jit = run_store(HeapStore::new(1 << 16, 17), source, true);
    assert_eq!(
        stress_jit, reference,
        "HeapStore JIT (GC stress=17) diverged from Model reference on `{name}`"
    );
}

#[test]
fn for_in_plain_empty_overflow_and_jit_warmup() {
    assert_all_modes_match(
        "for_in_plain_empty_overflow_and_jit_warmup",
        r#"
        function collect(o) {
            var out = [];
            for (var k in o) out.push(k + "=" + o[k]);
            return out.join(",");
        }
        var empty = {};
        var nullProtoEmpty = Object.create(null);
        var emptyArr = [];
        var small = { a: 1, b: 2, c: 3 };
        var overflow = { k0: 0, k1: 1, k2: 2, k3: 3, k4: 4, k5: 5, k6: 6, k7: 7, k8: 8 };
        var nullProtoFull = Object.create(null);
        nullProtoFull.x = 10;
        nullProtoFull.y = 20;

        for (var i = 0; i < 35; i++) {
            var a = collect(empty);
            var b = collect(nullProtoEmpty);
            var c = collect(emptyArr);
            var d = collect(small);
            var e = collect(overflow);
            var f = collect(nullProtoFull);
            if (i === 0 || i === 15 || i === 34) {
                print(i, a, b, c, d, e, f);
            }
        }
        "#,
    );
}

#[test]
fn for_in_mid_loop_mutation_delete_reconfigure_and_prototype_change() {
    assert_all_modes_match(
        "for_in_mid_loop_mutation",
        r#"
        // 1. Delete an unvisited property mid-loop (mutates shape -> shape guard must fall back).
        function runDelete() {
            var o = { a: 1, b: 2, c: 3, d: 4 };
            var seen = [];
            for (var k in o) {
                seen.push(k);
                if (k === "a") delete o.c;
            }
            return seen.join(",");
        }

        // 2. Make an unvisited property non-enumerable mid-loop.
        function runNonEnum() {
            var o = { a: 1, b: 2, c: 3, d: 4 };
            var seen = [];
            for (var k in o) {
                seen.push(k);
                if (k === "a") Object.defineProperty(o, "c", { enumerable: false });
            }
            return seen.join(",");
        }

        // 3. Re-add a deleted property (dictionary transition).
        function runDict() {
            var o = { a: 1, b: 2, c: 3, d: 4, e: 5 };
            delete o.b;
            o.f = 6;
            var seen = [];
            for (var k in o) seen.push(k + ":" + o[k]);
            return seen.join(",");
        }

        // 4. Prototype with enumerable properties + dynamic prototype addition.
        function runProto() {
            var p = { px: 10, py: 20 };
            var c = Object.create(p);
            c.a = 1;
            c.px = 99; // shadows p.px
            var seen = [];
            for (var k in c) seen.push(k + "=" + c[k]);
            return seen.join(",");
        }

        // 5. Mutating Object.prototype dynamically invalidates clean-proto fast path.
        function runObjProtoMutation() {
            var o = { a: 1, b: 2 };
            var before = [];
            for (var k in o) before.push(k);
            Object.prototype.injectedProtoProp = 42;
            var during = [];
            for (var k in o) during.push(k);
            delete Object.prototype.injectedProtoProp;
            var after = [];
            for (var k in o) after.push(k);
            return before.join(",") + "|" + during.join(",") + "|" + after.join(",");
        }

        // 6. Non-enumerable, symbol, accessor, numeric indices, dense array, Proxy.
        function runSpecials() {
            var sym = Symbol("s");
            var o = { a: 1, [sym]: 2, get g() { return 7; } };
            Object.defineProperty(o, "hidden", { value: 9, enumerable: false });
            var s1 = [];
            for (var k in o) s1.push(k);

            var indexed = { b: 1, 2: "two", 0: "zero", a: 2 };
            var s2 = [];
            for (var k in indexed) s2.push(k);

            var arr = ["x", , "z"];
            arr.extra = "e";
            var s3 = [];
            for (var k in arr) s3.push(k);

            var log = [];
            var proxy = new Proxy({ p: 1, q: 2 }, {
                ownKeys(t) { log.push("ownKeys"); return ["q", "p"]; },
                getOwnPropertyDescriptor(t, k) {
                    log.push("gopd:" + String(k));
                    return { enumerable: k === "q", configurable: true, value: t[k] };
                }
            });
            var s4 = [];
            for (var k in proxy) s4.push(k);

            return [s1.join(","), s2.join(","), s3.join(","), s4.join(","), log.join(",")].join("|");
        }

        for (var r = 0; r < 25; r++) {
            var res = [runDelete(), runNonEnum(), runDict(), runProto(), runObjProtoMutation(), runSpecials()].join(" ; ");
            if (r === 0 || r === 24) print(r, res);
        }
        "#,
    );
}

#[test]
fn object_keys_and_values_edge_cases() {
    assert_all_modes_match(
        "object_keys_and_values_edge_cases",
        r#"
        function check(label, o) {
            print(label, "K:", Object.keys(o).join(","), "V:", Object.values(o).join(","));
        }

        check("empty", {});
        check("nullproto", Object.create(null));
        check("inline", { a: 1, b: "two", c: true });
        check("overflow", { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7, h: 8, i: 9 });

        var mixed = { a: 1, b: 2 };
        Object.defineProperty(mixed, "nonEnum", { value: 99, enumerable: false });
        mixed[Symbol("sym")] = 123;
        check("mixed", mixed);

        var order = [];
        var withGetter = {
            a: 1,
            get b() { order.push("get_b"); this.c = 30; return 20; },
            c: 3,
        };
        check("getter", withGetter);
        print("getter_order:", order.join(","));

        // Getter that deletes a later property during Object.values
        var delObj = {
            get a() { delete this.b; return 1; },
            b: 2,
            c: 3,
        };
        check("getter_del", delObj);

        // Numeric keys & dense arrays
        check("indexed", { z: 1, 10: "ten", 2: "two", a: 3, 0: "zero" });
        var arr = [10, 20, 30];
        arr.tag = "t";
        check("array", arr);

        // Dictionary object
        var dict = { a: 1, b: 2, c: 3, d: 4 };
        delete dict.b;
        dict.e = 5;
        check("dict", dict);

        // Primitives
        check("str", "abc");
        check("num", 42);

        // Proxy
        var pLog = [];
        var p = new Proxy({ x: 1, y: 2 }, {
            ownKeys(t) { pLog.push("ownKeys"); return ["y", "x"]; },
            getOwnPropertyDescriptor(t, k) {
                pLog.push("desc:" + String(k));
                return { enumerable: true, configurable: true, value: t[k] };
            },
            get(t, k) { pLog.push("get:" + String(k)); return t[k] * 10; }
        });
        check("proxy", p);
        print("proxy_log:", pLog.join(","));

        // JIT loop warmup over keys/values
        function warm(n) {
            var sum = 0;
            for (var i = 0; i < n; i++) {
                var o = { x: i, y: i + 1, z: i + 2, w: i + 3, u: i + 4 };
                var ks = Object.keys(o);
                var vs = Object.values(o);
                sum += ks.length + vs[0] + vs[4];
            }
            return sum;
        }
        for (var r = 0; r < 25; r++) {
            var w = warm(10);
            if (r === 0 || r === 24) print("warm", r, w);
        }
        "#,
    );
}

#[test]
fn object_assign_shape_guard_symbols_getters_and_errors() {
    assert_all_modes_match(
        "object_assign_edge_cases",
        r#"
        // 1. Plain inline + overflow + multiple sources + null/undefined sources
        var t1 = Object.assign({ a: 0 }, null, undefined, { a: 1, b: 2 }, { c: 3, d: 4, e: 5, f: 6 });
        print("plain:", Object.keys(t1).map(k => k + "=" + t1[k]).join(","));

        // 2. Setter on target mutates source mid-assign -> shape guard MUST detect & fall back!
        var srcMut = { a: 1, b: 2, c: 3 };
        var targetMut = {};
        var setLog = [];
        Object.defineProperty(targetMut, "a", {
            enumerable: true,
            configurable: true,
            set(v) {
                setLog.push("set_a:" + v);
                delete srcMut.b;
                Object.defineProperty(srcMut, "c", { enumerable: false });
            }
        });
        Object.assign(targetMut, srcMut);
        print("mut:", setLog.join(","), "has_b:", ("b" in targetMut), "has_c:", ("c" in targetMut));

        // 3. Setter on target replaces source property with a getter mid-assign!
        var srcAcc = { a: 1, b: 2 };
        var targetAcc = {};
        Object.defineProperty(targetAcc, "a", {
            enumerable: true,
            configurable: true,
            set(v) {
                Object.defineProperty(srcAcc, "b", {
                    enumerable: true,
                    configurable: true,
                    get() { return 777; }
                });
            }
        });
        Object.assign(targetAcc, srcAcc);
        print("acc_swap:", targetAcc.b);

        // 4. Symbol properties on source must still be copied (fast path must reject symbols!)
        var s1 = Symbol("s1");
        var s2 = Symbol("s2");
        var srcSym = { a: 1, [s1]: "sym1" };
        Object.defineProperty(srcSym, s2, { value: "hiddenSym", enumerable: false });
        var targetSym = Object.assign({}, srcSym);
        print("sym:", targetSym.a, targetSym[s1], targetSym[s2]);

        // 5. Source with numeric keys
        var targetIdx = Object.assign({}, { b: "b", 1: "one", 0: "zero", a: "a" });
        print("idx:", Object.keys(targetIdx).join(","), targetIdx[0], targetIdx[1], targetIdx.a, targetIdx.b);

        // 6. Non-writable target property throws TypeError
        var frozen = Object.freeze({ x: 1 });
        try {
            Object.assign(frozen, { x: 2 });
            print("frozen:no_throw");
        } catch (e) {
            print("frozen:", e.name);
        }

        // 7. Array length read-only TypeError
        var arr = [1, 2];
        Object.defineProperty(arr, "length", { writable: false });
        var lenSrc = {};
        Object.defineProperty(lenSrc, "length", { value: 5, enumerable: true });
        try {
            Object.assign(arr, lenSrc);
            print("arr_len:no_throw");
        } catch (e) {
            print("arr_len:", e.name);
        }

        // 8. Warm JIT loop exercising fast_plain_data_props + fast_read_slot
        function mergeLoop(n) {
            var total = 0;
            for (var i = 0; i < n; i++) {
                var dst = Object.assign({}, { a: i, b: i + 1, c: i + 2, d: i + 3, e: i + 4 });
                total += dst.a + dst.e;
            }
            return total;
        }
        for (var r = 0; r < 25; r++) {
            var m = mergeLoop(10);
            if (r === 0 || r === 24) print("merge", r, m);
        }
        "#,
    );
}

#[test]
fn define_property_to_descriptor_fast_path_and_invalidation() {
    assert_all_modes_match(
        "define_property_to_descriptor",
        r#"
        // 1. Plain data descriptors (common jQuery/framework pattern)
        var obj = {};
        Object.defineProperty(obj, "a", { value: 42, configurable: true });
        Object.defineProperty(obj, "b", { value: "hi", writable: true, enumerable: true, configurable: false });
        Object.defineProperty(obj, "c", {});
        var da = Object.getOwnPropertyDescriptor(obj, "a");
        var db = Object.getOwnPropertyDescriptor(obj, "b");
        var dc = Object.getOwnPropertyDescriptor(obj, "c");
        print("a:", da.value, da.writable, da.enumerable, da.configurable);
        print("b:", db.value, db.writable, db.enumerable, db.configurable);
        print("c:", dc.value, dc.writable, dc.enumerable, dc.configurable);

        // 2. Accessor descriptor
        var backing = 5;
        Object.defineProperty(obj, "acc", {
            get: function() { return backing; },
            set: function(v) { backing = v * 2; },
            enumerable: true,
            configurable: true,
        });
        obj.acc = 11;
        print("acc:", obj.acc);

        // 3. Object.create(null) descriptor (null prototype -> valid plain descriptor!)
        var nullDesc = Object.create(null);
        nullDesc.value = 99;
        nullDesc.enumerable = true;
        Object.defineProperty(obj, "nullDesc", nullDesc);
        var dn = Object.getOwnPropertyDescriptor(obj, "nullDesc");
        print("nullDesc:", dn.value, dn.enumerable, dn.writable, dn.configurable);

        // 4. Error cases: invalid mixed descriptor, non-callable get/set, non-object descriptor
        var badCases = [
            function() { Object.defineProperty({}, "x", { value: 1, get: function() {} }); },
            function() { Object.defineProperty({}, "x", { writable: true, set: function() {} }); },
            function() { Object.defineProperty({}, "x", { get: 123 }); },
            function() { Object.defineProperty({}, "x", { set: "nope" }); },
            function() { Object.defineProperty({}, "x", 42); },
        ];
        for (var i = 0; i < badCases.length; i++) {
            try {
                badCases[i]();
                print("bad", i, "no_throw");
            } catch (e) {
                print("bad", i, e.name);
            }
        }

        // 5. Mutating Object.prototype with a descriptor field MUST invalidate `desc_clean_proto`!
        var p1 = {};
        Object.defineProperty(p1, "before", { value: 1 });
        Object.prototype.enumerable = true;
        Object.defineProperty(p1, "during", { value: 2 });
        delete Object.prototype.enumerable;
        Object.defineProperty(p1, "after", { value: 3 });
        print(
            "proto_inv:",
            Object.getOwnPropertyDescriptor(p1, "before").enumerable,
            Object.getOwnPropertyDescriptor(p1, "during").enumerable,
            Object.getOwnPropertyDescriptor(p1, "after").enumerable
        );

        // 6. Observable getter order on descriptor object (must NOT use fast path)
        var order = [];
        var fancyDesc = {
            get enumerable() { order.push("enum"); return true; },
            get configurable() { order.push("conf"); return true; },
            get value() { order.push("val"); return "ok"; },
            get writable() { order.push("writ"); return false; },
        };
        var p2 = {};
        Object.defineProperty(p2, "k", fancyDesc);
        print("getter_order:", order.join(","), p2.k);

        // 7. Dictionary descriptor object & Proxy descriptor object
        var dictDesc = { a: 1, b: 2, value: "dict", enumerable: true };
        delete dictDesc.a;
        Object.defineProperty(p2, "d", dictDesc);
        print("dictDesc:", p2.d, Object.getOwnPropertyDescriptor(p2, "d").enumerable);

        var proxyDesc = new Proxy({ value: "prox", writable: true }, {});
        Object.defineProperty(p2, "pr", proxyDesc);
        print("proxyDesc:", p2.pr, Object.getOwnPropertyDescriptor(p2, "pr").writable);

        // 8. Non-enumerable own property on descriptor (still visible to HasProperty / Get!)
        var nonEnumDesc = {};
        Object.defineProperty(nonEnumDesc, "value", { value: "hidden_val", enumerable: false });
        Object.defineProperty(nonEnumDesc, "enumerable", { value: true, enumerable: false });
        Object.defineProperty(p2, "ne", nonEnumDesc);
        print("nonEnumDesc:", p2.ne, Object.getOwnPropertyDescriptor(p2, "ne").enumerable);

        // 9. Warm JIT loop exercising fast_plain_descriptor + GC pressure
        function defLoop(n) {
            var sum = 0;
            for (var i = 0; i < n; i++) {
                var t = {};
                Object.defineProperty(t, "cache", { value: i, configurable: true });
                sum += t.cache;
            }
            return sum;
        }
        for (var r = 0; r < 25; r++) {
            var res = defLoop(20);
            if (r === 0 || r === 24) print("defLoop", r, res);
        }
        "#,
    );
}
