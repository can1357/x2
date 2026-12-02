// The inner loop of an LCS table over rows whose last few (visited first) are blank: the
// inner loop is recorded at a blank row, whose blank test (hoisted out of the loop) then
// fails at the entry of every pass over another row. A sibling root recorded on such a pass
// loops over those rows, instead of every pass running through the root's failing check and
// a side trace back into it.
function matchRows(current, target) {
  const n = current.length;
  const m = target.length;
  const lengths = new Uint16Array((n + 1) * (m + 1));
  for (let i = n - 1; i >= 0; i--) {
    for (let j = m - 1; j >= 0; j--) {
      lengths[i * (m + 1) + j] =
        current[i] !== "" && current[i] === target[j]
          ? lengths[(i + 1) * (m + 1) + j + 1] + 1
          : Math.max(lengths[(i + 1) * (m + 1) + j], lengths[i * (m + 1) + j + 1]);
    }
  }
  return lengths[0];
}
const rows = Array.from({ length: 60 }, (_, k) => (k >= 52 ? "" : `row ${k % 37} ${"x".repeat(k % 5)}`));
const target = rows.map((row, k) => (k % 3 === 0 ? `other ${k}` : row));
let total = 0;
for (let round = 0; round < 300; round++) total += matchRows(rows, target);
console.log("sibling root", total);
