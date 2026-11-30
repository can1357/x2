// internal:bun/test/extend — what `expect.extend` matchers run with (expect.rs
// `execute_custom_matcher`, `ExpectMatcherContext`, `ExpectMatcherUtils`,
// `CustomMatcherParamsFormatter`) and the asymmetric matcher a static call of a custom
// matcher creates (`ExpectCustomAsymmetricMatcher`).

import { classPrototype, defineGetter, defineMethod } from "internal:bun/test/asymmetric";
import { diffValues } from "internal:bun/test/diff";
import { asymmetricMatch, equals } from "internal:bun/equals";
import {
    type Flags,
    PROMISE_REJECTS,
    PROMISE_RESOLVES,
    SILENT_FAILURE,
    isPromise,
    pretty,
    prettyMatcherError,
    processPromise,
    show,
    waitFor,
} from "internal:bun/test/expect-util";
import { type AsymmetricMatcherInfo, asymmetricMatcher, inspect } from "internal:bun/inspect";
import { state } from "internal:bun/test/state";
import { ObjectCreate, ObjectDefineProperty } from "internal:primordials";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** A rejected promise (`waitForPromise` state 2). */
const REJECTED = 2;

/** The flags of each `ExpectMatcherContext` (instances have no own properties, as in Bun). */
const contextFlags = new WeakMap<object, Flags>();

const contextPrototype: Dynamic = classPrototype("ExpectMatcherContext");
const utilsPrototype: Dynamic = classPrototype("ExpectMatcherUtils");
/** `ExpectMatcherUtils__getSingleton`: the one `this.utils` object. */
const utils: Dynamic = ObjectCreate(utilsPrototype);

defineMethod(
    contextPrototype,
    "equals",
    (...args: unknown[]) => {
        if (args.length < 2) throw new Error("expect.extends matcher: this.util.equals expects at least 2 arguments");
        return equals(args[0], args[1], false);
    },
    3,
);
// Jest's `--expand`; Bun has no such switch.
defineGetter(contextPrototype, "expand", () => false);
defineGetter(contextPrototype, "isNot", function (this: unknown) {
    return (contextFlags.get(this as object) as Flags).not;
});
defineGetter(contextPrototype, "promise", function (this: unknown) {
    const promise = (contextFlags.get(this as object) as Flags).promise;
    return promise === PROMISE_REJECTS ? "rejects" : promise === PROMISE_RESOLVES ? "resolves" : "";
});
defineGetter(contextPrototype, "utils", () => utils);

/** `ExpectMatcherUtils::print_value`: the value as matcher messages print it, in `color`. */
function printValue(value: unknown, color: string | undefined): string {
    const text = inspect(value, { colors: false, quoteStrings: true });
    if (color === undefined || !state.colors) return text;
    return `${pretty(color)}${text}${pretty("<r>")}`;
}

const printExpected = (...args: unknown[]) => printValue(args[0], "<green>");
const printReceived = (...args: unknown[]) => printValue(args[0], "<red>");
defineMethod(utilsPrototype, "EXPECTED_COLOR", (...args: unknown[]) => printExpected(...args), 1);
defineMethod(utilsPrototype, "RECEIVED_COLOR", (...args: unknown[]) => printReceived(...args), 1);
defineMethod(
    utilsPrototype,
    "matcherHint",
    (...args: unknown[]) => {
        if (args.length === 0 || typeof args[0] !== "string") {
            throw new Error("matcherHint: the first argument (matcher name) must be a string");
        }
        const matcherName = args[0];
        const received = args.length > 1 ? args[1] : "received";
        const expected = args.length > 2 ? args[2] : "expected";
        const options: Dynamic = args.length > 3 ? args[3] : undefined;
        let isNot = false;
        if (options !== undefined && options !== null) {
            if (typeof options !== "object" && typeof options !== "function") {
                throw new Error("matcherHint: options must be an object (or undefined)");
            }
            if (options.isNot !== undefined) isNot = Boolean(options.isNot);
            // Read (and stringified) like Bun, which does not print them yet.
            for (const key of ["comment", "promise", "secondArgument"]) {
                if (options[key] !== undefined) String(options[key]);
            }
        }
        const diff = diffValues(received, expected, isNot);
        return `${pretty("<d>expect(<r><red>received<r><d>).<r>")}${isNot ? pretty("not<d>.<r>") : ""}${matcherName}${pretty("<d>(<r><green>expected<r><d>)<r>")}\n\n${diff}\n`;
    },
    1,
);
defineMethod(utilsPrototype, "printExpected", printExpected, 1);
defineMethod(utilsPrototype, "printReceived", printReceived, 1);
defineMethod(utilsPrototype, "stringify", (...args: unknown[]) => printValue(args[0], undefined), 1);

/** `CustomMatcherParamsFormatter`: the parameter names of the matcher function after the
 * received value, from its source (`(received, a, b)` prints `a, b`), else `...args`. */
export function customMatcherParams(matcherFn: Dynamic): string {
    let source: string | undefined;
    try {
        source = Function.prototype.toString.call(matcherFn);
    } catch {
        source = undefined;
    }
    if (source !== undefined) {
        const lparen = source.indexOf("(");
        const rparen = lparen < 0 ? -1 : source.indexOf(")", lparen);
        if (rparen >= 0) {
            let out = "";
            const names = source.slice(lparen + 1, rparen).split(",");
            for (let index = 1; index < names.length; index++) {
                if (index > 1) out += state.colors ? pretty("<r><d>, <r><green>") : ", ";
                else if (state.colors) out += "\x1b[32m";
                let start = 0;
                let end = names[index].length;
                while (start < end && names[index][start] === " ") start++;
                while (end > start && names[index][end - 1] === " ") end--;
                const name = names[index].slice(start, end);
                out += name !== "" ? name : `arg${index - 1}`;
            }
            if (names.length > 1 && state.colors) out += "\x1b[0m";
            return out;
        }
    }
    return pretty("<green>...args<r>");
}

/** `throw_invalid_matcher_error`: an `InvalidMatcherError` for a malformed matcher result. */
function invalidMatcherError(matcherName: string, result: unknown): Error {
    const error = new Error(
        `Unexpected return from matcher function \`${matcherName}\`.\nMatcher functions should return an object in the following format:\n  {message?: string | function, pass: boolean}\n'${show(result)}' was returned`,
    );
    error.name = "InvalidMatcherError";
    return error;
}

/** The `name` of a matcher function (`JSValue::get_name`). */
export function matcherNameOf(matcherFn: Dynamic): string {
    const name = matcherFn.name;
    return typeof name === "string" ? name : "";
}

/**
 * `Expect::execute_custom_matcher`: calls `matcherFn` with `this` a fresh matcher context and
 * `args` (`[received, ...expected]`), waiting for an async result. Returns whether it passed
 * (`.not` applied); a failure throws the matcher's message unless `silent`. A result that is
 * not `{ pass, message? }` throws `InvalidMatcherError` even when silent.
 */
export function executeCustomMatcher(
    matcherName: string,
    matcherFn: Dynamic,
    args: readonly unknown[],
    flags: Flags,
    silent: boolean,
): boolean {
    const context = Object.create(contextPrototype);
    contextFlags.set(context, flags);
    let result: Dynamic = matcherFn.apply(context, args);
    if (isPromise(result)) {
        const [status, value] = waitFor(result, false);
        if (status === REJECTED) {
            // Bun reports the rejection through the runner's error printer first.
            try {
                console.error(value);
            } catch {
                // Printing a rejection value whose conversion throws still fails the matcher.
            }
            throw new Error(`Matcher \`${matcherName}\` returned a promise that rejected`);
        }
        result = value;
    }
    let pass = false;
    let message: Dynamic;
    let valid = false;
    if (result !== null && (typeof result === "object" || typeof result === "function")) {
        const passValue = result.pass;
        if (passValue !== undefined) {
            pass = Boolean(passValue);
            valid = true;
            const messageValue = result.message;
            if (messageValue !== undefined) {
                if (typeof messageValue === "string" || typeof messageValue === "function") message = messageValue;
                else valid = false;
            }
        }
    }
    if (!valid) throw invalidMatcherError(matcherName, result);
    if (flags.not) pass = !pass;
    if (pass || silent) return pass;
    let messageText: string;
    if (message === undefined) messageText = "No message was specified for this matcher.";
    else if (typeof message === "string") messageText = message;
    else messageText = String(message.call(globalThis));
    throw prettyMatcherError(
        "",
        matcherName,
        customMatcherParams(matcherFn),
        { not: false, promise: 0 },
        messageText,
    );
}

// ExpectCustomAsymmetricMatcher --------------------------------------------------------------

/** The state of each `ExpectCustomAsymmetricMatcher` (instances have no own properties). */
const customs = new WeakMap<object, CustomState>();

interface CustomState {
    flags: Flags;
    matcherFn: Dynamic;
    capturedArgs: unknown[];
}

const customPrototype: Dynamic = classPrototype("ExpectCustomAsymmetricMatcher");

/** `ExpectCustomAsymmetricMatcher::execute_impl`: runs the matcher silently on `received`. */
function executeCustom(custom: CustomState, received: unknown): boolean {
    const name = matcherNameOf(custom.matcherFn);
    return executeCustomMatcher(name, custom.matcherFn, [received, ...custom.capturedArgs], custom.flags, true);
}

defineMethod(
    customPrototype,
    "asymmetricMatch",
    function (this: Dynamic, ...args: unknown[]) {
        return executeCustom((customs.get(this) as CustomState), args.length === 0 ? undefined : args[0]);
    },
    1,
);
ObjectDefineProperty(customPrototype, asymmetricMatch, {
    configurable: true,
    value(this: Dynamic, other: unknown): boolean {
        const custom: CustomState = (customs.get(this) as CustomState);
        let value: unknown;
        try {
            value = processPromise("", custom.flags, other, "", "", true);
        } catch (error) {
            if (error !== SILENT_FAILURE) throw error;
            // The failed promise step is negated by `.not` like any matcher's failure.
            return custom.flags.not;
        }
        // The matcher applies `.not` itself (it can read `this.isNot`).
        return executeCustom(custom, value);
    },
});
ObjectDefineProperty(customPrototype, asymmetricMatcher, {
    configurable: true,
    value(this: Dynamic): AsymmetricMatcherInfo {
        const custom: CustomState = (customs.get(this) as CustomState);
        return {
            not: custom.flags.not,
            promise:
                custom.flags.promise === PROMISE_RESOLVES
                    ? "resolves"
                    : custom.flags.promise === PROMISE_REJECTS
                      ? "rejects"
                      : undefined,
            kind: "custom",
            matcher: custom.matcherFn,
            args: custom.capturedArgs,
        };
    },
});

/** `ExpectCustomAsymmetricMatcher::create`: `expect.myMatcher(...args)` captures `args`. */
export function createCustomAsymmetricMatcher(flags: Flags, matcherFn: Dynamic, args: unknown[]): object {
    const instance = Object.create(customPrototype);
    customs.set(instance, { flags, matcherFn, capturedArgs: args });
    return instance;
}
