# TypedArray Element IC Benchmark Fixture

`typed_array_elem.js` is a deterministic micro-fixture isolating indexed TypedArray reads and writes (`GetElem` / `SetElem` on numeric TypedArrays), identified as ~27.3% of total CPU in Speedometer 3.1 `Perf-Dashboard` (`h_get_elem_slow` + `h_set_elem_slow`).

## Coverage

- All supported numeric TypedArray classes (`Int8Array`, `Uint8Array`, `Uint8ClampedArray`, `Int16Array`, `Uint16Array`, `Int32Array`, `Uint32Array`, `Float32Array`, `Float64Array`, and `Float16Array` when supported).
- Non-zero `byteOffset` subarrays.
- Fixed-length and length-tracking resizable `ArrayBuffer` views.
- `SharedArrayBuffer` views.
- 4-way polymorphic indexed access site mixing `Float64Array`, `Int32Array`, `Uint8Array`, and a dense plain `Array`.

## Reproducible Commands

Build `jsbench`:

```bash
cargo build --profile parity -p rustkit-js --example jsbench
```

Run with JIT enabled and disabled:

```bash
./target/parity/examples/jsbench --iterations 5 tools/sg-bench/fixtures/typed_array_elem.js
HIWAVE_JS_JIT=0 ./target/parity/examples/jsbench --iterations 5 tools/sg-bench/fixtures/typed_array_elem.js
```

Cross-check deterministic checksum against Node.js:

```bash
node -e 'const fs=require("fs"); eval(fs.readFileSync("tools/sg-bench/fixtures/typed_array_elem.js","utf8")+"\nconsole.log(new Benchmark().runIteration());");'
```
