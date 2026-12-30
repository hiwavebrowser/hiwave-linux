//! Direct differential tests comparing the optimized `RegExp` fast paths directly
//! against the original reference specification slow paths, as well as interpreter
//! vs JIT vs JIT+GC-stress.
//!
//! Every program runs 4 times on fresh `HeapStore` VMs:
//! 1. Reference slow path (`set_regexp_fast_path(false)`) + interpreter
//! 2. Optimized fast path (`set_regexp_fast_path(true)`) + interpreter
//! 3. Optimized fast path (`set_regexp_fast_path(true)`) + JIT
//! 4. Optimized fast path (`set_regexp_fast_path(true)`) + JIT + GC stress=31

use sg_bytecode::compile;
use sg_store::HeapStore;
use sg_vm::{Halt, Vm};

struct FastPathGuard(bool);
impl Drop for FastPathGuard {
    fn drop(&mut self) {
        sg_builtins::set_regexp_fast_path(self.0);
    }
}

fn run_cfg(source: &str, fast_path: bool, jit: bool, gc_stress: u32) -> (Vec<String>, Result<(), String>) {
    let _guard = FastPathGuard(sg_builtins::set_regexp_fast_path(fast_path));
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
    (vm.output(), end)
}

fn assert_fast_matches_reference(name: &str, source: &str) {
    let reference = run_cfg(source, false, false, 0);
    let fast_interp = run_cfg(source, true, false, 0);
    assert_eq!(
        fast_interp, reference,
        "Optimized RegExp fast path (interp) diverged from reference slow path on `{name}`"
    );
    let fast_jit = run_cfg(source, true, true, 0);
    assert_eq!(
        fast_jit, reference,
        "Optimized RegExp fast path (JIT) diverged from reference slow path on `{name}`"
    );
    let fast_jit_gc = run_cfg(source, true, true, 31);
    assert_eq!(
        fast_jit_gc, reference,
        "Optimized RegExp fast path (JIT + GC stress) diverged from reference slow path on `{name}`"
    );
}

#[test]
fn regexp_fast_vs_ref_unicode_surrogates_and_case_folding() {
    assert_fast_matches_reference(
        "unicode_surrogates_case_folding",
        r#"
        function run() {
            // Astral emoji & surrogate-pair advancement under /u and /v
            print("a😀b😀c".split(/😀/u).join("|"));
            print("a😀b😀c".split(/(😀)/u).join("|"));
            print("a😀b".split(/(?:)/u).join("|"));
            print("a😀b".split(/(?:)/).length);
            print("a😀b😀".match(/😀/gu).join(","));
            print("a😀b".match(/(?:)/gu).length);
            print("a😀b😀".replace(/😀/gu, "X"));
            print("a😀b😀".replace(/(?:)/gu, "|"));
            print("a😀b".search(/😀/u));

            // BMP non-ASCII delimiters & case-insensitive Unicode folding
            var lines = "l1\r\nl2\nl3\rl4\u2028l5\u2029l6";
            print(lines.split(/\r\n?|\n|\u2028|\u2029/).join("|"));
            print("éÉaA\u212AkK\u017FsS".match(/[k]/giu).join(","));
            print("éÉaA\u212AkK\u017FsS".replace(/s/giu, "Z"));
            print("café naïve".split(/\s+/).join("|"));
            print("abc\u00e9def".search(/é/));
            print("abc\u00e9def".replace(/[^a-z]/g, "_"));

            // Lone surrogates in non-unicode mode
            var lone = "x\ud800y\udc00z";
            print(lone.split(/\ud800/).length, lone.replace(/\udc00/g, "!"));
        }
        for (var i = 0; i < 12; i++) {
            if (i === 0 || i === 8 || i === 11) run();
        }
        "#,
    );
}

#[test]
fn regexp_fast_vs_ref_empty_matches_and_boundary_anchors() {
    assert_fast_matches_reference(
        "empty_matches_and_anchors",
        r#"
        function run() {
            var inputs = ["", "a", "ab", "a\nb\nc", "aaa"];
            var regexes = [/(?:)/, /(?:)/g, /a*/, /a*/g, /^/m, /^/gm, /$/m, /$/gm, /(?=a)/g, /(?<=a)/g, /\b/g];
            for (var i = 0; i < inputs.length; i++) {
                var s = inputs[i];
                for (var j = 0; j < regexes.length; j++) {
                    var r = regexes[j];
                    var sp0 = s.split(r);
                    var sp2 = s.split(r, 2);
                    var sp0lim = s.split(r, 0);
                    var rep = s.replace(r, ":");
                    var m = s.match(r);
                    var sr = s.search(r);
                    print(
                        i, j,
                        sp0.join("|"), sp2.join("|"), sp0lim.length,
                        rep,
                        m === null ? "null" : m.join("|"),
                        sr,
                        r.lastIndex,
                        RegExp.lastMatch
                    );
                }
            }
        }
        for (var k = 0; k < 10; k++) {
            if (k === 0 || k === 9) run();
        }
        "#,
    );
}

#[test]
fn regexp_fast_vs_ref_captures_substitutions_and_named_groups() {
    assert_fast_matches_reference(
        "captures_substitutions_and_named_groups",
        r##"
        function run() {
            // 12 capture groups to test $1, $9, $10, $11, $12, $13 (falls back to $1 + "3")
            var r12 = /(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)(k)(l)/g;
            print("abcdefghijkl".replace(r12, "$1-$9-$10-$11-$12-$13-$0-$00-$$-$&-$`-$'-$<nope>"));

            // Optional unmatched captures in split & replace
            var opt = /(a)|(b)/;
            var sp = "xaybz".split(opt);
            print(sp.length, sp.map(function(x) { return x === undefined ? "<undef>" : x; }).join("|"));
            print("xaybz".replace(/(a)|(b)/g, "[$1|$2]"));

            // Named groups & duplicate named groups
            var named = /(?<word>[a-z]+)=(?<num>\d+)/g;
            print("a=1 b=22".replace(named, "$<num>:$<word>:$<missing>:$<unclosed"));
            var dup = /(?:(?<v>[a-z]+)|(?<v>\d+))/g;
            print("foo 42 bar 9".replace(dup, "<$<v>>"));

            // Legacy RegExp.$1..$9 / lastMatch / lastParen / leftContext / rightContext
            "pre-foo=123-post".replace(/(foo)=(\d+)/, "$2:$1");
            print(RegExp.$1, RegExp.$2, RegExp.lastMatch, RegExp.lastParen, RegExp.leftContext, RegExp.rightContext, RegExp.input);

            "a1b2c3".split(/(\d)/);
            print(RegExp.$1, RegExp.lastMatch, RegExp.input);
        }
        for (var i = 0; i < 12; i++) {
            if (i === 0 || i === 7 || i === 8 || i === 11) run();
        }
        "##,
    );
}

#[test]
fn regexp_fast_vs_ref_lastindex_sticky_and_gy_modes() {
    assert_fast_matches_reference(
        "lastindex_sticky_gy",
        r#"
        function run() {
            // Sticky non-global replace, match, search, split
            var sy = /a+/y;
            sy.lastIndex = 2;
            print("bbaaac".replace(sy, "X"), sy.lastIndex);
            sy.lastIndex = 2;
            print("bbaaac".match(sy)[0], sy.lastIndex);
            sy.lastIndex = 0;
            print("bbaaac".match(sy) === null, sy.lastIndex);
            sy.lastIndex = 2;
            print("bbaaac".search(sy), sy.lastIndex);
            sy.lastIndex = 5;
            print("bbaaac".split(sy).join("|"), sy.lastIndex);

            // Global + sticky (/gy)
            var gy = /a/gy;
            gy.lastIndex = 3;
            print("aaabaa".match(gy).join(","), gy.lastIndex);
            gy.lastIndex = 3;
            print("aaabaa".replace(gy, "X"), gy.lastIndex);
            gy.lastIndex = 3;
            print("aaabaa".replace(gy, function(m, off) { return m + off; }), gy.lastIndex);

            // Special numeric lastIndex values: negative, NaN, -0, > length, float
            var specials = [-5, NaN, -0, 1.9, 999];
            for (var i = 0; i < specials.length; i++) {
                var r = /a/y;
                r.lastIndex = specials[i];
                var m = r.exec("aaa");
                print(i, m === null ? "null" : m.index, r.lastIndex);
            }

            // Non-writable lastIndex
            var nw0 = /a/;
            Object.defineProperty(nw0, "lastIndex", { value: 0, writable: false });
            print("nw0-search", "ba".search(nw0), "nw0-rep", "ba".replace(nw0, "X"));

            var nwNegZero = /a/;
            Object.defineProperty(nwNegZero, "lastIndex", { value: -0, writable: false });
            try { "ba".search(nwNegZero); print("nwNZ-ok"); } catch (e) { print("nwNZ", e.name); }

            var nwg = /a/g;
            Object.defineProperty(nwg, "lastIndex", { value: 0, writable: false });
            try { "ba".replace(nwg, "X"); print("nwg-rep-ok"); } catch (e) { print("nwg-rep", e.name); }
            try { "ba".match(nwg); print("nwg-match-ok"); } catch (e) { print("nwg-match", e.name); }
        }
        for (var k = 0; k < 12; k++) {
            if (k === 0 || k === 11) run();
        }
        "#,
    );
}

#[test]
fn regexp_fast_vs_ref_callbacks_and_observable_ordering() {
    assert_fast_matches_reference(
        "callbacks_and_observable_ordering",
        r#"
        function run() {
            // 1. All matches run before any functional replace callback (observable via RegExp.$1 and lastIndex)
            var re = /([a-z])(\d)/g;
            re.lastIndex = 99;
            var log = [];
            var out = "a1-b2-c3".replace(re, function(m, g1, g2, off, inp) {
                log.push(m + "@" + off + "|$1=" + RegExp.$1 + "|$2=" + RegExp.$2 + "|li=" + re.lastIndex);
                re.lastIndex = 77;
                return g2 + g1;
            });
            print("cb-order", out, log.join(";"), re.lastIndex);

            // 2. Named groups object passed as final callback argument
            var nlog = [];
            var nout = "x=1 y=2".replace(/(?<k>[a-z])=(?<v>\d)/g, function(m, g1, g2, off, inp, groups) {
                nlog.push(Object.getPrototypeOf(groups) === null, groups.k, groups.v, arguments.length);
                return groups.v + ":" + groups.k;
            });
            print("named-cb", nout, nlog.join(","));

            // 3. Observable coercion order on split: ToString(s) -> flags/species -> ToUint32(limit)
            var order = [];
            var sObj = { toString: function() { order.push("s"); return "a,b,c"; } };
            var limObj = { valueOf: function() { order.push("lim"); return 2; } };
            var rSplit = /,/;
            var origFlags = Object.getOwnPropertyDescriptor(RegExp.prototype, "flags");
            Object.defineProperty(rSplit, "flags", {
                get: function() { order.push("flags"); return ""; },
                configurable: true
            });
            var parts = RegExp.prototype[Symbol.split].call(rSplit, sObj, limObj);
            print("split-order", parts.join("|"), order.join(","));

            // 4. Observable coercion order on replace: ToString(s) -> ToString(rep) -> flags
            var rOrder = [];
            var rs = { toString: function() { rOrder.push("s"); return "ab"; } };
            var rrep = { toString: function() { rOrder.push("rep"); return "Z"; } };
            var rRep = /a/;
            Object.defineProperty(rRep, "flags", {
                get: function() { rOrder.push("flags"); return ""; },
                configurable: true
            });
            var rout = RegExp.prototype[Symbol.replace].call(rRep, rs, rrep);
            print("rep-order", rout, rOrder.join(","));
            void origFlags;
        }
        for (var k = 0; k < 10; k++) {
            if (k === 0 || k === 9) run();
        }
        "#,
    );
}

#[test]
fn regexp_fast_vs_ref_prototype_mutations_and_species() {
    assert_fast_matches_reference(
        "prototype_mutations_and_species",
        r#"
        function run() {
            // 1. Custom species constructor on split
            var origSpecies = Object.getOwnPropertyDescriptor(RegExp, Symbol.species);
            var spCalls = 0;
            Object.defineProperty(RegExp, Symbol.species, {
                get: function() {
                    spCalls++;
                    return function(rx, flags) { return new RegExp(";", flags); };
                },
                configurable: true
            });
            print("species", "a;b;c".split(/,/).join("|"), spCalls);
            Object.defineProperty(RegExp, Symbol.species, origSpecies);

            // 2. Prototype replacement on instance
            var re = /,/g;
            var altProto = Object.create(RegExp.prototype);
            var altHits = 0;
            altProto.exec = function(s) {
                altHits++;
                return RegExp.prototype.exec.call(this, s);
            };
            Object.setPrototypeOf(re, altProto);
            print("altProto", "a,b,c".replace(re, "-"), "a,b,c".match(re).join("+"), altHits);

            // 3. In-place accessor redefinition on RegExp.prototype.unicode & flags
            var origUni = Object.getOwnPropertyDescriptor(RegExp.prototype, "unicode");
            var uniHits = 0;
            Object.defineProperty(RegExp.prototype, "unicode", {
                get: function() { uniHits++; return false; },
                configurable: true
            });
            print("protoUni", "a,b,c".split(/,/).join("|"), uniHits);
            Object.defineProperty(RegExp.prototype, "unicode", origUni);

            // 4. Own Symbol.match falsy override on rx (affects RegExp constructor in split)
            var reNoMatch = /,/;
            reNoMatch[Symbol.match] = false;
            print("noSymMatch", "a,b,c".split(reNoMatch).join("|"));

            // 5. Restored intrinsics work identically on fast path again
            print("clean", "a,b,c".split(/,/).join("|"), "a,b,c".replace(/,/g, ":"), "a,b,c".match(/,/g).length, "a,b,c".search(/,/));
        }
        for (var k = 0; k < 12; k++) {
            if (k === 0 || k === 8 || k === 11) run();
        }
        "#,
    );
}
