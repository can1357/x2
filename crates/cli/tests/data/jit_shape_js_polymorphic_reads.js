function read(row) { return row.value; }
function get(row, key) { return row[key]; }
function method(row) { return row.read().value; }
function own() { return this; }
const rows = [
  {value: 1, read: own}, {a: 0, value: 2, read: own},
  {b: 0, c: 0, value: 3, read: own}, {d: 0, value: 4, read: own},
  {e: 0, value: 5, read: own}, {f: 0, value: 6, read: own},
  {g: 0, value: 7, read: own}, {h: 0, value: 8, read: own},
];
function scan() {
  let total = 0;
  for (let i = 0; i < 8192; ++i) {
    const row = rows[i & 7];
    total += read(row) + get(row, 'value') + method(row);
  }
  return total;
}
console.log(scan());
// A hit that changes to an inherited property or an accessor must re-run JS lookup.
Object.setPrototypeOf(rows[1], {value: 20}); delete rows[1].value;
let visits = 0;
Object.defineProperty(rows[2], 'value', {get() { ++visits; return 30; }});
console.log(scan(), visits);
