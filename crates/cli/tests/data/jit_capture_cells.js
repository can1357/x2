// Captured cells against cells a trace makes: a capture of a function older than the cell is
// another cell (its reads forward past stores to the new one), a function made over the cell
// reads that cell, and two closures told apart while recording may share one cell later.
function counter(start) {
  let n = start;
  return { get: () => n, add: (d) => { n += d; } };
}

function older(read, x) {
  let a = x;
  const bump = () => { a += 1; };
  let s = read();
  bump();
  s += read();
  bump();
  return s + a + read();
}

function younger(x) {
  let a = x;
  const box = { read: () => a };
  const bump = () => { a += 1; };
  const read = box.read;
  let s = read();
  bump();
  s += read();
  bump();
  return s + read();
}

function pair(get, add, x) {
  let s = get();
  add(x);
  return s + get();
}

const counters = [counter(1), counter(20), counter(300)];

function loops(n) {
  let total = 0;
  for (let i = 0; i < n; i++) {
    total += older(counters[i % 3].get, i);
    total += younger(i);
    // Different cells until the last rounds, then one cell behind both closures.
    const reader = counters[i % 3];
    const writer = i < n - 50 ? counters[(i + 1) % 3] : reader;
    total += pair(reader.get, writer.add, i & 3);
  }
  return total;
}

async function entries(n) {
  let total = 0;
  for (let i = 0; i < n; i++) {
    total += older(counters[i % 3].get, i);
    total += younger(i);
    const reader = counters[i % 3];
    const writer = i < n - 50 ? counters[(i + 1) % 3] : reader;
    total += pair(reader.get, writer.add, i & 3);
    if (i % 64 === 0) await null;
  }
  return total;
}

// The same bodies as function entry traces: a sort comparator runs them outside any loop.
function sorted(n) {
  let total = 0, i = 0;
  const items = Array.from({ length: n }, (_, k) => (k * 7919) % n);
  items.sort((x, y) => {
    total += older(counters[i % 3].get, i);
    total += younger(i);
    const reader = counters[i % 3];
    const writer = i < 8 * n ? counters[(i + 1) % 3] : reader;
    total += pair(reader.get, writer.add, i & 3);
    i++;
    return x - y;
  });
  return total;
}

console.log(loops(4000));
console.log(sorted(1500));
console.log(counters.map((c) => c.get()).join(" "));
entries(4000).then((total) => {
  console.log(total);
  console.log(counters.map((c) => c.get()).join(" "));
});
