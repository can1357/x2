// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit-stress %s
// RUN: --deopt-stress %s
// RUN: --gc-verify %s
// RUN: --jit=on --jit-hotloop=4 --gc-stress %s
// STDOUT-FILE: accessor_literal_sites.out
"use strict";
// One read site, one write site and one inherited-read site see every storage an object
// with these keys can have: an accessor literal sharing its template, the same after it
// took its own table, plain literals of the same and of other keys, objects grown or shrunk
// out of their literal, and objects inheriting from each. What one layout taught a site
// must never be applied to another.
const lines = [];
const note = (label, value) => lines.push(`${label}: ${value}`);

const kinds = [
  i => ({ a: i, get g() { return "getter" + i; }, h: i + 1, z: "z" }),          // accessor literal
  i => ({ a: i, g: "data" + i, get h() { return i + 2; }, z: "z" }),            // same keys, other accessor
  i => ({ a: i, g: "plain" + i, h: i + 3, z: "z" }),                            // plain literal, same keys
  i => ({ a: i, get g() { return "both" + i; }, set g(v) { this.a = v; }, get h() { return this.a + 4; }, z: "z" }),
  i => { const o = { a: i, get g() { return "own table" + i; }, h: i + 5, z: "z" }; o.extra = 1; return o; },
  i => { const o = { a: i, get g() { return "redefined"; }, h: i + 6, z: "z" }; Object.defineProperty(o, "g", { value: "now data" + i, writable: true, enumerable: true, configurable: true }); return o; },
  i => { const o = { a: i, g: "deleted h" + i, h: 0, z: "z" }; delete o.h; return o; },
  i => { const o = { a: i, h: i + 8, z: "z" }; Object.defineProperty(o, "g", { get() { return "defined" + this.a; }, enumerable: true, configurable: true }); return o; },
  i => { const o = { z: "z", h: i + 9 }; for (let k = 0; k < 12; k++) o["k" + k] = k; o.g = "grown" + i; o.a = i; return o; },
  i => Object.freeze({ a: i, get g() { return "frozen" + i; }, h: i + 10, z: "z" }),
  i => ({ g: "short" + i }),
  i => { const o = { a: i, get g() { return "no proto" + i; }, h: i + 12, z: "z" }; Object.setPrototypeOf(o, null); return o; },
];

const readG = object => object.g;
const readH = object => object.h;
const readA = object => object.a;
const readZ = object => object.z;
const readMissing = object => object.missing;
const writeA = (object, value) => { object.a = value; };
const writeG = (object, value) => { object.g = value; };

// Fresh objects of every kind through the same sites.
let digest = 0, text = "";
const hash = value => { const s = String(value); for (let i = 0; i < s.length; i++) digest = (digest * 31 + s.charCodeAt(i)) | 0; };
for (let round = 0; round < 240; round++) {
  const object = kinds[round % kinds.length](round);
  const child = Object.create(object);
  const row = [readG(object), readH(object), readA(object), readZ(object), readMissing(object), readG(child), readH(child), readA(child), readZ(child), readMissing(child)];
  row.forEach(hash);
  if (round >= 228) text += row.join(",") + ";";
}
note("fresh", `${digest} ${text}`);

// Long-lived objects: reads, then writes, then reads again, interleaved across kinds.
const live = kinds.map((make, k) => make(k));
const children = live.map(object => Object.create(object));
let acc = 0, refused = 0;
for (let round = 0; round < 3000; round++) {
  const k = round % live.length;
  const object = live[k], child = children[k];
  hash(readG(object)); hash(readH(child)); hash(readZ(child));
  if (round % 7 === 3) { try { writeA(object, round); acc++; } catch (error) { refused++; } }
  if (round % 11 === 5) { try { writeG(object, "w" + round); acc++; } catch (error) { refused++; } }
  if (round % 13 === 6) { try { writeA(child, -round); acc++; } catch (error) { refused++; } }
  hash(readA(object)); hash(readA(child)); hash(readG(child));
}
note("live", `${digest} ${acc} ${refused}`);
note("final", live.map((object, k) => `${k}:${readG(object)}/${readH(object)}/${readA(object)}/${Object.keys(object).length}/${readA(children[k])}`).join(" "));

// An accessor literal changes storage while the sites are hot on it.
const shifting = [];
for (let i = 0; i < 6; i++) shifting.push(kinds[0](i));
let shifted = "";
for (let round = 0; round < 600; round++) {
  const object = shifting[round % shifting.length];
  if (round === 150) shifting[1].late = 1;
  if (round === 250) delete shifting[2].g;
  if (round === 350) Object.defineProperty(shifting[3], "h", { get() { return "h getter"; }, configurable: true });
  if (round === 450) Object.freeze(shifting[4]);
  if (round === 550) Object.setPrototypeOf(shifting[5], { missing: "found" });
  const row = `${readG(object)}|${readH(object)}|${readA(object)}|${readMissing(object)}`;
  hash(row);
  if (round >= 594) shifted += row + ";";
}
note("shifting", `${digest} ${shifted}`);
console.log(lines.join("\n"));
