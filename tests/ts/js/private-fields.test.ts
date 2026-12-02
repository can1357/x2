// Oracle: node private-fields.test.ts and x2 private-fields.test.ts print the same stdout.
// Class private names (`#x` fields, methods, accessors, statics) and their brand checks on
// every kind of receiver: class instances and subclass instances (which keep the elements
// in fields of their own in x2), and objects a base constructor returns (plain objects,
// arrays, functions, proxies, frozen and non-extensible objects), which keep them aside.
// The hot loops run long enough for x2 to compile them.

const log = (...parts: unknown[]) => console.log(parts.map(String).join(" "));

function attempt(label: string, body: () => unknown): void {
	try {
		log(label, "ok", body());
	} catch (error) {
		log(label, "throws", (error as Error).constructor.name);
	}
}

// ── fields, methods, accessors ──────────────────────────────────────────────

class Point {
	#x: number;
	#y = 10;
	#label = `y=${this.#y}`;
	static #count = 0;
	constructor(x: number) {
		this.#x = x;
		Point.#count++;
	}
	get x() {
		return this.#x;
	}
	#norm() {
		return this.#x * this.#x + this.#y * this.#y;
	}
	get #twice() {
		return this.#x * 2;
	}
	set #twice(value: number) {
		this.#x = value / 2;
	}
	get #readOnly() {
		return 1;
	}
	set #writeOnly(value: number) {
		this.#y = value;
	}
	norm() {
		return this.#norm();
	}
	twice(value?: number) {
		if (value !== undefined) this.#twice = value;
		return this.#twice;
	}
	label() {
		return this.#label;
	}
	bump() {
		return ++this.#x;
	}
	static count() {
		return Point.#count;
	}
	static has(o: unknown) {
		return #x in (o as object);
	}
	static hasMethod(o: unknown) {
		return #norm in (o as object);
	}
	static hasAccessor(o: unknown) {
		return #twice in (o as object);
	}
	static readX(o: unknown) {
		return (o as Point).#x;
	}
	static writeX(o: unknown, value: number) {
		(o as Point).#x = value;
		return value;
	}
	static callNorm(o: unknown) {
		return (o as Point).#norm();
	}
	static assignMethod(o: Point) {
		// @ts-expect-error private methods are not writable
		o.#norm = () => 0;
	}
	static readWriteOnly(o: Point) {
		// @ts-expect-error a setter-only accessor has no getter
		return o.#writeOnly;
	}
	static writeReadOnly(o: Point) {
		// @ts-expect-error a getter-only accessor has no setter
		o.#readOnly = 2;
	}
	static setWriteOnly(o: Point, value: number) {
		o.#writeOnly = value;
		return o.#y;
	}
}

const p = new Point(3);
log("fields", p.x, p.norm(), p.twice(), p.twice(20), p.x, p.label(), p.bump(), Point.count());
log("brand", Point.has(p), Point.hasMethod(p), Point.hasAccessor(p), Point.has({}), Point.has([]), Point.has(Point));
attempt("primitive in", () => Point.has(1));
attempt("foreign read", () => Point.readX({}));
attempt("foreign write", () => Point.writeX({}, 1));
attempt("foreign method", () => Point.callNorm({ x: 1 }));
attempt("method assign", () => Point.assignMethod(p));
attempt("setter only read", () => Point.readWriteOnly(p));
attempt("getter only write", () => Point.writeReadOnly(p));
attempt("setter only write", () => Point.setWriteOnly(p, 7));
log("reflection", JSON.stringify(p), Object.keys(p).length, Object.getOwnPropertyNames(p).length,
	Reflect.ownKeys(p).length, Object.getOwnPropertySymbols(p).length);
const keys: string[] = [];
for (const key in p) keys.push(key);
log("for-in", keys.length, JSON.stringify({ ...p }), JSON.stringify(Object.assign({}, p)));
attempt("structuredClone", () => Point.has(structuredClone(p)));

// ── initialization order ────────────────────────────────────────────────────

class Early {
	#a = this.#readB();
	#b = 2;
	#readB() {
		return this.#b;
	}
}
attempt("read before init", () => new Early());

class Base {
	constructor() {
		(this as unknown as { probe(): unknown }).probe();
	}
}
class Derived extends Base {
	#late = 1;
	probe() {
		return this.#late;
	}
}
attempt("base reads derived field", () => new Derived());

class Methods extends Base {
	#m() {
		return 1;
	}
	probe() {
		return this.#m();
	}
}
attempt("base calls derived private method", () => new Methods());

// ── freezing and reflection-proofness ───────────────────────────────────────

class Freezable {
	#value = 1;
	constructor() {
		Object.freeze(this);
	}
	set(value: number) {
		this.#value = value;
		return this.#value;
	}
}
const frozenInstance = new Freezable();
log("frozen instance", Object.isFrozen(frozenInstance), frozenInstance.set(5));

// ── return override: elements on arbitrary objects ───────────────────────────

class Returner {
	constructor(target: object) {
		return target;
	}
}
class Stamp extends Returner {
	#stamp = "s";
	static #installs = 0;
	constructor(target: object) {
		super(target);
		Stamp.#installs++;
	}
	static read(o: object) {
		return (o as Stamp).#stamp;
	}
	static write(o: object, value: string) {
		(o as Stamp).#stamp = value;
		return (o as Stamp).#stamp;
	}
	static has(o: object) {
		return #stamp in o;
	}
	static installs() {
		return Stamp.#installs;
	}
}

let trapped = 0;
const proxyTarget = {};
const proxy = new Proxy(proxyTarget, {
	get(target, key, receiver) {
		trapped++;
		return Reflect.get(target, key, receiver);
	},
	set(target, key, value, receiver) {
		trapped++;
		return Reflect.set(target, key, value, receiver);
	},
	has(target, key) {
		trapped++;
		return Reflect.has(target, key);
	},
	defineProperty(target, key, descriptor) {
		trapped++;
		return Reflect.defineProperty(target, key, descriptor);
	},
	getOwnPropertyDescriptor(target, key) {
		trapped++;
		return Reflect.getOwnPropertyDescriptor(target, key);
	},
	ownKeys(target) {
		trapped++;
		return Reflect.ownKeys(target);
	},
});
const targets: [string, object][] = [
	["plain", { a: 1 }],
	["array", [1, 2]],
	["function", function named() {}],
	["frozen", Object.freeze({ a: 1 })],
	["sealed", Object.seal({ a: 1 })],
	["non-extensible", Object.preventExtensions({ a: 1 })],
	["proxy", proxy],
	["date", new Date(0)],
	["map", new Map()],
	["point", new Point(1)],
];
for (const [name, target] of targets) {
	const made = new Stamp(target);
	log("override", name, made === target, Stamp.has(target), Stamp.read(target), Stamp.write(target, `${name}!`),
		Point.has(target), Object.keys(target).length);
	attempt(`override twice ${name}`, () => new Stamp(target));
}
log("proxy traps", trapped, Stamp.has(proxyTarget), Stamp.installs());
attempt("override primitive", () => new Stamp(1 as unknown as object));

// Base-class fields installed on an instance of an unrelated class with its own privates.
class Holder {
	#own = "own";
	own() {
		return this.#own;
	}
}
const holder = new Holder();
new Stamp(holder);
log("foreign class instance", holder.own(), Stamp.read(holder), Stamp.has(new Holder()));

// ── subclasses and shadowing names ──────────────────────────────────────────

class Animal {
	#name: string;
	#sound = "...";
	constructor(name: string) {
		this.#name = name;
	}
	describe() {
		return `${this.#name} says ${this.#sound}`;
	}
	static isAnimal(o: object) {
		return #name in o;
	}
}
class Dog extends Animal {
	#sound = "woof";
	#tricks: string[] = [];
	learn(trick: string) {
		this.#tricks.push(trick);
		return this.#tricks.length;
	}
	bark() {
		return this.#sound;
	}
	static isDog(o: object) {
		return #tricks in o;
	}
}
class Puppy extends Dog {
	#age = 0;
	grow() {
		return ++this.#age;
	}
}
const puppy = new Puppy("rex");
log("subclass", puppy.describe(), puppy.bark(), puppy.learn("sit"), puppy.learn("roll"), puppy.grow(), puppy.grow());
log("subclass brands", Animal.isAnimal(puppy), Dog.isDog(puppy), Dog.isDog(new Animal("cat")), Animal.isAnimal({}));

// ── prototype changes keep the brand ─────────────────────────────────────────

const moved = new Dog("fido");
Object.setPrototypeOf(moved, Point.prototype);
log("setPrototypeOf", moved instanceof Point, Animal.isAnimal(moved), Dog.isDog(moved), Point.has(moved),
	Dog.prototype.bark.call(moved), Animal.prototype.describe.call(moved));
attempt("setPrototypeOf foreign read", () => Point.readX(moved));
const reparented = new Point(4);
Object.setPrototypeOf(reparented, null);
log("null prototype", Point.has(reparented), Point.readX(reparented), Object.getPrototypeOf(reparented));

// ── Reflect.construct with another newTarget ─────────────────────────────────

class Target {}
const constructed = Reflect.construct(Point, [6], Target) as unknown as Point;
// (x2 still gives the object Point's prototype instead of Target's; only the elements are checked.)
log("newTarget", Point.has(constructed), Point.readX(constructed), Point.callNorm(constructed));

// ── each class evaluation makes new names ────────────────────────────────────

function makeClass() {
	return class {
		#id = 1;
		static has(o: object) {
			return #id in o;
		}
		id() {
			return this.#id;
		}
	};
}
const First = makeClass();
const Second = makeClass();
const first = new First();
log("evaluations", First.has(first), Second.has(first), first.id());
attempt("other evaluation's method", () => Second.prototype.id.call(first));

// ── static privates ──────────────────────────────────────────────────────────

class Registry {
	static #items: string[] = [];
	static #prefix = "r:";
	static add(item: string) {
		this.#items.push(Registry.#prefix + item);
		return this.#items.length;
	}
	static #secret() {
		return "secret";
	}
	static reveal() {
		return Registry.#secret();
	}
	static hasItems(o: object) {
		return #items in o;
	}
}
class SubRegistry extends Registry {}
log("statics", Registry.add("a"), Registry.add("b"), Registry.reveal(), Registry.hasItems(Registry),
	Registry.hasItems(SubRegistry));
attempt("static on subclass", () => SubRegistry.add("c"));

// ── builtin subclasses ───────────────────────────────────────────────────────

class Stack extends Array {
	#pushes = 0;
	pushTracked(value: number) {
		this.#pushes++;
		return this.push(value);
	}
	pushes() {
		return this.#pushes;
	}
}
class Errorish extends Error {
	#code = 7;
	code() {
		return this.#code;
	}
}
class Table extends Map {
	#hits = 0;
	hit(key: string) {
		this.#hits++;
		return this.get(key);
	}
	hits() {
		return this.#hits;
	}
}
const stack = new Stack();
stack.pushTracked(1);
stack.pushTracked(2);
const table = new Table([["a", 1]]);
table.hit("a");
log("builtin subclasses", stack.length, stack.pushes(), new Errorish("e").code(), table.hit("a"), table.hits());

// ── hot loops ────────────────────────────────────────────────────────────────

class Hot {
	#count = 0;
	#text = "";
	#next: Hot | null;
	constructor(next: Hot | null) {
		this.#next = next;
	}
	step(i: number) {
		this.#count += i;
		this.#text = i % 2 ? "odd" : "even";
		return this.#count;
	}
	depth() {
		let depth = 0;
		for (let node: Hot | null = this; node; node = node.#next) depth++;
		return depth;
	}
	text() {
		return this.#text;
	}
	static is(o: object) {
		return #count in o;
	}
}
let total = 0;
let chain: Hot | null = null;
const hot = new Hot(null);
for (let i = 0; i < 20000; i++) {
	total += hot.step(i) % 7;
	if (i % 100 === 0) chain = new Hot(chain);
	if (Hot.is(i % 3 ? hot : {})) total++;
}
log("hot", total, hot.text(), chain!.depth());

let built = 0;
for (let i = 0; i < 20000; i++) {
	const point = new Point(i);
	built += point.x + (Point.has(point) ? 1 : 0);
}
log("hot construction", built, Point.count());

let overrides = 0;
for (let i = 0; i < 3000; i++) {
	const target = i % 2 ? { i } : [i];
	new Stamp(target);
	overrides += Stamp.read(target).length;
}
log("hot override", overrides);
