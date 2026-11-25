// Oracle: bun and x2 print identical stdout for this file.
import { YAML } from "bun";

const theme = YAML.parse(`
base: &base
  colors: ["#303030", blue]
  modes:
    - name: dark
      active: true
    - name: bright
      active: false
copy: *base
current:
  <<: *base
  modes: []
literal: |-
  hello
  world
folded: >
  first
  second
`);
console.log(JSON.stringify(theme), theme.base === theme.copy, theme.current.colors === theme.base.colors);
console.log(JSON.stringify(YAML.parse("---\na: 0o10\na: 0x10\nb: 2020-01-01\n---\n[yes, false, null]")));
console.log(JSON.stringify(YAML.parse(new Uint8Array([102, 58, 32, 49]))));
const blocks = YAML.parse("# config\r\nroot:\r\n  values:\r\n    - -0\r\n    - 'true'\r\n    - false # comment\r\n  empty:\r\n  __proto__: own\r\n  host: https://example.org\r\n  host: final\r\n");
console.log(JSON.stringify(blocks), Object.is(blocks.root.values[0], -0), Object.hasOwn(blocks.root, "__proto__"));
for (const yaml of [
	"k: 'a # b'\nx: 'a''b'",
	"start: 1\nlist:\n- first\n- second",
	"start: 1\nfold: text\n  continued",
	"start: 1\n---\nend: true",
	"x: !!str true\ny: !!int -0x10",
]) console.log(JSON.stringify(YAML.parse(yaml)));
const cycle = YAML.parse("&root {self: *root}");
console.log(cycle.self === cycle, YAML.stringify(cycle));
const shared = { note: "two\nlines", flag: "true" };
const object = { items: [shared, { x: 1, child: [0, -1] }, shared], empty: [], reserved: "a: b" };
for (const indent of [0, 2, 4, "\t"]) console.log(JSON.stringify(YAML.stringify(object, null, indent)));
for (const input of ["a: [1,", "a: 'unterminated", "a: *missing", 'x: "\\q"', "a\0b", "&a {x: {<<: *a}}"]) {
	try { console.log(YAML.parse(input)); } catch (e) { if (e instanceof Error) console.log(e.name, e.message); else throw e; }
}
// Documents the native block scanner covers: any string width, single-line flow
// collections, quoted escapes, anchors/aliases of whole nodes, compact entries.
const covered = YAML.parse([
	"name: ünïcode — 😀 key",
	"ключ: [text, image, 'it''s', \"\\u00e9\\x41\\t\\\"q\\\"\\U0001F600\"]",
	"cost: { input: 0.12, output: 2.5, cacheRead: 0, flag: true, none: ~ }",
	"empty: []",
	"map: {}",
	"nested: [1, [2, [3]], {k: v, url: http://x:80/a}]",
	"thinking: &shared",
	"  efforts: [low, high]",
	"  effortMap: { medium: high }",
	"again: *shared",
	"scalar: &s \"x # y\"",
	"copy: *s",
	"models:",
	"  - id: a",
	"    tags: [x]",
	"  - id: b",
	"    thinking: *shared",
	"  - - inner",
	"    - [z]",
	"path: /usr/bin/env",
	"var: $HOME/(x)",
].join("\n"));
console.log(JSON.stringify(covered), covered.again === covered.thinking, covered.models[1].thinking === covered.thinking);
for (const yaml of [
	"a: [1,]", "a: [1,,2]", "a: {b}", "a: {b: }", "a: [b: c]", "a: [x] y", "a: \"\\q\"", "a: \"\\uD83D\\uDE00\"",
	"a: *missing", "a: &x\nb: *x", "- &x k: v", "a: [b,\n  c]", "a: 'x\n  y'", "a: {'<<': 1}", "a: \"<<\"",
]) {
	try { console.log(JSON.stringify(YAML.parse(yaml))); } catch (e) { if (e instanceof Error) console.log(e.name, e.message); else throw e; }
}
const selfRef = YAML.parse("a: &x\n  b: *x\n  c: 1");
console.log(selfRef.a.b === selfRef.a, selfRef.a.c);
