// A loop that execs a global RegExp from a moving `lastIndex` and reads only `index`,
// `length` and a group of the result: the trace keeps the match array virtual (a sunk
// `NEWMATCH`), reading the positions `js_regexp_find` leaves, and allocates no array.
const word = /([a-z]+)(\d*)/g;
const doc = "alpha12 beta gamma3 delta 44 ".repeat(20);
function scan(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    word.lastIndex = i % 150;
    const m = word.exec(doc);
    if (m) s += m.index + m.length + m[1].length;
  }
  return s;
}
console.log("match virtual", scan(5000));
