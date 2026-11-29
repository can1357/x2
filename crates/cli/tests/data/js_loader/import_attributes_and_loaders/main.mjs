// RUN: %s
// STDOUT: main.out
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
console.log(j(Object.keys(json)), json.a, j(json.default), j(json.nested));
console.log(j(list), j(Object.keys(listNs)), listNs.__esModule);
console.log(j(Object.keys(jsonc)), j(jsonc.default));
console.log(j(Object.keys(toml)), toml.title, j(toml.owner));
console.log(j(text), j(Object.keys(textNs)));
console.log(j(asText));
console.log(rel(asFile), j(Object.keys(fileNs)), rel(fileNs.default));
console.log(j(md), j(py));
const dynText = await import("./data.json", { with: { type: "text" } });
console.log(j(Object.keys(dynText)), dynText.default === asText);
const dynJson = await import("./data.json");
console.log(dynJson === json);
