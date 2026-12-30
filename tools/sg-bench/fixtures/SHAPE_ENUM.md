# Shape-Guarded Enumeration & Descriptor Benchmark Fixture

`shape_enum_object.js` is a deterministic micro-fixture isolating the four JS object-enumeration and property-descriptor hotspots profiled across `React-Stockcharts-SVG`, `TodoMVC-React-Complex-DOM`, `TodoMVC-jQuery`, and `NewsSite-Nuxt`:

1. `for..in` over empty and plain objects (`for_in_start` / `for_in_next`).
2. `Object.keys` and `Object.values` on ordinary non-dictionary objects.
3. `Object.assign` shallow merges on plain-data source objects.
4. `Object.defineProperty` with plain descriptor objects (`ToPropertyDescriptor`).

## Reproducible Commands

Build `jsbench`:

```bash
cargo build --profile parity -p rustkit-js --example jsbench
```

Run with JIT enabled and disabled:

```bash
./target/parity/examples/jsbench --iterations 5 tools/sg-bench/fixtures/shape_enum_object.js
HIWAVE_JS_JIT=0 ./target/parity/examples/jsbench --iterations 5 tools/sg-bench/fixtures/shape_enum_object.js
```

Cross-check deterministic checksum against Node.js:

```bash
node -e 'const fs=require("fs"); eval(fs.readFileSync("tools/sg-bench/fixtures/shape_enum_object.js","utf8")+"\nconsole.log(new Benchmark().runIteration());");'
```
