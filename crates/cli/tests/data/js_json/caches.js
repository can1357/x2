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
console.log(out.join("\n"));
