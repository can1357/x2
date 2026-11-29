// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: true
// STDOUT: 1 2 3 a m b t
// STDOUT: c1 resolveP c2 newP c3 asyncRet c4

const out: string[] = [];
async function f() { out.push("1"); await null; out.push("3"); }
f(); out.push("2");
const asyncArrow = async (x: number) => x;
console.log(typeof asyncArrow(1).then === "function");
setTimeout(() => { out.push("t"); console.log(out.join(" ")); }, 0);
Promise.resolve().then(() => out.push("a")).then(() => out.push("b"));
queueMicrotask(() => out.push("m"));

const ticks: string[] = [];
const p = Promise.resolve();
new Promise<void>(r => r(p)).then(() => ticks.push("newP"));
p.then(() => ticks.push("c1")).then(() => ticks.push("c2")).then(() => ticks.push("c3")).then(() => ticks.push("c4"));
(async () => p)().then(() => ticks.push("asyncRet"));
Promise.resolve(p).then(() => ticks.push("resolveP"));
setTimeout(() => console.log(ticks.join(" ")), 1);
