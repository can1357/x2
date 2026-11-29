// RUN: %s
// UNSET: NODE_ENV
import * as json from "./data.json";
import list from "./list.json";
import * as listNs from "./list.json";
import * as jsonc from "./data.jsonc";
import * as toml from "./data.toml";
import text from "./note.txt";
import * as textNs from "./note.txt";
import asText from "./data.json" with { type: "text" };
import asFile from "./note.txt" with { type: "file" };
import * as fileNs from "./blob.bin";
import md from "./doc.md";
import py from "./script.py";
const j = (v) => JSON.stringify(v);
const rel = (v) => String(v).replaceAll(import.meta.dir, ".");
// STDOUT: ["a","default","nested"] 1 {"a":1,"nested":{"b":[1,2]},"default":9} {"b":[1,2]}
console.log(j(Object.keys(json)), json.a, j(json.default), j(json.nested));
// STDOUT: [1,2,3] ["__esModule","default"] true
console.log(j(list), j(Object.keys(listNs)), listNs.__esModule);
// STDOUT: ["c","d","default"] {"c":1,"d":[1,2]}
console.log(j(Object.keys(jsonc)), j(jsonc.default));
// STDOUT: ["default","owner","title"] t {"name":"n","nums":[1,2]}
console.log(j(Object.keys(toml)), toml.title, j(toml.owner));
// STDOUT: "hello\nworld\n" ["default"]
console.log(j(text), j(Object.keys(textNs)));
// STDOUT: "{\"a\":1,\"nested\":{\"b\":[1,2]},\"default\":9}\n"
console.log(j(asText));
// STDOUT: ./note.txt ["__esModule","default"] ./blob.bin
console.log(rel(asFile), j(Object.keys(fileNs)), rel(fileNs.default));
// STDOUT: "# Heading\n" "print(\"hi\")\n"
console.log(j(md), j(py));
const dynText = await import("./data.json", { with: { type: "text" } });
// STDOUT: ["default"] true
console.log(j(Object.keys(dynText)), dynText.default === asText);
const dynJson = await import("./data.json");
// STDOUT: true
console.log(dynJson === json);
