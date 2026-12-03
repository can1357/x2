// RUN: %tiers %s
// RUN: --gc-stress --jit=off %s
// A closure keeps alive what a sibling made by the same activation captured (one shared
// environment, as in JavaScriptCore and V8); a
// binding no closure captures dies with its own holders.
const gc = globalThis.Bun ? () => Bun.gc(true)
  : globalThis.gc ? () => globalThis.gc()
  : (await import("py:gc")).collect;
function siblings() {
  const big = { tag: "big" };
  const lone = { tag: "lone" };
  const refs = [new WeakRef(big), new WeakRef(lone)];
  const user = () => big.tag;
  const other = () => refs.length;
  user();
  return { other, refs };
}
const a = siblings();
await new Promise((resolve) => setTimeout(resolve, 0));
gc();
await new Promise((resolve) => setTimeout(resolve, 0));
gc();
// STDOUT: sibling capture big uncaptured undefined 2
console.log("sibling capture", a.refs[0].deref()?.tag, "uncaptured", a.refs[1].deref()?.tag, a.other());
