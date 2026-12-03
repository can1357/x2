// RUN: %s
// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit=on --jit-hotloop=4 --gc-stress %s
// RUN: --jit-stress %s
// RUN: --deopt-stress %s
// RUN: --baseline-stress %s
// RUN: --gc-verify %s
// STDOUT-FILE: accessor_absent_read.out
// Hot reads of a name that an object with accessors lacks (an optional member of an
// object literal with getters), across every change that must retire the cached
// `undefined`: the key added as own data or as an own getter, defined on and deleted
// from `Object.prototype` as data and as a getter using `this`, the receiver's
// prototype replaced, mutated, frozen or made a proxy, a sibling of the same literal
// site changed instead, and a call of the absent member.
const lines = [];
const note = (label, value) => lines.push(`${label}: ${value}`);

function make(tag) {
	return {
		tag,
		run: () => tag,
		get theme() {
			return `theme-${this.tag}`;
		},
		stop: () => {},
		get mode() {
			return "m";
		},
	};
}
function read(o) {
	return o.optional;
}
function readTwo(o) {
	const a = o.optional;
	const b = o.other;
	return `${a}/${b}/${o.theme}`;
}
function call(o) {
	return o.optional?.(1);
}
function hot(fn, o, n = 300) {
	let last;
	const seen = new Set();
	for (let i = 0; i < n; i++) {
		last = fn(o);
		seen.add(String(last));
	}
	return [...seen].join(",");
}

const a = make("a");
const b = make("b");
note("absent", hot(read, a));
note("absent two", hot(readTwo, a));
note("absent call", hot(call, a));
note("sibling", hot(read, b));

// Own data added to one receiver: its sibling keeps the layout and the miss.
a.optional = 1;
note("own data", hot(read, a));
note("sibling after add", hot(read, b));
delete a.optional;
note("own deleted", hot(read, a));

// An own getter using `this`.
Object.defineProperty(b, "optional", { get() { return `got-${this.tag}`; }, configurable: true });
note("own getter", hot(read, b));
delete b.optional;
note("getter deleted", hot(read, b));

// The key appears on Object.prototype mid-loop, as data and as a getter, and goes again.
const c = make("c");
const steps = [];
for (let i = 0; i < 400; i++) {
	if (i === 100) Object.prototype.optional = "root";
	if (i === 200) Object.defineProperty(Object.prototype, "optional", { get() { return `root-${this.tag}`; }, configurable: true });
	if (i === 300) delete Object.prototype.optional;
	const value = String(read(c));
	if (steps[steps.length - 1] !== value) steps.push(value);
}
note("root mid-loop", steps.join(","));

// The receiver's prototype replaced mid-loop, then the new prototype mutated.
const d = make("d");
const parent = { other: "parent-other" };
steps.length = 0;
for (let i = 0; i < 500; i++) {
	if (i === 100) Object.setPrototypeOf(d, parent);
	if (i === 200) parent.optional = "parent";
	if (i === 300) delete parent.optional;
	if (i === 400) Object.setPrototypeOf(d, null);
	const value = `${read(d)}|${readTwo(d)}`;
	if (steps[steps.length - 1] !== value) steps.push(value);
}
note("prototype replaced", steps.join(","));

// An accessor literal as the prototype of the receiver.
const e = Object.create(make("e"));
note("inherited miss", hot(readTwo, e));
Object.getPrototypeOf(e).optional = "from-proto";
note("inherited hit", hot(readTwo, e));

// Frozen receivers and prototypes keep missing.
const f = Object.freeze(make("f"));
note("frozen", hot(readTwo, f));
const g = Object.create(Object.freeze(make("g")));
note("frozen proto", hot(readTwo, g));

// A proxy in the chain answers every name.
const h = make("h");
note("before proxy", hot(read, h));
Object.setPrototypeOf(h, new Proxy({}, { get: (_, key, receiver) => `proxy-${String(key)}-${receiver.tag}` }));
note("proxy proto", hot(read, h));

// A layout reached by defining an accessor on a plain literal.
function defined(tag) {
	const o = { tag, x: 1 };
	Object.defineProperty(o, "theme", { get() { return `t-${this.tag}`; }, enumerable: true, configurable: true });
	return o;
}
const p = defined("p");
const q = defined("q");
note("defined absent", hot(readTwo, p));
q.other = "q-other";
note("defined sibling", `${hot(readTwo, q)} ${hot(readTwo, p)}`);

// Calling the absent member.
function invoke(o) {
	try {
		return o.optional();
	} catch (error) {
		return error instanceof TypeError ? "TypeError" : "other";
	}
}
const r = make("r");
note("call absent", hot(invoke, r));
r.optional = function () { return `called-${this.tag}`; };
note("call present", hot(invoke, r));

// Many receivers of two literal sites through one read site.
function other(tag) {
	return { tag, get theme() { return "o"; }, optional: `has-${tag}` };
}
const mixed = [];
for (let i = 0; i < 600; i++) mixed.push(String(read(i % 3 === 0 ? other(i % 2) : make(i))));
note("mixed", [...new Set(mixed)].join(","));

console.log(lines.join("\n"));
