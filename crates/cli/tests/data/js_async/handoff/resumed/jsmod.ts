// `outer` awaits `stage`, which calls back once while it starts and then runs two jobs of
// plain JS. `burst` opens every first gate, so every stage's resumption job is queued,
// and calls `hit` before any of them runs; the second gates open from a microtask. What
// each chain came to is collected after a timer turn: a chain whose coroutine was closed
// never settles.
const gate = () => {
  let open: (value: number) => void = () => {};
  const promise = new Promise<number>(resolve => { open = resolve; });
  return { promise, open };
};
async function stage(cb: any, i: number, first: Promise<number>, second: Promise<number>) {
  cb(i, "start");
  const a = await first;
  const b = await second;
  return a + b + i;
}
async function outer(cb: any, i: number, first: Promise<number>, second: Promise<number>) {
  try {
    return await stage(cb, i, first, second);
  } catch (error) {
    return -1000 - i;
  }
}
export function burst(cb: any, hit: any, n: number) {
  const firsts = [], seconds = [], out: any[] = [], drivers = [];
  for (let i = 0; i < n; i++) {
    const first = gate(), second = gate();
    firsts.push(first);
    seconds.push(second);
    out.push("pending");
    const driver = outer(cb, i, first.promise, second.promise);
    drivers.push(driver);
    driver.then(value => { out[i] = value; }, () => { out[i] = "rejected"; });
  }
  for (const first of firsts) first.open(1);
  hit(drivers);
  queueMicrotask(() => {
    for (let i = 0; i < n; i++) seconds[i].open(2);
  });
  return new Promise(resolve => setTimeout(() => resolve(out), 0));
}
