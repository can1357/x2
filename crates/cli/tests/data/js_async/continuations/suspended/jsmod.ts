// `outer` is resumed by a job, calls back, and suspends again at a pending promise; `inner`
// is resumed by a job and returns. Hot, both endings run from compiled continuations.
let open: (value: number) => void = () => {};
async function inner(cb: any, x: number, source: Promise<number>) {
  const got = await source;
  cb(x, "inner");
  return got + x;
}
async function outer(cb: any, x: number, source: Promise<number>, late: Promise<number>) {
  const got = await inner(cb, x, source);
  const acc = cb(got, "outer");
  const tail = await late;
  return cb(acc + tail, "tail");
}
export function burst(cb: any, n: number) {
  const late = new Promise<number>(resolve => { open = resolve; });
  const ps = [];
  for (let i = 0; i < n; i++) ps.push(outer(cb, i, Promise.resolve(i), late));
  queueMicrotask(() => queueMicrotask(() => queueMicrotask(() => queueMicrotask(() => open(100)))));
  return Promise.all(ps);
}
