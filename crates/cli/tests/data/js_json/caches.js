// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit-stress %s
// STDOUT-FILE: caches.out
const out = [];
// Many layouts, parsed repeatedly: more than the parser's layout windows.
const docs = [];
for (let round = 0; round < 3; round++)
  for (let width = 1; width <= 8; width++)
    for (let variant = 0; variant < 3; variant++) {
      const keys = Array.from({ length: width }, (_, i) => `k${variant}_${i}`);
      docs.push(JSON.parse("{" + keys.map((k, i) => `"${k}": ${i * round}`).join(",") + "}"));
    }
out.push(docs.length, JSON.stringify(docs[0]), JSON.stringify(docs[docs.length - 1]));
// Repeated wider shapes get independent mutable rows. A duplicate overwrites
// its value without moving its key, including after crossing the buffer limit.
for (const width of [7, 8, 64, 65]) {
    const parts = Array.from({length: width}, (_, i) => `"k${i}":"repeat"`);
    const body = "{" + parts.join(",") + "}";
    const duplicate = "{" + parts.join(",") + ',"k1":3}';
    const rows = JSON.parse("[" + [body, body, body, duplicate, duplicate, body].join(",") + "]" + " ".repeat(2048));
    rows[0].k0 = 1;
    if (rows[1].k0 !== "repeat" || rows[5].k1 !== "repeat" ||
        rows[4].k1 !== 3 || Object.keys(rows[3]).join() !== parts.map((_, i) => `k${i}`).join()) {
        throw new Error(`wide JSON row ${width}`);
    }
}
const geo = '{"type":"Feature","properties":{"name":"x"},"geometry":{"type":"Polygon","coordinates":[[1.5,2]]}}';
const many = Array.from({ length: 4 }, () => JSON.parse(geo));
out.push(JSON.stringify(many) === "[" + Array(4).fill(geo).join(",") + "]");
// One layout shared by several objects; one of them gains toJSON or an index key later.
const rows = JSON.parse('[{"a":1,"b":2},{"a":3,"b":4},{"a":5,"b":6}]');
out.push(JSON.stringify(rows));
rows[1].toJSON = function () { return "row" + this.a; };
out.push(JSON.stringify(rows));
delete rows[1].toJSON;
rows[2][0] = "index";
out.push(JSON.stringify(rows));
out.push(JSON.stringify(JSON.parse('{"b":1,"1":2,"0":3}')));
out.push(JSON.stringify([{ toJSON() { return 7; } }, { x: 1 }, { toJSON() { return 8; } }]));
// Keys and strings that need escapes, repeated so remembered answers are reused.
const esc = { "q\"k": "a\\b", "t\tk": "\u00e9\u2028", "c\u007f": "\u007f", plain: "p" };
esc["s" + "\ud800"] = "\udc00x";
out.push(JSON.stringify([esc, esc, esc]));
// Numbers around the notation cutoffs, repeated past the spelling cache's sets.
const nums = [0, -0, 1e-7, 1e-6, 1.25e-6, 1e20, -1e20, 1e21, 5e-324, 1.7976931348623157e308,
  123.456, -65.61361699999998, 1e16, 1.5e-5, 1 / 3, 2 ** 53, -(2 ** 31), NaN, Infinity];
out.push(JSON.stringify([nums, nums, nums]));
out.push(JSON.stringify(Array.from({ length: 300 }, (_, i) => i * 0.37)).slice(0, 120));
out.push(JSON.stringify({ k: [1, "x", null, true, false, [], {}] }, null, 2));
// Wide source units whose low byte is JSON syntax must neither end a string nor start a token.
for (const wide of ["\u0122\u015c\u0100", "\u{10022}\u{1005c}"]) {
    const doc = '{"' + wide + '":["ÿ","' + wide + '\\nÿ","repeat","repeat",12.5]}';
    const row = JSON.parse(doc + " ".repeat(2048));
    if (row[wide][0] !== "ÿ" || row[wide][1] !== wide + "\nÿ" || row[wide][4] !== 12.5)
        throw new Error("wide JSON string or number");
    try { JSON.parse("[" + wide + "]"); throw new Error("accepted non-ASCII token"); }
    catch (e) { if (!(e instanceof SyntaxError)) throw e; }
}
// The general writer must see the same gaps and invoke hooks exactly once after bailing out.
for (const gap of ["é", "\0x", "123456789😀", "\ud800"]) {
    const data = {a: [[], {}], b: {c: 1}};
    const expected = JSON.stringify(data, (k, v) => v, gap);
    if (JSON.stringify(data, null, gap) !== expected) throw new Error("compact indent");
    let calls = 0;
    data.b = {toJSON() { calls++; return {c: 1}; }};
    if (JSON.stringify(data, null, gap) !== expected || calls !== 1) throw new Error("indent fallback");
}
// A missing value in a dense array becomes null; an undefined property is
// omitted without leaving a comma or indentation, even across repeated layouts.
for (const gap of [undefined, 2]) {
    const values = [{a: undefined, b: 1}, {a: 2, b: undefined}, {a: undefined, b: undefined}, undefined];
    if (JSON.stringify(values, null, gap) !== JSON.stringify(values, (_, x) => x, gap))
        throw new Error("undefined array element or object property");
}
console.log(out.join("\n"));
