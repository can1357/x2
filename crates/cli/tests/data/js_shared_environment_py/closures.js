// Closures for main.py: `many` and `two` share one environment per call, `one` has a tuple
// of its own, `mixed` shares an environment holding a captured value and a cell.
export function two(n) {
  let a = { v: "a" + n };
  let b = { v: "b" + n };
  const f = () => a.v;
  b = { v: "B" + n };
  const g = () => { b = { v: b.v + "!" }; return b.v; };
  return [f, g];
}
export function many(n) {
  let a = { v: "a" + n }, b = { v: "b" + n }, c = { v: "c" + n }, d = { v: "d" + n }, e = { v: "e" + n }, z = { v: "z" + n };
  const fa = () => { a = a; return a.v; };
  const fb = () => { b = b; return b.v; };
  const fc = () => { c = c; return c.v; };
  const fd = () => { d = d; return d.v; };
  const fe = () => { e = e; return e.v; };
  const fz = () => { z = { v: z.v + "!" }; return z.v; };
  return [fa, fb, fc, fd, fe, fz];
}
export function one(n) {
  let q = { v: "q" + n };
  return () => { q = { v: q.v + "?" }; return q.v; };
}
export function mixed(p) {
  let m = { v: "m" };
  const byValue = () => p.v;
  const byCell = () => { m = { v: m.v + p.v }; return m.v; };
  return [byValue, byCell];
}
export function call(f) { return f(); }
