// RUN: %tiers %s
// STDOUT-FILE: arrays.bun.out
const t = (n, f) => { try { console.log(n, JSON.stringify(f())); } catch (e) { console.log(n, "THROW", e.name, e.message); } };
t("toReversed", () => [1, 2, 3].toReversed());
t("toSpliced", () => [1, 2, 3].toSpliced(1, 1, "x", "y"));
t("toSpliced0", () => [1, 2, 3].toSpliced());
t("with", () => [1, 2, 3].with(-1, 9));
t("with range", () => [1].with(5, 1));
t("toReversed holes", () => [1, , 3].toReversed());
t("toSorted holes", () => [3, , 1].toSorted());
t("holes", () => { const a = [1, 2]; a.length = 5; return [2 in a, a.length, a.indexOf(undefined), a.includes(undefined)]; });
t("len big", () => { const a = []; a.length = 2 ** 32; });
t("len neg", () => { const a = []; a.length = -1; });
t("new frac", () => new Array(1.5));
t("new neg", () => new Array(-1));
t("idx", () => { const a = []; a[2 ** 32 - 1] = 1; return a.length + "," + Object.keys(a); });
t("generic map", () => Array.prototype.map.call({ length: 2, 0: 1, 1: 2 }, (x) => x * 2));
t("generic join", () => Array.prototype.join.call({ length: 3, 0: "a", 2: "c" }, "-"));
t("generic push", () => { const o = { length: 1 }; Array.prototype.push.call(o, 5); return o; });
t("generic str", () => Array.prototype.indexOf.call("abc", "b"));
t("generic splice", () => { const q = { length: 5, 0: 1, 1: 2, 2: 3, 3: 4, 4: 5 }; return [Array.prototype.splice.call(q, 1, 2, "x"), q]; });
t("generic sort", () => Array.prototype.sort.call({ length: 4, 0: "b", 1: undefined, 3: "a" }));
t("generic entries", () => [...Array.prototype.entries.call({ length: 2, 0: "a", 1: "b" })]);
t("spreadable", () => [1].concat({ length: 2, 0: "a", 1: "b", [Symbol.isConcatSpreadable]: true }));
t("not spreadable", () => { const a = [1, 2]; a[Symbol.isConcatSpreadable] = false; return [0].concat(a).length; });
t("species", () => { const a = [1, 2]; a.constructor = { [Symbol.species]: function (n) { this.n = n; } }; return a.map((x) => x); });
t("warm species replacement", () => {
    const a = [1, 2], pick = () => a.filter(x => x === 2);
    for (let i = 0; i < 40; ++i) pick();
    let reads = 0;
    const old = Object.getOwnPropertyDescriptor(Array, Symbol.species);
    function Result(n) { this.initial = n; }
    try {
        Object.defineProperty(Array, Symbol.species, { configurable: true, get() { ++reads; return Result; } });
        const custom = pick();
        return [reads, custom instanceof Result, custom.initial, custom[0]];
    } finally { Object.defineProperty(Array, Symbol.species, old); }
});
t("warm prototype constructor overwrite", () => {
    const a = [3], pick = () => a.map(x => x + 1);
    for (let i = 0; i < 40; ++i) pick();
    const old = Array.prototype.constructor;
    function Result(n) { this.initial = n; }
    try {
        Array.prototype.constructor = { [Symbol.species]: Result };
        const custom = pick();
        return [custom instanceof Result, custom.initial, custom[0]];
    } finally { Array.prototype.constructor = old; }
});
t("groupBy", () => Object.groupBy([1, 2, 3], (x) => (x % 2 ? "odd" : "even")));
t("groupBy proto", () => Object.getPrototypeOf(Object.groupBy([], (x) => x)));
t("fromAsync type", () => typeof Array.fromAsync);
t("flat", () => [1, [2, [3, [4]]]].flat(Infinity));
t("literal spread custom iterator", () => {
	const original = Array.prototype[Symbol.iterator];
	function change() {
		Array.prototype[Symbol.iterator] = function* () { yield this.length; yield this[0] ?? "empty"; };
		return 7;
	}
	try { return [...[change()], ...(true ? [] : [9])]; }
	finally { Array.prototype[Symbol.iterator] = original; }
});
let sum = 0;
for (let i = 0; i < 300; i++) sum += [i, i + 1].toReversed()[0] + [i].with(0, 1)[0] + [1, 2, 3].toSpliced(0, 1).length;
console.log("hot", sum);
Array.fromAsync([1, Promise.resolve(2)]).then((a) => console.log("fromAsync", JSON.stringify(a)));
