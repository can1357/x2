// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: 144764
// STDOUT: 18606
// STDOUT: 49,48,47,46,45,44,43,42,41,40,39,38,37,36,35,34,33,32,31,30,29,28,27,26,25,24,23,22,21,20,19,18,17,16,15,14,13,12,11,10,9,8,7,6,5,4,3,2,1,0
// STDOUT: 10500
// STDOUT: 6600
// STDOUT: 21000
// STDOUT: 132249true
// STDOUT: 549313
// STDOUT: 3060
// STDOUT: 1000:499
// STDOUT: 1003000
// STDOUT: xy12

// Array destructuring, spread, `for … of` and `for … in` under changes the traces must
// notice: arrays changing length or growing holes, own and replaced `@@iterator`s, a
// `return` method appearing on `Object.prototype` and keys deleted during `for … in`.
const out = [];
function log(x) { out.push(String(x)); }

function destr(n) {
  let s = 0;
  const arr = [1, 2, 3];
  for (let i = 0; i < n; i++) {
    const [a, b] = arr;
    let [x = 10, y = 20, z = 30, w = 40] = arr;
    const [h, ...t] = arr;
    s += (a | 0) + (b | 0) + x + y + z + w + (h | 0) + t.length;
    if (i === 500) arr.push(4);
    if (i === 700) arr.length = 1;
    if (i === 900) { arr.length = 0; arr.push(7, 8, 9); }
  }
  return s;
}
log(destr(2000));

function holes(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    const arr = i % 300 === 299 ? [1, , 3] : [1, 2, 3];
    const [a, b = 5, c] = arr;
    const [p, q] = arr;
    s += a + b + c + (q === undefined ? 100 : q) + p;
  }
  return s;
}
log(holes(2000));

function swap(n) {
  const a = [];
  for (let i = 0; i < 50; i++) a.push(i);
  for (let k = 0; k < n; k++)
    for (let i = 0, j = a.length - 1; i < j; i++, j--) [a[i], a[j]] = [a[j], a[i]];
  return a.join(',');
}
log(swap(301));

function forof(n) {
  let s = 0;
  const arr = [1, 2, 3, 4];
  for (let k = 0; k < n; k++) {
    for (const x of arr) {
      s += x;
      if (k === 300 && x === 2) arr.push(5);
      if (k === 400 && x === 1) arr.pop();
    }
  }
  return s;
}
log(forof(1000));

function forin(n) {
  let s = '';
  for (let k = 0; k < n; k++) {
    const o = {a: 1, b: 2, c: 3};
    if (k % 100 === 7) o.d = 4;
    for (const key in o) {
      if (k === 350 && key === 'a') delete o.b;
      s += key;
    }
    if (k === 600) Object.prototype.inherited = 1;
  }
  delete Object.prototype.inherited;
  return s.length;
}
log(forin(1000));

function forinArr(n) {
  let s = 0;
  const arr = [5, 6, 7];
  for (let k = 0; k < n; k++) for (const i in arr) s += Number(i) + arr[i];
  return s;
}
log(forinArr(1000));

function spread(n) {
  let s = 0;
  const arr = [1, 2];
  for (let i = 0; i < n; i++) {
    const b = [0, ...arr, i];
    s += b.length + b[1] + b[3];
    if (i === 500) arr.push(3);
  }
  const holey = [1, , 3];
  const c = [...holey];
  return s + c.length + String(1 in c);
}
log(spread(1000));

function iterOverride(n) {
  let s = 0;
  const arr = [1, 2, 3];
  for (let i = 0; i < n; i++) {
    const [a, b] = arr;
    let [x = 0, y] = arr;
    for (const v of arr) s += v;
    s += a + b + x + y + [...arr].length;
    if (i === 600) {
      Array.prototype[Symbol.iterator] = function* () { yield 100; yield 200; };
    }
  }
  return s;
}
const savedIter = Array.prototype[Symbol.iterator];
log(iterOverride(1200));
Array.prototype[Symbol.iterator] = savedIter;

function ownIter(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    const arr = [1, 2, 3];
    if (i % 250 === 249) arr[Symbol.iterator] = function* () { yield 9; yield 9; };
    const [a, b] = arr;
    s += a + b;
  }
  return s;
}
log(ownIter(1000));

function closeReturn(n) {
  let s = 0, closed = 0;
  const arr = [1, 2, 3];
  for (let i = 0; i < n; i++) {
    let [x = 0] = arr;
    s += x;
    if (i === 500) {
      Object.prototype.return = function () { closed++; return {}; };
    }
  }
  delete Object.prototype.return;
  return s + ':' + closed;
}
log(closeReturn(1000));

function defaultPush(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    const arr = [1];
    const [a, b = arr.push(5), c] = arr;
    s += a + b + (c === undefined ? 1000 : c);
  }
  return s;
}
log(defaultPush(1000));

function strDestr(n) {
  let s = '';
  for (let i = 0; i < n; i++) {
    const [a, b] = 'xy';
    const [m, n2] = new Set([1, 2]);
    s = a + b + m + n2;
  }
  return s;
}
log(strDestr(1000));

console.log(out.join('\n'));
