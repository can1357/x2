class K {
  #n = 0;
  async #leaf(cb: any, x: number, tag: string) { this.#n += cb(x, tag); return this.#n; }
  // Each job that resumes `work` calls back right after the resume, from a callee its
  // continuation runs inline, and before its return.
  async work(cb: any, x: number, source: Promise<number>) {
    const got = await source;
    let acc = cb(got + x, "resumed");
    acc += await this.#leaf(cb, x, "leaf");
    const tail = await Promise.resolve(acc);
    return cb(tail, "returning") + 1;
  }
}
const k = new K();
export function burst(cb: any, n: number) {
  const ps = [];
  for (let i = 0; i < n; i++) ps.push(k.work(cb, i, Promise.resolve(i)));
  return Promise.all(ps);
}
