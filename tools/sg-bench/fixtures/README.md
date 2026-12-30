# sg-bench Reduced Fixtures

Deterministic, self-contained reduced fixtures isolating measured Striped Gorilla bottlenecks from
real-world browser workloads (Speedometer 3.1). Kept separate from `../micro/` so the 9-file micro
suite and its unit tests remain unchanged.

## `regexp_editor.js`

Isolates the `RegExp.prototype[Symbol.{split,replace,match,search}]` and `exec` paths that
accounted for 64.1% of active JS in `Editor-CodeMirror` and 19.1% of active JS in `Editor-TipTap`.

### Reproducible commands

```bash
# Build jsbench (parity profile: opt-level=3, parallel codegen)
cargo build --profile parity -p rustkit-js --example jsbench

# SG with JIT enabled (default)
./target/parity/examples/jsbench --iterations 5 tools/sg-bench/fixtures/regexp_editor.js

# SG interpreter-only comparison
HIWAVE_JS_JIT=0 ./target/parity/examples/jsbench --iterations 5 tools/sg-bench/fixtures/regexp_editor.js

# Reference Node/V8 run
node docs/diagnostics/2026-11-15/jsbench.mjs --iterations 5 tools/sg-bench/fixtures/regexp_editor.js

# Full 20/20 Speedometer 3.1 and targeted editor runs
cargo build --profile parity -p parity-capture
STRESS_SUITES=~/zg-measure/stress-suites python3 tools/stress/run.py \
    --suite speedometer --engine hiwave-headless \
    --binary target/parity/parity-capture --iterations 3 --max-load 3

STRESS_SUITES=~/zg-measure/stress-suites python3 tools/stress/run.py \
    --suite speedometer --engine hiwave-headless \
    --binary target/parity/parity-capture \
    --only Editor-CodeMirror --only Editor-TipTap --iterations 3 --frame-stages --keep
```
