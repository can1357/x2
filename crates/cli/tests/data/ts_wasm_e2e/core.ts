// RUN: %s
// STDOUT: core.out

function check(cond, label) {
    if (!cond) { throw new Error("check failed: " + label); }
}

interface Point { x: number; y: number; }
type Pair<A, B> = [A, B];
function id<T>(x: T): T { return x; }
const ident = <T,>(x: T): T => x;
check(id<number>(4) === 4, "generic call");
check(ident("s") === "s", "generic arrow");
const grid: Array<Array<number>> = [[1, 2], [3, 4]];
check(grid[1][0] === 3, "nested generic array");
const p: Point = { x: 1, y: 2 } satisfies Point;
const pair: Pair<string, number> = ["a", 1];
const anyVal: unknown = 5;
check((anyVal as number) + 1 === 6, "as");
const maybe: Point | undefined = p;
check(maybe!.y === 2 && pair[1] === 1, "non-null");

enum Color { Red, Green = 5, Blue }
check(Color.Green === 5 && Color.Blue === 6, "enum values");
check(Color[0] === "Red" && Color[6] === "Blue", "enum reverse mapping");
const enum Dir { Up = 1, Down = 2 }
check(Dir.Up + Dir.Down === 3, "const enum");

namespace Geo { export const scale = 3; export function triple(n: number): number { return n * scale; } }
check(Geo.triple(2) === 6, "namespace");

class Animal {
    static count = 0;
    constructor(public name: string, private _age: number) { Animal.count++; }
    get age(): number { return this._age; }
    set age(v: number) { this._age = v; }
    speak(): string { return this.name + " makes a sound"; }
    static make(n: string): Animal { return new Animal(n, 1); }
}
class Dog extends Animal {
    constructor(name: string) { super(name, 3); }
    speak(): string { return super.speak() + " (woof)"; }
}
const d = new Dog("rex");
d.age = d.age + 1;
check(d.speak() === "rex makes a sound (woof)", "super method");
check(d.age === 4 && d instanceof Animal, "accessors / instanceof");
check(Animal.make("cat").name === "cat" && Animal.count === 2, "static");

const fns: Array<() => number> = [];
for (let i = 0; i < 4; i++) fns.push(() => i);
check(fns.map(f => f()).join(",") === "0,1,2,3", "per-iteration capture");
function counter() { let n = 0; return () => ++n; }
const c = counter(); c(); check(c() === 2, "closure");

const { x, ...restObj } = { x: 1, y: 2, z: 3 };
const [first, , ...restArr] = [10, 20, 30, 40];
check(x === 1 && Object.keys(restObj).join() === "y,z", "object destructuring");
check(first === 10 && restArr.length === 2 && [...restArr, 50][2] === 50, "array destructuring");
const merged = { ...restObj, w: 9 };
check(merged.w === 9 && merged.y === 2, "object spread");

const deep: { a?: { b?: number } } | null = { a: {} };
check(deep?.a?.b === undefined && (null as any)?.q === undefined, "optional chaining");
check((deep?.a?.b ?? 7) === 7 && (0 ?? 7) === 0, "nullish coalescing");
check(`p=${p.x + p.y}!` === "p=3!", "template literal");

function catchIt(f: () => void): string {
    let log = "";
    try { f(); log += "no"; }
    catch (e) { log += typeof e === "object" ? (e as Error).message : String(e); }
    finally { log += "|f"; }
    return log;
}
check(catchIt(() => { throw "boom"; }) === "boom|f", "throw string");
check(catchIt(() => { throw 42; }) === "42|f", "throw number");
check(catchIt(() => { throw new Error("msg"); }) === "msg|f", "throw Error");
const err = new Error("e2"); check(err instanceof Error && err.message === "e2", "Error object");

function sw(v: number | string): string {
    switch (v) { case 1: return "one"; case "1": return "str"; case 2: case 3: return "few"; default: return "many"; }
}
check([1, "1", 3, 9].map(sw).join() === "one,str,few,many", "switch is strict");
function byLength(x: unknown) {
    switch (x) { case "a": return 1; case "aa": return 2; case "aaa": return 3; case "aaaa": return 4; default: return 0; }
}
function byInitial(x: unknown) {
    switch (x) { case "aa": return 1; case "bb": return 2; case "cc": return 3; case "dd": return 4; default: return 0; }
}
check(["a", "aaaa", "bb", 3, ""].map(byLength).join() === "1,4,0,0,0", "length selects only a candidate");
check(["aa", "bb", "c", "da", ""].map(byInitial).join() === "1,2,0,0,0", "initial selects only a candidate");

let found = "";
outer: for (let i = 0; i < 3; i++) {
    for (let j = 0; j < 3; j++) {
        if (j === 1) continue outer;
        if (i === 2) break outer;
        found += `${i}${j};`;
    }
}
check(found === "00;10;", "labeled loops");

function* gen(n: number): Generator<number> { for (let i = 0; i < n; i++) yield i * i; }
check([...gen(4)].join() === "0,1,4,9", "generator");
const g = gen(2); g.next(); g.next();
check(g.next().done === true, "generator done");
console.log("core ok");
