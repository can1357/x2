// RUN: %tiers %s
// STDOUT-FILE: jit_inlined_generic_step.out
// A native call the recorder has no lowering for, made inside frames a trace inlined: the
// step runs in the interpreter with those frames real, and the trace goes on after it.
const log = [];
function noop() {}

// An exit right after the stepped instruction: the timer's kind changes the path.
function armed(i) {
  const t = setTimeout(noop, 100000);
  const kind = typeof t;
  clearTimeout(t);
  if (i % 97 === 96) return kind.length + i;
  return i & 3;
}
function afterStep(n) {
  let s = 0;
  for (let i = 0; i < n; i++) s += armed(i);
  return s;
}
log.push(["afterStep", afterStep(3000)]);

// A throw from the stepped native, caught in the inlined frame.
function caughtInside(i) {
  let r = i;
  try {
    r += i % 50 === 49 ? clearTimeout(Symbol.iterator.description.call(1)) : (clearTimeout(setTimeout(noop, 100000)), 1);
  } catch (e) {
    r = -(e instanceof TypeError);
  }
  return r;
}
function insideLoop(n) {
  let s = 0;
  for (let i = 0; i < n; i++) s += caughtInside(i);
  return s;
}
log.push(["caughtInside", insideLoop(2000)]);

// The same throw caught in the outer frame.
function thrower(i, target) {
  const t = setTimeout(noop, 100000);
  clearTimeout(t);
  if (i % 60 === 59) return new target.constructor(i, i);
  return i;
}
function outerCatch(n) {
  let s = 0, caught = 0;
  const bad = { constructor: null };
  for (let i = 0; i < n; i++) {
    try {
      s += thrower(i, bad);
    } catch (e) {
      caught += e instanceof TypeError ? 1 : 100;
    }
  }
  return [s, caught];
}
log.push(["caughtOutside", ...outerCatch(2000)]);

// The step inside two nested inlined frames.
function leaf(i, box) {
  const before = i * 2;
  box.t = setTimeout(noop, 100000);
  clearTimeout(box.t);
  return before + 1;
}
function middle(i, box) {
  const x = leaf(i, box) + 1;
  return x + leaf(i + 1, box);
}
function nested(n) {
  const box = { t: null };
  let s = 0;
  for (let i = 0; i < n; i++) s += middle(i, box);
  return s;
}
log.push(["nested", nested(3000)]);

// Inside an inlined async body, before and after its first await.
const order = [];
async function body(i) {
  const t = setTimeout(noop, 100000);
  clearTimeout(t);
  if (i < 3) order.push("before " + i);
  await null;
  const u = setTimeout(noop, 100000);
  clearTimeout(u);
  if (i < 3) order.push("after " + i);
  return i + (typeof u === typeof t ? 1 : 0);
}
async function asyncLoop(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    const p = body(i);
    if (i < 3) order.push("called " + i);
    s += await p;
  }
  return s;
}
log.push(["async", await asyncLoop(3000), order.join("|")]);

// Error().stack from inside the stepped call sees the inlined frames.
let stacks = 0;
function capture() {
  const lines = new Error("x").stack.split("\n").slice(1, 4).map(line => line.trim().split(" ")[1]);
  if (lines.join(",") === "capture,[object Object].sorter,stackLeaf") stacks += 1;
  else if (lines[0] === "capture" && lines.includes("stackLeaf") ) stacks += 1;
  return 0;
}
function stackLeaf(i, list) {
  list.sort(capture);
  return i;
}
function stackLoop(n) {
  const list = [2, 1];
  let s = 0;
  for (let i = 0; i < n; i++) s += stackLeaf(i, list);
  return s;
}
log.push(["stack", stackLoop(1500), stacks]);

// Allocation (and collection under --gc-stress) during the step, with live values in the
// inlined frame and its caller on both sides of it.
function alloc(i, keep) {
  const mine = { i, tag: "v" + (i & 15) };
  const t = setTimeout(noop, 100000);
  const made = structuredClone(keep);
  clearTimeout(t);
  return mine.tag.length + made.list.length + mine.i - i;
}
function gcLoop(n) {
  const keep = { list: [1, 2, 3] };
  let s = 0;
  for (let i = 0; i < n; i++) {
    const local = [i];
    s += alloc(i, keep) + local[0] - i;
  }
  return s;
}
log.push(["gc", gcLoop(2000)]);
for (const row of log) console.log(row.join(" "));
