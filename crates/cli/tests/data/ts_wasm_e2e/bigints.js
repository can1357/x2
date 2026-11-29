// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT-FILE: bigints.out

// BigInt hot loops and the visible surface. The expected output is Bun's.
function strictZero(limit) {
  let hits = 0;
  for (let i = 0n; i < limit; i += 1n) if (i % 3n === 0n) hits++;
  return hits;
}
function oddBits(n) {
  let odd = 0, falsy = 0;
  while (n > 0n) {
    if (n & 1n) odd++;
    if (!(n & 2n)) falsy++;
    n >>= 1n;
  }
  return [odd, falsy];
}
function mixed(limit) {
  let same = 0;
  for (let i = 0; i < limit; i++) {
    const v = i % 2 ? BigInt(i) : i;
    if (v === 7) same++;
    if (v === 7n) same += 10;
    if (v == 9) same += 100;
  }
  return same;
}
console.log(strictZero(3000n), oddBits((2n ** 300n - 1n) / 3n).join(), mixed(3000));
console.log(1n, -0x10n, [2n ** 64n], { k: 0b11n }, new Map([[1n, 2n]]), `${-5n}`, String(7n) + 1);
console.log(7n / -2n, -7n % 2n, (255n).toString(16), (-255n).toString(2), BigInt.asIntN(8, 255n), BigInt.asUintN(64, -1n));
console.log(typeof 1n, typeof BigInt.prototype, (1n).constructor === BigInt, Object.getPrototypeOf(1n) === BigInt.prototype);
console.log(1n == 1, 1n === 1, 2n > 1.5, "0x10" == 16n, 1n < "x", 0n == "", [0n, -0n].includes(0n));
for (const f of [() => 1n + 1, () => +1n, () => 1n >>> 0n, () => 2n ** -1n, () => 1n / 0n,
                 () => BigInt(1.5), () => BigInt("1.5"), () => BigInt(undefined), () => JSON.stringify(1n),
                 () => BigInt.prototype.toString.call(1), () => (1n).toString(37), () => new BigInt(1)]) {
  try { f(); } catch (e) { console.log(e.name + ": " + e.message); }
}
function divide(a, b) { return a / b; }
for (let i = 0; i < 100; i++) {
  if (divide(-7n, 3n) !== -2n) throw new Error("BigInt division must truncate toward zero");
}
let zero;
try { divide(7n, 0n); } catch (e) { zero = e.name; }
console.log(zero, divide(9, 2), divide({ valueOf() { return 9n; } }, 2n));
BigInt.prototype.toJSON = function () { return this.toString() + "n"; };
console.log(JSON.stringify({ a: 12n, b: [3n] }));
