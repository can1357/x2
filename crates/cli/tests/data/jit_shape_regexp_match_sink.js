// RegExp `exec` results the trace keeps virtual (no match array allocated) while the loop
// reads only groups, `index`, `length`, `input` and an `undefined` `groups`, and made real when
// they escape, are mutated, carry named groups, or an exit (a deopt in a callee) needs them.
const word = /([a-z]+)(\d*)/g;
const anchored = /^(\w+)\s+(\w+)?/;
const named = /(?<key>[a-z]+)=(?<value>\d+)/g;
const doc = "alpha12 beta gamma3 delta 44 ".repeat(20);

function readOnly(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    word.lastIndex = i % 150;
    const m = word.exec(doc);
    if (m) {
      s += m.index + m.length + m[0].length + m[1].length + (m[2] === "" ? 1 : 2);
      s += (m.input === doc ? 3 : 0) + (m.groups === undefined ? 5 : 0);
    }
  }
  return s;
}
function nonParticipating(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    const m = anchored.exec(i & 1 ? "one two" : "solo ");
    if (m) s += m[1].length + (m[2] === undefined ? 100 : m[2].length);
  }
  return s;
}
const kept = [];
function escape(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    word.lastIndex = i % 150;
    const m = word.exec(doc);
    if (m && i % 97 === 0) kept.push(m);
    if (m) s += m[0].length;
  }
  return s + kept.length + kept.reduce((a, m) => a + m.index + m[1].length + m.length, 0);
}
function mutate(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    const m = anchored.exec("first second");
    if ((i & 7) === 0) {
      m[1] = "changed";
      m.index = 99;
    }
    s += m[1].length + m.index;
    if ((i & 15) === 1) m.push("x");
    s += m.length;
  }
  return s;
}
function namedGroups(n) {
  let s = 0;
  const text = "a=1 bb=22 ccc=333";
  for (let i = 0; i < n; i++) {
    named.lastIndex = i % 12;
    const m = named.exec(text);
    if (m) s += m.groups.key.length * 10 + m.groups.value.length + m.index;
  }
  return s;
}
function helper(m, i) {
  const extra = i < 2500 ? 1 : "x";
  return m[1].length + (typeof extra === "number" ? extra : extra.length * 2) + m.index;
}
function deoptInCallee(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    word.lastIndex = i % 150;
    const m = word.exec(doc);
    if (m) s += helper(m, i);
  }
  return s;
}
function sticky(n) {
  const re = /(\w)(\w)?/y;
  let s = 0;
  for (let i = 0; i < n; i++) {
    re.lastIndex = i % 40;
    const m = re.exec("ab cd e fgh");
    s += m ? m.index * 3 + m.length + re.lastIndex + (m[2] === undefined ? 7 : 0) : -re.lastIndex - 1;
  }
  return s;
}
function unicode(n) {
  const re = /(\u{1F600})|(.)/gu;
  const text = "a😀b😀c";
  let s = 0;
  for (let i = 0; i < n; i++) {
    re.lastIndex = i % 8;
    const m = re.exec(text);
    s += m ? m.index + m[0].length + (m[1] === undefined ? 0 : 10) + re.lastIndex : 0;
  }
  return s;
}
console.log("match sink", readOnly(4000), nonParticipating(4000), escape(4000), mutate(4000),
  namedGroups(4000), deoptInCallee(5000), sticky(4000), unicode(4000));
