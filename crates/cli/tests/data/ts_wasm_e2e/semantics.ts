// RUN: %s
// STDOUT: semantics.out

function check(cond, label) {
    if (!cond) { throw new Error("check failed: " + label); }
}

const big = 2 ** 46 + 1;
check(typeof big === "number" && big * 2 ** 10 === 72057594037928960, "overflow to float");
check(2 ** 53 + 1 === 2 ** 53, "float precision");
check(1 / 0 === Infinity && -1 / 0 === -Infinity, "infinity");
check(0 / 0 !== 0 / 0 && Number.isNaN(0 / 0), "nan");
check(-5 % 3 === -2 && 5.5 % 2 === 1.5, "remainder sign");
check(7 / 2 === 3.5, "true division");
check((0x80000000 | 0) === -2147483648, "int32 or");
check((-1 >>> 0) === 4294967295, "unsigned shift");
check((1 << 32) === 1 && (1 << 31) === -2147483648, "shift count mod 32");
check((~5) === -6 && (5 ^ 3) === 6 && (2 ** 32 + 7 & 0xff) === 7, "bitwise int32");
check((true as any) !== 1 && (true as any) == 1, "strict vs loose bool");
check(null == undefined && null !== undefined, "null undefined");
check(NaN !== NaN && ("1" as any) == 1 && ("" as any) == 0, "loose coercions");
check(Boolean(NaN) === false && Boolean([]) === true && Boolean({}) === true, "truthiness objects");
check(Boolean("") === false && Boolean(-0.0) === false && Boolean("0") === true, "truthiness primitives");
check("😀".length === 2 && "😀".charCodeAt(0) === 0xd83d, "utf-16 length");
check("a" + 1 + 2 === "a12" && 1 + 2 + "a" === "3a", "string concatenation");

function loose(a: any, b?: any): string { return `${a}:${b}`; }
check((loose as any)(1) === "1:undefined", "missing args");
check((loose as any)(1, 2, 3) === "1:2", "excess args");
function rest(...xs: number[]): boolean { return Array.isArray(xs) && xs.length === 3; }
check(rest(1, 2, 3), "rest is Array");
check(loose.length === 2, "function length");

const proto = { greet(): string { return "hi " + (this as any).name; } };
const o = Object.create(proto); o.name = "bob";
check(o.greet() === "hi bob" && Object.getPrototypeOf(o) === proto, "prototype chain");
check(!o.hasOwnProperty("greet") && o.hasOwnProperty("name"), "own properties");
const bare = Object.create(null);
check(Object.getPrototypeOf(bare) === null && bare.toString === undefined, "null prototype");

const arr = [3, 1, 2];
check(arr.map(v => v * 2).filter(v => v > 2).reduce((a, b) => a + b, 0) === 10, "array pipeline");
check([...arr].sort().join("-") === "1-2-3" && arr.indexOf(2) === 2 && arr.includes(1), "array search");
check([10, 9, 1].sort().join() === "1,10,9", "default sort is lexicographic");
arr.push(4); check(arr.length === 4 && arr.pop() === 4 && arr.slice(1).join() === "1,2", "push/pop/slice");
check([1, [2, [3]]].flat(Infinity).join() === "1,2,3" && Array.from({ length: 3 }, (_, i) => i).join() === "0,1,2", "flat/from");
check("Hello".toUpperCase() === "HELLO" && " x ".trim() === "x" && "a,b".split(",").length === 2, "string methods");
check("abc".padStart(5, "*") === "**abc" && "abcabc".replaceAll("b", "") === "acac" && "abc".at(-1) === "c", "string methods 2");
check(Object.keys({ b: 1, a: 2 }).join() === "b,a" && Object.entries({ k: 1 })[0][1] === 1, "object methods");
check(Object.assign({}, { q: 1 }).q === 1 && Object.freeze !== undefined, "object assign");
check((255).toString(16) === "ff" && (3.14159).toFixed(2) === "3.14" && Number("12") === 12, "number methods");
check(Number.parseInt("42px") === 42 && Number.isInteger(5.0) && String(1.0) === "1", "number parse");
function add(this: any, a: number, b: number): number { return this.base + a + b; }
check(add.call({ base: 1 }, 2, 3) === 6 && add.apply({ base: 0 }, [1, 1]) === 2 && add.bind({ base: 10 }, 1)(1) === 12, "function methods");
check(Math.max(1, 5, 3) === 5 && Math.floor(-1.5) === -2 && Math.round(2.5) === 3 && Math.abs(-2) === 2, "math");
check(Math.sqrt(16) === 4 && Math.PI > 3.14 && Math.trunc(-4.7) === -4 && Math.sign(-3) === -1, "math 2");
const json = JSON.stringify({ a: [1, "x", null, true], b: { c: 1.5 } });
check(json === '{"a":[1,"x",null,true],"b":{"c":1.5}}', "json stringify");
check(JSON.parse(json).b.c === 1.5 && JSON.parse("[1,2]").length === 2, "json parse");
const m = new Map<string, number>([["a", 1]]); m.set("b", 2);
check(m.get("b") === 2 && m.size === 2 && m.has("a") && [...m.keys()].join() === "a,b", "map");
const set = new Set([1, 2, 2, 3]);
check(set.size === 3 && set.has(2) && !set.has(4), "set");
const re = /(\d+)-(\w+)/;
const mm = re.exec("id 12-ab");
check(mm !== null && mm[1] === "12" && mm[2] === "ab" && /^a/i.test("Abc"), "regexp");
check("a1b22c".replace(/\d+/g, "#") === "a#b#c", "regexp replace");
console.log("semantics ok");
