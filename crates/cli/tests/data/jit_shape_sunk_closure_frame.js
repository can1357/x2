// A closure made in the loop and only called inside it is sunk by the loop's trace. A side
// trace that starts inside a function the closure calls returns into the closure's frame,
// whose function (and the captured `k` its LOAD_CELL reads) must be the replayed closure,
// not whatever stack word the frame's header slot held.
const log = [];
function slow(x) {
  log.push(x);
  if (log.length > 64) log.length = 0;
  return x * 3;
}
function inner(x, k) {
  if (k < 12000) return x * 2;
  return slow(x);
}
function work(items, k) {
  const out = items.map(x => {
    const y = inner(x, k);
    return y + k;
  });
  return out[0] + out[out.length - 1];
}
const items = [1, 2, 3, 4, 5, 6, 7, 8];
let total = 0;
for (let i = 0; i < 20000; i++) total += work(items, i);
console.log("sunk closure", total);
