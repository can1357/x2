// RUN: %tiers %s
// STDOUT-FILE: scalars.bun.out
// Lone surrogates and surrogate pairs in each storage width, at the block and chunk
// boundaries of the native scans: toWellFormed, isWellFormed, Buffer.byteLength,
// TextEncoder.encode and JSON.stringify.
const H = "\ud83d", L = "\ude0a", E = "😊";
const pad = (n) => "a".repeat(n);
const samples = [
  "", "a", H, L, H + "x", "x" + L, L + H, E, E + L, H + E, "é" + H, "─" + L + "│",
  pad(31) + "─" + H, pad(32) + H + "─", pad(63) + E + "─", pad(63) + "─" + H,
  pad(64) + L + "─", "─".repeat(70) + H + L + "x", "\uf015 \ue0b0 ╭─╮ " + E + " ✨",
  "\u0000\u001f\u007f\"\\\b\f\n\r\t─", pad(3) + "\u007f─" + pad(5), "\ud800\udbff\udc00\udfff",
];
const codes = (s) => [...s].map((c) => c.codePointAt(0).toString(16)).join(" ");
const encoder = new TextEncoder();
for (const s of samples) {
  const fixed = s.toWellFormed();
  const bytes = encoder.encode(s);
  console.log(
    s.isWellFormed(), fixed.isWellFormed(), fixed === s, codes(fixed),
    Buffer.byteLength(s), bytes.length, Buffer.from(bytes).toString("hex").slice(-24),
    JSON.stringify(s), JSON.stringify(s).length,
  );
}
const document = { "é": 1, box: "─│╭", nerd: "\uf015", emoji: E, lone: H, keys: { [E]: [L, "ok"] } };
const compact = JSON.stringify(document);
console.log(compact, compact.length, codes(compact).length);
// Indented output, a replacer, and omitted non-ASCII members exercise the general writer.
const pretty = JSON.stringify({ "─": undefined, a: "é", "é": () => 1, b: E }, null, "─");
console.log(pretty, pretty.length, pretty === JSON.parse(JSON.stringify(pretty)));
const replaced = JSON.stringify({ "é": "x", b: "─", c: H }, (k, v) => (k === "b" ? undefined : v));
console.log(replaced, replaced.length, replaced.isWellFormed());
console.log(JSON.stringify({ a: "é" }, ["a"]), JSON.stringify(["é", undefined, "─"], null, 1).length);
// The widest member is omitted after its key was written: the result is narrower.
const narrowed = JSON.stringify({ [E]: 1, "─": 2, a: "é" }, (k, v) => (k === E || k === "─" ? undefined : v));
console.log(narrowed, narrowed === '{"a":"é"}', narrowed.length);
