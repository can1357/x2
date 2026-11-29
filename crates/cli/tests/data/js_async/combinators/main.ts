// RUN: %s
// STDOUT: true
// STDOUT: true
// STDOUT: [1,2,3]
// STDOUT: []
// STDOUT: [{"status":"fulfilled","value":1},{"status":"rejected","reason":"no"}]
// STDOUT: fast
// STDOUT: 2
// STDOUT: true 0 All promises were rejected
// STDOUT: 9 4 11
// STDOUT: finally passes 7
// STDOUT: [object Promise]

const err = new Error("x");
try { await Promise.reject(5); } catch (e) { console.log(e === 5); }
try { await (async () => { throw err; })(); } catch (e) { console.log(e === err); }
console.log(JSON.stringify(await Promise.all([1, Promise.resolve(2), new Promise(r => setTimeout(() => r(3), 1))])));
console.log(JSON.stringify(await Promise.all([])));
console.log(JSON.stringify(await Promise.allSettled([1, Promise.reject("no")])));
console.log(await Promise.race([new Promise(r => setTimeout(() => r("slow"), 20)), "fast"]));
console.log(await Promise.any([Promise.reject(1), Promise.resolve(2)]));
try { await Promise.any([]); } catch (e: any) { console.log(e instanceof AggregateError, e.errors.length, e.message); }
const { promise, resolve } = Promise.withResolvers<number>();
resolve(9);
console.log(await promise, await Promise.resolve(4).finally(() => 99), await Promise.try(() => 11));
try { await Promise.reject(7).finally(() => {}); } catch (e) { console.log("finally passes", e); }
console.log(Object.prototype.toString.call(promise));
