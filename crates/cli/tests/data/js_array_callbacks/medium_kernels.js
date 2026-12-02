// Callback methods over arrays of a few dozen items, longer than a window body unrolls, with
// a fresh closure per call: each site's kernel runs them in a traced loop. The filter's
// predicate alternates, so its loop exits at the branch until that exit grows a side trace.
function main() {
  const items = Array.from({ length: 50 }, (_, i) => i);
  let total = 0;
  for (let round = 0; round < 400; round++) {
    const k = round & 3;
    total += items.map((v) => v * 2 + k).length;
    total += items.filter((v) => (v & 1) === (k & 1)).length;
    items.forEach((v) => { total += v & k; });
    total += items.some((v) => v > 48 + k) ? 1 : 0;
    total += items.every((v) => v < 50) ? 1 : 0;
    total += items.find((v) => v === 40 + k);
    total += items.reduce((acc, v) => acc + (v ^ k), 0);
  }
  console.log("medium kernels", total);
}
main();
