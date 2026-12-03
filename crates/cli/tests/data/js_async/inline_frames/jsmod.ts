class K {
  #n = 0;
  async #leaf(cb: any, x: number) { this.#n += cb(x); return this.#n; }
  async #mid(cb: any, x: number) { const v = await this.#leaf(cb, x); return v + 1; }
  async pub(cb: any, x: number) { return cb(x) + 1; }
  run(cb: any, x: number) { return this.#mid(cb, x); }
  both(cb: any, x: number) { return Promise.all([this.#mid(cb, x), this.pub(cb, x)]); }
}
const k = new K();
export function burst(cb: any, n: number) {
  const ps = [];
  for (let i = 0; i < n; i++) ps.push(i % 4 === 3 ? k.both(cb, i) : k.run(cb, i));
  return Promise.all(ps);
}
