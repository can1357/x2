// internal:bun/test/expect — `bun:test`'s `expect` (Bun's expect.rs and expect/*.rs): the
// callable `Expect` class with its 90 prototype members (matchers, aliases, `.not`,
// `.resolves`, `.rejects`), the statics (`expect.extend`, asymmetric matcher factories,
// `expect.assertions`, ...), the custom matchers `expect.extend` installs, and the check of
// `expect.assertions(n)`/`hasAssertions()` when a test ends.
//
// Every failure message is Bun's, byte for byte: the template's `<tag>` markup is applied
// with the run's colors (expect-util `render`), values print with Bun's console formatter
// (format.ts `inspect`) and diffs with diff.ts.

import {
    any,
    anyConstructor,
    anything,
    arrayContaining,
    closeTo,
    createExpectStatic,
    defineGetter,
    defineMethod,
    expectStaticPrototype,
    flagsOfStatic,
    noFlags,
    objectContaining,
    stringContaining,
    stringMatching,
} from "internal:bun/test/asymmetric";
import { diffValues, printDiff } from "internal:bun/test/diff";
import { deepMatch, enumerableKeys, equals, isAsymmetricMatcher } from "internal:bun/test/equals";
import {
    type Flags,
    PROMISE_NONE,
    PROMISE_REJECTS,
    PROMISE_RESOLVES,
    invalidArgumentType,
    invalidArguments,
    isPromise,
    matcherError,
    pretty,
    processPromise,
    rustFloat,
    show,
    signature,
    waitFor,
} from "internal:bun/test/expect-util";
import {
    createCustomAsymmetricMatcher,
    customMatcherParams,
    executeCustomMatcher,
    matcherNameOf,
} from "internal:bun/test/extend";
import { inspect } from "internal:bun/test/format";
import { getMockCalls, getMockResults } from "internal:bun/test/mock";
import { countInlineSnapshot, matchInlineSnapshot, matchSnapshot } from "internal:bun/test/snapshot";
import { type RunningTest, state } from "internal:bun/test/state";
import { isProxy } from "internal:types";
import * as types from "node:util/types";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** What one `expect(value, label)` call captured. */
interface ExpectState {
    /** `capturedValue`. */
    readonly value: unknown;
    flags: Flags;
    /** The custom label replacing the `expect(received)...` header, "" when none. */
    readonly label: string;
    /** Whether a test file was running (`parent`: Bun's ref to the active `BunTest`). */
    readonly inFile: boolean;
}

/** The captured state of each `Expect` instance. Instances have no own properties: Bun keeps
 * it in native slots, and its formatter prints every own key. */
const expectStates = new WeakMap<object, ExpectState>();

/** A rejected promise (`waitForPromise` state 2). */
const REJECTED = 2;

/** `increment_expect_call_counter`: one more `expect()` assertion in the test and the run. */
function countAssertion(): void {
    if (state.test !== undefined) state.test.expectCalls++;
    else state.expectCalls++;
}

/** The state of an `Expect` instance, `undefined` for any other value. */
function expectStateOf(value: unknown): ExpectState | undefined {
    return value !== null && typeof value === "object" ? expectStates.get(value) : undefined;
}

function stateOf(self: unknown, member: string): ExpectState {
    const st = expectStateOf(self);
    if (st === undefined) throw new TypeError(`Expect.prototype.${member} can only be called on instances of Expect`);
    return st;
}

/** `Expect::get_value`: the received value, awaited for `.resolves`/`.rejects`. */
function getValue(st: ExpectState, matcherName: string, params: string): Dynamic {
    return processPromise(st.label, st.flags, st.value, matcherName, pretty(params), false);
}

/** `matcher_prelude`: the received value, then the assertion is counted. */
function prelude(st: ExpectState, matcherName: string, params: string): Dynamic {
    const value = getValue(st, matcherName, params);
    countAssertion();
    return value;
}

/** Throws a matcher failure (`throw!`). */
function fail(st: ExpectState, sig: string, template: string, ...args: unknown[]): never {
    throw matcherError(st.label, sig, template, ...args);
}

/** JSC `isObject`: objects and functions. */
function isObject(value: unknown): value is Dynamic {
    return value !== null && (typeof value === "object" || typeof value === "function");
}

/** `JSValue::isAnyInt`: an int32, or a double holding an int52 (`-0` is not one). */
function isAnyInt(value: unknown): value is number {
    return typeof value === "number" && Number.isInteger(value) && !Object.is(value, -0) && Math.abs(value) < 2 ** 51;
}

/** `JSValue::isUInt32AsAnyInt`. */
function isUint32AsAnyInt(value: unknown): value is number {
    return isAnyInt(value) && value >= 0 && value <= 0xffffffff;
}

/** `hasIteratorMethod`. */
function isIterable(value: unknown): boolean {
    return value !== null && value !== undefined && typeof (value as Dynamic)[Symbol.iterator] === "function";
}

/** `JSType::isArrayLike`: arrays, typed arrays and `arguments`. */
function isArrayLike(value: unknown): value is ArrayLike<unknown> {
    return Array.isArray(value) || types.isTypedArray(value) || types.isArgumentsObject(value);
}

/** `JSValue::toError`: the value when it is an error instance. */
function isError(value: unknown): boolean {
    return types.isNativeError(value);
}

/** `JSValue::isInstanceOf`: `instanceof` for a callable right-hand side (which may define
 * `Symbol.hasInstance`), `false` for any other value. */
function isInstanceOf(value: unknown, ctor: Dynamic): boolean {
    return typeof ctor === "function" && value instanceof ctor;
}

/** `JSValue::get_class_name`: a function's `name`, else the constructor name of the object. */
function classNameOf(value: Dynamic): string {
    if (typeof value === "function") return String(value.name ?? "");
    if (!isObject(value)) return "";
    const proto = Object.getPrototypeOf(value);
    const ctor = proto === null ? undefined : proto.constructor;
    return typeof ctor === "function" && ctor.name ? ctor.name : "Object";
}

/** `getLengthIfPropertyExistsInternal`: the length/size of a value, `Infinity` when it has
 * none (JSC returns 0 for non-cell primitives). */
function lengthOf(value: Dynamic): number {
    if (typeof value === "string") return value.length;
    if (typeof value === "symbol") return Number.POSITIVE_INFINITY;
    // Small BigInts are immediates (BigInt32) in JSC, larger ones heap cells.
    if (typeof value === "bigint") return value >= -(2n ** 31n) && value < 2n ** 31n ? 0 : Number.POSITIVE_INFINITY;
    if (!isObject(value)) return 0;
    if (Array.isArray(value) && !isProxy(value)) return value.length;
    if (types.isTypedArray(value)) return value.length;
    if (types.isMap(value) || types.isSet(value)) return value.size;
    if (types.isAnyArrayBuffer(value)) return value.byteLength;
    const g: Dynamic = globalThis;
    if (typeof g.Headers === "function" && value instanceof g.Headers) return [...value].length;
    if (typeof g.Blob === "function" && value instanceof g.Blob) return value.size;
    if ("length" in value) return Number(value.length);
    return Number.POSITIVE_INFINITY;
}

/** `getIfPropertyExistsFromPath`: Jest's property path (`"a.b[0]"` or `["a", "b"]`), `undefined`
 * as `found: false` when a step does not exist. */
function propertyFromPath(value: Dynamic, path: Dynamic): { found: boolean; value?: unknown } {
    const step = (current: Dynamic, key: string): { found: boolean; value?: unknown } => {
        // `toObject` of a string is a String object: its length, its characters, then
        // String.prototype.
        if (typeof current === "string") {
            if (key === "length") return { found: true, value: current.length };
            const index = Number(key);
            if (String(index >>> 0) === key && index < current.length) return { found: true, value: current[index] };
            return key in String.prototype ? { found: true, value: (String.prototype as Dynamic)[key] } : { found: false };
        }
        const object = Object(current);
        return key in object ? { found: true, value: object[key] } : { found: false };
    };
    if (typeof path === "string") {
        const length = path.length;
        if (length === 0) return step(value, "");
        // Jest skips every "[" and "]", and reads "" for a leading, trailing or doubled ".".
        let current: { found: boolean; value?: unknown } = { found: true, value };
        let i = 0;
        let j = 0;
        if (path[0] === ".") {
            current = step(current.value, "");
            if (!current.found) return current;
        }
        while (i < length) {
            let ic = path[i];
            while (ic === "[" || ic === "]" || ic === ".") {
                i++;
                if (i === length) {
                    if (ic === ".") return step(current.value, "");
                    if (j === 0) return { found: false };
                    return current;
                }
                const previous = ic;
                ic = path[i];
                if (previous === "." && ic === ".") {
                    current = step(current.value, "");
                    if (!current.found) return current;
                }
            }
            j = i;
            let jc = path[j];
            while (!(jc === "[" || jc === "]" || jc === ".")) {
                j++;
                if (j === length) break;
                jc = path[j];
            }
            current = step(current.value, path.slice(i, j));
            if (!current.found) return current;
            i = j;
        }
        return current;
    }
    if (Array.isArray(path)) {
        let current: { found: boolean; value?: unknown } = { found: true, value };
        for (let index = 0; index < path.length; index++) {
            const item = path[index];
            if (typeof item !== "string" && typeof item !== "number") return { found: false };
            current = step(current.value, String(item));
            if (!current.found) return current;
        }
        return current;
    }
    return { found: false };
}

/** `RegExpObject::match`: whether `regexp` matches `text` (global patterns from the start). */
function regexpMatches(regexp: RegExp, text: string): boolean {
    if (regexp.global) {
        regexp.lastIndex = 0;
        const matched = RegExp.prototype.exec.call(regexp, text) !== null;
        regexp.lastIndex = 0;
        return matched;
    }
    return RegExp.prototype.exec.call(regexp, text) !== null;
}

/** Zig's `std.ascii.whitespace`. */
function isZigWhitespace(ch: string): boolean {
    return ch === " " || ch === "\t" || ch === "\n" || ch === "\x0b" || ch === "\x0c" || ch === "\r";
}

/** The mock-backed array a `toHave*` matcher reads (`mock_prologue`'s `MockKind`). */
const enum MockKind {
    /** `mock.calls`; a non-mock is "Expected value must be a mock function: …". */
    Calls,
    /** `mock.calls`; a non-mock is the signature's "Matcher error: …". */
    CallsWithSig,
    /** `mock.results`. */
    Returns,
}

/** `mock_prologue`: the received value, the assertion counted, its `mock.calls`/`mock.results`. */
function mockPrologue(
    st: ExpectState,
    matcherName: string,
    params: string,
    kind: MockKind,
): { array: Dynamic[]; value: Dynamic } {
    const value = prelude(st, matcherName, params);
    const array: Dynamic = kind === MockKind.Returns ? getMockResults(value) : getMockCalls(value);
    if (!Array.isArray(array)) {
        if (kind === MockKind.CallsWithSig) {
            fail(
                st,
                signature(matcherName, params, false),
                "\n\nMatcher error: <red>received<r> value must be a mock function\nReceived: {}",
                show(value),
            );
        }
        throw new Error(`Expected value must be a mock function: ${show(value)}`);
    }
    return { array, value };
}

/** `jest_mock_return_object_type`: "return", "throw" or "incomplete" of a `mock.results` item. */
function returnType(item: Dynamic): string {
    if (isObject(item)) {
        const type = item.type;
        if (type === "throw" || type === "return" || type === "incomplete") return type;
    }
    throw new Error(`Expected value must be a mock function with returns: ${show(item)}`);
}

/** Right-aligns `n` in `width` columns (Rust's `{:>width}`). */
function pad(n: number, width: number): string {
    return String(n).padStart(width, " ");
}

/** `AllCallsWithArgsFormatter`. */
function formatAllCalls(calls: Dynamic[]): string {
    if (calls.length === 0) return "(no calls)";
    return calls.map((args, i) => `           ${pad(i + 1, 4)}: ${show(args)}`).join("\n");
}

// The Expect class ---------------------------------------------------------------------------

/**
 * `expect(value, customLabel?)`: an `Expect` capturing `value`. A string (or an object with a
 * `toString`) as second argument replaces the `expect(received)...` header of failure
 * messages.
 */
export const expect: Dynamic = function Expect(this: unknown, ...args: unknown[]) {
    if (this instanceof expect) throw new Error("expect() cannot be called with new");
    const value = args.length < 1 ? undefined : args[0];
    let label = "";
    if (args.length > 1) {
        const candidate: Dynamic = args[1];
        if (typeof candidate === "string" || (isObject(candidate) && typeof candidate.toString === "function")) {
            label = String(candidate);
        }
    }
    const instance = Object.create(expectPrototype);
    expectStates.set(instance, { value, flags: noFlags(), label, inFile: state.file !== undefined });
    return instance;
};

/** `expect.prototype`, filled at the end of the module from `members`. */
const expectPrototype: Dynamic = {};

/** The members of `expect.prototype` while this module defines them: JSC lists a class's
 * members sorted by name (then `constructor`), so they are copied over in that order. */
const members: Dynamic = {};

/** Defines `expect.prototype[name]` (and its aliases) as Bun's generated class does. */
function matcher(names: string | string[], length: number, body: (this: Dynamic, ...args: Dynamic[]) => unknown): void {
    for (const name of Array.isArray(names) ? names : [names]) {
        defineMethod(
            members,
            name,
            function (this: unknown, ...args: unknown[]) {
                return body.apply(this, args);
            },
            length,
        );
    }
}

defineGetter(members, "not", function (this: unknown) {
    const st = stateOf(this, "not");
    st.flags = { not: !st.flags.not, promise: st.flags.promise };
    return this;
});
defineGetter(members, "resolves", function (this: unknown) {
    const st = stateOf(this, "resolves");
    if (st.flags.promise === PROMISE_REJECTS) throw new Error("Cannot chain .resolves() after .rejects()");
    st.flags = { not: st.flags.not, promise: PROMISE_RESOLVES };
    return this;
});
defineGetter(members, "rejects", function (this: unknown) {
    const st = stateOf(this, "rejects");
    if (st.flags.promise === PROMISE_RESOLVES) throw new Error("Cannot chain .rejects() after .resolves()");
    st.flags = { not: st.flags.not, promise: PROMISE_REJECTS };
    return this;
});

matcher("pass", 1, function (...args) {
    const st = stateOf(this, "pass");
    let message = "passes by .pass() assertion";
    if (args.length > 0) {
        if (typeof args[0] !== "string") throw invalidArgumentType("pass", "message", "string");
        message = args[0];
    }
    countAssertion();
    if (!st.flags.not) return undefined;
    fail(st, signature("pass", "", true), "\n\n{}\n", message);
});

matcher("fail", 1, function (...args) {
    const st = stateOf(this, "fail");
    let message = "fails by .fail() assertion";
    if (args.length > 0) {
        if (typeof args[0] !== "string") throw invalidArgumentType("fail", "message", "string");
        message = args[0];
    }
    countAssertion();
    if (st.flags.not) return undefined;
    fail(st, signature("fail", "", true), "\n\n{}\n", message);
});

matcher("toBe", 1, function (...args) {
    const st = stateOf(this, "toBe");
    const left = prelude(st, "toBe", "<green>expected<r>");
    const not = st.flags.not;
    if (args.length < 1) throw invalidArguments("toBe() takes 1 argument");
    const right = args[0];
    if (Object.is(right, left) !== not) return undefined;
    if (not) fail(st, signature("toBe", "<green>expected<r>", true), "\n\nExpected: not <green>{}<r>\n", show(right));
    const sig = signature("toBe", "<green>expected<r>", false);
    if (equals(left, right, false) || equals(left, right, true)) {
        // Bun prints the hint only with a custom label (its `has_custom_label` is inverted).
        if (st.label !== "") {
            fail(
                st,
                sig,
                '\n\n<d>If this test should pass, replace "toBe" with "toEqual" or "toStrictEqual"<r>\n\nExpected: <green>{}<r>\nReceived: serializes to the same string\n',
                show(right),
            );
        }
        fail(st, sig, "\n\nExpected: <green>{}<r>\nReceived: serializes to the same string\n", show(right));
    }
    if (typeof right === "string" && typeof left === "string") fail(st, sig, "\n\n{}\n", diffValues(left, right, not));
    fail(st, sig, "\n\nExpected: <green>{}<r>\nReceived: <red>{}<r>\n", show(right), show(left));
});

matcher("toBeArrayOfSize", 1, function (...args) {
    const st = stateOf(this, "toBeArrayOfSize");
    if (args.length < 1) throw invalidArguments("toBeArrayOfSize() requires 1 argument");
    const value = getValue(st, "toBeArrayOfSize", "");
    const size = args[0];
    if (!isAnyInt(size)) throw new Error("toBeArrayOfSize() requires the first argument to be a number");
    countAssertion();
    const not = st.flags.not;
    const pass = Array.isArray(value) && value.length === Math.trunc(size);
    if (pass !== not) return undefined;
    fail(st, signature("toBeArrayOfSize", "", not), "\n\nReceived: <red>{}<r>\n", show(value));
});

matcher("toBeCloseTo", 1, function (...args) {
    const st = stateOf(this, "toBeCloseTo");
    countAssertion();
    if (args.length < 1) {
        throw invalidArguments("toBeCloseTo() requires at least 1 argument. Expected value must be a number");
    }
    const expectedValue = args[0];
    if (typeof expectedValue !== "number") throw invalidArgumentType("toBeCloseTo", "expected", "number");
    let precision = 2;
    if (args.length > 1) {
        if (typeof args[1] !== "number") throw invalidArgumentType("toBeCloseTo", "precision", "number");
        precision = args[1];
    }
    const receivedValue = getValue(st, "toBeCloseTo", "<green>expected<r>, precision");
    if (typeof receivedValue !== "number") throw invalidArgumentType("expect", "received", "number");
    let expected = expectedValue;
    let received = receivedValue;
    if (expected === Number.NEGATIVE_INFINITY) expected = -expected;
    if (received === Number.NEGATIVE_INFINITY) received = -received;
    if (expected === Number.POSITIVE_INFINITY && received === Number.POSITIVE_INFINITY) return undefined;
    const expectedDiff = 10 ** -precision / 2;
    const actualDiff = Math.abs(received - expected);
    const not = st.flags.not;
    if (actualDiff < expectedDiff !== not) return undefined;
    fail(
        st,
        signature("toBeCloseTo", "<green>expected<r>, precision", not),
        "\n\nExpected: <green>{}<r>\nReceived: <red>{}<r>\n\nExpected precision: {}\nExpected difference: \\< <green>{}<r>\nReceived difference: <red>{}<r>\n",
        show(expectedValue),
        show(receivedValue),
        rustFloat(precision),
        rustFloat(expectedDiff),
        rustFloat(actualDiff),
    );
});

matcher("toBeEmpty", 0, function () {
    const st = stateOf(this, "toBeEmpty");
    const value = prelude(st, "toBeEmpty", "");
    const not = st.flags.not;
    let pass: boolean;
    const actualLength = lengthOf(value);
    if (actualLength === Number.POSITIVE_INFINITY) {
        if (isObject(value)) {
            if (isIterable(value)) {
                pass = true;
                for (const _ of value) {
                    pass = false;
                    break;
                }
            } else {
                pass = enumerableKeys(value).length === 0;
            }
        } else {
            fail(
                st,
                signature("toBeEmpty", "", false),
                "\n\nExpected value to be a string, object, or iterable\n\nReceived: <red>{}<r>\n",
                show(value),
            );
        }
    } else if (Number.isNaN(actualLength)) {
        throw new Error(`Received value has non-number length property: ${rustFloat(actualLength)}`);
    } else {
        pass = actualLength === 0;
    }
    if (not && pass) {
        fail(
            st,
            signature("toBeEmpty", "", true),
            "\n\nExpected value <b>not<r> to be a string, object, or iterable\n\nReceived: <red>{}<r>\n",
            show(value),
        );
    }
    if (pass !== not) return undefined;
    if (not) {
        fail(st, signature("toBeEmpty", "", true), "\n\nExpected value <b>not<r> to be empty\n\nReceived: <red>{}<r>\n", show(value));
    }
    fail(st, signature("toBeEmpty", "", false), "\n\nExpected value to be empty\n\nReceived: <red>{}<r>\n", show(value));
});

matcher("toBeEmptyObject", 0, function () {
    const st = stateOf(this, "toBeEmptyObject");
    const value = prelude(st, "toBeEmptyObject", "");
    const not = st.flags.not;
    // `JSValue::is_object_empty` (jest-get-type): maps, sets, regexps and dates never are.
    const pass =
        !(types.isMap(value) || types.isSet(value) || types.isRegExp(value) || types.isDate(value)) &&
        isObject(value) &&
        Object.keys(value).length === 0;
    if (pass !== not) return this;
    fail(st, signature("toBeEmptyObject", "", not), "\n\nReceived: <red>{}<r>\n", show(value));
});

/** `run_unary_predicate`: a zero-argument predicate matcher with the stock message. */
function unaryPredicate(name: string, predicate: (value: Dynamic) => boolean): void {
    matcher(name, 0, function () {
        const st = stateOf(this, name);
        const value = prelude(st, name, "");
        const not = st.flags.not;
        if (predicate(value) !== not) return undefined;
        fail(st, signature(name, "", not), "\n\nReceived: <red>{}<r>\n", show(value));
    });
}

unaryPredicate("toBeArray", (v) => Array.isArray(v));
unaryPredicate("toBeBoolean", (v) => typeof v === "boolean");
unaryPredicate("toBeDate", (v) => types.isDate(v));
unaryPredicate("toBeDefined", (v) => v !== undefined);
unaryPredicate("toBeFalse", (v) => v === false);
unaryPredicate("toBeFalsy", (v) => !v);
unaryPredicate("toBeFunction", (v) => typeof v === "function");
unaryPredicate("toBeInteger", (v) => isAnyInt(v));
unaryPredicate("toBeNaN", (v) => typeof v === "number" && Number.isNaN(v));
unaryPredicate("toBeNil", (v) => v === undefined || v === null);
unaryPredicate("toBeNull", (v) => v === null);
unaryPredicate("toBeNumber", (v) => typeof v === "number");
unaryPredicate("toBeString", (v) => typeof v === "string");
unaryPredicate("toBeSymbol", (v) => typeof v === "symbol");
unaryPredicate("toBeTrue", (v) => v === true);
unaryPredicate("toBeTruthy", (v) => Boolean(v));
unaryPredicate("toBeUndefined", (v) => v === undefined);
unaryPredicate("toBeFinite", (v) => typeof v === "number" && Number.isFinite(v));
// `f64::round` rounds half away from zero: -0.4 is not negative, -0.5 is.
const rustRound = (n: number) => Math.sign(n) * Math.round(Math.abs(n));
unaryPredicate("toBeNegative", (v) => typeof v === "number" && rustRound(v) < 0 && Number.isFinite(v));
unaryPredicate("toBePositive", (v) => typeof v === "number" && rustRound(v) > 0 && Number.isFinite(v));
/** `rem_euclid` for floats. */
const remEuclid = (n: number, m: number) => ((n % m) + m) % m;
unaryPredicate("toBeEven", (v) => {
    if (typeof v === "bigint") return (v & 1n) === 0n;
    if (typeof v === "number") return remEuclid(v, 1) === 0 && remEuclid(v, 2) === 0;
    return false;
});
unaryPredicate("toBeOdd", (v) => {
    if (typeof v === "bigint") return (v & 1n) === 1n;
    if (typeof v === "number") return remEuclid(v, 1) === 0 && remEuclid(v, 2) === 1;
    return false;
});

/** `numeric_ordering_matcher`: toBeGreaterThan/OrEqual, toBeLessThan/OrEqual. */
function ordering(name: string, glyph: string, compare: (a: Dynamic, b: Dynamic) => boolean): void {
    matcher(name, 1, function (...args) {
        const st = stateOf(this, name);
        if (args.length === 0) throw invalidArguments(`${name}() requires 1 argument`);
        countAssertion();
        const other = args[0];
        const value = getValue(st, name, "<green>expected<r>");
        const numeric = (v: unknown) => typeof v === "number" || typeof v === "bigint";
        if (!numeric(value) || !numeric(other)) throw new Error("Expected and actual values must be numbers or bigints");
        const not = st.flags.not;
        if (compare(value, other) !== not) return undefined;
        fail(
            st,
            signature(name, "<green>expected<r>", not),
            not ? "\n\nExpected: not {} <green>{}<r>\nReceived: <red>{}<r>\n" : "\n\nExpected: {} <green>{}<r>\nReceived: <red>{}<r>\n",
            glyph,
            show(other),
            show(value),
        );
    });
}
ordering("toBeGreaterThan", ">", (a, b) => a > b);
ordering("toBeGreaterThanOrEqual", ">=", (a, b) => a >= b);
ordering("toBeLessThan", "<", (a, b) => a < b);
ordering("toBeLessThanOrEqual", "<=", (a, b) => a <= b);

matcher("toBeInstanceOf", 1, function (...args) {
    const st = stateOf(this, "toBeInstanceOf");
    if (args.length < 1) throw invalidArguments("toBeInstanceOf() requires 1 argument");
    countAssertion();
    const expected: Dynamic = args[0];
    if (!isConstructorValue(expected)) throw new Error(`Expected value must be a function: ${show(expected)}`);
    const value = getValue(st, "toBeInstanceOf", "<green>expected<r>");
    const not = st.flags.not;
    if (isInstanceOf(value, expected) !== not) return undefined;
    fail(
        st,
        signature("toBeInstanceOf", "<green>expected<r>", not),
        not
            ? "\n\nExpected constructor: not <green>{}<r>\nReceived value: <red>{}<r>\n"
            : "\n\nExpected constructor: <green>{}<r>\nReceived value: <red>{}<r>\n",
        show(expected),
        show(value),
    );
});

/** `JSValue::isConstructor`. */
function isConstructorValue(value: unknown): boolean {
    if (typeof value !== "function") return false;
    try {
        Reflect.construct(String, [], value);
        return true;
    } catch {
        return false;
    }
}

matcher("toBeObject", 0, function () {
    const st = stateOf(this, "toBeObject");
    const value = getValue(st, "toBeObject", "");
    countAssertion();
    const not = st.flags.not;
    if (isObject(value) !== not) return this;
    if (not) {
        fail(st, signature("toBeObject", "", true), "\n\nExpected value <b>not<r> to be an object\n\nReceived: <red>{}<r>\n", show(value));
    }
    fail(st, signature("toBeObject", "", false), "\n\nExpected value to be an object\n\nReceived: <red>{}<r>\n", show(value));
});

matcher("toBeOneOf", 1, function (...args) {
    const st = stateOf(this, "toBeOneOf");
    const expected = prelude(st, "toBeOneOf", "<green>expected<r>");
    const not = st.flags.not;
    if (args.length < 1) throw invalidArguments("toBeOneOf() takes 1 argument");
    const list: Dynamic = args[0];
    let pass = false;
    if (isArrayLike(list)) {
        for (let i = 0; i < list.length; i++) {
            if (equals(list[i], expected, false)) {
                pass = true;
                break;
            }
        }
    } else if (isIterable(list)) {
        for (const item of list) {
            if (equals(item, expected, false)) pass = true;
        }
    } else {
        throw new Error("Received value must be an array type, or both received and expected values must be strings.");
    }
    if (pass !== not) return undefined;
    fail(
        st,
        signature("toBeOneOf", "<green>expected<r>", not),
        not
            ? "\n\nExpected to not be one of: <green>{}<r>\nReceived: <red>{}<r>\n"
            : "\n\nExpected to be one of: <green>{}<r>\nReceived: <red>{}<r>\n",
        show(list),
        show(expected),
    );
});

const TYPE_NAMES = ["function", "object", "bigint", "boolean", "number", "string", "symbol", "undefined"];

matcher("toBeTypeOf", 1, function (...args) {
    const st = stateOf(this, "toBeTypeOf");
    const value = prelude(st, "toBeTypeOf", "");
    const not = st.flags.not;
    if (args.length < 1) throw invalidArguments("toBeTypeOf() requires 1 argument");
    const expected = args[0];
    if (typeof expected !== "string") throw invalidArguments("toBeTypeOf() requires a string argument");
    if (!TYPE_NAMES.includes(expected)) {
        throw invalidArguments(
            "toBeTypeOf() requires a valid type string argument ('function', 'object', 'bigint', 'boolean', 'number', 'string', 'symbol', 'undefined')",
        );
    }
    const actual = value === null ? "object" : typeof value;
    if ((expected === actual) !== not) return undefined;
    fail(
        st,
        signature("toBeTypeOf", "", not),
        not
            ? '\n\nExpected type: not <green>{}<r>\nReceived type: <red>"{}"<r>\nReceived value: <red>{}<r>\n'
            : '\n\nExpected type: <green>{}<r>\nReceived type: <red>"{}"<r>\nReceived value: <red>{}<r>\n',
        show(expected),
        actual,
        show(value),
    );
});

matcher("toBeValidDate", 0, function () {
    const st = stateOf(this, "toBeValidDate");
    const value = prelude(st, "toBeValidDate", "");
    const not = st.flags.not;
    const pass = types.isDate(value) && !Number.isNaN(value.getTime());
    if (pass !== not) return this;
    fail(st, signature("toBeValidDate", "", not), "\n\nReceived: <red>{}<r>\n", show(value));
});

matcher("toBeWithin", 2, function (...args) {
    const st = stateOf(this, "toBeWithin");
    const params = "<green>start<r><d>, <r><green>end<r>";
    const value = prelude(st, "toBeWithin", params);
    const not = st.flags.not;
    if (args.length < 2) throw invalidArguments("toBeWithin() requires 2 arguments");
    const start = args[0];
    if (typeof start !== "number") throw new Error("toBeWithin() requires the first argument to be a number");
    const end = args[1];
    if (typeof end !== "number") throw new Error("toBeWithin() requires the second argument to be a number");
    const pass = typeof value === "number" && value >= start && value < end;
    if (pass !== not) return undefined;
    fail(
        st,
        signature("toBeWithin", params, not),
        not
            ? "\n\nExpected: not between <green>{}<r> <d>(inclusive)<r> and <green>{}<r> <d>(exclusive)<r>\nReceived: <red>{}<r>\n"
            : "\n\nExpected: between <green>{}<r> <d>(inclusive)<r> and <green>{}<r> <d>(exclusive)<r>\nReceived: <red>{}<r>\n",
        show(start),
        show(end),
        show(value),
    );
});

matcher("toContain", 1, function (...args) {
    const st = stateOf(this, "toContain");
    const value = prelude(st, "toContain", "<green>expected<r>");
    const not = st.flags.not;
    if (args.length < 1) throw invalidArguments("toContain() takes 1 argument");
    const expected = args[0];
    let pass = false;
    if (isArrayLike(value)) {
        for (let i = 0; i < value.length; i++) {
            if (value[i] === expected) {
                pass = true;
                break;
            }
        }
    } else if (typeof value === "string" && typeof expected === "string") {
        pass = value.includes(expected);
    } else if (isIterable(value)) {
        for (const item of value) {
            if (item === expected) pass = true;
        }
    } else {
        throw new Error("Received value must be an array type, or both received and expected values must be strings.");
    }
    if (pass !== not) return undefined;
    fail(
        st,
        signature("toContain", "<green>expected<r>", not),
        not ? "\n\nExpected to not contain: <green>{}<r>\nReceived: <red>{}<r>\n" : "\n\nExpected to contain: <green>{}<r>\nReceived: <red>{}<r>\n",
        show(expected),
        show(value),
    );
});

/** Where `contain_matcher` checks that `expected` is an array, relative to reading the value. */
const enum ExpectedArray {
    None,
    BeforeValue,
    AfterValue,
}

/** `contain_matcher`: toContainKey(s)/AllKeys/AnyKeys/Value(s)/AllValues/AnyValues. */
function containMatcher(
    name: string,
    expectedArray: ExpectedArray,
    verb: string,
    body: (value: Dynamic, expected: Dynamic) => { pass: boolean; received?: unknown },
): void {
    matcher(name, 1, function (...args) {
        const st = stateOf(this, name);
        if (args.length < 1) throw invalidArguments(`${name}() takes 1 argument`);
        countAssertion();
        const expected = args[0];
        if (expectedArray === ExpectedArray.BeforeValue && !Array.isArray(expected)) {
            throw invalidArgumentType(name, "expected", "array");
        }
        const value = getValue(st, name, "<green>expected<r>");
        if (expectedArray === ExpectedArray.AfterValue && !Array.isArray(expected)) {
            throw invalidArgumentType(name, "expected", "array");
        }
        const not = st.flags.not;
        const outcome = body(value, expected);
        if (outcome.pass !== not) return this;
        const received = "received" in outcome ? outcome.received : value;
        fail(
            st,
            signature(name, "<green>expected<r>", not),
            `\n\nExpected to ${not ? "not " : ""}${verb}: <green>{}<r>\nReceived: <red>{}<r>\n`,
            show(expected),
            show(received),
        );
    });
}

const hasOwn = (value: Dynamic, key: unknown) => Object.prototype.hasOwnProperty.call(value, key as PropertyKey);

containMatcher("toContainKey", ExpectedArray.None, "contain", (value, expected) => {
    if (!isObject(value)) throw invalidArguments(`Expected value must be an object\nReceived: ${show(value)}`);
    return { pass: hasOwn(value, expected) };
});
containMatcher("toContainKeys", ExpectedArray.AfterValue, "contain", (value, expected) => {
    if (!isObject(value)) return { pass: expected.length === 0 };
    for (let i = 0; i < expected.length; i++) if (!hasOwn(value, expected[i])) return { pass: false };
    return { pass: true };
});
containMatcher("toContainAllKeys", ExpectedArray.AfterValue, "contain all keys", (value, expected) => {
    const keys = Object.keys(value);
    let pass = false;
    if (keys.length === expected.length) {
        pass = true;
        outer: for (const key of keys) {
            for (let i = 0; i < expected.length; i++) if (equals(key, expected[i], false)) continue outer;
            pass = false;
            break;
        }
    }
    return { pass, received: keys };
});
containMatcher("toContainAnyKeys", ExpectedArray.AfterValue, "contain", (value, expected) => {
    if (!isObject(value)) return { pass: false };
    for (let i = 0; i < expected.length; i++) if (hasOwn(value, expected[i])) return { pass: true };
    return { pass: false };
});
containMatcher("toContainValue", ExpectedArray.None, "contain", (value, expected) => {
    if (value === undefined || value === null) return { pass: false };
    for (const item of Object.values(value)) if (equals(item, expected, false)) return { pass: true };
    return { pass: false };
});
containMatcher("toContainValues", ExpectedArray.BeforeValue, "contain", (value, expected) => {
    if (value === undefined || value === null) return { pass: true };
    const values = Object.values(value);
    outer: for (const item of expected) {
        for (const candidate of values) if (equals(candidate, item, false)) continue outer;
        return { pass: false };
    }
    return { pass: true };
});
containMatcher("toContainAllValues", ExpectedArray.BeforeValue, "contain all values", (value, expected) => {
    if (value === undefined || value === null) return { pass: false };
    const values = Object.values(value);
    if (values.length !== expected.length) return { pass: false };
    let pass = false;
    outer: for (const item of expected) {
        for (const candidate of values) {
            if (equals(candidate, item, false)) {
                pass = true;
                continue outer;
            }
        }
        return { pass: false };
    }
    return { pass };
});
containMatcher("toContainAnyValues", ExpectedArray.BeforeValue, "contain any of the following values", (value, expected) => {
    if (value === undefined || value === null) return { pass: false };
    const values = Object.values(value);
    for (const item of expected) {
        for (const candidate of values) if (equals(candidate, item, false)) return { pass: true };
    }
    return { pass: false };
});

matcher("toContainEqual", 1, function (...args) {
    const st = stateOf(this, "toContainEqual");
    const value = prelude(st, "toContainEqual", "<green>expected<r>");
    const not = st.flags.not;
    if (args.length < 1) throw invalidArguments("toContainEqual() takes 1 argument");
    const expected = args[0];
    let pass = false;
    const stringLike = (v: unknown) => typeof v === "string" || types.isStringObject(v);
    if (isArrayLike(value)) {
        for (let i = 0; i < value.length; i++) {
            if (equals(value[i], expected, false)) {
                pass = true;
                break;
            }
        }
    } else if (stringLike(value) && stringLike(expected)) {
        if (types.isStringObject(expected) && typeof value === "string") {
            pass = false;
        } else {
            const expectedText = String(expected);
            // More than one code point never matches.
            pass = [...expectedText].length > 1 ? false : String(value).includes(expectedText);
        }
    } else if (isIterable(value)) {
        for (const item of value) {
            if (equals(item, expected, false)) pass = true;
        }
    } else {
        throw new Error("Received value must be an array type, or both received and expected values must be strings.");
    }
    if (pass !== not) return this;
    if (not) fail(st, signature("toContainEqual", "<green>expected<r>", true), "\n\nExpected to not contain: <green>{}<r>\n", show(expected));
    fail(
        st,
        signature("toContainEqual", "<green>expected<r>", false),
        "\n\nExpected to contain: <green>{}<r>\nReceived: <red>{}<r>\n",
        show(expected),
        show(value),
    );
});

/** toEqual / toStrictEqual. */
function equalityMatcher(name: string, strict: boolean): void {
    matcher(name, 1, function (...args) {
        const st = stateOf(this, name);
        const value = prelude(st, name, "<green>expected<r>");
        const not = st.flags.not;
        if (args.length < 1) throw invalidArguments(`${name}() requires 1 argument`);
        const expected = args[0];
        if (equals(value, expected, strict) !== not) return undefined;
        fail(st, signature(name, "<green>expected<r>", not), "\n\n{}\n", diffValues(value, expected, not));
    });
}
equalityMatcher("toEqual", false);
equalityMatcher("toStrictEqual", true);

matcher("toEqualIgnoringWhitespace", 1, function (...args) {
    const st = stateOf(this, "toEqualIgnoringWhitespace");
    const value = prelude(st, "toEqualIgnoringWhitespace", "<green>expected<r>");
    const not = st.flags.not;
    if (args.length < 1) throw invalidArguments("toEqualIgnoringWhitespace() requires 1 argument");
    const expected = args[0];
    if (typeof expected !== "string") throw new Error("toEqualIgnoringWhitespace() requires argument to be a string");
    let pass = typeof value === "string";
    if (pass) {
        const strip = (text: string) => [...text].filter((ch) => !isZigWhitespace(ch)).join("");
        pass = strip(value) === strip(expected);
    }
    if (pass !== not) return undefined;
    fail(
        st,
        signature("toEqualIgnoringWhitespace", "<green>expected<r>", not),
        not ? "\n\nExpected: not <green>{}<r>\nReceived: <red>{}<r>\n" : "\n\nExpected: <green>{}<r>\nReceived: <red>{}<r>\n",
        show(expected),
        show(value),
    );
});

matcher(["toHaveBeenCalled", "toBeCalled"], 0, function (...args) {
    const st = stateOf(this, "toHaveBeenCalled");
    const { array: calls } = mockPrologue(st, "toHaveBeenCalled", "", MockKind.Calls);
    if (args[0] !== undefined) throw invalidArguments("toHaveBeenCalled() must not have an argument");
    const not = st.flags.not;
    if (calls.length > 0 !== not) return undefined;
    fail(
        st,
        signature("toHaveBeenCalled", "", not),
        not
            ? "\n\nExpected number of calls: <green>0<r>\nReceived number of calls: <red>{}<r>\n"
            : "\n\nExpected number of calls: \\>= <green>1<r>\nReceived number of calls: <red>{}<r>\n",
        calls.length,
    );
});

matcher("toHaveBeenCalledOnce", 0, function () {
    const st = stateOf(this, "toHaveBeenCalledOnce");
    const { array: calls } = mockPrologue(st, "toHaveBeenCalledOnce", "<green>expected<r>", MockKind.Calls);
    const not = st.flags.not;
    if ((calls.length === 1) !== not) return undefined;
    fail(
        st,
        signature("toHaveBeenCalledOnce", "<green>expected<r>", not),
        not
            ? "\n\nExpected number of calls: not <green>1<r>\nReceived number of calls: <red>{}<r>\n"
            : "\n\nExpected number of calls: <green>1<r>\nReceived number of calls: <red>{}<r>\n",
        calls.length,
    );
});

matcher(["toHaveBeenCalledTimes", "toBeCalledTimes"], 1, function (...args) {
    const st = stateOf(this, "toHaveBeenCalledTimes");
    const { array: calls } = mockPrologue(st, "toHaveBeenCalledTimes", "<green>expected<r>", MockKind.Calls);
    if (args.length < 1 || !isUint32AsAnyInt(args[0])) {
        throw invalidArguments("toHaveBeenCalledTimes() requires 1 non-negative integer argument");
    }
    const times = args[0];
    const not = st.flags.not;
    if ((calls.length === times) !== not) return undefined;
    fail(
        st,
        signature("toHaveBeenCalledTimes", "<green>expected<r>", not),
        not
            ? "\n\nExpected number of calls: not <green>{}<r>\nReceived number of calls: <red>{}<r>\n"
            : "\n\nExpected number of calls: <green>{}<r>\nReceived number of calls: <red>{}<r>\n",
        times,
        calls.length,
    );
});

/** Whether the arguments of one call deep-equal `expected`. */
function callMatches(callArgs: Dynamic[], expected: readonly unknown[]): boolean {
    if (callArgs.length !== expected.length) return false;
    for (let i = 0; i < callArgs.length; i++) if (!equals(callArgs[i], expected[i], false)) return false;
    return true;
}

matcher(["toHaveBeenCalledWith", "toBeCalledWith"], 0, function (...args) {
    const st = stateOf(this, "toHaveBeenCalledWith");
    const params = "<green>...expected<r>";
    const { array: calls } = mockPrologue(st, "toHaveBeenCalledWith", params, MockKind.CallsWithSig);
    let pass = false;
    for (const call of calls) {
        if (!Array.isArray(call)) throw new Error("Internal error: expected mock call item to be an array of arguments.");
        if (callMatches(call, args)) {
            pass = true;
            break;
        }
    }
    const not = st.flags.not;
    if (pass !== not) return undefined;
    if (not) {
        fail(
            st,
            signature("toHaveBeenCalledWith", params, true),
            "\n\nExpected mock function not to have been called with: <green>{}<r>\nBut it was.",
            show(args),
        );
    }
    const sig = signature("toHaveBeenCalledWith", params, false);
    if (calls.length === 0) fail(st, sig, "\n\nExpected: <green>{}<r>\nBut it was not called.", show(args));
    if (calls.length === 1) fail(st, sig, "\n\n{}\n", diffValues(calls[0], args, false));
    fail(
        st,
        sig,
        "\n\n    <green>Expected<r>: {}\n    <red>Received<r>:\n{}\n\n    Number of calls: {}\n",
        show(args),
        formatAllCalls(calls),
        calls.length,
    );
});

matcher(["toHaveBeenLastCalledWith", "lastCalledWith"], 0, function (...args) {
    const st = stateOf(this, "toHaveBeenLastCalledWith");
    const params = "<green>...expected<r>";
    const { array: calls, value } = mockPrologue(st, "toHaveBeenLastCalledWith", params, MockKind.CallsWithSig);
    const total = calls.length;
    let lastCall: Dynamic;
    let pass = total > 0;
    if (pass) {
        lastCall = calls[total - 1];
        if (!Array.isArray(lastCall)) throw new Error(`Expected value must be a mock function with calls: ${show(value)}`);
        pass = callMatches(lastCall, args);
    }
    const not = st.flags.not;
    if (pass !== not) return undefined;
    if (not) {
        fail(
            st,
            signature("toHaveBeenLastCalledWith", params, true),
            "\n\nExpected last call not to be with: <green>{}<r>\nBut it was.",
            show(args),
        );
    }
    const sig = signature("toHaveBeenLastCalledWith", params, false);
    if (total === 0) fail(st, sig, "\n\nExpected: <green>{}<r>\nBut it was not called.", show(args));
    fail(st, sig, "\n\n{}\n", diffValues(lastCall, args, false));
});

matcher(["toHaveBeenNthCalledWith", "nthCalledWith"], 0, function (...args) {
    const st = stateOf(this, "toHaveBeenNthCalledWith");
    const params = "<green>n<r>, <green>...expected<r>";
    const { array: calls } = mockPrologue(st, "toHaveBeenNthCalledWith", params, MockKind.CallsWithSig);
    if (args.length === 0 || !isAnyInt(args[0])) {
        throw invalidArguments("toHaveBeenNthCalledWith() requires a positive integer as the first argument");
    }
    const n = args[0] | 0;
    if (n <= 0) throw invalidArguments("toHaveBeenNthCalledWith() first argument must be a positive integer");
    const expected = args.slice(1);
    const total = calls.length;
    let pass = total >= n;
    let nthCall: Dynamic;
    if (pass) {
        nthCall = calls[n - 1];
        if (!Array.isArray(nthCall)) throw new Error("Internal error: expected mock call item to be an array of arguments.");
        pass = callMatches(nthCall, expected);
    }
    const not = st.flags.not;
    if (pass !== not) return undefined;
    if (not) {
        fail(
            st,
            signature("toHaveBeenNthCalledWith", params, true),
            "\n\nExpected call #{} not to be with: <green>{}<r>\nBut it was.",
            n,
            show(expected),
        );
    }
    const sig = signature("toHaveBeenNthCalledWith", params, false);
    if (total < n) {
        fail(st, sig, "\n\nThe mock function was called {} time{}, but call {} was requested.", total, total === 1 ? "" : "s", n);
    }
    fail(st, sig, "\n\nCall #{}:\n{}\n", n, diffValues(nthCall, expected, false));
});

/** The outcome of one `mock.results` item as the `*ReturnedWith` matchers read it. */
function readResult(result: Dynamic): { type: string | undefined; value: unknown } {
    if (!isObject(result)) return { type: undefined, value: undefined };
    const type = result.type;
    if (typeof type !== "string") return { type: undefined, value: undefined };
    return { type, value: type === "return" || type === "throw" ? result.value : undefined };
}

matcher(["toHaveLastReturnedWith", "lastReturnedWith"], 1, function (...args) {
    const st = stateOf(this, "toHaveLastReturnedWith");
    const expected = args[0];
    const name = "toHaveBeenLastReturnedWith";
    const params = "<green>expected<r>";
    const { array: returns } = mockPrologue(st, name, params, MockKind.Returns);
    const count = returns.length;
    let pass = false;
    let lastReturn: unknown;
    let threw = false;
    let lastError: unknown;
    if (count > 0) {
        const last = readResult(returns[count - 1]);
        if (last.type === "return") {
            lastReturn = last.value;
            pass = equals(lastReturn, expected, false);
        } else if (last.type === "throw") {
            threw = true;
            lastError = last.value;
        }
    }
    if (pass !== st.flags.not) return undefined;
    if (st.flags.not) {
        fail(
            st,
            signature(name, params, true),
            "\n\nExpected mock function not to have last returned: <green>{}<r>\nBut it did.\n",
            show(expected),
        );
    }
    const sig = signature(name, params, false);
    if (count === 0) fail(st, sig, "\n\nThe mock function was not called.");
    if (threw) fail(st, sig, "\n\nThe last call threw an error: <red>{}<r>\n", show(lastError));
    if (typeof expected === "string" && typeof lastReturn === "string") {
        fail(st, sig, "\n\n{}\n", diffValues(lastReturn, expected, false));
    }
    fail(st, sig, "\n\nExpected: <green>{}<r>\nReceived: <red>{}<r>", show(expected), show(lastReturn));
});

matcher(["toHaveNthReturnedWith", "nthReturnedWith"], 1, function (...args) {
    const st = stateOf(this, "toHaveNthReturnedWith");
    const nth = args[0];
    const expected = args[1];
    const params = "<green>n<r>, <green>expected<r>";
    const { array: returns } = mockPrologue(st, "toHaveNthReturnedWith", params, MockKind.Returns);
    if (!isAnyInt(nth)) throw invalidArguments("toHaveNthReturnedWith() first argument must be an integer");
    const n = nth | 0;
    if (n <= 0) throw invalidArguments("toHaveNthReturnedWith() n must be greater than 0");
    const count = returns.length;
    let pass = false;
    let nthReturn: unknown;
    let threw = false;
    let nthError: unknown;
    const exists = n - 1 < count;
    if (exists) {
        const result = readResult(returns[n - 1]);
        if (result.type === "return") {
            nthReturn = result.value;
            pass = equals(nthReturn, expected, false);
        } else if (result.type === "throw") {
            threw = true;
            nthError = result.value;
        }
    }
    if (pass !== st.flags.not) return undefined;
    if (st.flags.not) {
        fail(
            st,
            signature("toHaveNthReturnedWith", params, true),
            "\n\nExpected mock function not to have returned on call {}: <green>{}<r>\nBut it did.\n",
            n,
            show(expected),
        );
    }
    const sig = signature("toHaveNthReturnedWith", params, false);
    if (!exists) {
        fail(st, sig, "\n\nThe mock function was called {} time{}, but call {} was requested.\n", count, count === 1 ? "" : "s", n);
    }
    if (threw) fail(st, sig, "\n\nCall {} threw an error: <red>{}<r>\n", n, show(nthError));
    if (typeof expected === "string" && typeof nthReturn === "string") {
        fail(st, sig, "\n\nCall {}:\n{}\n", n, diffValues(nthReturn, expected, false));
    }
    fail(st, sig, "\n\nCall {}:\nExpected: <green>{}<r>\nReceived: <red>{}<r>", n, show(expected), show(nthReturn));
});

/** toHaveReturned / toHaveReturnedTimes (`to_have_returned_times_fn`). */
function returnedTimes(this: unknown, name: "toHaveReturned" | "toHaveReturnedTimes", args: unknown[]): unknown {
    const st = stateOf(this, name);
    const { array: returns } = mockPrologue(st, name, "<green>expected<r>", MockKind.Returns);
    let expectedCount: number;
    if (name === "toHaveReturned") {
        if (args.length > 0 && args[0] !== undefined) throw invalidArguments(`${name}() must not have an argument`);
        expectedCount = 1;
    } else {
        if (args.length < 1 || !isUint32AsAnyInt(args[0])) {
            throw invalidArguments(`${name}() requires 1 non-negative integer argument`);
        }
        expectedCount = args[0] | 0;
    }
    let successes = 0;
    let total = 0;
    for (const item of returns) {
        if (returnType(item) === "return") successes++;
        total++;
    }
    const not = st.flags.not;
    const pass = name === "toHaveReturned" ? successes >= expectedCount : successes === expectedCount;
    if (pass !== not) return undefined;
    const [op, space] =
        name === "toHaveReturned" ? (not ? ["< ", "  "] : [">= ", "   "]) : not ? ["!= ", "   "] : ["== ", "   "];
    fail(
        st,
        signature(name, "<green>expected<r>", not),
        "\n\nExpected number of succesful returns: {}<green>{}<r>\nReceived number of succesful returns: {}<red>{}<r>\nReceived number of calls:             {}<red>{}<r>\n",
        op,
        expectedCount,
        space,
        successes,
        space,
        total,
    );
}
matcher(["toHaveReturned", "toReturn"], 1, function (...args) {
    return returnedTimes.call(this, "toHaveReturned", args);
});
matcher("toHaveReturnedTimes", 1, function (...args) {
    return returnedTimes.call(this, "toHaveReturnedTimes", args);
});

matcher("toHaveReturnedWith", 1, function (...args) {
    const st = stateOf(this, "toHaveReturnedWith");
    const expected = args[0];
    const params = "<green>expected<r>";
    const { array: returns } = mockPrologue(st, "toHaveReturnedWith", params, MockKind.Returns);
    const count = returns.length;
    let pass = false;
    const successful: unknown[] = [];
    let hasErrors = false;
    for (let i = 0; i < count; i++) {
        const result = readResult(returns[i]);
        if (result.type === "return") {
            successful.push(result.value);
            if (!pass && equals(result.value, expected, false)) pass = true;
        } else if (result.type === "throw") {
            hasErrors = true;
        }
    }
    if (pass !== st.flags.not) return undefined;
    const sig = signature("toHaveReturnedWith", params, false);
    if (st.flags.not) {
        fail(
            st,
            signature("toHaveReturnedWith", params, true),
            "\n\nExpected mock function not to have returned: <green>{}<r>\n",
            show(expected),
        );
    }
    if (count === 1 && successful.length === 1) {
        const received = successful[0];
        if (typeof expected === "string" && typeof received === "string") {
            fail(st, sig, "\n\n{}\n", diffValues(received, expected, false));
        }
        fail(st, sig, "\n\nExpected: <green>{}<r>\nReceived: <red>{}<r>", show(expected), show(received));
    }
    if (hasErrors) {
        // `AllCallsFormatter`: every call, its value or its error.
        const lines = returns.map((item: Dynamic, i: number) => {
            const value = isObject(item) ? item.value : undefined;
            const type = returnType(item);
            const head = `           ${pad(i + 1, 2)}: `;
            if (type === "return") return head + show(value);
            if (type === "throw") return `${head}function call threw an error: ${show(value)}`;
            return `${head}<incomplete call>`;
        });
        fail(
            st,
            sig,
            "\n\nSome calls errored:\n\n    Expected: {}\n    Received:\n{}\n\n    Number of returns: {}\n    Number of calls:   {}\n",
            show(expected),
            lines.join("\n"),
            successful.length,
            count,
        );
    }
    // `SuccessfulReturnsFormatter`.
    const lines = successful.map((value, i) => `           ${pad(i + 1, 4)}: ${show(value)}`);
    fail(
        st,
        sig,
        "\n\n    <green>Expected<r>: {}\n    <red>Received<r>:\n{}\n\n    Number of returns: {}\n",
        show(expected),
        lines.join("\n"),
        successful.length,
    );
});

matcher("toHaveLength", 1, function (...args) {
    const st = stateOf(this, "toHaveLength");
    const value = prelude(st, "toHaveLength", "<green>expected<r>");
    const not = st.flags.not;
    if (args.length < 1) throw invalidArguments("toHaveLength() takes 1 argument");
    const expected = args[0];
    if (!isObject(value) && typeof value !== "string") {
        throw new Error(`Received value does not have a length property: ${show(value)}`);
    }
    if (typeof expected !== "number" || !Number.isInteger(expected) || expected < 0) {
        throw new Error(`Expected value must be a non-negative integer: ${show(expected)}`);
    }
    const actual = lengthOf(value);
    if (actual === Number.POSITIVE_INFINITY) {
        throw new Error(`Received value does not have a length property: ${show(value)}`);
    }
    if (Number.isNaN(actual)) throw new Error(`Received value has non-number length property: ${rustFloat(actual)}`);
    if ((actual === expected) !== not) return undefined;
    if (not) {
        fail(st, signature("toHaveLength", "<green>expected<r>", true), "\n\nExpected length: not <green>{}<r>\n", rustFloat(expected));
    }
    fail(
        st,
        signature("toHaveLength", "<green>expected<r>", false),
        "\n\nExpected length: <green>{}<r>\nReceived length: <red>{}<r>\n",
        rustFloat(expected),
        rustFloat(actual),
    );
});

matcher("toHaveProperty", 2, function (...args) {
    const st = stateOf(this, "toHaveProperty");
    if (args.length < 1) throw invalidArguments("toHaveProperty() requires at least 1 argument");
    countAssertion();
    const path: Dynamic = args[0];
    const hasExpected = args.length > 1;
    const expected = args[1];
    const value = getValue(st, "toHaveProperty", "<green>path<r><d>, <r><green>value<r>");
    if (typeof path !== "string" && !isIterable(path)) throw new Error("Expected path must be a string or an array");
    const not = st.flags.not;
    let pass = value !== undefined && value !== null;
    let received: { found: boolean; value?: unknown } = { found: false };
    if (pass) {
        received = propertyFromPath(value, path);
        pass = received.found;
    }
    if (pass && hasExpected) pass = equals(received.value, expected, false);
    if (pass !== not) return undefined;
    if (not) {
        if (hasExpected && received.found) {
            fail(
                st,
                signature("toHaveProperty", "<green>path<r><d>, <r><green>value<r>", true),
                "\n\nExpected path: <green>{}<r>\n\nExpected value: not <green>{}<r>\n",
                show(path),
                show(expected),
            );
        }
        fail(
            st,
            signature("toHaveProperty", "<green>path<r>", true),
            "\n\nExpected path: not <green>{}<r>\n\nReceived value: <red>{}<r>\n",
            show(path),
            show(received.value),
        );
    }
    if (hasExpected) {
        const sig = signature("toHaveProperty", "<green>path<r><d>, <r><green>value<r>", false);
        if (received.found) fail(st, sig, "\n\n{}\n", diffValues(received.value, expected, false));
        fail(
            st,
            sig,
            "\n\nExpected path: <green>{}<r>\n\nExpected value: <green>{}<r>\n\nUnable to find property\n",
            show(path),
            show(expected),
        );
    }
    fail(st, signature("toHaveProperty", "<green>path<r>", false), "\n\nExpected path: <green>{}<r>\n\nUnable to find property\n", show(path));
});

/** Bun's `strings::count`: non-overlapping occurrences of `needle`. */
function countOccurrences(haystack: string, needle: string): number {
    return haystack.split(needle).length - 1;
}

matcher("toIncludeRepeated", 2, function (...args) {
    const st = stateOf(this, "toIncludeRepeated");
    if (args.length < 2) throw invalidArguments("toIncludeRepeated() requires 2 arguments");
    countAssertion();
    const substring = args[0];
    if (typeof substring !== "string") throw new Error("toIncludeRepeated() requires the first argument to be a string");
    const count = args[1];
    if (!isAnyInt(count)) throw new Error("toIncludeRepeated() requires the second argument to be a number");
    const times = count >>> 0;
    // Reads the captured value as is: no `.resolves`/`.rejects`.
    const text = st.value;
    if (typeof text !== "string") throw new Error("toIncludeRepeated() requires the expect(value) to be a string");
    const not = st.flags.not;
    if (substring === "") throw new Error("toIncludeRepeated() requires the first argument to be a non-empty string");
    if ((countOccurrences(text, substring) === times) !== not) return undefined;
    const sig = signature("toIncludeRepeated", "<green>expected<r>", not);
    if (not) {
        if (times === 0) fail(st, sig, "\n\nExpected to include: <green>{}<r> \nReceived: <red>{}<r>\n", show(substring), show(text));
        if (times === 1) fail(st, sig, "\n\nExpected not to include: <green>{}<r> \nReceived: <red>{}<r>\n", show(substring), show(text));
        fail(
            st,
            sig,
            "\n\nExpected not to include: <green>{}<r> <green>{}<r> times \nReceived: <red>{}<r>\n",
            show(substring),
            show(count),
            show(text),
        );
    }
    if (times === 0) fail(st, sig, "\n\nExpected to not include: <green>{}<r>\nReceived: <red>{}<r>\n", show(substring), show(text));
    if (times === 1) fail(st, sig, "\n\nExpected to include: <green>{}<r>\nReceived: <red>{}<r>\n", show(substring), show(text));
    fail(
        st,
        sig,
        "\n\nExpected to include: <green>{}<r> <green>{}<r> times \nReceived: <red>{}<r>\n",
        show(substring),
        show(count),
        show(text),
    );
});

/** toStartWith / toEndWith / toInclude (`run_string_affix_matcher`). */
function affixMatcher(name: string, verb: string, test: (value: string, expected: string) => boolean): void {
    matcher(name, 1, function (...args) {
        const st = stateOf(this, name);
        if (args.length < 1) throw invalidArguments(`${name}() requires 1 argument`);
        const expected = args[0];
        if (typeof expected !== "string") throw new Error(`${name}() requires the first argument to be a string`);
        const value = getValue(st, name, "<green>expected<r>");
        countAssertion();
        const pass = typeof value === "string" && (expected === "" || test(value, expected));
        const not = st.flags.not;
        if (pass !== not) return undefined;
        fail(
            st,
            signature(name, "<green>expected<r>", not),
            `\n\nExpected to ${not ? "not " : ""}${verb}: <green>{}<r>\nReceived: <red>{}<r>\n`,
            show(expected),
            show(value),
        );
    });
}
affixMatcher("toStartWith", "start with", (value, expected) => value.startsWith(expected));
affixMatcher("toEndWith", "end with", (value, expected) => value.endsWith(expected));
affixMatcher("toInclude", "include", (value, expected) => value.includes(expected));

matcher("toMatch", 1, function (...args) {
    const st = stateOf(this, "toMatch");
    const value = prelude(st, "toMatch", "<green>expected<r>");
    const not = st.flags.not;
    if (args.length < 1) throw invalidArguments("toMatch() requires 1 argument");
    const expected = args[0];
    if (typeof expected !== "string" && !types.isRegExp(expected)) {
        throw new Error(`Expected value must be a string or regular expression: ${show(expected)}`);
    }
    if (typeof value !== "string") throw new Error(`Received value must be a string: ${show(value)}`);
    const pass = typeof expected === "string" ? value.includes(expected) : regexpMatches(expected as RegExp, value);
    if (pass !== not) return undefined;
    fail(
        st,
        signature("toMatch", "<green>expected<r>", not),
        not
            ? "\n\nExpected substring or pattern: not <green>{}<r>\nReceived: <red>{}<r>\n"
            : "\n\nExpected substring or pattern: <green>{}<r>\nReceived: <red>{}<r>\n",
        show(expected),
        show(value),
    );
});

matcher("toMatchObject", 1, function (...args) {
    const st = stateOf(this, "toMatchObject");
    const received = prelude(st, "toMatchObject", "<green>expected<r>");
    const not = st.flags.not;
    if (!isObject(received)) {
        fail(
            st,
            signature("toMatchObject", "<green>expected<r>", not),
            "\n\n<b>Matcher error<r>: <red>received<r> value must be a non-null object\n",
        );
    }
    if (args.length < 1 || !isObject(args[0])) {
        fail(st, signature("toMatchObject", "", not), "\n\n<b>Matcher error<r>: <green>expected<r> value must be a non-null object\n");
    }
    const properties = args[0];
    if (deepMatch(received, properties, true, false) !== not) return undefined;
    fail(st, signature("toMatchObject", "<green>expected<r>", not), "\n\n{}\n", diffValues(received, properties, not));
});

matcher("toSatisfy", 1, function (...args) {
    const st = stateOf(this, "toSatisfy");
    if (args.length < 1) throw invalidArguments("toSatisfy() requires 1 argument");
    countAssertion();
    const predicate: Dynamic = args[0];
    if (typeof predicate !== "function") throw new Error("toSatisfy() argument must be a function");
    // Reads the captured value as is: no `.resolves`/`.rejects`.
    const value = st.value;
    const result = predicate.call(undefined, value);
    const not = st.flags.not;
    if ((result === true) !== not) return undefined;
    if (not) fail(st, signature("toSatisfy", "<green>expected<r>", true), "\n\nExpected: not <green>{}<r>\n", show(predicate));
    fail(st, signature("toSatisfy", "<green>expected<r>", false), "\n\nExpected: <green>{}<r>\nReceived: <red>{}<r>\n", show(predicate), show(value));
});

/** What calling the received function gave (`get_value_as_to_throw`). */
interface ThrowOutcome {
    /** Whether it threw, rejected, or returned an error. */
    threw: boolean;
    /** The thrown value, rejection reason or returned error. */
    thrown: unknown;
    /** The function's return value (or its exception). */
    returned: unknown;
}

/** `Expect::get_value_as_to_throw`. */
function valueAsToThrow(st: ExpectState, value: Dynamic): ThrowOutcome {
    if (typeof value !== "function") {
        // With `.rejects`, the rejection reason is what was thrown.
        if (st.flags.promise !== PROMISE_NONE) return { threw: true, thrown: value, returned: undefined };
        throw new Error("Expected value must be a function");
    }
    let returned: unknown;
    try {
        returned = value.call(undefined);
    } catch (exception) {
        return { threw: true, thrown: exception, returned: exception };
    }
    if (isPromise(returned)) {
        const [status, result] = waitFor(returned, true);
        if (status === REJECTED) return { threw: true, thrown: result, returned };
        return { threw: false, thrown: undefined, returned };
    }
    // A returned error counts as thrown (`return_value.to_error()`).
    if (isError(returned)) return { threw: true, thrown: returned, returned };
    return { threw: false, thrown: undefined, returned };
}

/** The `message` of a thrown object (`undefined` when absent), or the thrown primitive as text. */
function thrownMessage(thrown: Dynamic): { present: boolean; value: unknown } {
    if (isObject(thrown)) {
        const message = thrown.message;
        return { present: message !== undefined, value: message };
    }
    // JSC's ToString, which throws for a symbol (unlike `String(symbol)`).
    return { present: true, value: `${thrown}` };
}

matcher(["toThrow", "toThrowError"], 1, function (...args) {
    const st = stateOf(this, "toThrow");
    countAssertion();
    let expected: Dynamic = args[0];
    let hasExpected = true;
    if (expected === undefined) {
        hasExpected = false;
    } else if (expected === null || (!isObject(expected) && typeof expected !== "string")) {
        throw new Error(`Expected value must be string or Error: ${show(expected)}`);
    } else if (isObject(expected)) {
        const ctor = anyConstructor(expected);
        if (ctor !== undefined) expected = ctor;
    } else if (expected === "") {
        hasExpected = false;
    }
    const not = st.flags.not;
    const outcome = valueAsToThrow(st, getValue(st, "toThrow", "<green>expected<r>"));
    const sig = signature("toThrow", "<green>expected<r>", not);

    if (not) {
        if (!outcome.threw) return undefined;
        const result: Dynamic = outcome.thrown;
        if (!hasExpected) {
            const sigNoArgs = signature("toThrow", "", true);
            if (isError(result)) {
                const name = result.name || undefined;
                const message = result.message || undefined;
                fail(st, sigNoArgs, "\n\nError name: <red>{}<r>\nError message: <red>{}<r>\n", show(name), show(message));
            }
            fail(st, sigNoArgs, "\n\nThrown value: <red>{}<r>\n", show(result));
        }
        if (typeof expected === "string") {
            const received = thrownMessage(result).value;
            if (!String(received).includes(expected)) return undefined;
            fail(st, sig, "\n\nExpected substring: not <green>{}<r>\nReceived message: <red>{}<r>\n", show(expected), show(received));
        }
        if (types.isRegExp(expected)) {
            const received = thrownMessage(result).value;
            const test = expected.test;
            if (test !== undefined && !test.call(expected, received)) return undefined;
            fail(st, sig, "\n\nExpected pattern: not <green>{}<r>\nReceived message: <red>{}<r>\n", show(expected), show(received));
        }
        const expectedMessage = expected.message;
        if (expectedMessage !== undefined) {
            if (!Object.is(expectedMessage, thrownMessage(result).value)) return undefined;
            fail(st, sig, "\n\nExpected message: not <green>{}<r>\n", show(expectedMessage));
        }
        if (!isInstanceOf(result, expected)) return undefined;
        const expectedClass = classNameOf(expected);
        const receivedMessage = isObject(result) ? result.message : undefined;
        if (receivedMessage !== undefined) {
            fail(
                st,
                sig,
                "\n\nExpected constructor: not <green>{}<r>\n\nReceived message: <red>{}<r>\n",
                expectedClass,
                show(receivedMessage),
            );
        }
        fail(st, sig, "\n\nExpected constructor: not <green>{}<r>\n\nReceived value: <red>{}<r>\n", expectedClass, show(result));
    }

    if (outcome.threw) {
        if (!hasExpected) return undefined;
        const result: Dynamic = outcome.thrown;
        const message = thrownMessage(result);
        if (typeof expected === "string") {
            if (message.present && String(message.value).includes(expected)) return undefined;
            if (message.present) {
                fail(st, sig, "\n\nExpected substring: <green>{}<r>\nReceived message: <red>{}<r>\n", show(expected), show(message.value));
            }
            fail(st, sig, "\n\nExpected substring: <green>{}<r>\nReceived value: <red>{}<r>", show(expected), show(result));
        }
        if (types.isRegExp(expected)) {
            if (message.present) {
                const test = expected.test;
                if (test !== undefined && test.call(expected, message.value)) return undefined;
                fail(st, sig, "\n\nExpected pattern: <green>{}<r>\nReceived message: <red>{}<r>\n", show(expected), show(message.value));
            }
            fail(st, sig, "\n\nExpected pattern: <green>{}<r>\nReceived value: <red>{}<r>", show(expected), show(result));
        }
        if (isAsymmetricMatcher(expected)) {
            if (equals(result, expected, true)) return undefined;
            fail(st, sig, "\n\nExpected value: <green>{}<r>\nReceived value: <red>{}<r>\n", show(expected), show(result));
        }
        const expectedMessage = expected.message;
        if (expectedMessage !== undefined) {
            if (message.present && Object.is(message.value, expectedMessage)) return undefined;
            if (message.present) {
                fail(
                    st,
                    sig,
                    "\n\nExpected message: <green>{}<r>\nReceived message: <red>{}<r>\n",
                    show(expectedMessage),
                    show(message.value),
                );
            }
            fail(st, sig, "\n\nExpected message: <green>{}<r>\nReceived value: <red>{}<r>\n", show(expectedMessage), show(result));
        }
        if (isInstanceOf(result, expected)) return undefined;
        const expectedClass = classNameOf(expected);
        const receivedClass = classNameOf(result);
        if (message.present) {
            fail(
                st,
                sig,
                "\n\nExpected constructor: <green>{}<r>\nReceived constructor: <red>{}<r>\n\nReceived message: <red>{}<r>\n",
                expectedClass,
                receivedClass,
                show(message.value),
            );
        }
        fail(
            st,
            sig,
            "\n\nExpected constructor: <green>{}<r>\nReceived constructor: <red>{}<r>\n\nReceived value: <red>{}<r>\n",
            expectedClass,
            receivedClass,
            show(result),
        );
    }

    const returned = outcome.returned;
    if (!hasExpected) {
        fail(st, signature("toThrow", "", false), "\n\nReceived function did not throw\nReceived value: <red>{}<r>\n", show(returned));
    }
    const notThrown = "\n\nReceived function did not throw\nReceived value: <red>{}<r>\n";
    if (typeof expected === "string") fail(st, sig, `\n\nExpected substring: <green>{}<r>${notThrown}`, show(expected), show(returned));
    if (types.isRegExp(expected)) fail(st, sig, `\n\nExpected pattern: <green>{}<r>${notThrown}`, show(expected), show(returned));
    const expectedMessage = expected.message;
    if (expectedMessage !== undefined) {
        fail(st, sig, `\n\nExpected message: <green>{}<r>${notThrown}`, show(expectedMessage), show(returned));
    }
    fail(st, sig, `\n\nExpected constructor: <green>{}<r>${notThrown}`, classNameOf(expected), show(returned));
});

// Snapshots ----------------------------------------------------------------------------------

/** `match_and_fmt_snapshot`'s property-matcher check, before the value is serialized. */
function checkPropertyMatchers(st: ExpectState, fnName: string, value: Dynamic, propertyMatchers: unknown): void {
    if (propertyMatchers === undefined) return;
    if (!isObject(value)) {
        fail(
            st,
            signature(fnName, "<green>properties<r><d>, <r>hint", false),
            "\n\n<b>Matcher error: <red>received<r> values must be an object when the matcher has <green>properties<r>\n",
        );
    }
    if (!deepMatch(value, propertyMatchers, true, false)) {
        fail(
            st,
            signature(fnName, "<green>propertyMatchers<r>", false),
            "\n\nExpected <green>propertyMatchers<r> to match properties from received object\n\nReceived: {}\n",
            inspect(value, { colors: false, quoteStrings: false }),
        );
    }
}

/** `Expect::snapshot`: compares with the file snapshot (snapshot.ts) and throws the diff. */
function fileSnapshot(st: ExpectState, value: unknown, propertyMatchers: unknown, hint: string, fnName: string): undefined {
    checkPropertyMatchers(st, fnName, value, propertyMatchers);
    const result = matchSnapshot(value, hint);
    if (result.pass) return undefined;
    fail(
        st,
        signature(fnName, "<green>expected<r>", false),
        "\n\n{}\n",
        printDiff(result.actual, result.expected ?? "", false, state.colors, state.agent),
    );
}

/** `Expect::inline_snapshot`: compares with (or records) the inline snapshot argument. */
function inlineSnapshot(
    st: ExpectState,
    value: unknown,
    propertyMatchers: unknown,
    inline: string | undefined,
    fnName: "toMatchInlineSnapshot" | "toThrowErrorMatchingInlineSnapshot",
): undefined {
    if (state.file === undefined) {
        fail(st, signature(fnName, "", false), "\n\n<b>Matcher error<r>: Snapshot matchers cannot be used outside of a test\n");
    }
    countInlineSnapshot();
    checkPropertyMatchers(st, fnName, value, propertyMatchers);
    const result = matchInlineSnapshot(value, inline, propertyMatchers !== undefined, fnName);
    if (result.pass) return undefined;
    if (result.matcherError !== undefined) {
        throw new Error((st.label === "" ? signature(fnName, "", false) : st.label) + result.matcherError);
    }
    fail(
        st,
        signature(fnName, "<green>expected<r>", false),
        "\n\n{}\n",
        printDiff(result.actual, result.expected ?? "", false, state.colors, state.agent),
    );
}

/** `fn_to_err_string_or_undefined`: the message of what the received function threw. */
function thrownErrorMessage(st: ExpectState, received: unknown): { threw: boolean; value: unknown } {
    const outcome = valueAsToThrow(st, received);
    if (!outcome.threw) return { threw: false, value: undefined };
    const thrown: Dynamic = outcome.thrown;
    return { threw: true, value: isError(thrown) ? thrown.message || undefined : undefined };
}

const notWithSnapshot = "\n\n<b>Matcher error<r>: Snapshot matchers cannot be used with <b>not<r>\n";
const outsideTest = "\n\n<b>Matcher error<r>: Snapshot matchers cannot be used outside of a test\n";
const snapshotParams = "<green>properties<r><d>, <r>hint";

matcher("toMatchSnapshot", 1, function (...args) {
    const st = stateOf(this, "toMatchSnapshot");
    countAssertion();
    if (st.flags.not) fail(st, signature("toMatchSnapshot", "", true), notWithSnapshot);
    if (!st.inFile) fail(st, signature("toMatchSnapshot", "", true), outsideTest);
    let hint = "";
    let propertyMatchers: unknown;
    if (args.length === 1) {
        if (typeof args[0] === "string") hint = args[0];
        else if (isObject(args[0])) propertyMatchers = args[0];
        else fail(st, "", "\n\nMatcher error: Expected first argument to be a string or object\n");
    } else if (args.length > 1) {
        if (!isObject(args[0])) {
            fail(st, signature("toMatchSnapshot", snapshotParams, false), "\n\nMatcher error: Expected <green>properties<r> must be an object\n");
        }
        propertyMatchers = args[0];
        if (typeof args[1] === "string") hint = args[1];
        else fail(st, "", "\n\nMatcher error: Expected second argument to be a string\n");
    }
    const value = getValue(st, "toMatchSnapshot", snapshotParams);
    return fileSnapshot(st, value, propertyMatchers, hint, "toMatchSnapshot");
});

matcher("toMatchInlineSnapshot", 1, function (...args) {
    const st = stateOf(this, "toMatchInlineSnapshot");
    countAssertion();
    if (st.flags.not) fail(st, signature("toMatchInlineSnapshot", "", true), notWithSnapshot);
    let inline: string | undefined;
    let propertyMatchers: unknown;
    if (args.length === 1) {
        if (typeof args[0] === "string") inline = args[0];
        else if (isObject(args[0])) propertyMatchers = args[0];
        else fail(st, "", "\n\nMatcher error: Expected first argument to be a string or object\n");
    } else if (args.length > 1) {
        if (!isObject(args[0])) {
            fail(
                st,
                signature("toMatchInlineSnapshot", snapshotParams, false),
                "\n\nMatcher error: Expected <green>properties<r> must be an object\n",
            );
        }
        propertyMatchers = args[0];
        if (typeof args[1] === "string") inline = args[1];
    }
    const value = getValue(st, "toMatchInlineSnapshot", snapshotParams);
    return inlineSnapshot(st, value, propertyMatchers, inline, "toMatchInlineSnapshot");
});

matcher("toThrowErrorMatchingSnapshot", 1, function (...args) {
    const st = stateOf(this, "toThrowErrorMatchingSnapshot");
    countAssertion();
    if (st.flags.not) fail(st, signature("toThrowErrorMatchingSnapshot", "", true), notWithSnapshot);
    if (!st.inFile) fail(st, signature("toThrowErrorMatchingSnapshot", "", true), outsideTest);
    let hint = "";
    if (args.length === 1) {
        if (typeof args[0] === "string") hint = args[0];
        else fail(st, "", "\n\nMatcher error: Expected first argument to be a string\n");
    } else if (args.length > 1) {
        fail(st, "", "\n\nMatcher error: Expected zero or one arguments\n");
    }
    const thrown = thrownErrorMessage(st, getValue(st, "toThrowErrorMatchingSnapshot", snapshotParams));
    if (!thrown.threw) {
        fail(st, signature("toThrowErrorMatchingSnapshot", "", false), "\n\n<b>Matcher error<r>: Received function did not throw\n");
    }
    return fileSnapshot(st, thrown.value, undefined, hint, "toThrowErrorMatchingSnapshot");
});

matcher("toThrowErrorMatchingInlineSnapshot", 1, function (...args) {
    const st = stateOf(this, "toThrowErrorMatchingInlineSnapshot");
    countAssertion();
    if (st.flags.not) fail(st, signature("toThrowErrorMatchingInlineSnapshot", "", true), notWithSnapshot);
    let inline: string | undefined;
    if (args.length === 1) {
        if (typeof args[0] === "string") inline = args[0];
        else fail(st, "", "\n\nMatcher error: Expected first argument to be a string\n");
    } else if (args.length > 1) {
        fail(st, "", "\n\nMatcher error: Expected zero or one arguments\n");
    }
    const received = getValue(st, "toThrowErrorMatchingInlineSnapshot", snapshotParams);
    const thrown = thrownErrorMessage(st, received);
    if (!thrown.threw) {
        fail(
            st,
            signature("toThrowErrorMatchingInlineSnapshot", "", false),
            "\n\n<b>Matcher error<r>: Received function did not throw\n",
        );
    }
    return inlineSnapshot(st, thrown.value, undefined, inline, "toThrowErrorMatchingInlineSnapshot");
});

// Statics ----------------------------------------------------------------------------------

defineMethod(
    expect,
    "addSnapshotSerializer",
    () => {
        // Bun 1.4.4: `Expect::add_snapshot_serializer` is `not_implemented_static_fn`.
        throw new Error("Not implemented");
    },
    1,
);
defineMethod(expect, "any", (...args: unknown[]) => any(noFlags(), args), 1);
defineMethod(expect, "anything", () => anything(noFlags()), 1);
defineMethod(expect, "arrayContaining", (...args: unknown[]) => arrayContaining(noFlags(), args), 1);

/** The running test `expect.assertions()`/`hasAssertions()` configure. */
function assertionTest(): RunningTest {
    if (state.file === undefined) throw new Error("expect.assertions() must be called within a test");
    if (state.test === undefined) {
        throw new Error(
            "expect.assertions() is not supported in the describe phase, in concurrent tests, between tests, or after test execution has completed",
        );
    }
    return state.test;
}

defineMethod(
    expect,
    "assertions",
    (...args: unknown[]) => {
        if (args.length === 0) throw invalidArguments("expect.assertions() takes 1 argument");
        const expected = args[0];
        if (
            typeof expected !== "number" ||
            !Number.isInteger(expected) ||
            expected < 0 ||
            expected > 0xffffffff
        ) {
            throw new Error(`Expected value must be a non-negative integer: ${show(expected)}`);
        }
        assertionTest().assertions = expected;
        return undefined;
    },
    1,
);
defineMethod(expect, "closeTo", (...args: unknown[]) => closeTo(noFlags(), args), 1);

defineMethod(
    expect,
    "extend",
    (...args: unknown[]) => {
        const matchers: Dynamic = args[0];
        if (args.length === 0 || !isObject(matchers)) {
            throw new Error(pretty("<d>expect.<r>extend<d>(<r>matchers<d>)<r>\n\nExpected an object containing matchers\n"));
        }
        for (const name in matchers) {
            const matcherFn = matchers[name];
            if (typeof matcherFn !== "function") {
                const type = matcherFn === null ? "null" : typeof matcherFn;
                throw invalidArguments(`expect.extend: \`${name}\` is not a valid matcher. Must be a function, is "${type}"`);
            }
            const wrapper = customMatcherWrapper(name, matcherFn);
            Reflect.set(expectPrototype, name, wrapper);
            Reflect.set(expect, name, wrapper);
            Reflect.set(expectStaticPrototype, name, wrapper);
        }
        return undefined;
    },
    1,
);

/**
 * The function `expect.extend` installs for one matcher (`apply_custom_matcher`): called on an
 * `Expect` it runs the matcher on the received value and returns the `Expect`; called on
 * `expect`/`expect.not`/... it returns an asymmetric matcher capturing its arguments.
 */
function customMatcherWrapper(name: string, matcherFn: Dynamic): Dynamic {
    const wrapper = {
        [name](this: unknown, ...args: unknown[]): unknown {
            const st = expectStateOf(this);
            if (st === undefined) return createCustomAsymmetricMatcher(flagsOfStatic(this) ?? noFlags(), matcherFn, args);
            const matcherName = matcherNameOf(matcherFn);
            const value = processPromise(st.label, st.flags, st.value, matcherName, customMatcherParams(matcherFn), false);
            countAssertion();
            executeCustomMatcher(matcherName, matcherFn, [value, ...args], st.flags, false);
            return this;
        },
    }[name];
    Object.defineProperty(wrapper, "length", { value: 0, configurable: true });
    Object.defineProperty(wrapper, "name", { value: name, configurable: true });
    return wrapper;
}

defineMethod(
    expect,
    "hasAssertions",
    () => {
        assertionTest().hasAssertions = true;
        return undefined;
    },
    1,
);
/**
 * Defines a static getter of `expect`. x2 cannot yet put an accessor on a function object
 * (`Object.defineProperty(fn, key, { get })` throws "Cannot define property"); there the
 * property holds one `ExpectStatic` instead of a fresh one per read, which only differs in
 * identity (`expect.not !== expect.not` in Bun): `ExpectStatic`s are immutable.
 */
function defineStaticGetter(key: string, get: () => object): void {
    try {
        defineGetter(expect, key, get);
    } catch (error) {
        if (!(error instanceof TypeError)) throw error;
        Object.defineProperty(expect, key, { value: get(), writable: false, enumerable: true, configurable: false });
    }
}

defineStaticGetter("not", () => createExpectStatic({ not: true, promise: PROMISE_NONE }));
defineMethod(expect, "objectContaining", (...args: unknown[]) => objectContaining(noFlags(), args), 1);
defineStaticGetter("rejectsTo", () => createExpectStatic({ not: false, promise: PROMISE_REJECTS }));
defineStaticGetter("resolvesTo", () => createExpectStatic({ not: false, promise: PROMISE_RESOLVES }));
defineMethod(expect, "stringContaining", (...args: unknown[]) => stringContaining(noFlags(), args), 1);
defineMethod(expect, "stringMatching", (...args: unknown[]) => stringMatching(noFlags(), args), 1);
defineMethod(
    expect,
    "unreachable",
    (...args: unknown[]) => {
        const arg = args[0];
        if (arg === undefined || arg === null) {
            const error = new Error("reached unreachable code");
            error.name = "UnreachableError";
            throw error;
        }
        if (typeof arg === "string") {
            const error = new Error(arg);
            error.name = "UnreachableError";
            throw error;
        }
        throw arg;
    },
    1,
);
for (const key of Object.keys(members).sort()) {
    Object.defineProperty(expectPrototype, key, Object.getOwnPropertyDescriptor(members, key) as PropertyDescriptor);
}
Object.defineProperty(expectPrototype, "constructor", {
    value: expect,
    writable: true,
    enumerable: false,
    configurable: true,
});
Object.defineProperty(expectPrototype, Symbol.toStringTag, { value: "Expect", configurable: true });
Object.defineProperty(expect, "prototype", { value: expectPrototype, writable: false, enumerable: false, configurable: false });
