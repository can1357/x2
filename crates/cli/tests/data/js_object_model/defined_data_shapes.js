// RUN: %s
// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit=on --jit-hotloop=4 --gc-stress %s
// RUN: --jit-stress %s
// RUN: --deopt-stress %s
// RUN: --baseline-stress %s
// RUN: --gc-verify %s
// STDOUT-FILE: defined_data_shapes.out
// `Object.defineProperty` with data descriptors on compact objects (literals, objects made
// by `Object.create`, objects with accessors), arrays, functions, class instances and
// prototypes: every writable/enumerable/configurable combination, redefinition, later
// strict writes, deletion, freezing and sealing, descriptor round
// trips, enumeration, and hot sites that define the same key on each new object. Extra
// seeds come from the command line.
const lines = [];
const note = (label, value) => lines.push(`${label}: ${value}`);

function random(seed) {
	let state = seed >>> 0 || 1;
	return n => {
		state ^= state << 13; state >>>= 0;
		state ^= state >>> 17;
		state ^= state << 5; state >>>= 0;
		return state % n;
	};
}
function strictWrite(o, k, v) {
	"use strict";
	try { o[k] = v; return `ok ${String(o[k])}`; } catch (error) { return error.constructor.name; }
}
function strictDelete(o, k) {
	"use strict";
	try { return String(delete o[k]); } catch (error) { return error.constructor.name; }
}
function show(o, k) {
	const d = Object.getOwnPropertyDescriptor(o, k);
	if (!d) return "none";
	const kind = "value" in d ? `v=${String(d.value)}` : `g=${typeof d.get}/s=${typeof d.set}`;
	return `${kind} ${d.writable ? "w" : "-"}${d.enumerable ? "e" : "-"}${d.configurable ? "c" : "-"}`;
}
function summary(o) {
	const own = Reflect.ownKeys(o).filter(k => typeof k === "string" && k !== "length" && k !== "name" && k !== "prototype");
	const forIn = [];
	for (const k in o) forIn.push(k);
	let json;
	try { json = JSON.stringify(o); } catch { json = "cyclic"; }
	return `own=${own.join(",")} keys=${Object.keys(o).join(",")} in=${forIn.join(",")} json=${typeof o === "function" ? "fn" : json} spread=${Object.keys({ ...o }).join(",")}`;
}
function attempt(fn) {
	try { return String(fn()); } catch (error) { return error.constructor.name; }
}

class Point { constructor() { this.x = 1; } get twice() { return this.x * 2; } }
const parent = { inherited: "p", get viaGetter() { return `g-${this.a}`; } };
const makers = [
	() => ({}),
	() => ({ a: 1, b: 2 }),
	() => Object.create(parent),
	() => Object.create(null),
	() => ({ a: 1, get acc() { return this.a; } }),
	() => [1, 2, 3],
	() => function named() {},
	() => new Point(),
	() => Object.create(Point.prototype),
	() => { const o = { a: 1 }; Object.defineProperty(o, "acc", { get() { return 7; }, configurable: true }); return o; },
];
const keys = ["a", "b", "ui", "k3", "acc", "k0", "inherited", "viaGetter"];

function run(seed) {
	const pick = random(seed);
	const out = [];
	for (let round = 0; round < 12; round++) {
		const which = pick(makers.length);
		const o = makers[which]();
		const log = [`m${which}`];
		for (let step = 0; step < 14; step++) {
			const k = keys[pick(keys.length)];
			switch (pick(12)) {
				case 0: case 1: case 2: case 3: {
					const bits = pick(8);
					const d = { value: `v${round}${step}` };
					if (pick(4)) d.writable = (bits & 1) !== 0;
					if (pick(4)) d.enumerable = (bits & 2) !== 0;
					if (pick(4)) d.configurable = (bits & 4) !== 0;
					log.push(`def ${k} ${attempt(() => (Object.defineProperty(o, k, d), show(o, k)))}`);
					break;
				}
				case 4: log.push(`set ${k} ${strictWrite(o, k, `s${step}`)} ${String(o[k])}`); break;
				case 5: log.push(`sset ${k} ${strictWrite(o, k, `t${step}`)}`); break;
				case 6: log.push(`del ${k} ${strictDelete(o, k)} ${k in o}`); break;
				case 7: log.push(`get ${k} ${String(o[k])} ${show(o, k)}`); break;
				case 8: log.push(`redef ${k} ${attempt(() => (Object.defineProperty(o, k, { value: step }), show(o, k)))}`); break;
				case 9: {
					const op = ["freeze", "seal", "preventExtensions"][pick(3)];
					if (pick(3) === 0) { Object[op](o); log.push(`${op} ${Object.isFrozen(o)}${Object.isSealed(o)}${Object.isExtensible(o)}`); }
					break;
				}
				case 10: log.push(`acc ${k} ${attempt(() => (Object.defineProperty(o, k, { get() { return `got${step}`; }, enumerable: pick(2) === 0, configurable: pick(2) === 0 }), show(o, k)))}`); break;
				default: log.push(`sum ${summary(o)}`);
			}
		}
		log.push(summary(o), keys.map(k => show(o, k)).join("|"));
		out.push(log.join("; "));
	}
	return out.join("\n");
}

// Hot sites: each new object takes the same define.
function scoped(ctx, ui) {
	const o = Object.create(ctx);
	Object.defineProperty(o, "ui", { value: ui, enumerable: true, configurable: true });
	return o;
}
function tagged(i) {
	const o = { id: i };
	Object.defineProperty(o, "hidden", { value: i * 2, writable: true });
	Object.defineProperty(o, "fixed", { value: "f", enumerable: true });
	return o;
}
const ctx = { cwd: "/", get model() { return `model-${this.ui}`; }, hasUI: true };
let acc = 0;
const seen = new Set();
for (let i = 0; i < 600; i++) {
	const s = scoped(ctx, i & 3);
	acc += s.ui + (s.hasUI ? 1 : 0);
	if (i === 300) ctx.extra = "x";
	const t = tagged(i);
	strictWrite(t, "fixed", "changed");
	t.hidden += 1;
	if (i % 150 === 0) {
		seen.add(`${s.model} ${s.cwd} ${s.extra} ${show(s, "ui")} ${strictWrite(s, "ui", 9)} ${strictWrite(s, "ui", 8)} ${Object.keys(s)} ${JSON.stringify(t)} ${show(t, "hidden")} ${show(t, "fixed")} ${t.hidden} ${strictWrite(t, "fixed", 1)}`);
		delete s.ui;
		seen.add(`${s.ui} ${show(s, "ui")} ${Object.getPrototypeOf(s) === ctx}`);
		Object.setPrototypeOf(s, { ui: "other" });
		seen.add(`${s.ui} ${s.cwd}`);
	}
}
note("hot", `${acc} ${[...seen].join(" # ")}`);

const seeds = process.argv.length > 2 ? process.argv.slice(2).map(Number) : [1, 2, 3, 4, 5, 6];
for (const seed of seeds) note(`seed ${seed}`, `\n${run(seed)}`);
console.log(lines.join("\n"));
