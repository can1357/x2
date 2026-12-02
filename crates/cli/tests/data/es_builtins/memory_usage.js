// RUN: %tiers %s
// STDOUT-FILE: memory_usage.bun.out
// process.memoryUsage() reports the heap apart from the process: heapUsed stays within
// heapTotal and below rss, grows with what the program allocates and falls once a full
// collection frees what it dropped.
const gc = globalThis.Bun ? () => Bun.gc(true) : (await import("py:gc")).collect;
const start = process.memoryUsage();
console.log(Object.keys(start).join());
console.log(start.heapUsed > 0, start.heapUsed <= start.heapTotal, start.heapUsed < start.rss, start.external >= 0);
function allocate() {
  const objects = [];
  for (let i = 0; i < 200000; i++) objects.push({ i, text: "item " + i });
  return process.memoryUsage().heapUsed + objects.length * 0;
}
const grown = allocate();
gc();
const freed = process.memoryUsage().heapUsed;
console.log("grew", grown - start.heapUsed > 8e6, "freed", grown - freed > 8e6);
