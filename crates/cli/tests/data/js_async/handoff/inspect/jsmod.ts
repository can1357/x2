// `stage` calls back once while it starts, then runs two jobs of plain JS: the first ends
// at a pending promise, the second at its return. Hot, both jobs run in compiled
// continuations that end the job themselves and enter the next stage's continuation. Two
// `probe` coroutines in the middle of the chain call back from their own jobs.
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
async function probe(cb: any, tag: string, at: Promise<number>) {
  const got = await at;
  cb(got, tag);
  return 0;
}
export function burst(cb: any, n: number) {
  const firsts = [], seconds = [], ps = [];
  for (let i = 0; i < n; i++) {
    const first = gate(), second = gate();
    firsts.push(first);
    seconds.push(second);
    ps.push(i === n >> 1 ? probe(cb, "first", first.promise) : stage(cb, i, first.promise, second.promise));
  }
  const last = gate();
  ps.push(probe(cb, "second", last.promise));
  for (const first of firsts) first.open(1);
  queueMicrotask(() => {
    for (let i = 0; i < n; i++) {
      if (i === n >> 1) last.open(i);
      seconds[i].open(2);
    }
  });
  return Promise.all(ps);
}
