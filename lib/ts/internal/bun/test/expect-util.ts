// internal:bun/test/expect-util — the message and promise plumbing every `expect` matcher
// shares (Bun's expect.rs: `get_signature`, the `throw!` sink, `process_promise`, the
// `ConsoleObject` formatter matchers print values with, `throw_invalid_arguments`).

import { inspect } from "internal:bun/inspect";
import { prettyFmt } from "internal:bun/pretty-fmt";
import { state } from "internal:bun/test/state";
import { promiseState, waitForPromise } from "internal:bun-test-native";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** `Promise::None`: no `.resolves`/`.rejects` on the chain. */
export const PROMISE_NONE = 0;
/** `Promise::Resolves`. */
export const PROMISE_RESOLVES = 1;
/** `Promise::Rejects`. */
export const PROMISE_REJECTS = 2;

/** Bun's packed `Expect.Flags`: the `.not` bit and the async modifier of a chain. */
export interface Flags {
    not: boolean;
    promise: 0 | 1 | 2;
}

/** A pending promise (`promiseState`/`waitForPromise` state 0). */
const PENDING = 0;
/** A fulfilled promise (or a value that is not a promise). */
const FULFILLED = 1;

/** Bun's `Output.prettyFmt` of a static template with the run's color setting. */
export function pretty(template: string): string {
    return prettyFmt(template, state.colors);
}

/**
 * Renders a matcher message template: the `<tag>` markup of the template is applied (Bun
 * rewrites it at compile time), then each `{}` is replaced by the next argument verbatim, so
 * user data containing `<…>` is never scanned.
 */
export function render(template: string, args: readonly unknown[]): string {
    const pieces = template.split("{}");
    let out = pretty(pieces[0]);
    for (let i = 1; i < pieces.length; i++) {
        out += String(args[i - 1]) + pretty(pieces[i]);
    }
    return out;
}

/** `Expect::get_signature`: the `expect(received).[not.]name(params)` header. */
export function signature(matcherName: string, params: string, not: boolean): string {
    return pretty(
        `<d>expect(<r><red>received<r><d>).<r>${not ? "not<d>.<r>" : ""}${matcherName}<d>(<r>${params}<d>)<r>`,
    );
}

/** The `throw!` sink: `signature + body`, or `label + body` when `expect(value, label)` set a
 * custom label. Returns the error for the caller to throw. */
export function matcherError(label: string, sig: string, template: string, ...args: unknown[]): Error {
    return new Error((label === "" ? sig : label) + render(template, args));
}

/** `throw_pretty_matcher_error`: the header carries the `.resolves`/`.rejects`/`.not` chain. */
export function prettyMatcherError(
    label: string,
    matcherName: string,
    matcherParams: string,
    flags: Flags,
    message: string,
): Error {
    if (label !== "") return new Error(`${label}\n\n${message}`);
    let chain = "";
    if (flags.promise === PROMISE_RESOLVES) chain = flags.not ? "resolves<d>.<r>not<d>.<r>" : "resolves<d>.<r>";
    else if (flags.promise === PROMISE_REJECTS) chain = flags.not ? "rejects<d>.<r>not<d>.<r>" : "rejects<d>.<r>";
    else if (flags.not) chain = "not<d>.<r>";
    return new Error(
        `${pretty(`<d>expect(<r><red>received<r><d>).<r>${chain}`)}${matcherName}${pretty("<d>(<r>")}${matcherParams}${pretty("<d>)<r>")}\n\n${message}`,
    );
}

/** A value the way matcher messages print it (`make_formatter`: quoted strings, no colors). */
export function show(value: unknown): string {
    return inspect(value, { colors: false, quoteStrings: true });
}

/** `global.throwInvalidArguments(...)`: a `TypeError` with Bun's `ERR_INVALID_ARG_TYPE` code. */
export function invalidArguments(message: string): TypeError {
    const error: Dynamic = new TypeError(message);
    error.code = "ERR_INVALID_ARG_TYPE";
    return error;
}

/** `global.throwInvalidArgumentType(fn, argument, type)`. */
export function invalidArgumentType(fn: string, argument: string, type: string): TypeError {
    return invalidArguments(`Expected ${argument} to be a ${type} for '${fn}'.`);
}

/** Rust's `Display` of an `f64` (`{}`): shortest round-trip digits, never an exponent;
 * `inf`/`-inf`/`NaN`. */
export function rustFloat(n: number): string {
    if (Number.isNaN(n)) return "NaN";
    if (n === Number.POSITIVE_INFINITY) return "inf";
    if (n === Number.NEGATIVE_INFINITY) return "-inf";
    if (n === 0) return Object.is(n, -0) ? "-0" : "0";
    const text = String(n);
    const e = text.indexOf("e");
    if (e < 0) return text;
    const negative = text[0] === "-";
    const mantissa = text.slice(negative ? 1 : 0, e);
    const exponent = Number(text.slice(e + 1));
    const dot = mantissa.indexOf(".");
    const digits = dot < 0 ? mantissa : mantissa.slice(0, dot) + mantissa.slice(dot + 1);
    const integerLength = (dot < 0 ? mantissa.length : dot) + exponent;
    let out: string;
    if (integerLength <= 0) out = `0.${"0".repeat(-integerLength)}${digits}`;
    else if (integerLength >= digits.length) out = digits + "0".repeat(integerLength - digits.length);
    else out = `${digits.slice(0, integerLength)}.${digits.slice(integerLength)}`;
    return (negative ? "-" : "") + out;
}

/** Whether `value` is a promise (`JSValue::as_any_promise`). */
export function isPromise(value: unknown): value is Promise<unknown> {
    return value instanceof Promise;
}

/** Marks `promise` handled without changing its outcome. */
function markHandled(promise: Promise<unknown>): void {
    Promise.prototype.then.call(promise, undefined, () => undefined);
}

/** `call_then_if_pending`: a Promise subclass can start its work in `then()` (a `Bun.sql`
 * query does), so a pending promise gets one `then()` call before it is waited for. */
function callThenIfPending(value: Dynamic): void {
    if (promiseState(value)[0] !== PENDING) return;
    const then = value.then;
    if (typeof then !== "function") return;
    const derived = then.call(value);
    if (isPromise(derived)) markHandled(derived);
}

/**
 * Waits for `promise` as Bun's `waitForPromise` does (the event loop runs nested until it
 * settles) and returns `[state, result]`; state 0 when nothing could settle it. With
 * `startThen`, a pending promise first gets its `then()` called (`call_then_if_pending`).
 */
export function waitFor(promise: Promise<unknown>, startThen: boolean): [number, unknown] {
    markHandled(promise);
    if (startThen) callThenIfPending(promise);
    return waitForPromise(promise) as [number, unknown];
}

/** Thrown by [`processPromise`] in silent mode: the asymmetric matcher fails. */
export const SILENT_FAILURE: unique symbol = Symbol("bun:test silent promise failure");

/**
 * `Expect::process_promise`: with `.resolves`/`.rejects` on the chain, waits for the received
 * promise and returns its value or reason; without, returns `value`. A mismatch (a value that
 * is no promise, a promise that settled the other way) throws Bun's matcher error, or
 * `SILENT_FAILURE` when `silent`.
 */
export function processPromise(
    label: string,
    flags: Flags,
    value: unknown,
    matcherName: string,
    matcherParams: string,
    silent: boolean,
): unknown {
    if (flags.promise === PROMISE_NONE) return value;
    const fail = (expected: string, received: string): never => {
        if (silent) throw SILENT_FAILURE;
        throw prettyMatcherError(
            label,
            matcherName,
            matcherParams,
            flags,
            `${expected}${pretty("<r>")}\n${received}${pretty("<red>")}${show(value)}${pretty("<r>")}\n`,
        );
    };
    if (!isPromise(value)) return fail("Expected promise", "Received: ");
    const [status, result] = waitFor(value, true);
    if (status === PENDING) {
        // Bun's loop only returns with the promise settled; here nothing is left that could
        // settle it, which Bun would wait on forever.
        if (silent) throw SILENT_FAILURE;
        throw new Error("expect(): the received promise can never settle: the event loop has no pending work");
    }
    if (status === FULFILLED) {
        if (flags.promise === PROMISE_REJECTS) {
            return fail("Expected promise that rejects", "Received promise that resolved: ");
        }
    } else if (flags.promise === PROMISE_RESOLVES) {
        return fail("Expected promise that resolves", "Received promise that rejected: ");
    }
    return result;
}
