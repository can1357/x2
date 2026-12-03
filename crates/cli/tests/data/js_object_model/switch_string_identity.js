// RUN: %s
// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit=on --jit-hotloop=4 --gc-stress %s
// RUN: --jit-stress %s
// RUN: --deopt-stress %s
// RUN: --baseline-stress %s
// RUN: --gc-verify %s
// STDOUT-FILE: switch_string_identity.out
// Hot `switch` statements over strings: the same string object, equal strings built at
// run time, strings that select the default arm, scrutinees of other types against string
// and mixed tables, duplicate and computed case labels, fallthrough, and one site whose
// scrutinee changes identity, value and type mid-loop.
const lines = [];
const note = (label, value) => lines.push(`${label}: ${value}`);

function kind(type) {
	switch (type) {
		case "agent_start": return 1;
		case "agent_end": return 2;
		case "turn_start": return 3;
		case "turn_end": return 4;
		case "message_start": return 5;
		case "message_update": return 6;
		case "message_end": return 7;
		case "tool_execution_start": return 8;
		case "tool_execution_update": return 9;
		case "tool_execution_end": return 10;
		case "": return 11;
		case "é": return 12;
		case "\u{1F600}": return 13;
		default: return 0;
	}
}
function mixed(value) {
	switch (value) {
		case "1": return "string one";
		case 1: return "number one";
		case true: return "true";
		case null: return "null";
		case undefined: return "undefined";
		case "true": return "string true";
		case 0: return "zero";
		case "null": return "string null";
		default: return "default";
	}
}
function fallthrough(type) {
	const out = [];
	switch (type) {
		case "a": out.push("a");
		case "b": out.push("b"); break;
		case "c": out.push("c");
		default: out.push("d");
		case "e": out.push("e");
	}
	return out.join("");
}
function duplicate(type) {
	switch (type) {
		case "x": return "first x";
		case "y": return "y";
		case "x": return "second x";
		default: return "none";
	}
}
const label = "comp";
let evaluated = 0;
function computed(type) {
	switch (type) {
		case `${label}uted`: return "template";
		case (evaluated++, "side"): return "side";
		case label + "!": return "concat";
		default: return "none";
	}
}
function hot(fn, values, n = 400) {
	const seen = [];
	for (let i = 0; i < n; i++) {
		const value = String(fn(values[i % values.length]));
		if (!seen.includes(value)) seen.push(value);
	}
	return seen.join(",");
}
const built = (...parts) => parts.join("");

note("same object", hot(kind, ["message_update"]));
note("built equal", hot(kind, [built("message", "_", "update")]));
const events = [{ type: "message_update" }, { type: built("message_", "update") }, { type: "message_end" }];
let sum = 0;
for (let i = 0; i < 600; i++) sum += kind(events[i % 3].type);
note("mixed identities", sum);
note("default", hot(kind, ["nothing", built("message_", "updat"), "message_update ", "MESSAGE_UPDATE"]));
note("empty and wide", hot(kind, ["", "é", built("\u00e9"), "\u{1F600}", "e\u0301"]));
note("all cases", hot(kind, ["agent_start", "agent_end", "turn_start", "turn_end", "message_start", "message_update", "message_end", "tool_execution_start", "tool_execution_update", "tool_execution_end"]));
note("other types", hot(kind, [6, null, undefined, true, { toString: () => "message_update" }, ["message_update"], new String("message_update"), Symbol.iterator, 1n, NaN]));
note("mixed table", hot(mixed, ["1", 1, true, null, undefined, "true", 0, -0, "null", "0", 1.0, built("tr", "ue"), NaN, 1n, "", false]));
note("fallthrough", hot(fallthrough, ["a", "b", "c", "e", "z", built("a")]));
note("duplicate", hot(duplicate, ["x", "y", built("x"), "z"]));
note("computed", `${hot(computed, ["computed", "side", "comp!", "comp", built("si", "de")])} ${evaluated > 0}`);

// One site, the scrutinee changing identity, then value, then type.
const phases = [];
let value = "turn_end";
for (let i = 0; i < 800; i++) {
	if (i === 200) value = built("turn_", "end");
	if (i === 400) value = "tool_execution_end";
	if (i === 500) value = 4;
	if (i === 600) value = built("no", "ne");
	if (i === 700) value = "turn_end";
	const result = kind(value);
	if (phases[phases.length - 1] !== result) phases.push(result);
}
note("phases", phases.join(","));

console.log(lines.join("\n"));
