// Oracle: node regexp-direct-steps.test.ts and x2 regexp-direct-steps.test.ts print the same stdout.
// `exec` and `test` in hot loops (which the JIT runs directly on the compiled program) while
// `lastIndex` takes integer, out-of-range, negative and non-integer values, and while the
// prototype, an instance or a subclass replaces `exec`, `lastIndex` turns read-only, or a
// flags getter is patched: every step must see what the interpreter sees.

let valueOfCalls = 0;
const coerced = { valueOf: () => (valueOfCalls++, 3) };
// `lastIndex` accepts any value and coerces it at each step; typed as numbers for assignment.
const ODD_INDICES = ["2", 1.5, coerced, Number.NaN, Number.POSITIVE_INFINITY, -0, 2 ** 40, null, undefined] as unknown as number[];

function indexAt(i: number, length: number): number {
	if (i % 97 === 13) return ODD_INDICES[(i / 97 | 0) % ODD_INDICES.length];
	switch (i % 7) {
		case 0: return length + 3;
		case 1: return -2;
		case 2: return length;
		default: return i % (length + 1);
	}
}

function show(m: RegExpExecArray | null): string {
	return m === null ? "null" : `${m.index}:${m.length}:${m.join("|")}`;
}

function drive(name: string, re: RegExp, subjects: string[]): void {
	let digest = 0;
	let last = "";
	for (let i = 0; i < 4000; i++) {
		const subject = subjects[i % subjects.length]!;
		re.lastIndex = indexAt(i, subject.length);
		let line: string;
		if (i & 1) {
			line = `t${re.test(subject)}@${String(re.lastIndex)}`;
		} else {
			line = `e${show(re.exec(subject))}@${String(re.lastIndex)}`;
		}
		for (let k = 0; k < line.length; k++) digest = (digest * 31 + line.charCodeAt(k)) | 0;
		if (i % 1000 === 999) last = line;
	}
	console.log(name, digest, last, valueOfCalls);
}

const ASCII = ["Prose with **bold**", "", "x", "__under__ `code` [link]", "a*b_c`d[e\\f"];
const ASTRAL = ["ab😀cd😀", "😀", "x\uD83D\uDE00y\uD800z", "😀😀 tail *"];

drive("anchored", /^[a-zA-Z]+/, ASCII);
drive("anchored-miss", /^\\([!"#$%&'()*+,\-./:;<=>?@[\\\]^_`{|}~])/, ASCII);
drive("sticky", /[*_`[\\]/y, ASCII);
drive("global", /[*_`[\\]/g, ASCII);
drive("global-groups", /(?<mark>[*_])(\w*)/g, ASCII);
drive("sticky-unicode", /./uy, ASTRAL);
drive("global-unicode", /😀|\uD800/gu, ASTRAL);
drive("global-plain-astral", /\uDE00|y/g, ASTRAL);

// The prototype's `exec` replaced halfway: `test` looks it up at every call.
{
	const re = /[a-z]+/g;
	const original = RegExp.prototype.exec;
	let calls = 0;
	let digest = 0;
	for (let i = 0; i < 3000; i++) {
		if (i === 1000) {
			RegExp.prototype.exec = function (this: RegExp, s: string) {
				calls++;
				return original.call(this, s);
			};
		}
		if (i === 2000) RegExp.prototype.exec = original;
		re.lastIndex = i % 5;
		digest = (digest * 31 + (re.test("ab cd ef") ? re.lastIndex + 1 : 0)) | 0;
	}
	console.log("prototype exec", digest, calls);
}

// An own `exec` on the instance halfway, then deleted.
{
	const re = /b+/y;
	let calls = 0;
	let digest = 0;
	for (let i = 0; i < 3000; i++) {
		if (i === 1200) {
			Reflect.set(re, "exec", (s: string) => {
				calls++;
				return RegExp.prototype.exec.call(re, s);
			});
		}
		if (i === 2400) Reflect.deleteProperty(re, "exec");
		re.lastIndex = i % 4;
		digest = (digest * 31 + (re.test("abbbc") ? re.lastIndex : -1)) | 0;
	}
	console.log("own exec", digest, calls);
}

// A subclass overriding `exec`, and one that does not.
{
	let calls = 0;
	class Counting extends RegExp {
		override exec(s: string): RegExpExecArray | null {
			calls++;
			return super.exec(s);
		}
	}
	class Plain extends RegExp {}
	const counting = new Counting("[0-9]+", "g");
	const plain = new Plain("[0-9]+", "g");
	let digest = 0;
	for (let i = 0; i < 3000; i++) {
		counting.lastIndex = i % 6;
		plain.lastIndex = i % 6;
		const a = counting.test("a1b22c333");
		const m = plain.exec("a1b22c333");
		digest = (digest * 31 + (a ? counting.lastIndex : 0) + (m ? m.index * 7 + plain.lastIndex : 0)) | 0;
	}
	console.log("subclass", digest, calls);
}

// `lastIndex` made read-only halfway: a global step that must write it throws.
{
	const re = /x/g;
	let thrown = 0;
	let digest = 0;
	for (let i = 0; i < 3000; i++) {
		if (i === 1500) Object.defineProperty(re, "lastIndex", { value: 0, writable: false });
		try {
			digest = (digest * 31 + (re.test("axbx") ? 1 : 2)) | 0;
		} catch (e) {
			thrown++;
			if (thrown === 1) console.log("read-only lastIndex:", e instanceof Error ? e.constructor.name : String(e));
		}
	}
	console.log("read-only", digest, thrown);
}

// A patched flags getter does not change what `exec` and `test` do ([[OriginalFlags]]).
{
	const descriptor = Object.getOwnPropertyDescriptor(RegExp.prototype, "global")!;
	const re = /o/g;
	let digest = 0;
	for (let i = 0; i < 3000; i++) {
		if (i === 1000) Object.defineProperty(RegExp.prototype, "global", { get: () => false, configurable: true });
		if (i === 2000) Object.defineProperty(RegExp.prototype, "global", descriptor);
		re.lastIndex = i % 9;
		const m = re.exec("foo boo zoo");
		digest = (digest * 31 + (m ? m.index : -1) + re.lastIndex) | 0;
	}
	console.log("flags getter", digest);
}

// A non-string subject is converted by ToString, once per call.
{
	const re = /\d+/y;
	let conversions = 0;
	// ToString of an object subject runs its `toString`; typed as a string for `exec`.
	const subject = { toString: () => (conversions++, "12ab34") } as unknown as string;
	let digest = 0;
	for (let i = 0; i < 3000; i++) {
		re.lastIndex = i % 7;
		const m = re.exec(i % 3 === 0 ? subject : "9x88");
		digest = (digest * 31 + (m ? m.index + m[0].length : -1) + re.lastIndex) | 0;
	}
	console.log("tostring", digest, conversions);
}
