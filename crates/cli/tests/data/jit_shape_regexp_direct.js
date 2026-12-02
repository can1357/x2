// RegExp `exec` and `test` on string subjects in hot loops: the trace runs the compiled program
// itself (`js_regexp_match_end`, `js_regexp_find`) with `lastIndex` read in place and, for a
// global or sticky RegExp, written by the trace.
const doc = "Prose with **bold**, _italic_, `inline code`, a [link](https://example.com/docs).\n".repeat(8);
const word = /^[a-zA-Z]+/;
const escape = /^\\([!"#$%&'()*+,\-./:;<=>?@[\\\]^_`{|}~])/;
const sticky = /[*_`[\\]/y;
const global = /[*_`[\\]/g;

function anchored(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    const m = word.exec(i & 1 ? "Prose with" : "  x");
    if (m) s += m[0].length;
    if (escape.exec(i & 3 ? "Prose" : "\\*")) s += 100;
  }
  return s;
}
function tests(n) {
  let s = 0;
  for (let i = 0; i < n; i++) if (word.test(i & 1 ? "Prose with" : "1x")) s++;
  return s;
}
function stickyTests(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    sticky.lastIndex = i % 200;
    if (sticky.test(doc)) s += sticky.lastIndex;
  }
  return s;
}
function globalExecs(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    global.lastIndex = i % 200;
    const m = global.exec(doc);
    if (m) s += m.index + global.lastIndex;
  }
  return s;
}
console.log("regexp direct", anchored(5000), tests(5000), stickyTests(5000), globalExecs(5000));
