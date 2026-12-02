// Short loops inside inlined callees: an early-exit scan whose counted distance is long
// (its own recordings leave the loop) and a counted loop of at most three trips reached
// from a side trace. The callers' traces unroll both instead of ending before the call.
function isBlank(line) {
  const len = line.length;
  for (let i = 0; i < len - 1; i++) {
    const c = line.charCodeAt(i);
    if (c === 0x20 || c === 0x09) continue;
    return false;
  }
  return true;
}
function lead(s, offset) {
  let i = offset;
  const limit = offset + 3;
  while (i < limit) {
    const c = s.charCodeAt(i);
    if (c !== 0x20) break;
    i++;
  }
  return i - offset;
}
function run(lines, n) {
  let blank = 0, indent = 0;
  for (let k = 0; k < n; k++) {
    const line = lines[k & 7];
    if (isBlank(line)) blank++;
    indent += lead(line, 0);
  }
  return blank * 1000 + indent;
}
const lines = [];
for (let i = 0; i < 8; i++) lines.push(i === 5 ? "   \n" : " ".repeat(i & 3) + "x".repeat(200) + "\n");
let total = 0;
for (let k = 0; k < 200; k++) total += run(lines, 1000);
console.log("short loops", total);
