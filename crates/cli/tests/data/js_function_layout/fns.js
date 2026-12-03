export const arrow = (a, b) => a + b;
export function plain(a, b = 2, ...rest) { return a + b + rest.length; }
export const obj = { method(x) { return x * 2; } };
export class Klass { constructor(v) { this.v = v; } get() { return this.v; } static make(v) { return new Klass(v); } }
export const bound = plain.bind(null, 1);
export function* gen() { yield 1; }
export async function later() { return 3; }
export function closures(n) {
  const out = [];
  for (let i = 0; i < n; i++) out.push(() => i);
  return out;
}
export function call(f, ...args) { return f(...args); }
export function describe(f) {
  return [f.name, f.length, typeof f.prototype, Object.keys(f).join(",")].join("|");
}
