// Dynamic-key stores into fresh objects. The trace is recorded with other lengths; later
// nine-unit keys that are not `__proto__` stay on it, while a computed `__proto__` (also
// nine units) still sets the prototype.
const short = ["a", "bb", "x".repeat(12)];
const nine = ["provider1", "modelName", "abcdefghi"];
const proto = "_".repeat(2) + "proto" + "__";
const marker = { marked: true };
function make(key, value) {
  const record = {};
  record[key] = value;
  return record;
}
let total = 0;
for (let i = 0; i < 6000; i++) {
  const record = make(i < 3000 ? short[i % 3] : nine[i % 3], i);
  total += Object.keys(record)[0].length;
}
const special = make(proto, marker);
console.log(total, Object.getPrototypeOf(special) === marker, Object.keys(special).length);
