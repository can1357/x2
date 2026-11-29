// RUN: %tiers %s
// STDOUT: ok

function read(row) { return row.namedReadCacheValue; }
function call(row) { return row.namedReadCacheMethod(); }
function original() { return this.id; }
function changed() { return this.id + 20; }
function check(value, expected) {
  if (value !== expected) throw new Error(`got ${value}, expected ${expected}`);
}

const root = Object.prototype;
const parent = { namedReadCacheMethod: original };
const middle = Object.create(parent);
const rows = [];
for (let id = 0; id < 24; id++) {
  const row = { ["shape" + id]: id, id };
  Object.setPrototypeOf(row, middle);
  rows.push(row);
}
for (let i = 0; i < 2400; i++) {
  const row = rows[i % rows.length];
  check(read(row), undefined);
  check(call(row), row.id);
}

root.namedReadCacheValue = 7;
try {
  for (const row of rows) check(read(row), 7);
  parent.namedReadCacheValue = 8;
  for (const row of rows) check(read(row), 8);
  delete parent.namedReadCacheValue;
  for (const row of rows) check(read(row), 7);
} finally {
  delete root.namedReadCacheValue;
}
for (const row of rows) check(read(row), undefined);
parent.namedReadCacheMethod = changed;
for (const row of rows) check(call(row), row.id + 20);
 
let gets = 0;
Object.defineProperty(parent, "namedReadCacheValue", {
  configurable: true,
  get() { gets++; return this.id + 10; },
});
for (const row of rows) check(read(row), row.id + 10);
check(gets, rows.length);
Object.defineProperty(parent, "namedReadCacheMethod", {
  configurable: true,
  get() { gets++; return changed; },
});
for (const row of rows) check(call(row), row.id + 20);
check(gets, rows.length * 2);

const row = rows[0];
Object.defineProperty(row, "namedReadCacheValue", { configurable: true, value: 31 });
check(read(row), 31);
delete row.namedReadCacheValue;
check(read(row), 10);

row.__proto__ = { namedReadCacheValue: 32, namedReadCacheMethod: original };
check(read(row), 32);
check(call(row), 0);

let traps = 0;
Object.setPrototypeOf(middle, new Proxy({}, {
  get(_target, name, receiver) {
    traps++;
    return name === "namedReadCacheMethod" ? original : receiver.id + 40;
  },
}));
for (const row of rows.slice(1)) {
  check(read(row), row.id + 40);
  check(call(row), row.id);
}
check(traps, (rows.length - 1) * 2);

Object.setPrototypeOf(middle, null);
for (const row of rows.slice(1)) check(read(row), undefined);
console.log("ok");
