// RUN: %s
// STDOUT: clean,tick1,tick2,tick3,value:7,tick4
// STDOUT: original cleanup thrown
// STDOUT: 9 10
// STDOUT: cleanup,kept
const order = [];
let resolve;
const pending = new Promise(r => { resolve = r; });
const result = pending.finally(() => { order.push("clean"); return false; });
result.then(v => order.push(`value:${v}`));
resolve(7);
function tick(i) {
    order.push(`tick${i}`);
    if (i < 4) queueMicrotask(() => tick(i + 1));
}
queueMicrotask(() => tick(1));
await result;
await Promise.resolve();
console.log(order.join(","));

const errors = await Promise.allSettled([
    Promise.reject("original").finally(() => Promise.resolve(0)),
    Promise.resolve(7).finally(() => ({ then(_, reject) { reject("cleanup"); } })),
    Promise.resolve(7).finally(() => { throw "thrown"; }),
]);
console.log(...errors.map(e => e.reason));

const nativeThen = Promise.prototype.then;
const source = Promise.resolve(0);
source.then = function (ok) { return nativeThen.call(this, () => ok(9)); };
const adopted = new Promise(r => r(source));
delete source.then;
Promise.prototype.then = function (ok) { return nativeThen.call(this, () => ok(10)); };
const patched = new Promise(r => r(source));
Promise.prototype.then = nativeThen;
console.log(await adopted, await patched);

const observable = Promise.resolve();
observable.then = (ok, fail) => {
    if (typeof fail !== "function") throw new Error("finally did not pass a rejection handler");
    return ok("kept");
};
const log = [];
log.push(await observable.finally(() => { log.push("cleanup"); }));
console.log(log.join(","));
