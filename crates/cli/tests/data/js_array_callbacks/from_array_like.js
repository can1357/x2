// Array.from over an array-like plain object: indices it lacks read as `undefined` until a
// callback adds one to it or to Object.prototype, defines a getter, or replaces its prototype.
const show = (value) => JSON.stringify(value, (_, v) => (v === undefined ? "u" : v));
const out = [];
out.push(show(Array.from({ length: 4 }, (v, i) => [v, i])));
{
  const src = { length: 5 };
  out.push(show(Array.from(src, (v, i) => { if (i === 1) src[3] = "own"; return v; })));
}
out.push(show(Array.from({ length: 5 }, (v, i) => { if (i === 1) Object.prototype[2] = "inherited"; return v; })));
delete Object.prototype[2];
{
  const src = { length: 4 };
  out.push(show(Array.from(src, (v, i) => {
    if (i === 0) Object.defineProperty(src, "2", { get() { return "getter"; } });
    return v;
  })));
}
{
  const src = { length: 4 };
  out.push(show(Array.from(src, (v, i) => { if (i === 0) Object.setPrototypeOf(src, { 1: "p1", 3: "p3" }); return v; })));
}
out.push(show(Array.from({ length: 3, 1: "b" })));
Object.prototype[0] = "zero";
out.push(show(Array.from({ length: 2 })));
delete Object.prototype[0];
out.push(show(Array.from({ length: 2 }, function (...args) { return [this.tag, args.length]; }, { tag: "t" })));
out.push(show(Array.from({ length: "3" })));
let total = 0;
for (let r = 0; r < 3000; r++) total += Array.from({ length: 6 }, (_, i) => i * r).reduce((a, b) => a + b, 0);
out.push(total);
console.log(out.join("\n"));
