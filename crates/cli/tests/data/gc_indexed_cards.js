// RUN: %tiers --jit-hotloop=3 --gc-verify %s
// RUN: %tiers --jit-hotloop=3 --gc-stress %s
// STDOUT: survived

const CARD = 128;
const SIZE = 4096;

function item(n) {
  return [n];
}

function fillCards(array, offset, base) {
  for (let i = 0; i < SIZE; i += CARD) {
    array[i + offset] = item(base + i);
  }
}

function checkCards(array, offset, base) {
  for (let i = 0; i < SIZE; i += CARD) {
    if (array[i + offset][0] !== base + i) throw Error(`card ${i / CARD}`);
  }
}

function abandonedOwner() {
  const array = new Array(SIZE).fill(null);
  Bun.gc(false);
  fillCards(array, 0, 1000);
}

// The full sweep can retire the abandoned owner and reuse its address below.
abandonedOwner();
Bun.gc(true);
const dense = new Array(SIZE).fill(null);
const small = new Array(8).fill(null);
const sparse = new Array(1 << 16);
const dict = {};
const keys = [];
for (let i = 0; i < 2048; i++) {
  const key = `p${i}`;
  keys.push(key);
  dict[key] = null;
}
Bun.gc(false);

function overwriteNamed(map, start) {
  for (let i = 0; i < 24; i++) map.p129 = item(start + i);
}

function overwrite(map, key, start) {
  for (let i = 0; i < 24; i++) map[key] = item(start + i);
}

for (let round = 0; round < 3; round++) {
  const base = round * SIZE;
  // The second pass rewrites already dirty cards before the collection.
  fillCards(dense, 0, base);
  fillCards(dense, 1, base + 1);
  for (let j = 0; j < 32; j++) small[j & 7] = item(base + j);
  sparse[129] = item(base + 129);
  sparse[65001] = item(base + 65001);
  overwriteNamed(dict, base + 100);
  overwrite(dict, keys[1701], base + 200);
  Bun.gc(round === 1);
  checkCards(dense, 0, base);
  checkCards(dense, 1, base + 1);
  if (small[0][0] !== base + 24 || small[7][0] !== base + 31) throw Error('small');
  if (sparse[129][0] !== base + 129 || sparse[65001][0] !== base + 65001 || 1024 in sparse) {
    throw Error('sparse');
  }
  if (dict[keys[129]][0] !== base + 123 || dict[keys[1701]][0] !== base + 223) {
    throw Error('dict');
  }
}
console.log('survived');
