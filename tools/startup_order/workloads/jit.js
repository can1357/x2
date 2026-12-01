// JIT workload for generate.py (ADR 0212): the first hot loops of a process, so the trace
// recorder, optimizer, assembler and installer run for the first time. Root traces over numbers,
// strings, arrays and objects; side traces from branches that turn after compilation.

function wrap(words, width) {
  const lines = [];
  let current = [];
  let size = 0;
  for (const word of words) {
    if (size + word.length > width && current.length) {
      lines.push(current.join(" "));
      current = [];
      size = 0;
    }
    current.push(word);
    size += word.length + 1;
  }
  return lines;
}

function mixed(n) {
  let total = 0;
  let scale = 0.5;
  const counts = new Map();
  for (let i = 0; i < n; i++) {
    if (i < n / 2) {
      total += i * 3;
    } else {
      // Turns hot only after the root trace exists: a side trace.
      scale = scale * 1.0001 + (i % 7);
    }
    const key = i & 15;
    counts.set(key, (counts.get(key) || 0) + 1);
  }
  return [total, scale, counts.size];
}

class Point {
  constructor(x, y) {
    this.x = x;
    this.y = y;
  }
  norm2() {
    return this.x * this.x + this.y * this.y;
  }
}

function objects(n) {
  let sum = 0;
  for (let i = 0; i < n; i++) sum += new Point(i, -i).norm2();
  return sum;
}

const words = Array(40).fill("the quick brown fox jumps over the lazy dog".split(" ")).flat();
console.log(wrap(words, 30).length, mixed(20000), objects(20000));
