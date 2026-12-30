// Reduced deterministic fixture reproducing the dominant JS object-enumeration
// and property-descriptor hotspots profiled on React-Stockcharts-SVG,
// TodoMVC-React-Complex-DOM, TodoMVC-jQuery, and NewsSite-Nuxt:
//   1. `for..in` over plain & empty objects (React/Stockcharts/Nuxt)
//   2. `Object.keys` / `Object.values` on plain objects (React/Next/Nuxt)
//   3. `Object.assign` shallow object clones/merges (React/Stockcharts)
//   4. `Object.defineProperty` with plain descriptors (jQuery Data cache)
//
// Self-verifying checksum ensures every optimization preserves exact semantics.

function makePlain(i) {
  return {
    id: i,
    kind: "item",
    x: i * 3,
    y: i * 5,
    active: (i & 1) === 0,
    label: "row",
  };
}

function benchForIn(objs, iters) {
  let acc = 0;
  const empty = {};
  for (let r = 0; r < iters; r++) {
    for (let k in empty) acc += k.length;
    for (let i = 0; i < objs.length; i++) {
      const o = objs[i];
      for (let k in o) {
        const v = o[k];
        if (typeof v === "number") acc = (acc + v) | 0;
        else acc = (acc + k.length) | 0;
      }
    }
  }
  return acc;
}

function benchKeysValues(objs, iters) {
  let acc = 0;
  for (let r = 0; r < iters; r++) {
    for (let i = 0; i < objs.length; i++) {
      const o = objs[i];
      const ks = Object.keys(o);
      const vs = Object.values(o);
      acc = (acc + ks.length + vs.length + (vs[0] | 0) + (vs[2] | 0)) | 0;
    }
  }
  return acc;
}

function benchAssign(objs, iters) {
  let acc = 0;
  const patch = { active: true, extra: 7 };
  for (let r = 0; r < iters; r++) {
    for (let i = 0; i < objs.length; i++) {
      const merged = Object.assign({}, objs[i], patch);
      acc = (acc + merged.id + merged.extra) | 0;
    }
  }
  return acc;
}

function benchDefineProperty(iters) {
  let acc = 0;
  const expando = "jQueryData";
  for (let i = 0; i < iters; i++) {
    const host = {};
    Object.defineProperty(host, expando, {
      value: i,
      configurable: true,
    });
    acc = (acc + host[expando]) | 0;
  }
  return acc;
}

class Benchmark {
  runIteration() {
    const objs = [];
    for (let i = 0; i < 64; i++) objs.push(makePlain(i));

    const c1 = benchForIn(objs, 200);
    const c2 = benchKeysValues(objs, 200);
    const c3 = benchAssign(objs, 200);
    const c4 = benchDefineProperty(12000);
    const checksum = (c1 ^ c2 ^ c3 ^ c4) | 0;
    if (checksum !== 74299024) {
      throw new Error("unexpected checksum: " + checksum);
    }
    return checksum;
  }
}
