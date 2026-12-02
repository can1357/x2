// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT-FILE: jit_map_hint_keys.js.out

// Map.get/has and Set.has of string keys built afresh for each lookup, in loops hot enough to
// be compiled, while the table's last lookup or insertion (which a trace may compare the query
// with) moves: other keys read in between, the hinted key deleted, cleared or overwritten, the
// table grown past its entry buffer, long and two-byte keys, and keys of other types that
// print alike. The expected output is node's.
const out = [];
const key = (w, h) => `${w}x${h ?? ""}`;

function lookups(maps, w, h) {
    let s = "";
    for (const m of maps) {
        const v = m.get(key(w, h));
        s += v === undefined ? "-" : String(v);
        s += m.has(key(w, h)) ? "+" : "!";
    }
    return s;
}
const maps = Array.from({ length: 8 }, (_, i) => new Map([[key(80), i], [80, "n"], [key(81, "z"), "z"]]));
const rows = [];
for (let round = 0; round < 30; round++) {
    const w = round % 7 === 6 ? 81 : 80;
    const h = round % 7 === 6 ? "z" : undefined;
    rows.push(lookups(maps, w, h));
    if (round === 10) maps[1].delete(key(80));
    if (round === 12) maps[1].set(key(80), "back");
    if (round === 14) maps[2].clear();
    if (round === 16) for (let i = 0; i < 40; i++) maps[3].set(key(i, "grow"), i);
    if (round === 18) maps[4].set(key(80), "new");
    if (round === 20) maps[5].get(80);
}
out.push(...new Set(rows));

// Long keys (past the inline compare) and two-byte keys, and a Set.
const long = "a key that is a good deal longer than sixteen units ";
const sets = [new Set([`${long}1`, "\u4e2d1"]), new Set([`${long}2`])];
let hits = "";
for (let round = 0; round < 20; round++) {
    const n = 1 + (round % 2);
    for (const set of sets) hits += set.has(`${long}${n}`) ? "L" : set.has(`\u4e2d${n}`) ? "W" : ".";
}
out.push(hits);

// A string key equal in content to a number key's spelling is another key.
const typed = new Map([[80, "number"], ["80", "string"]]);
let spelled = "";
for (let i = 0; i < 12; i++) spelled += typed.get(`${80 + (i % 2) * 0}`)[0] + (typed.get(80 + i * 0)[0]);
out.push(spelled);

console.log(out.join("\n"));
