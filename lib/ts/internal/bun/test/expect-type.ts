// internal:bun/test/expect-type — `expectTypeOf`, Bun's runtime half of the type-level
// assertions (expect.rs `ExpectTypeOf`, jest.classes.ts): every assertion is checked by the
// type checker, so at run time the methods return `undefined` and the chaining getters and
// `map` return a fresh `ExpectTypeOf`.

import { ObjectDefineProperty } from "internal:primordials";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** Marks the objects `expectTypeOf()` creates; the getters answer `undefined` on anything else. */
const kExpectTypeOf = Symbol("bun:test.ExpectTypeOf");

/** Prototype members, in Bun's (alphabetical) property order. */
const MEMBERS: readonly [string, "void" | "getter" | "map"][] = [
    ["asserts", "getter"],
    ["branded", "getter"],
    ["constructorParameters", "getter"],
    ["exclude", "void"],
    ["extract", "void"],
    ["guards", "getter"],
    ["instance", "getter"],
    ["items", "getter"],
    ["map", "map"],
    ["not", "getter"],
    ["omit", "void"],
    ["parameter", "void"],
    ["parameters", "getter"],
    ["pick", "void"],
    ["resolves", "getter"],
    ["returns", "getter"],
    ["thisParameter", "getter"],
    ["toBeAny", "void"],
    ["toBeArray", "void"],
    ["toBeBigInt", "void"],
    ["toBeBoolean", "void"],
    ["toBeCallableWith", "void"],
    ["toBeConstructibleWith", "void"],
    ["toBeFunction", "void"],
    ["toBeNever", "void"],
    ["toBeNull", "void"],
    ["toBeNumber", "void"],
    ["toBeObject", "void"],
    ["toBeString", "void"],
    ["toBeSymbol", "void"],
    ["toBeUndefined", "void"],
    ["toBeUnknown", "void"],
    ["toBeVoid", "void"],
    ["toEqualTypeOf", "void"],
    ["toExtend", "void"],
    ["toHaveProperty", "void"],
    ["toMatchObjectType", "void"],
    ["toMatchTypeOf", "void"],
];

const prototype: Dynamic = {};

function create(): Dynamic {
    const value = Object.create(prototype);
    Object.defineProperty(value, kExpectTypeOf, { value: true });
    return value;
}

for (let index = 0; index < MEMBERS.length; index++) {
    const name = MEMBERS[index][0], kind = MEMBERS[index][1];
    if (kind === "getter") {
        const get = function (this: Dynamic) {
            return this !== null && typeof this === "object" && this[kExpectTypeOf] === true ? create() : undefined;
        };
        ObjectDefineProperty(get, "name", { value: name });
        ObjectDefineProperty(prototype, name, { get, enumerable: true, configurable: false });
        continue;
    }
    const method =
        kind === "map"
            ? function (this: Dynamic, _: Dynamic) {
                  return create();
              }
            : function (this: Dynamic, _: Dynamic) {
                  return undefined;
              };
    ObjectDefineProperty(method, "name", { value: name });
    ObjectDefineProperty(prototype, name, { value: method, writable: true, enumerable: true, configurable: false });
}
ObjectDefineProperty(prototype, Symbol.toStringTag, { value: "ExpectTypeOf", configurable: true });

/** `expectTypeOf(value)`: a fresh `ExpectTypeOf`; `new expectTypeOf()` throws as in Bun. */
export const expectTypeOf: Dynamic = function ExpectTypeOf(this: Dynamic) {
    if (new.target !== undefined) throw new TypeError("expectTypeOf() cannot be called with new");
    return create();
};
ObjectDefineProperty(expectTypeOf, "length", { value: 0 });
ObjectDefineProperty(expectTypeOf, "prototype", { value: prototype, writable: false, enumerable: false, configurable: false });
ObjectDefineProperty(prototype, "constructor", { value: expectTypeOf, writable: true, enumerable: false, configurable: true });
