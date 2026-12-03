// RUN: %tiers %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 %s
// RUN: --jit=on --jit-stress %s
// RUN: --gc-stress %s
// STDOUT: siblings 4,5,ReferenceError: Cannot access 'early' before initialization,6,ReferenceError: Cannot access 'late' before initialization,ReferenceError: Cannot access 'late' before initialization,late,,2
// STDOUT: loop 15752500 0
// STDOUT: closures a0a0,b10b11,d2d2
// STDOUT: jumps 10,102,7,4,-3,14,19,8,-7,18,10,-11
// STDOUT: misses 1,ReferenceError,Cannot access 'direct' before initialization,Cannot access 'direct' before initialization,3,2
// STDOUT: gen 0,1,undefined,6,20,25
// STDOUT: waits 3499667
function attempt(f) {
  try {
    return f();
  } catch (e) {
    return `${e.name}: ${e.message}`;
  }
}

// Sibling blocks: neither a value nor an initialized state crosses over.
function siblings(n) {
  const out = [];
  if (n > 0) {
    const a = n * 2;
    const b = a + 1;
    out.push(a, b);
  }
  if (n > 1) {
    out.push(attempt(() => early));
    let early = n * 3;
    out.push(early);
  }
  {
    out.push(attempt(() => typeof late));
    out.push(attempt(() => { late = 1; return "written"; }));
    const late = "late";
    out.push(late);
  }
  {
    let unset;
    out.push(unset);
    unset = n;
    out.push(unset);
  }
  return out.join(",");
}
console.log("siblings", siblings(2));

// The same block again, and its neighbours, in a hot loop.
function loop(n) {
  let sum = 0;
  let errors = 0;
  for (let i = 0; i < n; i++) {
    if (i % 3 === 0) {
      const x = i;
      const y = x * 2;
      sum += y;
    } else if (i % 3 === 1) {
      let x;
      if (x !== undefined) errors++;
      x = i + 1;
      const z = x + 1;
      sum += z;
    } else {
      try {
        if (i % 2) throw i;
        const p = i;
        const q = p + 1;
        sum += q;
      } catch (e) {
        const r = e * 2;
        sum += r;
      } finally {
        const s = 1;
        const t = s + 1;
        sum += t;
      }
    }
    {
      const [first, second = first + 1] = [i];
      const { k = second, m = k + first } = {};
      sum += m;
    }
  }
  return `${sum} ${errors}`;
}
console.log("loop", loop(3000));

// Closures made in sibling blocks keep their own values.
function closures() {
  const fns = [];
  for (let i = 0; i < 3; i++) {
    if (i === 0) {
      const a = "a" + i;
      fns.push(() => a);
    } else if (i === 1) {
      const b = "b" + i;
      let c = 0;
      fns.push(() => b + c++);
    } else {
      const d = "d" + i;
      fns.push(() => d);
    }
  }
  return fns.map((f) => f() + f()).join(",");
}
console.log("closures", closures());

// Blocks nested inside switch cases, labelled blocks and jumps out of them.
function jumps(n) {
  const out = [];
  outer: for (let i = 0; i < n; i++) {
    switch (i & 3) {
      case 0: {
        const a = i;
        const b = a + 10;
        out.push(b);
        break;
      }
      case 1: {
        const c = i * 2;
        if (c > 8) continue outer;
        const d = c + 100;
        out.push(d);
        break;
      }
      case 2: {
        let e = i;
        label: {
          const f = e * 3;
          if (f > 20) break label;
          const g = f + 1;
          e = g;
        }
        out.push(e);
        break;
      }
      default: {
        const h = i;
        try {
          const j = h + 1;
          if (j > 8) break outer;
          out.push(j);
        } finally {
          const k = -h;
          out.push(k);
        }
      }
    }
  }
  return out.join(",");
}
console.log("jumps", jumps(16));

// An inner function declared in a block reads a later sibling-block name as a global miss.
function misses() {
  const out = [];
  {
    const inner = 1;
    out.push(inner);
  }
  {
    out.push(attempt(() => inner).split(":")[0]);
    try {
      out.push(direct);
    } catch (e) {
      out.push(e.message);
    }
    try {
      direct = 5;
    } catch (e) {
      out.push(e.message);
    }
    let direct = 3;
    out.push(direct);
    const other = 2;
    out.push(other);
  }
  return out.join(",");
}
console.log("misses", misses());

// Suspended frames keep block values; siblings entered after a resume start clean.
function* gen(n) {
  for (let i = 0; i < n; i++) {
    if (i % 2 === 0) {
      const a = i * 10;
      const got = yield a;
      const b = a + got;
      yield b;
    } else {
      let c;
      const before = c;
      c = yield String(before);
      const d = c * 2;
      yield d;
    }
  }
}
const steps = [];
const it = gen(3);
let sent = 0;
for (let r = it.next(); !r.done; r = it.next(++sent)) steps.push(r.value);
console.log("gen", steps.join(","));

async function leaf(x) {
  return x;
}
async function waits(n) {
  let total = 0;
  for (let i = 0; i < n; i++) {
    switch (i % 4) {
      case 0: {
        const a = await leaf(i);
        const b = a + 1;
        total += b;
        break;
      }
      case 1: {
        const c = i;
        const d = await leaf(c * 2);
        total += c + d;
        break;
      }
      case 2: {
        try {
          const e = await leaf(i);
          if (e % 3 === 0) throw e;
          total += e;
        } catch (err) {
          const f = await leaf(err + 1);
          total += f;
        } finally {
          const g = await leaf(1);
          total += g;
        }
        break;
      }
      default: {
        let h;
        if (h !== undefined) total = NaN;
        h = await leaf(i);
        const j = h * 2;
        total += j;
      }
    }
  }
  return total;
}
console.log("waits", await waits(2000));
