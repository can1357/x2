// RUN: %s
// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit=on --jit-hotloop=4 --gc-stress %s
// RUN: --jit-stress %s
// RUN: --deopt-stress %s
// RUN: --baseline-stress %s
// RUN: --gc-verify %s
// STDOUT-FILE: iterator_close_new_guards.out
// Early exits of hot `for…of` loops and array destructuring over arrays while a `return`
// method appears on and leaves each prototype of the array iterator's chain and `next`
// is replaced, and hot `new` of plain, derived, Error and Map classes while a prototype
// gains and loses a member.
const lines = [];
const note = (label, value) => lines.push(`${label}: ${value}`);

const lists = [[{ n: 0 }, { n: 1 }], [{ n: 1 }], [{ n: 0 }, { n: 0 }, { n: 1 }], [{ n: 0 }]];
function has(list) {
	for (const item of list) {
		if (item.n > 0) return true;
	}
	return false;
}
function firstTwo(list) {
	const [a, b] = list;
	return `${a?.n}${b?.n}`;
}
function broken(list) {
	let seen = 0;
	for (const item of list) {
		seen++;
		if (item.n > 0) break;
	}
	return seen;
}

const iteratorProto = Object.getPrototypeOf([][Symbol.iterator]());
const sharedProto = Object.getPrototypeOf(iteratorProto);
const closes = [];
const steps = [];
let calls = 0;
for (let i = 0; i < 900; i++) {
	if (i === 100) iteratorProto.return = function () { calls++; closes.push("own"); return {}; };
	if (i === 200) delete iteratorProto.return;
	if (i === 300) sharedProto.return = function () { calls++; closes.push("shared"); return {}; };
	if (i === 400) delete sharedProto.return;
	if (i === 500) Object.prototype.return = function () { calls++; closes.push("root"); return {}; };
	if (i === 600) delete Object.prototype.return;
	if (i === 700) Object.defineProperty(iteratorProto, "return", { get() { calls++; closes.push("getter"); return undefined; }, configurable: true });
	if (i === 800) delete iteratorProto.return;
	const before = calls;
	const state = `${has(lists[i % 4])}|${firstTwo(lists[i % 4])}|${broken(lists[i % 4])}|${calls - before}`;
	if (i % 100 < 4) steps.push(`${i}:${state}`);
}
note("closes", steps.join(" "));
note("closers", [...new Set(closes)].join(","));
note("calls", calls);

// A replaced `next` with and without a `return` beside it.
const originalNext = iteratorProto.next;
let nexts = 0;
iteratorProto.next = function () { nexts++; return originalNext.call(this); };
let total = 0;
for (let i = 0; i < 200; i++) total += has(lists[i % 4]) ? 1 : 0;
iteratorProto.return = function () { calls++; return {}; };
for (let i = 0; i < 200; i++) total += broken(lists[i % 4]);
delete iteratorProto.return;
iteratorProto.next = originalNext;
for (let i = 0; i < 200; i++) total += has(lists[i % 4]) ? 1 : 0;
note("replaced next", `${total} ${nexts > 0} ${calls}`);

// A `return` that throws, and one returning a non-object.
iteratorProto.return = function () { throw new RangeError("closing"); };
let thrown = 0;
for (let i = 0; i < 100; i++) {
	try { has(lists[i % 4]); } catch (error) { thrown += error instanceof RangeError ? 1 : 100; }
}
iteratorProto.return = function () { return 1; };
let typeErrors = 0;
for (let i = 0; i < 100; i++) {
	try { broken(lists[i % 4]); } catch (error) { typeErrors += error instanceof TypeError ? 1 : 100; }
}
delete iteratorProto.return;
note("throwing return", `${thrown} ${typeErrors}`);

// Hot construction across class shapes.
class Plain { constructor(a) { this.a = a; } }
class Derived extends Plain { constructor(a) { super(a + 1); this.d = true; } }
class Failure extends Error { constructor(m) { super(m); this.name = "Failure"; } }
class Bag extends Map { constructor() { super(); this.tag = "bag"; } }
class Other { constructor(a) { this.o = a * 2; } }
function build(i) {
	const p = new Plain(i);
	const d = new Derived(i);
	const f = new Failure(`m${i & 1}`);
	const b = new Bag();
	b.set(i, p);
	return `${p.a - i}${d.a - i}${d.d}${f.name}${f.message}${f instanceof Error}${b.size}${b.tag}${d instanceof Plain}${d instanceof Other}${d.o}`;
}
const built = [];
for (let i = 0; i < 900; i++) {
	if (i === 300) Plain.prototype.o = "plain";
	if (i === 600) delete Plain.prototype.o;
	const value = build(i);
	if (built[built.length - 1] !== value) built.push(value);
}
note("built", built.join(" "));
note("construct", `${Reflect.construct(Plain, [1], Derived) instanceof Derived} ${new (class extends Set {})([1, 2]).size}`);

console.log(lines.join("\n"));
