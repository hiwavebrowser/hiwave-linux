// Reduced deterministic fixture isolating indexed TypedArray reads and writes
// (h_get_elem_slow / h_set_elem_slow), identified at ~27.3% of total CPU in
// Speedometer 3.1 Perf-Dashboard.
//
// Covers all supported numeric TypedArray types, non-zero byteOffset subarrays,
// resizable ArrayBuffer views, SharedArrayBuffer views, and a 4-way polymorphic
// element call site mixing TypedArrays with a dense plain Array.
//
// Run with `jsbench`:
//   cargo build --profile parity -p rustkit-js --example jsbench
//   ./target/parity/examples/jsbench --iterations 5 tools/sg-bench/fixtures/typed_array_elem.js
//   HIWAVE_JS_JIT=0 ./target/parity/examples/jsbench --iterations 5 tools/sg-bench/fixtures/typed_array_elem.js

const N = 4096;

const i8 = new Int8Array(N);
const u8 = new Uint8Array(N);
const u8c = new Uint8ClampedArray(N);
const i16 = new Int16Array(N);
const u16 = new Uint16Array(N);
const i32 = new Int32Array(N);
const u32 = new Uint32Array(N);
const f32 = new Float32Array(N);
const f64 = new Float64Array(N);

// Subarray with non-zero byteOffset.
const rawBuf = new ArrayBuffer((N + 32) * 4);
const subI32 = new Int32Array(rawBuf, 64, N);

// Resizable ArrayBuffer with fixed-length and length-tracking views.
const rab = new ArrayBuffer(N * 4, { maxByteLength: N * 8 });
const rabFixed = new Uint32Array(rab, 0, N);
const rabTrack = new Uint32Array(rab);

// SharedArrayBuffer view (when exposed by host; falls back to ArrayBuffer in non-COI hosts).
const sab = typeof SharedArrayBuffer === "function" ? new SharedArrayBuffer(N * 4) : new ArrayBuffer(N * 4);
const sabI32 = new Int32Array(sab);

// Plain dense Array for 4-way polymorphic element site testing.
const denseArr = new Array(N);

for (let i = 0; i < N; i++) {
  i8[i] = (i * 7) - 128;
  u8[i] = (i * 13) & 255;
  u8c[i] = (i % 300) - 20;
  i16[i] = (i * 31) - 16384;
  u16[i] = (i * 61) & 65535;
  i32[i] = (i * 97) - 100000;
  u32[i] = (0x80000000 + i * 17) >>> 0;
  f32[i] = (i - 2048) * 0.25;
  f64[i] = (i - 2048) * 0.125;
  subI32[i] = i * 3 + 1;
  rabFixed[i] = i + 5;
  sabI32[i] = i * 5 - 10;
  denseArr[i] = (i & 255) + 1;
}

function sumPoly(arr, len) {
  let s = 0;
  for (let i = 0; i < len; i++) {
    s += arr[i];
  }
  return s;
}

function saxpyF64(dst, src, a, len) {
  let acc = 0;
  for (let i = 0; i < len; i++) {
    const v = src[i] * a + dst[i];
    dst[i] = v;
    acc += v;
  }
  return acc;
}

function transformInt(dst, src, len) {
  let acc = 0;
  for (let i = 0; i < len; i++) {
    const v = (src[i] ^ i) & 0xff;
    dst[i] = v;
    acc += dst[i];
  }
  return acc;
}

function clampSweep(arr, len) {
  let acc = 0;
  for (let i = 0; i < len; i++) {
    arr[i] = ((i & 511) - 64) + 0.5;
    acc += arr[i];
  }
  return acc;
}

function scanAllTypes(len) {
  let acc = 0;
  for (let i = 0; i < len; i++) {
    acc += i8[i] + u8[i] + i16[i] + u16[i] + i32[i] + subI32[i] + sabI32[i];
    acc += (u32[i] & 0xffff) + f32[i];
  }
  return acc;
}

const polyTargets = [f64, i32, u8, denseArr];
const f16 = typeof Float16Array === "function" ? new Float16Array(512) : null;
if (f16) {
  for (let i = 0; i < f16.length; i++) f16[i] = (i - 256) * 0.5;
}

class Benchmark {
  runIteration() {
    // Reset mutated buffers so every iteration is deterministic.
    for (let i = 0; i < N; i++) {
      f64[i] = (i - 2048) * 0.125;
      u8[i] = (i * 13) & 255;
    }

    let checksum = 0;
    for (let r = 0; r < 16; r++) {
      checksum += saxpyF64(f64, f32, 0.25, N);
      checksum += transformInt(u8, i32, N);
      checksum += clampSweep(u8c, N);
      checksum += scanAllTypes(N);
      for (let t = 0; t < polyTargets.length; t++) {
        checksum += sumPoly(polyTargets[t], N);
      }
      checksum += sumPoly(rabFixed, N) + sumPoly(rabTrack, N);
    }

    if (f16) {
      let f16Sum = 0;
      for (let r = 0; r < 16; r++) {
        for (let i = 0; i < f16.length; i++) {
          f16[i] = (i - 256) * 0.5;
          f16Sum += f16[i];
        }
      }
      if (f16Sum !== -2048) {
        throw new Error("unexpected f16Sum: " + f16Sum);
      }
    }

    const rounded = Math.round(checksum);
    if (rounded !== 18437330816) {
      throw new Error("unexpected checksum: " + rounded);
    }
    return rounded;
  }
}
