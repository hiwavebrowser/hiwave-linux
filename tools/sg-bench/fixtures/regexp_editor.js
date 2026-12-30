// Reduced deterministic fixture isolating editor-heavy RegExp execution paths
// (@@split, @@replace string/callback, @@match, @@search, exec/test) identified in
// Speedometer 3.1 Editor-CodeMirror and Editor-TipTap.
//
// Run with `jsbench`:
//   cargo build --profile parity -p rustkit-js --example jsbench
//   ./target/parity/examples/jsbench --iterations 5 tools/sg-bench/fixtures/regexp_editor.js
//   HIWAVE_JS_JIT=0 ./target/parity/examples/jsbench --iterations 5 tools/sg-bench/fixtures/regexp_editor.js

const baseLines = [
  "function parseDocument(source, state) {",
  "  const tokens = [];",
  "  for (let i = 0; i < source.length; i++) {",
  "    const ch = source.charCodeAt(i);",
  "    if (ch === 10 || ch === 13) state.line++;",
  "    tokens.push({ kind: 'ident', from: i, to: i + 1, text: 'alpha_beta_gamma' });",
  "  }",
  "  return { tokens, lines: state.line, ok: true };",
  "}",
  "// Markdown-like paragraph with <tags> & \"quotes\" and 'apostrophes' plus <b>bold</b> words.",
];

const docParts = [];
for (let i = 0; i < 120; i++) {
  docParts.push(baseLines[i % baseLines.length]);
}
const doc = docParts.join("\n"); // ~7.2 KB, 120 lines
const bigDoc = (doc + "\r\n").repeat(8); // ~58 KB, 960 lines

const lineRe = /\r\n?|\n/;
const escapeRe = /[&<>"']/g;
const escapeMap = { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" };
const tagRe = /<\/?([a-z]+)>/g;
const wordRe = /\b[a-zA-Z_][a-zA-Z0-9_]*\b/g;
const capSplitRe = /(\r\n|\n|\r)/;
const searchRe = /tokens\.push/;

class Benchmark {
  runIteration() {
    let checksum = 0;
    for (let i = 0; i < 40; i++) checksum += bigDoc.split(lineRe).length;
    for (let i = 0; i < 80; i++) checksum += doc.split(capSplitRe).length;
    for (let i = 0; i < 40; i++) checksum += bigDoc.replace(tagRe, "[$1]").length;
    for (let i = 0; i < 40; i++) checksum += bigDoc.replace(escapeRe, (c) => escapeMap[c]).length;
    for (let i = 0; i < 80; i++) checksum += doc.match(wordRe).length;
    for (let i = 0; i < 200; i++) checksum += bigDoc.search(searchRe);
    for (let i = 0; i < 40; i++) {
      wordRe.lastIndex = 0;
      while (wordRe.exec(doc) !== null) checksum++;
    }
    if (checksum !== 3605880) {
      throw new Error("unexpected checksum: " + checksum);
    }
    return checksum;
  }
}
