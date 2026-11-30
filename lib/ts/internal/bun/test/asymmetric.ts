// internal:bun/test/asymmetric — `bun:test`'s built-in asymmetric matchers (expect.rs
// `ExpectAnything`, `ExpectAny`, `ExpectArrayContaining`, `ExpectCloseTo`,
// `ExpectObjectContaining`, `ExpectStringContaining`, `ExpectStringMatching`), their matching
// (bindings.cpp `matchAsymmetricMatcherAndGetFlags`), and `ExpectStatic`, the object
// `expect.not`/`expect.resolvesTo`/`expect.rejectsTo` return.
//
// Like Bun's JSC classes, each kind is a prototype without `constructor` tagged by
// `Symbol.toStringTag`. Instances have no own properties at all: Bun keeps their state in
// native slots and its formatter prints every own key, non-enumerable symbols included
// (`forEachPropertyOrdered`), so the state lives in WeakMaps keyed by the instance.

import { asymmetricMatch, deepMatch, equals } from "internal:bun/equals";
import {
    type Flags,
    PROMISE_NONE,
    PROMISE_REJECTS,
    PROMISE_RESOLVES,
    SILENT_FAILURE,
    pretty,
    processPromise,
} from "internal:bun/test/expect-util";
import { type AsymmetricMatcherInfo, asymmetricMatcher, isConstructor } from "internal:bun/inspect";
import { isProxy } from "internal:types";
import * as types from "node:util/types";
import { ArrayPrototypeSort, ObjectDefineProperty, ObjectGetOwnPropertyDescriptor, ObjectKeys } from "internal:primordials";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** `AsymmetricMatcherConstructorType`: how `expect.any(ctor)` tests a value. */
const enum AnyType {
    Symbol,
    String,
    Object,
    Array,
    BigInt,
    Boolean,
    Number,
    Promise,
    InstanceOf,
}

/** The state of one built-in asymmetric matcher instance. */
type MatcherState =
    | { kind: "anything"; flags: Flags }
    | { kind: "any"; flags: Flags; constructor: Dynamic; type: AnyType }
    | { kind: "arrayContaining"; flags: Flags; array: Dynamic[] }
    | { kind: "closeTo"; flags: Flags; number: number; digits: number }
    | { kind: "objectContaining"; flags: Flags; object: Dynamic }
    | { kind: "stringContaining"; flags: Flags; string: string }
    | { kind: "stringMatching"; flags: Flags; test: string | RegExp };

/** The state of each built-in matcher instance (see the module comment for why not a property). */
const matchers = new WeakMap<object, MatcherState>();

/** Defines `key` on `target` as Bun's generated classes do: enumerable, not configurable. */
export function defineMethod(target: object, key: string, fn: Dynamic, length: number): void {
    ObjectDefineProperty(fn, "name", { value: key, configurable: true });
    ObjectDefineProperty(fn, "length", { value: length, configurable: true });
    ObjectDefineProperty(target, key, { value: fn, writable: true, enumerable: true, configurable: false });
}

/** Defines a getter the way Bun's generated classes do (`get <key>`, enumerable). */
export function defineGetter(target: object, key: string, get: () => unknown): void {
    ObjectDefineProperty(get, "name", { value: `get ${key}`, configurable: true });
    ObjectDefineProperty(target, key, { get, enumerable: true, configurable: false });
}

/** A class prototype: `Object.prototype`'s child tagged `[object <tag>]`, no `constructor`. */
export function classPrototype(tag: string): object {
    const proto = {};
    ObjectDefineProperty(proto, Symbol.toStringTag, { value: tag, configurable: true });
    return proto;
}

/** The format.ts hook: how `inspect`/`prettyFormat` print a built-in matcher. */
function describe(this: object): AsymmetricMatcherInfo {
    const matcher = matchers.get(this) as MatcherState;
    const flags = matcher.flags;
    const base = {
        not: flags.not,
        promise: flags.promise === PROMISE_RESOLVES ? "resolves" : flags.promise === PROMISE_REJECTS ? "rejects" : undefined,
    } as const;
    switch (matcher.kind) {
        case "anything":
            return { ...base, kind: "anything" };
        case "any":
            return { ...base, kind: "any", constructor: matcher.constructor };
        case "closeTo":
            return { ...base, kind: "closeTo", number: matcher.number, digits: matcher.digits };
        case "objectContaining":
            return { ...base, kind: "objectContaining", object: matcher.object };
        case "stringContaining":
            return { ...base, kind: "stringContaining", string: matcher.string };
        case "stringMatching":
            return { ...base, kind: "stringMatching", test: matcher.test };
        case "arrayContaining":
            throw new TypeError("arrayContaining prints as an object");
    }
}

/**
 * `readFlagsAndProcessPromise` + the not-flag inversion of `matchAsymmetricMatcher`: the
 * value under test (awaited for `resolvesTo`/`rejectsTo`), `test` applied, the result negated
 * with `.not`. A failed promise step fails the match before `.not` is applied.
 */
function matchWithFlags(flags: Flags, other: unknown, test: (value: Dynamic) => boolean): boolean {
    let value: unknown;
    let pass: boolean;
    try {
        value = processPromise("", flags, other, "", "", true);
        pass = test(value);
    } catch (error) {
        if (error !== SILENT_FAILURE) throw error;
        pass = false;
    }
    return flags.not ? !pass : pass;
}

/** `matchAsymmetricMatcherAndGetFlags` for one built-in matcher. */
function match(this: object, other: unknown): boolean {
    const matcher = matchers.get(this) as MatcherState;
    switch (matcher.kind) {
        case "anything":
            return matchWithFlags(matcher.flags, other, (value) => value !== undefined && value !== null);
        case "any":
            return matchWithFlags(matcher.flags, other, (value) => matchesAny(matcher.type, matcher.constructor, value));
        case "stringContaining":
            return matchWithFlags(
                matcher.flags,
                other,
                (value) => typeof value === "string" && value.includes(matcher.string),
            );
        case "stringMatching":
            return matchWithFlags(matcher.flags, other, (value) => {
                if (typeof value !== "string") return false;
                const test = matcher.test;
                return typeof test === "string" ? value.includes(test) : RegExp.prototype.test.call(test, value);
            });
        case "arrayContaining":
            return matchWithFlags(matcher.flags, other, (value) => {
                const expected = matcher.array;
                if (!Array.isArray(expected) || isProxy(expected) || !Array.isArray(value) || isProxy(value)) return false;
                // An empty array is a subset of every array.
                if (expected.length === 0) return true;
                const otherArray: Dynamic[] = value;
                for (let m = 0; m < expected.length; m++) {
                    const expectedValue = expected[m];
                    let found = false;
                    for (let n = 0; n < otherArray.length; n++) {
                        if (equals(expectedValue, otherArray[n], false)) {
                            found = true;
                            break;
                        }
                    }
                    if (!found) return false;
                }
                return true;
            });
        case "objectContaining":
            return matchWithFlags(matcher.flags, other, (value) => {
                const pattern = matcher.object;
                const isObject = (v: unknown) => v !== null && (typeof v === "object" || typeof v === "function");
                return isObject(pattern) && isObject(value) && deepMatch(value, pattern, false, true);
            });
        case "closeTo": {
            let value: unknown;
            try {
                value = processPromise("", matcher.flags, other, "", "", true);
            } catch (error) {
                if (error !== SILENT_FAILURE) throw error;
                return matcher.flags.not;
            }
            // Not a number fails even under `.not`.
            if (typeof value !== "number") return false;
            const received = value;
            const expected = matcher.number;
            let pass: boolean;
            if (
                (received === Number.POSITIVE_INFINITY && expected === Number.POSITIVE_INFINITY) ||
                (received === Number.NEGATIVE_INFINITY && expected === Number.NEGATIVE_INFINITY)
            ) {
                pass = true;
            } else {
                const threshold = 0.5 * 10 ** -(matcher.digits | 0);
                pass = Math.abs(expected - received) < threshold;
            }
            return matcher.flags.not ? !pass : pass;
        }
    }
}

/** The `ExpectAny` arm of `matchAsymmetricMatcherAndGetFlags`. */
function matchesAny(type: AnyType, ctor: Dynamic, value: Dynamic): boolean {
    switch (type) {
        case AnyType.Symbol:
            if (typeof value === "symbol") return true;
            break;
        case AnyType.String:
            if (typeof value === "string" || types.isStringObject(value)) return true;
            break;
        case AnyType.BigInt:
            if (typeof value === "bigint") return true;
            break;
        case AnyType.Boolean:
            if (typeof value === "boolean" || types.isBooleanObject(value)) return true;
            break;
        case AnyType.Number:
            if (typeof value === "number" || types.isNumberObject(value)) return true;
            break;
        case AnyType.Promise:
            if (value instanceof Promise) return true;
            break;
        case AnyType.Array:
            if (Array.isArray(value)) return true;
            break;
        case AnyType.Object:
            // Jest: `typeof other === 'object'` (null matches, functions do not).
            return value === null || (typeof value === "object" && typeof value !== "function");
        case AnyType.InstanceOf:
            break;
    }
    return value instanceof ctor;
}

/** `AsymmetricMatcherConstructorType__fromJS`. */
function anyType(ctor: unknown): AnyType {
    switch (ctor) {
        case Number:
            return AnyType.Number;
        case Boolean:
            return AnyType.Boolean;
        case String:
            return AnyType.String;
        case Symbol:
            return AnyType.Symbol;
        case BigInt:
            return AnyType.BigInt;
        case Promise:
            return AnyType.Promise;
        case Array:
            return AnyType.Array;
        case Object:
            return AnyType.Object;
        default:
            return AnyType.InstanceOf;
    }
}

const PROTOTYPES: Record<MatcherState["kind"], object> = {
    anything: classPrototype("ExpectAnything"),
    any: classPrototype("ExpectAny"),
    arrayContaining: classPrototype("ExpectArrayContaining"),
    closeTo: classPrototype("ExpectCloseTo"),
    objectContaining: classPrototype("ExpectObjectContaining"),
    stringContaining: classPrototype("ExpectStringContaining"),
    stringMatching: classPrototype("ExpectStringMatching"),
};
for (const kind in PROTOTYPES) {
    const proto = PROTOTYPES[kind as MatcherState["kind"]];
    ObjectDefineProperty(proto, asymmetricMatch, { value: match, configurable: true });
    // ArrayContaining prints as a plain `ExpectArrayContaining {}` object in Bun.
    if (kind !== "arrayContaining") ObjectDefineProperty(proto, asymmetricMatcher, { value: describe, configurable: true });
}

function create(state: MatcherState): object {
    const instance = Object.create(PROTOTYPES[state.kind]);
    matchers.set(instance, state);
    return instance;
}

/** An unset `Flags`. */
export function noFlags(): Flags {
    return { not: false, promise: PROMISE_NONE };
}

/** Throws a `throw_pretty_static!` error: a static template with its markup applied. */
function staticError(template: string): Error {
    return new Error(pretty(template));
}

/** `expect.anything()`. */
export function anything(flags: Flags): object {
    return create({ kind: "anything", flags });
}

/** `expect.any(constructor)`. */
export function any(flags: Flags, args: readonly unknown[]): object {
    if (args.length === 0) {
        throw new Error(
            "any() expects to be passed a constructor function. Please pass one or use anything() to match any object.",
        );
    }
    const ctor = args[0];
    if (!isConstructor(ctor)) {
        throw staticError("<d>expect.<r>any<d>(<r>constructor<d>)<r>\n\nExpected a constructor\n");
    }
    return create({ kind: "any", flags, constructor: ctor, type: anyType(ctor) });
}

/** `expect.arrayContaining(array)`. */
export function arrayContaining(flags: Flags, args: readonly unknown[]): object {
    if (args.length === 0 || !Array.isArray(args[0])) {
        throw staticError("<d>expect.<r>arrayContaining<d>(<r>array<d>)<r>\n\nExpected a array\n");
    }
    return create({ kind: "arrayContaining", flags, array: args[0] });
}

/** `expect.closeTo(number, precision = 2)`. */
export function closeTo(flags: Flags, args: readonly unknown[]): object {
    if (args.length === 0 || typeof args[0] !== "number") {
        throw staticError("<d>expect.<r>closeTo<d>(<r>number<d>, precision?)<r>\n\nExpected a number value");
    }
    let precision = args.length > 1 ? args[1] : undefined;
    if (precision === undefined) precision = 2;
    if (typeof precision !== "number") {
        throw staticError("<d>expect.<r>closeTo<d>(number, <r>precision?<d>)<r>\n\nPrecision must be a number or undefined");
    }
    return create({ kind: "closeTo", flags, number: args[0], digits: precision });
}

/** `expect.objectContaining(object)`. */
export function objectContaining(flags: Flags, args: readonly unknown[]): object {
    const object = args[0];
    if (args.length === 0 || object === null || (typeof object !== "object" && typeof object !== "function")) {
        throw staticError("<d>expect.<r>objectContaining<d>(<r>object<d>)<r>\n\nExpected an object\n");
    }
    return create({ kind: "objectContaining", flags, object });
}

/** `expect.stringContaining(string)`. */
export function stringContaining(flags: Flags, args: readonly unknown[]): object {
    if (args.length === 0 || typeof args[0] !== "string") {
        throw staticError("<d>expect.<r>stringContaining<d>(<r>string<d>)<r>\n\nExpected a string\n");
    }
    return create({ kind: "stringContaining", flags, string: args[0] });
}

/** `expect.stringMatching(stringOrRegExp)`. */
export function stringMatching(flags: Flags, args: readonly unknown[]): object {
    if (args.length === 0 || (typeof args[0] !== "string" && !types.isRegExp(args[0]))) {
        // Bun's message names stringContaining here.
        throw staticError(
            "<d>expect.<r>stringContaining<d>(<r>string<d>)<r>\n\nExpected a string or regular expression\n",
        );
    }
    return create({ kind: "stringMatching", flags, test: args[0] as string | RegExp });
}

/** The constructor of an `ExpectAny` (what `toThrow(expect.any(Ctor))` compares with), or
 * `undefined` when `value` is no `expect.any(...)`. */
export function anyConstructor(value: unknown): unknown {
    if (value === null || typeof value !== "object") return undefined;
    const state = matchers.get(value);
    return state?.kind === "any" ? state.constructor : undefined;
}

// ExpectStatic -----------------------------------------------------------------------------

/** The flags of each `ExpectStatic` instance. */
const staticFlags = new WeakMap<object, Flags>();

/** The prototype of `ExpectStatic`; `expect.extend` adds custom matchers to it. */
export const expectStaticPrototype: Dynamic = classPrototype("ExpectStatic");

/** `ExpectStatic::create`. */
export function createExpectStatic(flags: Flags): object {
    const instance = Object.create(expectStaticPrototype);
    staticFlags.set(instance, flags);
    return instance;
}

/** The flags of an `ExpectStatic` (`expect.not`, ...), `undefined` for anything else. */
export function flagsOfStatic(value: unknown): Flags | undefined {
    return value !== null && typeof value === "object" ? staticFlags.get(value) : undefined;
}

function thisStaticFlags(self: unknown): Flags {
    const flags = flagsOfStatic(self);
    if (flags === undefined) throw new TypeError("The ExpectStatic.prototype functions can only be called on an ExpectStatic");
    return flags;
}

/** `ExpectStatic::async_chaining_error`. */
function asyncChainingError(flags: Flags, name: string): Error {
    const previous = flags.promise === PROMISE_RESOLVES ? "resolvesTo" : "rejectsTo";
    return new Error(`expect.${name}: already called expect.${previous} on this chain`);
}

/** The members of `ExpectStatic.prototype` while they are defined; copied over sorted by name,
 * the order JSC lists a class's members in. */
const staticMembers: Dynamic = {};
const STATIC_FACTORIES: [string, (flags: Flags, args: readonly unknown[]) => object][] = [
    ["anything", (flags) => anything(flags)],
    ["any", any],
    ["arrayContaining", arrayContaining],
    ["closeTo", closeTo],
    ["objectContaining", objectContaining],
    ["stringContaining", stringContaining],
    ["stringMatching", stringMatching],
];
for (let index = 0; index < STATIC_FACTORIES.length; index++) {
    const name = STATIC_FACTORIES[index][0], factory = STATIC_FACTORIES[index][1];
    // `create_asymmetric_matcher_with_flags`: the matcher takes the chain's not/promise.
    defineMethod(
        staticMembers,
        name,
        function (this: unknown, ...args: unknown[]) {
            const flags = thisStaticFlags(this);
            return factory({ not: flags.not, promise: flags.promise }, args);
        },
        1,
    );
}
defineGetter(staticMembers, "not", function (this: unknown) {
    const flags = thisStaticFlags(this);
    return createExpectStatic({ not: !flags.not, promise: flags.promise });
});
defineGetter(staticMembers, "resolvesTo", function (this: unknown) {
    const flags = thisStaticFlags(this);
    if (flags.promise !== PROMISE_NONE) throw asyncChainingError(flags, "resolvesTo");
    return createExpectStatic({ not: flags.not, promise: PROMISE_RESOLVES });
});
defineGetter(staticMembers, "rejectsTo", function (this: unknown) {
    const flags = thisStaticFlags(this);
    if (flags.promise !== PROMISE_NONE) throw asyncChainingError(flags, "rejectsTo");
    return createExpectStatic({ not: flags.not, promise: PROMISE_REJECTS });
});
for (let index = 0, items = ArrayPrototypeSort(ObjectKeys(staticMembers)); index < items.length; index++) {
    const key = items[index];
    ObjectDefineProperty(expectStaticPrototype, key, ObjectGetOwnPropertyDescriptor(staticMembers, key) as PropertyDescriptor);
}
