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

// A side which recorded an absent field must notice both a new own value and a
// new inherited accessor (including for a different computed key).
function optional(row, key) { return (row.optional ?? 0) + (row[key] ?? 0); }
const optionalRows = [{a:1}, {b:1, optional:3}, {optional:2, extra:4}, {d:1}];
function scanOptional() {
  let total = 0;
  for (let i = 0; i < 4096; i++) total += optional(optionalRows[i & 3], (i & 4) ? "extra" : "optional");
  return total;
}
if (scanOptional() !== 9728) throw Error("initial optional fields");
optionalRows[0].optional = 1;
Object.setPrototypeOf(optionalRows[3], {optional: 7});
let inheritedCalls = 0;
Object.defineProperty(Object.prototype, "extra", {configurable:true, get(){ inheritedCalls++; return 1; }});
try {
  if (scanOptional() !== 23552 || inheritedCalls !== 1536) throw Error("changed optional fields");
} finally { delete Object.prototype.extra; }
