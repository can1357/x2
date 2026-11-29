// RUN: %tiers %s
// STDOUT-FILE: js_async_await_objects.out
// `await` of objects that are not promises, from async functions and async generators:
// plain objects and non-callable `then` fulfil one job later, a throwing `then` getter
// rejects, a thenable adopts; every case keeps its place among the other microtasks.
const log = [];
let reads = 0;
const plain = { v: 1 };
const inert = { then: 42 };
const throwing = { get then() { reads++; throw new Error("then getter"); } };
const counted = { get then() { reads++; return undefined; } };
const thenable = { then(resolve) { log.push("thenable called"); resolve("adopted"); } };
class Sub extends Promise {}

async function fn(label, value) {
  log.push(`${label} start`);
  try {
    const got = await value;
    log.push(`${label} got ${got === value ? "itself" : got}`);
  } catch (e) {
    log.push(`${label} threw ${e.message}`);
  }
}

async function* gen() {
  const a = await plain;
  const b = await counted;
  yield `${a.v}:${b === counted}`;
  try { await throwing; } catch (e) { yield `gen threw ${e.message}`; }
  yield await thenable;
}

async function main() {
  for (const [label, value] of [["plain", plain], ["inert", inert], ["throwing", throwing],
    ["counted", counted], ["thenable", thenable], ["sub", Sub.resolve(7)]]) {
    const done = fn(label, value);
    queueMicrotask(() => log.push(`${label} tick 1`));
    Promise.resolve().then(() => log.push(`${label} tick 2`)).then(() => log.push(`${label} tick 3`));
    await done;
    await null;
    await null;
    await null;
  }
  for await (const item of gen()) log.push(`item ${item}`);
  let total = 0;
  for (let i = 0; i < 300; i++) {
    for await (const item of (async function* () { yield (await { n: i }).n; })()) total += item;
  }
  log.push(`total ${total} reads ${reads}`);
  console.log(log.join("\n"));
}
main();
