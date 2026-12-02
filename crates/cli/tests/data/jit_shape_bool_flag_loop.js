// A loop over codes whose `expect` flag a code 38 sets and the next iteration clears: the
// recording that starts right after a 38 enters with `expect` true, which no iteration's
// end has, and is recorded again from another iteration, so the trace closes its loop.
const jit = require("x2:jit");
function scan(codes) {
  let expect = false;
  let sum = 0;
  for (let i = 0; i < codes.length; i++) {
    const code = codes[i];
    if (expect) {
      expect = false;
      sum += code * 3;
      continue;
    }
    if (code === 38) expect = true;
    else sum += code & 7;
  }
  return sum;
}
const codes = Array.from({ length: 4000 }, (_, k) => (k % 5 === 4 ? 38 : k % 11));
let total = 0;
for (let r = 0; r < 20; r++) total += scan(codes);
const links = jit.traces().filter((t) => t.title.includes(" at scan ") && t.kind === "loop").map((t) => t.info().link);
console.log("flag loop", total, links.includes("loop") && !links.includes("stop") ? "closed" : `links ${links}`);
