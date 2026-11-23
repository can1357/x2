// internal:bun/test/format — Bun's value formatters for `bun:test`: the `<tag>` colour template
// language (`Output.prettyFmt`), `JestPrettyFormat` (what diffs and snapshots print) and the
// console formatter (what `Bun.inspect`/`console.log` and matcher messages print).
//
// Ported from Bun src/bun_core/output.rs (`pretty_fmt_runtime`), src/bun_output_tags/lib.rs,
// src/runtime/test_runner/pretty_format.rs and src/jsc/ConsoleObject.rs.
//
// Bun classifies values by their JSC cell type; here each cell type is recognised by the brand
// check or `instanceof` test that distinguishes it in JS, and names come from what JSC reads:
// a function's declared name (its source text, not its `name` property), a class name from
// `constructor` (`JSObject::calculatedClassName`), `Symbol.toStringTag`.

import * as builtins from "py:builtins";
import { formatError } from "internal:bun/print-error";
import { prettyFmt } from "internal:bun/pretty-fmt";
import { isBodyUsed } from "internal:fetch/body";
import { responseInternal } from "internal:fetch/response";
import { promiseStatus } from "internal:bun-test-native";
import { isMockFunction } from "internal:bun/test/mock";
import { timerInfo } from "internal:bun/test/timers";
import { isProxy } from "internal:types";
import { functionKind } from "internal:util/inspect";
import { isArgumentsObject, isGeneratorObject, isMapIterator, isSetIterator } from "node:util/types";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const G: Dynamic = globalThis;

export { ansi, prettyFmt } from "internal:bun/pretty-fmt";

// ───────────────────────────── value classification ─────────────────────────────

function instanceOfGlobal(value: unknown, name: string): boolean {
    const ctor = G[name];
    return typeof ctor === "function" && value instanceof ctor;
}

const ObjectToString = Object.prototype.toString;

/** JSC `ErrorInstance` cells: objects made by an error constructor. */
function isErrorInstance(value: object): boolean {
    const isError: Dynamic = (Error as Dynamic).isError;
    if (typeof isError === "function") return isError(value) === true;
    return value instanceof Error;
}

// The cell type of an object, by the constructor whose instances JSC gives that cell type.
function isMap(value: object): boolean {
    return value instanceof Map;
}
function isWeakMap(value: object): boolean {
    return instanceOfGlobal(value, "WeakMap");
}
function isSet(value: object): boolean {
    return value instanceof Set;
}
function isWeakSet(value: object): boolean {
    return instanceOfGlobal(value, "WeakSet");
}
function isDate(value: object): boolean {
    return value instanceof Date;
}
function isNumberObject(value: unknown): boolean {
    return typeof value === "object" && value instanceof Number;
}
function isStringObject(value: unknown): boolean {
    return typeof value === "object" && value instanceof String;
}
function isBooleanObject(value: unknown): boolean {
    return typeof value === "object" && value instanceof Boolean;
}
function isRegExp(value: object): boolean {
    return value instanceof RegExp;
}
function isPromise(value: object): boolean {
    return value instanceof Promise;
}

const TYPED_ARRAY_NAMES = [
    "Int8Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "Int16Array",
    "Uint16Array",
    "Int32Array",
    "Uint32Array",
    "Float16Array",
    "Float32Array",
    "Float64Array",
    "BigInt64Array",
    "BigUint64Array",
];

/** The JSC typed-array cell type name of `value` (`typed_array_name`), or `undefined`. */
function typedArrayName(value: object): string | undefined {
    if (ArrayBuffer.isView(value)) {
        if (instanceOfGlobal(value, "DataView")) return "DataView";
        for (const name of TYPED_ARRAY_NAMES) {
            if (instanceOfGlobal(value, name)) return name;
        }
        return "Uint8Array";
    }
    if (value instanceof ArrayBuffer || instanceOfGlobal(value, "SharedArrayBuffer")) return "ArrayBuffer";
    return undefined;
}

/** Bytes of a typed array, `DataView` or array buffer. */
function byteView(value: Dynamic): Uint8Array {
    if (ArrayBuffer.isView(value)) return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
    return new Uint8Array(value);
}

/**
 * Objects JSC keeps in cell types `JestPrettyFormat` prints with `JSON.stringify` (its default
 * arm): arguments objects, built-in iterators and generators, `FinalizationRegistry`.
 */
const JSON_TAGS: Record<string, true> = {
    "[object Arguments]": true,
    "[object Array Iterator]": true,
    "[object Map Iterator]": true,
    "[object Set Iterator]": true,
    "[object String Iterator]": true,
    "[object RegExp String Iterator]": true,
    "[object Generator]": true,
    "[object AsyncGenerator]": true,
    "[object FinalizationRegistry]": true,
    "[object Iterator Helper]": true,
    "[object Async-from-Sync Iterator]": true,
};

function isJsonCell(value: object): boolean {
    if (isArgumentsObject(value) || isGeneratorObject(value) || isMapIterator(value) || isSetIterator(value)) return true;
    let tag: string;
    try {
        tag = ObjectToString.call(value);
    } catch {
        return false;
    }
    if (JSON_TAGS[tag] !== true) return false;
    // A user object naming itself after a built-in kind with an own tag is a plain object.
    return !Object.prototype.hasOwnProperty.call(value, Symbol.toStringTag);
}

/** WebCore objects (JSC `DOMWrapper` cells): their attributes live on the prototype. */
const DOM_WRAPPER_NAMES = [
    "Response",
    "Request",
    "Blob",
    "FormData",
    "URL",
    "URLSearchParams",
    "Headers",
    "AbortController",
    "AbortSignal",
    "TextEncoder",
    "TextDecoder",
    "EventTarget",
    "BroadcastChannel",
    "MessageChannel",
    "MessagePort",
    "WebSocket",
    "Worker",
    "DOMException",
    "TextEncoderStream",
    "TextDecoderStream",
    "CompressionStream",
    "DecompressionStream",
    "ReadableStream",
    "WritableStream",
    "TransformStream",
    "ReadableStreamDefaultReader",
    "WritableStreamDefaultWriter",
    "CountQueuingStrategy",
    "ByteLengthQueuingStrategy",
    "Performance",
    "PerformanceEntry",
    "PerformanceMark",
    "PerformanceMeasure",
    "Crypto",
    "CryptoKey",
    "SubtleCrypto",
];

function isDomWrapper(value: object): boolean {
    if (instanceOfGlobal(value, "Event")) return false;
    for (const name of DOM_WRAPPER_NAMES) {
        if (instanceOfGlobal(value, name)) return true;
    }
    return false;
}

/** JSC `Event` cells. */
function isEvent(value: object): boolean {
    return instanceOfGlobal(value, "Event");
}

// ───────────────────────────── names ─────────────────────────────

const FunctionToString = Function.prototype.toString;

function sourceOf(fn: unknown): string {
    try {
        return FunctionToString.call(fn);
    } catch {
        return "";
    }
}

function isNativeSource(source: string): boolean {
    return /\{\s*\[native code\]\s*\}\s*$/.test(source);
}

/** Whether `fn` can be called with `new` (`JSValue::isConstructor`). */
export function isConstructor(fn: unknown): boolean {
    if (typeof fn !== "function") return false;
    try {
        Reflect.construct(String, [], fn as Dynamic);
        return true;
    } catch {
        return false;
    }
}

/** Whether `fn` is a bound function (a native function whose name starts with `bound `). */
function isBoundFunction(fn: Dynamic): boolean {
    const name = fnName(fn);
    return name !== undefined && name.startsWith("bound ") && isNativeSource(sourceOf(fn));
}

/** The `name` property of a function when it is a string. */
function fnName(fn: Dynamic): string | undefined {
    try {
        const name = fn.name;
        return typeof name === "string" ? name : undefined;
    } catch {
        return undefined;
    }
}

/**
 * JSC `JSValue::isClass`: a class constructor, or a native constructor (a runtime type) that is
 * not bound.
 */
function isClass(value: Dynamic): boolean {
    if (isProxy(value)) return isConstructor(value);
    const source = sourceOf(value);
    if (/^class\b/.test(source)) return true;
    return isNativeSource(source) && builtins.isinstance(value, builtins.type);
}

/**
 * The name JSC's executable carries for `fn` (`JSFunction::name`): the identifier written in its
 * source (empty for arrows and anonymous function expressions), a native function's own name,
 * a bound function's target name.
 */
function declaredName(fn: Dynamic): string {
    const source = sourceOf(fn);
    if (isNativeSource(source)) {
        if (isBoundFunction(fn)) return (fnName(fn) as string).slice("bound ".length);
        const name = fnName(fn);
        if (name !== undefined) return name;
        const match = /^(?:async\s+)?function\s*\*?\s*([^\s(]*)\s*\(/.exec(source);
        return match ? match[1] : "";
    }
    let match = /^class(?:\s+(?!extends\b)([^\s{]+))?/.exec(source);
    if (match) return match[1] ?? "";
    match = /^(?:async\s+)?function\b\s*\*?\s*([^\s(]*)\s*\(/.exec(source);
    if (match) return match[1];
    if (/^(?:async\s*)?(?:\([^)]*\)|[^\s(=]+)\s*=>/.test(source)) return "";
    match = /^(?:async\s+)?(?:\*\s*)?(?:get\s+|set\s+)?([A-Za-z_$][\w$]*)\s*\(/.exec(source);
    if (match) return match[1];
    return fnName(fn) ?? "";
}

/** JSC `JSFunction::calculatedDisplayName`: `displayName`, else the declared or inferred name. */
function displayName(fn: Dynamic): string {
    const explicit = Object.getOwnPropertyDescriptor(fn, "displayName")?.value;
    if (typeof explicit === "string" && explicit !== "") return explicit;
    const declared = declaredName(fn);
    if (declared !== "" || isNativeSource(sourceOf(fn))) return declared;
    return fnName(fn) ?? "";
}

function stringTag(value: Dynamic): string {
    let tag: unknown;
    try {
        tag = value[Symbol.toStringTag];
    } catch {
        return "";
    }
    if (typeof tag === "string") return tag;
    // `AsyncFunction.prototype` and the generator function prototypes carry these tags.
    if (typeof value === "function") {
        const kind = functionKind(value);
        if (kind !== "Function") return kind;
    }
    return "";
}

/** Bun `JSValue::getNameProperty`: `Symbol.toStringTag`, else a function's declared name. */
function getNameProperty(value: unknown): string {
    if (value === null || (typeof value !== "object" && typeof value !== "function")) return "";
    const tag = stringTag(value);
    if (tag !== "") return tag;
    if (typeof value === "function") return declaredName(value);
    return "";
}

/**
 * The display name of the function `holder.constructor` holds (own only, or found along the
 * prototype chain), when that property is a data property holding a function.
 */
function constructorDisplayName(holder: Dynamic, own: boolean): string | undefined {
    let desc: PropertyDescriptor | undefined;
    try {
        desc = Object.getOwnPropertyDescriptor(holder, "constructor");
    } catch {
        return undefined;
    }
    if (desc !== undefined) {
        return "value" in desc && typeof desc.value === "function" ? displayName(desc.value) : undefined;
    }
    if (own) return undefined;
    let ctor: unknown;
    try {
        ctor = holder.constructor;
    } catch {
        return undefined;
    }
    return typeof ctor === "function" ? displayName(ctor) : undefined;
}

/** The JSC class-info name of an object (what `JSCell::className` reports). */
function cellClassName(value: Dynamic): string {
    if (typeof value === "function") return "Function";
    if (Array.isArray(value)) return "Array";
    if (isErrorInstance(value)) return "Error";
    const typed = typedArrayName(value);
    if (typed !== undefined) return typed;
    if (isMap(value)) return "Map";
    if (isSet(value)) return "Set";
    if (isWeakMap(value)) return "WeakMap";
    if (isWeakSet(value)) return "WeakSet";
    if (isDate(value)) return "Date";
    if (isRegExp(value)) return "RegExp";
    if (isPromise(value)) return "Promise";
    if (isNumberObject(value)) return "Number";
    if (isStringObject(value)) return "String";
    if (isBooleanObject(value)) return "Boolean";
    return "Object";
}

/**
 * Bun `JSValue::getClassName` (`JSC__JSValue__getClassName`): a function's name property, else
 * `JSObject::calculatedClassName` — the display name of an own or inherited `constructor`,
 * falling back to `Symbol.toStringTag` and the cell's class name when that is `Object`.
 */
function getClassName(value: unknown): string {
    if (value === null || (typeof value !== "object" && typeof value !== "function")) return "";
    const cell = cellClassName(value);
    if (cell === "Function") return getNameProperty(value);
    // `obj.constructor` own, else inherited: the prototype's `constructor` lookup.
    const name = constructorDisplayName(value, true) ?? constructorDisplayName(value, false);
    if (name === undefined || name === "Object") {
        const tag = stringTag(value);
        if (tag !== "") return tag;
        if (cell !== "Object" || name === undefined) return cell;
    }
    return name;
}

// ───────────────────────────── shared pieces ─────────────────────────────

/** Bun's `strings::codepointCompare` over UTF-16 strings. */
function codePointCompare(a: string, b: string): number {
    const n = Math.min(a.length, b.length);
    for (let i = 0; i < n; i++) {
        let x = a.charCodeAt(i);
        let y = b.charCodeAt(i);
        if (x === y) continue;
        // Surrogates sort after the rest of the BMP when comparing code points.
        if (x >= 0xd800 && x <= 0xdfff) x += 0x2000;
        else if (x >= 0xe000) x -= 0x800;
        if (y >= 0xd800 && y <= 0xdfff) y += 0x2000;
        else if (y >= 0xe000) y -= 0x800;
        return x - y;
    }
    return a.length - b.length;
}

interface OwnProperty {
    key: string | symbol;
    /** The key as JSC reports it: the string, or a symbol's description. */
    name: string;
    value: unknown;
    /** An accessor defined in JS: JSC hands over its `GetterSetter` cell. */
    accessor: boolean;
}

/**
 * JSC `JSValue::forEachPropertyOrdered`: own string and symbol keys (enumerable or not), sorted
 * by code point, without `constructor`, a non-enumerable `__proto__` or `Symbol.toStringTag`.
 * A JS accessor yields its getter/setter pair (printed as native code); a native accessor its
 * value, as for JSC custom accessors.
 */
function orderedProperties(value: Dynamic): OwnProperty[] {
    if (isDomWrapper(value)) return [];
    if (isEvent(value)) {
        return [{ key: "isTrusted", name: "isTrusted", value: value.isTrusted, accessor: false }];
    }
    const keys = Reflect.ownKeys(value);
    const named = keys.map((key) => ({
        key,
        name: typeof key === "symbol" ? (key.description ?? "") : key,
    }));
    named.sort((a, b) => codePointCompare(a.name, b.name));
    const out: OwnProperty[] = [];
    for (const { key, name } of named) {
        if (key === "constructor") continue;
        let desc: PropertyDescriptor | undefined;
        try {
            desc = Object.getOwnPropertyDescriptor(value, key);
        } catch {
            desc = undefined;
        }
        if (desc === undefined) continue;
        if (!desc.enumerable && (key === "__proto__" || key === Symbol.toStringTag)) continue;
        if ("get" in desc || "set" in desc) {
            const getter = desc.get;
            if (getter !== undefined && isNativeSource(sourceOf(getter))) {
                let result: unknown;
                try {
                    result = getter.call(value);
                } catch {
                    result = undefined;
                }
                out.push({ key, name, value: result, accessor: false });
            } else {
                out.push({ key, name, value: undefined, accessor: true });
            }
            continue;
        }
        out.push({ key, name, value: desc.value, accessor: false });
    }
    return out;
}

/** The marker of a JS accessor in a property list (a `GetterSetter` cell: prints as native code). */
const GETTER_SETTER: unique symbol = Symbol("GetterSetter");

function isAsciiIdentifier(key: string): boolean {
    return /^[A-Za-z$_][0-9A-Za-z$_]*$/.test(key);
}

function isLatin1(text: string): boolean {
    for (let i = 0; i < text.length; i++) {
        if (text.charCodeAt(i) > 0xff) return false;
    }
    return true;
}

/**
 * Bun's JSON string writer over a Latin-1 string (`write_json_string`, `format_json_string_latin1`):
 * quoted, `"` and backslash escaped, the named control escapes, other control characters as `\u00XX` with
 * uppercase hex; everything else as is.
 */
function jsonQuoteLatin1(text: string): string {
    let out = '"';
    for (let i = 0; i < text.length; i++) {
        const c = text.charCodeAt(i);
        switch (c) {
            case 0x22:
                out += '\\"';
                break;
            case 0x5c:
                out += "\\\\";
                break;
            case 0x0a:
                out += "\\n";
                break;
            case 0x0d:
                out += "\\r";
                break;
            case 0x09:
                out += "\\t";
                break;
            case 0x08:
                out += "\\b";
                break;
            case 0x0c:
                out += "\\f";
                break;
            default:
                out += c < 0x20 ? `\\u00${c.toString(16).toUpperCase().padStart(2, "0")}` : text[i];
        }
    }
    return `${out}"`;
}

/** JSC's number-to-string (`WTF::dtoa`), keeping the sign of `-0`. */
function formatDouble(num: number): string {
    return Object.is(num, -0) ? "-0" : String(num);
}

/** Expands JS exponent notation (`1e+21`, `1.5e-7`) to the positional form Rust's `Display` prints. */
function positional(text: string): string {
    const match = /^(-?)(\d+)(?:\.(\d+))?e([+-]\d+)$/.exec(text);
    if (!match) return text;
    const [, sign, int, frac = "", expText] = match;
    const exp = Number(expText);
    const digits = int + frac;
    const point = int.length + exp;
    if (point <= 0) return `${sign}0.${"0".repeat(-point)}${digits}`;
    if (point >= digits.length) return sign + digits + "0".repeat(point - digits.length);
    return `${sign}${digits.slice(0, point)}.${digits.slice(point)}`;
}

/** Rust's `Display` for a float of the given width: shortest round-trip digits, positional, `inf`. */
function rustFloat(num: number, round: (x: number) => number, maxDigits: number): string {
    if (Number.isNaN(num)) return "NaN";
    if (num === Infinity) return "inf";
    if (num === -Infinity) return "-inf";
    if (num === 0) return Object.is(num, -0) ? "-0" : "0";
    let text = String(num);
    if (maxDigits < 17) {
        for (let p = 1; p <= maxDigits; p++) {
            const candidate = num.toPrecision(p);
            if (round(Number(candidate)) === num) {
                text = String(Number(candidate));
                break;
            }
        }
    }
    return positional(text);
}

const f16round: (x: number) => number =
    typeof (Math as Dynamic).f16round === "function"
        ? (Math as Dynamic).f16round
        : typeof G.Float16Array === "function"
          ? (x: number) => new G.Float16Array([x])[0]
          : (x: number) => x;

/** One element of a typed array as Rust's `Display` prints the element type. */
function typedElement(name: string, element: unknown): string {
    if (typeof element === "bigint") return String(element);
    const num = element as number;
    if (name === "Float64Array") return rustFloat(num, (x) => x, 17);
    if (name === "Float32Array") return rustFloat(num, Math.fround, 9);
    if (name === "Float16Array") return rustFloat(num, f16round, 5);
    return String(num);
}

// ───────────────────────────── asymmetric matchers ─────────────────────────────

/**
 * Method an asymmetric matcher (`expect.any(…)`, `expect.objectContaining(…)`, a custom
 * `expect.extend` matcher, …) carries under this symbol: it returns how the formatters print it
 * (Bun's `print_asymmetric_matcher`). Put it on the matcher's prototype, non-enumerable.
 */
export const asymmetricMatcher: unique symbol = Symbol("bun:test asymmetric matcher");

/** What an asymmetric matcher reports about itself for printing. */
export type AsymmetricMatcherInfo = {
    /** Built by `expect.not.*`. */
    not: boolean;
    /** Built by `expect.resolvesTo.*` / `expect.rejectsTo.*`. */
    promise: "resolves" | "rejects" | undefined;
} & (
    | { kind: "anything" }
    | { kind: "any"; constructor: unknown }
    | { kind: "closeTo"; number: number; digits: number }
    | { kind: "objectContaining"; object: unknown }
    | { kind: "stringContaining"; string: unknown }
    | { kind: "stringMatching"; test: unknown }
    | { kind: "custom"; matcher: Dynamic; args: unknown[] }
);

/** Whether `value` is an asymmetric matcher (carries the `asymmetricMatcher` method). */
export function isAsymmetricMatcher(value: unknown): boolean {
    if (value === null || (typeof value !== "object" && typeof value !== "function")) return false;
    try {
        return typeof (value as Dynamic)[asymmetricMatcher] === "function";
    } catch {
        return false;
    }
}

/** The formatter surface `printAsymmetricMatcher` needs (Bun's `AsymmetricMatcherFormatter`). */
interface MatcherPrinter {
    out: string;
    colors: boolean;
    quoteStrings: boolean;
    addForNewLine(n: number): void;
    printAs(tag: Tag, value: unknown, cell: Cell): void;
}

/** Bun `JestPrettyFormat::print_asymmetric_matcher`; false when `value` is not a matcher. */
function printAsymmetricMatcher(f: MatcherPrinter, value: unknown): boolean {
    if (!isAsymmetricMatcher(value)) return false;
    const info: AsymmetricMatcherInfo = (value as Dynamic)[asymmetricMatcher]();
    const prefix = () => {
        if (info.promise === "resolves") {
            f.addForNewLine("promise resolved to ".length);
            f.out += "promise resolved to ";
        } else if (info.promise === "rejects") {
            f.addForNewLine("promise rejected to ".length);
            f.out += "promise rejected to ";
        }
    };
    const word = (not: string, yes: string) => {
        const text = info.not ? not : yes;
        f.addForNewLine(text.length);
        f.out += text;
    };
    switch (info.kind) {
        case "anything":
            prefix();
            word("NotAnything", "Anything");
            break;
        case "any": {
            prefix();
            word("NotAny<", "Any<");
            const className = getClassName(info.constructor);
            f.addForNewLine(className.length);
            f.out += prettyFmt("<cyan>", f.colors) + className + prettyFmt("<r>", f.colors);
            f.addForNewLine(1);
            f.out += ">";
            break;
        }
        case "closeTo": {
            const number = toInt32(info.number);
            const digits = toInt32(info.digits);
            prefix();
            word("NumberNotCloseTo", "NumberCloseTo ");
            f.out += `${number} (${digits} digit${digits === 1 ? "" : "s"})`;
            break;
        }
        case "objectContaining":
            prefix();
            word("ObjectNotContaining ", "ObjectContaining ");
            f.printAs("Object", info.object, "Object");
            break;
        case "stringContaining":
            prefix();
            word("StringNotContaining ", "StringContaining ");
            f.printAs("String", info.string, "String");
            break;
        case "stringMatching": {
            prefix();
            word("StringNotMatching ", "StringMatching ");
            const original = f.quoteStrings;
            if (info.test !== null && typeof info.test === "object" && isRegExp(info.test)) f.quoteStrings = false;
            f.printAs("String", info.test, "String");
            f.quoteStrings = original;
            break;
        }
        case "custom": {
            // `ExpectCustomAsymmetricMatcher::custom_print`: when the matcher has a callable
            // `toAsymmetricMatcher`, Bun calls the matcher itself (not that function) with the
            // captured arguments and writes the result's string, then reports "not printed", so
            // the default print follows it (Bun 1.4.4 prints `[object Object]myMatch [ 3 ]`).
            const toAsymmetric = info.matcher?.toAsymmetricMatcher;
            if (typeof toAsymmetric === "function") {
                try {
                    f.out += String(info.matcher.call(value, ...info.args));
                } catch {
                    // `dont_throw`: a throwing custom printer prints nothing.
                }
            }
            const name = getNameForCustom(info.matcher);
            prefix();
            if (info.not) {
                f.addForNewLine("not ".length);
                f.out += "not ";
            }
            f.addForNewLine(name.length + 1);
            f.out += `${name} `;
            f.printAs("Array", info.args, "Array");
            break;
        }
    }
    return true;
}

/** JSC `getCalculatedDisplayName` + `Symbol.toStringTag` (Bun `JSValue::getName`). */
function getNameForCustom(fn: Dynamic): string {
    if (fn === null || (typeof fn !== "object" && typeof fn !== "function")) return "";
    const name = typeof fn === "function" ? displayName(fn) : "";
    return name !== "" ? name : stringTag(fn);
}

function toInt32(value: unknown): number {
    return Number(value) | 0;
}

// ───────────────────────────── web objects ─────────────────────────────

/** A body the way Bun's printers see it (`Body::Value`). */
interface BodyFormatInfo {
    /** The size the header shows (`Body::Value::size`): 0 for an empty, used or streaming body;
     * `undefined` when the value has no body record. */
    size?: number;
    /** Byte length of a string or bytes held in memory (Bun's `WTFStringImpl`/`InternalBlob`),
     * printed as a `Blob` of that size. */
    memory?: number;
    /** The `Blob` the body wraps. */
    blob?: unknown;
    /** The stream of a body that is still streaming. */
    stream?: unknown;
}

/** The formatter surface the web-object printers (`write_format` hooks) use. */
interface WebFormatter {
    out: string;
    readonly colors: boolean;
    indent: number;
    writeIndent(): void;
    printComma(): void;
    resetLine(): void;
    printAs(tag: "Boolean" | "Double" | "Object" | "Private", value: unknown, cell: Cell): void;
}

/** Bun `bun_core::fmt::size`: `0 KB`, `N bytes` below 512, else SI units. */
export function formatSize(bytes: number): string {
    if (bytes === 0) return "0 KB";
    if (bytes < 512) return `${bytes} bytes`;
    const mags = " KMGTPEZY";
    const log2 = Math.floor(Math.log2(bytes));
    const magnitude = Math.min(Math.floor(log2 / 9), mags.length - 1);
    const value = bytes / 1000 ** magnitude;
    const suffix = mags[magnitude];
    if (suffix === " ") return `${(value / 1000).toFixed(2)} KB`;
    const precision = Math.abs(value - Math.trunc(value)) <= 0.1 ? 1 : 2;
    return `${value.toFixed(precision)} ${suffix}B`;
}

/** Reads the Fetch body record of a `Response` without consuming it: `Empty` and `Used` show
 * size 0 only, `Locked` its stream, a `Blob` the blob, and a string or bytes their size (Bun's
 * `WTFStringImpl`/`InternalBlob`). */
function bodyInfo(value: Dynamic): BodyFormatInfo {
    const response = responseInternal(value);
    if (response === undefined) return {};
    const body = response.body;
    if (body === null || isBodyUsed(body)) return { size: 0 };
    if (body.stream !== null) return { size: 0, stream: body.stream.object };
    const source = body.source;
    switch (source.kind) {
        case "text": {
            const size = new TextEncoder().encode(source.text).length;
            return { size, memory: size };
        }
        case "bytes":
            return { size: source.bytes.length, memory: source.bytes.length };
        case "blob":
            return { size: source.blob.size, blob: source.blob.object };
        default:
            return { size: 0 };
    }
}

/** Bun `blob::write_format_for_size`. */
function writeBlobForSize(f: WebFormatter, isFile: boolean, size: number): void {
    f.out += prettyFmt(isFile ? "<r>File<r>" : "<r>Blob<r>", f.colors);
    f.out += `${prettyFmt(" (<yellow>", f.colors)}${formatSize(size)}${prettyFmt("<r>)", f.colors)}`;
}

/** Bun `Blob::write_format` for a blob held in memory (a `Blob` or `File`). */
function writeBlob(f: WebFormatter, blob: Dynamic): void {
    const c = (template: string) => prettyFmt(template, f.colors);
    const isFile = instanceOfGlobal(blob, "File");
    const size = Number(blob.size);
    writeBlobForSize(f, isFile, size);
    const type = typeof blob.type === "string" ? blob.type : "";
    const name = isFile && typeof blob.name === "string" ? blob.name : undefined;
    const lastModified = isFile ? Number(blob.lastModified) : 0;
    const showName = name !== undefined;
    if (type === "" && !showName && lastModified === 0) return;
    f.out += " {\n";
    f.indent += 1;
    if (showName) {
        f.writeIndent();
        f.out += `name${c("<d>:<r> <green>")}"${name}"${c("<r>")}`;
        if (type !== "" || lastModified !== 0) f.printComma();
        f.out += "\n";
    }
    if (type !== "") {
        f.writeIndent();
        f.out += `type${c("<d>:<r> <green>")}"${type}"${c("<r>")}`;
        if (lastModified !== 0) f.printComma();
        f.out += "\n";
    }
    if (lastModified !== 0) {
        f.writeIndent();
        f.out += `lastModified${c("<d>:<r> <yellow>")}${lastModified}${c("<r>")}\n`;
    }
    f.indent = Math.max(0, f.indent - 1);
    f.writeIndent();
    f.out += "}";
}

/** Bun `Response::write_format`. */
function writeResponse(f: WebFormatter, response: Dynamic): void {
    const c = (template: string) => prettyFmt(template, f.colors);
    const body = bodyInfo(response);
    f.out += body.size !== undefined ? `Response (${formatSize(body.size)}) {\n` : "Response {\n";
    f.indent += 1;
    try {
        f.writeIndent();
        f.out += c("<r>ok<d>:<r> ");
        f.printAs("Boolean", response.ok === true, "Object");
        f.printComma();
        f.out += "\n";
        f.writeIndent();
        f.out += `${c('<r>url<d>:<r> "')}${c("<r><b>")}${String(response.url)}${c("<r>")}"`;
        f.printComma();
        f.out += "\n";
        f.writeIndent();
        f.out += c("<r>status<d>:<r> ");
        f.printAs("Double", Number(response.status), "None");
        f.printComma();
        f.out += "\n";
        f.writeIndent();
        f.out += `${c("<r>statusText<d>:<r> ")}${c('<r>"<b>')}${String(response.statusText)}${c('<r>"')}`;
        f.printComma();
        f.out += "\n";
        f.writeIndent();
        f.out += c("<r>headers<d>:<r> ");
        f.printAs("Private", response.headers, "DOMWrapper");
        f.printComma();
        f.out += "\n";
        f.writeIndent();
        f.out += c("<r>redirected<d>:<r> ");
        f.printAs("Boolean", response.redirected === true, "Object");
        f.printComma();
        f.out += "\n";
        f.resetLine();
        writeBody(f, response, body);
    } finally {
        f.indent = Math.max(0, f.indent - 1);
    }
    f.out += "\n";
    f.writeIndent();
    f.out += "}";
    f.resetLine();
}

/** Bun `Body::write_format`. */
function writeBody(f: WebFormatter, owner: Dynamic, body: BodyFormatInfo): void {
    f.writeIndent();
    f.out += prettyFmt("<r>bodyUsed<d>:<r> ", f.colors);
    f.printAs("Boolean", owner.bodyUsed === true, "Object");
    if (body.blob !== undefined) {
        f.printComma();
        f.out += "\n";
        f.writeIndent();
        writeBlob(f, body.blob);
    } else if (body.memory !== undefined) {
        f.printComma();
        f.out += "\n";
        f.writeIndent();
        writeBlobForSize(f, false, body.memory);
    } else if (body.stream !== undefined) {
        f.printComma();
        f.out += "\n";
        f.writeIndent();
        f.printAs("Object", body.stream, "Object");
    }
}

/** Bun `Request::write_format`. */
function writeRequest(f: WebFormatter, request: Dynamic): void {
    const c = (template: string) => prettyFmt(template, f.colors);
    const body = bodyInfo(request);
    const params = request.params;
    const label = params !== undefined && params !== null && typeof params === "object" ? "BunRequest" : "Request";
    f.out += body.size !== undefined ? `${label} (${formatSize(body.size)}) {\n` : `${label} {\n`;
    f.indent += 1;
    try {
        f.writeIndent();
        f.out += `${c('<r>method<d>:<r> "')}${String(request.method)}"`;
        f.printComma();
        f.out += "\n";
        f.writeIndent();
        f.out += `${c("<r>url<d>:<r> ")}${c('"<b>')}${String(request.url)}${c('<r>"')}`;
        f.printComma();
        f.out += "\n";
        if (label === "BunRequest") {
            f.writeIndent();
            f.out += c("<r>params<d>:<r> ");
            f.printAs("Private", params, "Object");
            f.printComma();
            f.out += "\n";
        }
        f.writeIndent();
        f.out += c("<r>headers<d>:<r> ");
        f.printAs("Private", request.headers, "DOMWrapper");
        if (body.blob !== undefined) {
            f.out += "\n";
            f.writeIndent();
            writeBlob(f, body.blob);
        } else if (body.memory !== undefined) {
            f.out += "\n";
            f.writeIndent();
            writeBlobForSize(f, false, body.memory);
        } else if (body.stream !== undefined) {
            f.out += "\n";
            f.writeIndent();
            f.printAs("Object", body.stream, "Object");
        }
    } finally {
        f.indent = Math.max(0, f.indent - 1);
    }
    f.out += "\n";
    f.writeIndent();
    f.out += "}";
}

/**
 * Bun's printer of `Timeout`/`Immediate` objects: `Timeout (#1)`, `Timeout (#2, repeats)`,
 * `Immediate (#3)`. False when `value` is not a timer.
 */
function writeTimer(f: WebFormatter & { addForNewLine(n: number): void }, value: unknown): boolean {
    const info = timerInfo(value);
    if (info === undefined) return false;
    const c = (template: string) => prettyFmt(template, f.colors);
    const digits = String(info.id).length;
    const name = info.kind === "immediate" ? "Immediate" : "Timeout";
    f.addForNewLine(`${name}(# ) `.length + digits);
    let tail = "";
    if (info.kind === "interval") {
        f.addForNewLine("repeats ".length + digits);
        tail = ", repeats";
    }
    f.out += `${c("<r><blue>")}${name}${c("<r>")} ${c("<d>")}(#${c("<yellow>")}${info.id}${c("<r>")}${c("<d>")}${tail})${c("<r>")}`;
    return true;
}

// ───────────────────────────── JestPrettyFormat ─────────────────────────────

type Tag =
    | "String"
    | "Undefined"
    | "Double"
    | "Integer"
    | "Null"
    | "Boolean"
    | "Array"
    | "Object"
    | "Function"
    | "Class"
    | "Error"
    | "TypedArray"
    | "Map"
    | "Set"
    | "Symbol"
    | "BigInt"
    | "GlobalObject"
    | "Private"
    | "Promise"
    | "JSON"
    | "NativeCode"
    | "JSX"
    | "Event";

/** The JSC cell types the formatter distinguishes beyond its tag. */
type Cell =
    | "None"
    | "String"
    | "StringObject"
    | "Symbol"
    | "BigInt"
    | "Object"
    | "Function"
    | "Array"
    | "RegExp"
    | "Date"
    | "Map"
    | "WeakMap"
    | "Set"
    | "WeakSet"
    | "Uint8Array"
    | "TypedArray"
    | "Event"
    | "DOMWrapper"
    | "Proxy"
    | "Mock"
    | "GetterSetter";

interface TagResult {
    tag: Tag;
    cell: Cell;
}

const REACT_ELEMENT = Symbol.for("react.element");
const REACT_FRAGMENT = Symbol.for("react.fragment");

function isInt32(num: number): boolean {
    return Number.isInteger(num) && num >= -2147483648 && num <= 2147483647 && !Object.is(num, -0);
}

/** Bun `JestPrettyFormat` `Tag::get`. */
function prettyTag(value: unknown): TagResult {
    if (value === undefined) return { tag: "Undefined", cell: "None" };
    if (value === null) return { tag: "Null", cell: "None" };
    if (value === GETTER_SETTER) return { tag: "NativeCode", cell: "GetterSetter" };
    switch (typeof value) {
        case "number":
            return { tag: isInt32(value) ? "Integer" : "Double", cell: "None" };
        case "boolean":
            return { tag: "Boolean", cell: "None" };
        case "string":
            return { tag: "String", cell: "String" };
        case "symbol":
            return { tag: "Symbol", cell: "Symbol" };
        case "bigint":
            return { tag: "BigInt", cell: "BigInt" };
    }
    const obj = value as Dynamic;
    if (isAsymmetricMatcher(obj) || isBunPrivate(obj)) return { tag: "Private", cell: "DOMWrapper" };
    // A mock function is a constructible native function to JSC: a class named `Function`.
    if (isMockFunction(obj)) return { tag: "Class", cell: "Mock" };
    if (typeof obj === "function") {
        if (isClass(obj)) return { tag: "Class", cell: "Function" };
        return { tag: "Function", cell: "Function" };
    }
    if (isProxy(obj)) return { tag: "JSON", cell: "Proxy" };
    if (isDomWrapper(obj)) return { tag: "Private", cell: "DOMWrapper" };
    if (isReactElement(obj)) return { tag: "JSX", cell: "Object" };
    if (isErrorInstance(obj)) return { tag: "Error", cell: "Object" };
    if (Array.isArray(obj)) return { tag: "Array", cell: "Array" };
    if (isNumberObject(obj)) return { tag: "Double", cell: "Object" };
    if (isStringObject(obj)) return { tag: "String", cell: "StringObject" };
    if (isBooleanObject(obj)) return { tag: "Boolean", cell: "Object" };
    if (isRegExp(obj)) return { tag: "String", cell: "RegExp" };
    if (isMap(obj)) return { tag: "Map", cell: "Map" };
    if (isWeakMap(obj)) return { tag: "Map", cell: "WeakMap" };
    if (isSet(obj)) return { tag: "Set", cell: "Set" };
    if (isWeakSet(obj)) return { tag: "Set", cell: "WeakSet" };
    if (isDate(obj)) return { tag: "JSON", cell: "Date" };
    if (isPromise(obj)) return { tag: "Promise", cell: "Object" };
    const typed = typedArrayName(obj);
    if (typed !== undefined) return { tag: "TypedArray", cell: typed === "Uint8Array" ? "Uint8Array" : "TypedArray" };
    if (isEvent(obj)) return { tag: "Event", cell: "Event" };
    if (isJsonCell(obj)) return { tag: "JSON", cell: "Object" };
    return { tag: "Object", cell: "Object" };
}

function isReactElement(obj: Dynamic): boolean {
    let desc: PropertyDescriptor | undefined;
    try {
        desc = Object.getOwnPropertyDescriptor(obj, "$$typeof");
    } catch {
        return false;
    }
    if (desc === undefined) return false;
    const typeofSymbol = "value" in desc ? desc.value : desc.get?.call(obj);
    return typeofSymbol === REACT_ELEMENT || typeofSymbol === REACT_FRAGMENT;
}

/** Bun-native objects with their own printers (`Response`, `Request`, `Blob`, `FormData`, timers). */
function isBunPrivate(obj: Dynamic): boolean {
    return (
        timerInfo(obj) !== undefined ||
        instanceOfGlobal(obj, "Response") ||
        instanceOfGlobal(obj, "Request") ||
        instanceOfGlobal(obj, "Blob") ||
        instanceOfGlobal(obj, "FormData")
    );
}

/** Options of `prettyFormat`. */
export interface PrettyFormatOptions {
    /** ANSI colours (`FormatOptions.enable_colors`). */
    colors?: boolean;
    /** Print strings quoted (`FormatOptions.quote_strings`); nested strings are always quoted. */
    quoteStrings?: boolean;
}

class PrettyFormatter implements MatcherPrinter {
    out = "";
    indent = 0;
    quoteStrings = false;
    estimatedLineLength = 0;
    alwaysNewlineScope = false;
    readonly colors: boolean;
    private readonly visited: unknown[] = [];

    constructor(colors: boolean) {
        this.colors = colors;
    }

    private c(template: string): string {
        return prettyFmt(template, this.colors);
    }

    goodTimeForANewLine(): boolean {
        if (this.estimatedLineLength > 80) {
            this.resetLine();
            return true;
        }
        return false;
    }

    resetLine(): void {
        this.estimatedLineLength = this.indent * 2;
    }

    addForNewLine(len: number): void {
        this.estimatedLineLength += len;
    }

    writeIndent(): void {
        this.out += "  ".repeat(Math.min(this.indent, 32));
    }

    printComma(): void {
        this.out += this.c("<r><d>,<r>");
        this.estimatedLineLength += 1;
    }

    format(result: TagResult, value: unknown): void {
        this.printAs(result.tag, value, result.cell);
    }

    printAs(tag: Tag, value: unknown, cell: Cell): void {
        const circular = tag === "Array" || tag === "Object" || tag === "Map" || tag === "Set" || tag === "JSX";
        if (circular) {
            if (this.visited.includes(value)) {
                this.out += this.c("<r><cyan>[Circular]<r>");
                return;
            }
            this.visited.push(value);
        }
        try {
            this.printTag(tag, value, cell);
        } finally {
            if (circular) {
                const at = this.visited.lastIndexOf(value);
                if (at >= 0) this.visited.splice(at, 1);
            }
        }
    }

    private printTag(tag: Tag, value: Dynamic, cell: Cell): void {
        switch (tag) {
            case "String":
                return this.printString(value, cell);
            case "Integer": {
                const text = String(value);
                this.addForNewLine(text.length);
                this.out += this.c("<r><yellow>") + text + this.c("<r>");
                return;
            }
            case "BigInt": {
                const text = String(value);
                this.addForNewLine(text.length);
                this.out += `${this.c("<r><yellow>")}${text}n${this.c("<r>")}`;
                return;
            }
            case "Double": {
                if (typeof value === "object") return this.printAs("Object", value, "Object");
                let text: string;
                if (value === Infinity) text = "Infinity";
                else if (value === -Infinity) text = "-Infinity";
                else if (Number.isNaN(value)) text = "NaN";
                else text = formatDouble(value);
                this.addForNewLine(text.length);
                this.out += this.c("<r><yellow>") + text + this.c("<r>");
                return;
            }
            case "Undefined":
                this.addForNewLine(9);
                this.out += `${this.c("<r><d>")}undefined${this.c("<r>")}`;
                return;
            case "Null":
                this.addForNewLine(4);
                this.out += `${this.c("<r><yellow>")}null${this.c("<r>")}`;
                return;
            case "Symbol": {
                const description = (value as symbol).description ?? "";
                this.addForNewLine("Symbol".length);
                if (description !== "") {
                    this.addForNewLine(description.length + 2);
                    this.out += `${this.c("<r><blue>")}Symbol(${description})${this.c("<r>")}`;
                } else {
                    this.out += `${this.c("<r><blue>")}Symbol${this.c("<r>")}`;
                }
                return;
            }
            case "Error": {
                const className = getClassName(value);
                const message = value.message;
                const text = message === undefined || message === null ? "" : String(message);
                this.out += text === "" ? `[${className}]` : `[${className}: ${text}]`;
                return;
            }
            case "Class": {
                const printable = cell === "Mock" ? "Function" : isProxy(value) ? "ProxyObject" : getClassName(value);
                this.addForNewLine(printable.length);
                this.out +=
                    printable === ""
                        ? `${this.c("<cyan>")}[class]${this.c("<r>")}`
                        : `${this.c("<cyan>")}[class ${printable}]${this.c("<r>")}`;
                return;
            }
            case "Function": {
                const printable = isProxy(value) ? "" : getNameProperty(value);
                this.out +=
                    printable === ""
                        ? `${this.c("<cyan>")}[Function]${this.c("<r>")}`
                        : `${this.c("<cyan>")}[Function: ${printable}]${this.c("<r>")}`;
                return;
            }
            case "Array":
                return this.printArray(value);
            case "Private":
                return this.printPrivate(value, cell);
            case "NativeCode":
                this.addForNewLine("[native code]".length);
                this.out += "[native code]";
                return;
            case "Promise":
                if (this.goodTimeForANewLine()) {
                    this.out += "\n";
                    this.writeIndent();
                }
                this.out += "Promise {}";
                return;
            case "Boolean":
                if (typeof value === "object") return this.printAs("Object", value, "Object");
                if (value) {
                    this.addForNewLine(4);
                    this.out += this.c("<r><yellow>true<r>");
                } else {
                    this.addForNewLine(5);
                    this.out += this.c("<r><yellow>false<r>");
                }
                return;
            case "GlobalObject":
                this.addForNewLine("[this.globalThis]".length);
                this.out += this.c("<cyan>[this.globalThis]<r>");
                return;
            case "Map":
                return this.printMap(value, cell);
            case "Set":
                return this.printSet(value, cell);
            case "JSON":
                return this.printJson(value, cell);
            case "Event":
                return this.printEvent(value);
            case "JSX":
                return this.printJsx(value);
            case "Object":
                return this.printObject(value);
            case "TypedArray":
                return this.printTypedArray(value, cell);
        }
    }

    private printString(value: Dynamic, cell: Cell): void {
        if (cell === "StringObject") {
            const str: string = value.valueOf();
            this.addForNewLine(str.length);
            if (str.length === 0) {
                this.out += "String {}";
                return;
            }
            if (this.indent === 0) this.out += "\n";
            this.out += "String {\n";
            this.indent += 1;
            this.resetLine();
            this.writeIndent();
            for (let i = 0; i < str.length; i++) {
                this.out += `"${i}": "${toWellFormed(str[i])}",\n`;
                if (i !== str.length - 1) this.writeIndent();
            }
            this.resetLine();
            this.out += "}\n";
            this.indent = Math.max(0, this.indent - 1);
            return;
        }
        const str = cell === "RegExp" ? String(value) : typeof value === "string" ? value : String(value);
        this.addForNewLine(str.length);
        if (this.quoteStrings && cell !== "RegExp") {
            if (str.length === 0) {
                this.out += '""';
                return;
            }
            if (this.colors) this.out += this.c("<r><green>");
            const hasNewline = /[\n\r]/.test(str);
            if (hasNewline) this.out += "\n";
            this.out += '"';
            let remaining = str;
            for (;;) {
                const at = remaining.search(/[\\\r]/);
                if (at < 0) break;
                if (remaining[at] === "\\") {
                    this.out += `${remaining.slice(0, at)}\\`;
                } else if (at + 1 < remaining.length && remaining[at + 1] === "\n") {
                    this.out += remaining.slice(0, at);
                } else {
                    this.out += `${remaining.slice(0, at)}\n`;
                }
                remaining = remaining.slice(at + 1);
            }
            this.out += `${remaining}"`;
            if (hasNewline) this.out += "\n";
            if (this.colors) this.out += this.c("<r>");
            return;
        }
        if (cell === "RegExp" && this.colors) this.out += this.c("<r><red>");
        this.out += toWellFormed(str);
        if (cell === "RegExp" && this.colors) this.out += this.c("<r>");
    }

    private printArray(value: Dynamic): void {
        const len = toUint32(value.length);
        if (len === 0) {
            this.out += "[]";
            this.addForNewLine(2);
            return;
        }
        if (this.indent === 0) this.out += "\n";
        let wasGoodTime = this.alwaysNewlineScope;
        this.indent += 1;
        this.addForNewLine(2);
        const prevQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        try {
            {
                const element = value[0];
                const tag = prettyTag(element);
                wasGoodTime = wasGoodTime || !isPrimitiveTag(tag.tag) || this.goodTimeForANewLine();
                this.resetLine();
                this.out += "[\n";
                this.writeIndent();
                this.addForNewLine(1);
                this.format(tag, element);
                if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r>");
                if (len === 1) this.printComma();
            }
            for (let i = 1; i < len; i++) {
                this.printComma();
                this.out += "\n";
                this.writeIndent();
                const element = value[i];
                const tag = prettyTag(element);
                this.format(tag, element);
                if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r>");
                if (i === len - 1) this.printComma();
            }
        } finally {
            this.quoteStrings = prevQuoteStrings;
            this.indent = Math.max(0, this.indent - 1);
        }
        void wasGoodTime;
        this.resetLine();
        this.out += "\n";
        this.writeIndent();
        this.out += "]";
        if (this.indent === 0) this.out += "\n";
        this.resetLine();
        this.addForNewLine(1);
    }

    private printPrivate(value: Dynamic, cell: Cell): void {
        if (writeTimer(this, value)) return;
        if (instanceOfGlobal(value, "Response")) {
            // Bun's arm for `Response` does not return after the response printer: the object
            // printer follows it (`Response {}`).
            writeResponse(this, value);
            this.printAs("Object", value, "DOMWrapper");
            return;
        }
        if (instanceOfGlobal(value, "Request")) {
            writeRequest(this, value);
            return;
        }
        if (instanceOfGlobal(value, "Blob")) {
            writeBlob(this, value);
            return;
        }
        if (instanceOfGlobal(value, "FormData")) {
            const toJSON = value.toJSON;
            if (typeof toJSON === "function") {
                this.addForNewLine("FormData (entries) ".length);
                this.out += this.c("<r><blue>FormData<r> <d>(entries)<r> ");
                this.printAs("Object", toJSON.call(value), "Object");
                return;
            }
            this.printAs("Object", value, "Event");
            return;
        }
        if (printAsymmetricMatcher(this, value)) return;
        if (cell !== "DOMWrapper") {
            if (typeof value === "function") return this.printAs("Function", value, cell);
            return this.printAs("Object", value, cell);
        }
        this.printAs("Object", value, "Event");
    }

    private printMap(value: Dynamic, cell: Cell): void {
        const size = cell === "WeakMap" ? undefined : value.size;
        const length = typeof size === "number" ? toInt32(size) : 0;
        const prevQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        const name = cell === "WeakMap" ? "WeakMap" : "Map";
        if (length === 0) {
            this.quoteStrings = prevQuoteStrings;
            this.out += `${name} {}`;
            return;
        }
        this.out += `\n${name} {\n`;
        this.indent += 1;
        try {
            for (const [key, entry] of value.entries()) {
                this.writeIndent();
                this.format(prettyTag(key), key);
                this.out += " => ";
                this.format(prettyTag(entry), entry);
                this.printComma();
                this.out += "\n";
            }
        } finally {
            this.indent = Math.max(0, this.indent - 1);
            this.quoteStrings = prevQuoteStrings;
        }
        this.writeIndent();
        this.out += "}\n";
    }

    private printSet(value: Dynamic, cell: Cell): void {
        const size = cell === "WeakSet" ? undefined : value.size;
        const length = typeof size === "number" ? toInt32(size) : 0;
        const prevQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        this.writeIndent();
        const name = cell === "WeakSet" ? "WeakSet" : "Set";
        if (length === 0) {
            this.quoteStrings = prevQuoteStrings;
            this.out += `${name} {}`;
            return;
        }
        this.out += `\n${name} {\n`;
        this.indent += 1;
        try {
            for (const entry of value.values()) {
                this.writeIndent();
                this.format(prettyTag(entry), entry);
                this.printComma();
                this.out += "\n";
            }
        } finally {
            this.indent = Math.max(0, this.indent - 1);
            this.quoteStrings = prevQuoteStrings;
        }
        this.writeIndent();
        this.out += "}\n";
    }

    private printJson(value: Dynamic, cell: Cell): void {
        const str = jsonStringify(value, this.indent);
        this.addForNewLine(str.length);
        if (cell === "Date") {
            // Bun copies the JSON text into a 36-byte buffer and trims the quotes.
            let out = str.length <= 36 ? str : "";
            if (out.length > 2) out = out.slice(1, -1);
            this.out += this.c("<r><magenta>") + out + this.c("<r>");
            return;
        }
        this.out += str;
    }

    private printEvent(value: Dynamic): void {
        const typeValue = value.type;
        const type = typeof typeValue === "string" ? typeValue : undefined;
        if (type !== "message" && type !== "error") {
            this.printAs("Object", value, "Event");
            return;
        }
        const name = type === "message" ? "MessageEvent" : "ErrorEvent";
        this.out += `${this.c("<r><cyan>")}${name}${this.c("<r>")} {\n`;
        this.indent += 1;
        const oldQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        try {
            this.writeIndent();
            this.out += `${this.c("<r>")}type: ${this.c("<green>")}"${type}"${this.c("<r>")}${this.c("<d>")},${this.c("<r>")}\n`;
            const message = value.message;
            if (typeof message === "string") {
                this.writeIndent();
                this.out += `${this.c("<r><blue>")}message${this.c("<d>")}:${this.c("<r>")} `;
                this.format(prettyTag(message), message);
                this.out += ", \n";
            }
            if (type === "message") {
                this.writeIndent();
                this.out += `${this.c("<r><blue>")}data${this.c("<d>")}:${this.c("<r>")} `;
                const data = value.data;
                this.format(prettyTag(data), data);
                this.out += ", \n";
            } else {
                const error = value.error;
                if (error !== undefined) {
                    this.writeIndent();
                    this.out += `${this.c("<r><blue>")}error${this.c("<d>")}:${this.c("<r>")} `;
                    this.format(prettyTag(error), error);
                    this.out += "\n";
                }
            }
        } finally {
            this.quoteStrings = oldQuoteStrings;
            this.indent = Math.max(0, this.indent - 1);
        }
        this.writeIndent();
        this.out += "}";
    }

    private printJsx(value: Dynamic): void {
        this.out += this.c("<r>");
        this.out += "<";
        let needsSpace: boolean;
        let tagName: string;
        let isTagKindPrimitive = false;
        const typeValue = value.type;
        if (typeValue !== undefined) {
            if (typeof typeValue === "symbol") {
                tagName = "";
            } else if (typeof typeValue === "string" || (typeof typeValue === "object" && typeValue !== null && isStringObject(typeValue))) {
                tagName = String(typeValue);
                isTagKindPrimitive = true;
            } else if ((typeof typeValue === "object" && typeValue !== null) || typeof typeValue === "function") {
                const name = getNameProperty(typeValue);
                tagName = name === "" ? "NoName" : name;
            } else {
                tagName = String(typeValue);
            }
            needsSpace = true;
        } else {
            tagName = "unknown";
            needsSpace = true;
        }
        this.out += this.c(isTagKindPrimitive ? "<green>" : "<cyan>");
        this.out += tagName;
        if (this.colors) this.out += this.c("<r>");

        const keyValue = value.key;
        if (keyValue !== undefined && keyValue !== null) {
            this.out += needsSpace ? " key=" : "key=";
            const old = this.quoteStrings;
            this.quoteStrings = true;
            try {
                this.format(prettyTag(keyValue), keyValue);
            } finally {
                this.quoteStrings = old;
            }
            needsSpace = true;
        }

        const props = value.props;
        if (props !== undefined) {
            const prevQuoteStrings = this.quoteStrings;
            this.quoteStrings = true;
            let closed = false;
            try {
                closed = this.printJsxProps(props, tagName, isTagKindPrimitive, needsSpace);
            } finally {
                this.quoteStrings = prevQuoteStrings;
            }
            if (closed) return;
        }
        this.out += " />";
    }

    /** The props and children of a JSX element; true when it printed the closing tag. */
    private printJsxProps(props: Dynamic, tagName: string, isTagKindPrimitive: boolean, needsSpaceIn: boolean): boolean {
        if (props === null || (typeof props !== "object" && typeof props !== "function")) return false;
        let needsSpace = needsSpaceIn;
        // `JSPropertyIterator` with `skip_empty_name`: own enumerable string keys in order.
        const keys = Object.keys(props).filter((key) => key !== "");
        const hasChildren = "children" in props;
        const children = hasChildren ? props.children : undefined;
        if (keys.length === 0) return false;
        this.indent += 1;
        try {
            const countWithoutChildren = keys.length - (hasChildren ? 1 : 0);
            let iterI = 0;
            for (const prop of keys) {
                iterI += 1;
                if (prop === "children") continue;
                const propertyValue = props[prop];
                const tag = prettyTag(propertyValue);
                if (needsSpace) this.out += " ";
                needsSpace = false;
                this.out += `${this.c("<r><blue>")}${prop.slice(0, 128)}${this.c("<d>")}=${this.c("<r>")}`;
                if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r><green>");
                this.format(tag, propertyValue);
                if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r>");
                if (iterI + 1 < countWithoutChildren && iterI > 3) {
                    this.out += "\n";
                    this.writeIndent();
                } else if (iterI + 1 < countWithoutChildren) {
                    this.out += " ";
                }
            }
        } finally {
            this.indent = Math.max(0, this.indent - 1);
        }
        if (!hasChildren) return false;
        const tag = prettyTag(children);
        if (tag.tag !== "String" && tag.tag !== "JSX" && tag.tag !== "Array") return false;
        printChildren: {
            if (tag.tag === "String") {
                const text = String(children);
                if (text.length === 0) break printChildren;
                if (this.colors) this.out += this.c("<r>");
                this.out += ">";
                if (text.length < 128) {
                    this.out += text;
                } else {
                    this.indent += 1;
                    this.out += "\n";
                    this.writeIndent();
                    this.indent = Math.max(0, this.indent - 1);
                    this.out += `${text}\n`;
                    this.writeIndent();
                }
            } else if (tag.tag === "JSX") {
                this.out += ">\n";
                this.indent += 1;
                try {
                    this.writeIndent();
                    this.format(prettyTag(children), children);
                } finally {
                    this.indent = Math.max(0, this.indent - 1);
                }
                this.out += "\n";
                this.writeIndent();
            } else {
                const length = toUint32(children.length);
                if (length === 0) break printChildren;
                this.out += ">\n";
                this.indent += 1;
                this.writeIndent();
                const prev = this.quoteStrings;
                this.quoteStrings = false;
                try {
                    for (let j = 0; j < length; j++) {
                        const child = children[j];
                        this.format(prettyTag(child), child);
                        if (j + 1 < length) {
                            this.out += "\n";
                            this.writeIndent();
                        }
                    }
                } finally {
                    this.quoteStrings = prev;
                    this.indent = Math.max(0, this.indent - 1);
                }
                this.out += "\n";
                this.writeIndent();
            }
            this.out += "</";
            this.out += this.c(isTagKindPrimitive ? "<r><green>" : "<r><cyan>");
            this.out += tagName;
            if (this.colors) this.out += this.c("<r>");
            this.out += ">";
        }
        return true;
    }

    private printObject(value: Dynamic): void {
        const prevQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        const prevAlwaysNewlineScope = this.alwaysNewlineScope;
        let alwaysNewline = this.alwaysNewlineScope || this.goodTimeForANewLine();
        let i = 0;
        try {
            for (const prop of orderedProperties(value)) {
                const propValue = prop.accessor ? GETTER_SETTER : prop.value;
                const tag = prettyTag(propValue);
                if (i === 0) {
                    this.handleFirstProperty(value);
                    alwaysNewline = true;
                } else {
                    this.printComma();
                }
                if (i > 0) {
                    if (alwaysNewline || this.alwaysNewlineScope || this.goodTimeForANewLine()) {
                        this.out += "\n";
                        this.writeIndent();
                        this.resetLine();
                    } else {
                        this.estimatedLineLength += 1;
                        this.out += " ";
                    }
                }
                if (typeof prop.key !== "symbol") {
                    const key = prop.key;
                    if (isLatin1(key) && isAsciiIdentifier(key)) {
                        this.addForNewLine(key.length + 2);
                        this.out += `${this.c("<r>")}"${key}"${this.c("<d>")}:${this.c("<r>")} `;
                    } else if (!isLatin1(key)) {
                        this.addForNewLine(key.length + 2);
                        if (this.colors) this.out += this.c("<r><green>");
                        this.out += `"${toWellFormed(key)}"${this.c("<r><d>")}:${this.c("<r>")} `;
                    } else {
                        this.addForNewLine(key.length + 2);
                        this.out += `${this.c("<r><green>")}${jsonQuoteLatin1(key)}${this.c("<r><d>")}:${this.c("<r>")} `;
                    }
                } else {
                    this.addForNewLine(1 + "[Symbol()]:".length + prop.name.length);
                    this.out += `${this.c("<r><d>")}[${this.c("<r><blue>")}Symbol(${prop.name})${this.c("<r><d>")}]:${this.c("<r>")} `;
                }
                if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r><green>");
                this.format(tag, propValue);
                if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r>");
                i += 1;
            }
        } finally {
            this.alwaysNewlineScope = prevAlwaysNewlineScope;
            this.quoteStrings = prevQuoteStrings;
        }
        if (i === 0) {
            const name = getClassName(value);
            this.out += name !== "Object" ? `${name} {}` : "{}";
            return;
        }
        this.printComma();
        if (alwaysNewline) {
            this.indent = Math.max(0, this.indent - 1);
            this.out += "\n";
            this.writeIndent();
            this.out += "}";
            this.estimatedLineLength += 1;
        } else {
            this.estimatedLineLength += 2;
            this.out += " }";
        }
        if (this.indent === 0) this.out += "\n";
    }

    /** Bun `PropertyIterator::handle_first_property`. */
    private handleFirstProperty(value: Dynamic): void {
        if (typeof value !== "function") {
            let name = getNameProperty(value);
            if (name !== "" && name !== "Object") {
                this.out += `${name} `;
            } else {
                name = getNameProperty(Object.getPrototypeOf(value));
                if (name !== "" && name !== "Object") this.out += `${name} `;
            }
        }
        this.estimatedLineLength = this.indent * 2 + 1;
        if (this.indent === 0) this.out += "\n";
        const className = getClassName(value);
        if (className !== "" && className !== "Object") this.out += `${className} `;
        this.out += "{\n";
        this.indent += 1;
        this.writeIndent();
    }

    private printTypedArray(value: Dynamic, cell: Cell): void {
        const name = typedArrayName(value) ?? "Uint8Array";
        const bytes = byteView(value);
        if (this.indent === 0 && bytes.length > 0) this.out += "\n";
        if (cell === "Uint8Array" && getClassName(value) === "Buffer") {
            if (bytes.length === 0 && this.indent === 0) this.out += "\n";
            this.out += "{\n";
            this.indent += 1;
            this.writeIndent();
            this.out += '"data": [';
            this.indent += 1;
            for (const byte of bytes) {
                this.out += "\n";
                this.writeIndent();
                this.out += `${byte},`;
            }
            this.indent = Math.max(0, this.indent - 1);
            if (bytes.length > 0) {
                this.out += "\n";
                this.writeIndent();
                this.out += "],\n";
            } else {
                this.out += "],\n";
            }
            this.writeIndent();
            this.out += '"type": "Buffer",\n';
            this.indent = Math.max(0, this.indent - 1);
            this.writeIndent();
            this.out += "}";
            if (this.indent === 0) this.out += "\n";
            return;
        }
        this.out += `${name} [`;
        if (bytes.length > 0) {
            const elements: ArrayLike<unknown> =
                name === "ArrayBuffer" || name === "DataView" || name === "Uint8ClampedArray" || name === "Uint8Array"
                    ? bytes
                    : (value as ArrayLike<unknown>);
            this.indent += 1;
            for (let i = 0; i < elements.length; i++) {
                this.out += "\n";
                this.writeIndent();
                this.out += `${typedElement(name, elements[i])},`;
            }
            this.indent = Math.max(0, this.indent - 1);
            this.out += "\n";
            this.writeIndent();
            this.out += "]";
            if (this.indent === 0) this.out += "\n";
        } else {
            this.out += "]";
        }
    }
}

function isPrimitiveTag(tag: Tag): boolean {
    return (
        tag === "String" ||
        tag === "Undefined" ||
        tag === "Double" ||
        tag === "Integer" ||
        tag === "Null" ||
        tag === "Boolean" ||
        tag === "Symbol" ||
        tag === "BigInt"
    );
}

function isStringLike(cell: Cell): boolean {
    return cell === "String" || cell === "StringObject";
}

function toUint32(value: unknown): number {
    return Number(value) >>> 0;
}

/** Lone surrogates as U+FFFD, as Bun's UTF-16 → UTF-8 output writes them. */
function toWellFormed(text: string): string {
    const wellFormed: Dynamic = (String.prototype as Dynamic).toWellFormed;
    if (typeof wellFormed === "function") return wellFormed.call(text);
    return text.replace(/[\ud800-\udbff](?![\udc00-\udfff])|(?<![\ud800-\udbff])[\udc00-\udfff]/g, "\ufffd");
}

/** JSC `JSONStringify(value, indent)`: the text, or empty when the value has no JSON form. */
function jsonStringify(value: unknown, indent: number): string {
    const text = JSON.stringify(value, null, indent);
    return text === undefined ? "" : text;
}

/**
 * Bun's `JestPrettyFormat`: what diffs (`DiffFormatter`) and snapshots print for `value`.
 * Containers print one entry per line with trailing commas, keys sorted and quoted; a value
 * printed alone keeps the newlines Bun writes around top-level containers.
 */
export function prettyFormat(value: unknown, options: PrettyFormatOptions = {}): string {
    const formatter = new PrettyFormatter(options.colors === true);
    formatter.quoteStrings = options.quoteStrings === true;
    formatter.format(prettyTag(value), value);
    return formatter.out;
}

// ───────────────────────────── console formatter ─────────────────────────────

/** `util.inspect.custom`: an object's own printer for the console formatter. */
const INSPECT_CUSTOM = Symbol.for("nodejs.util.inspect.custom");

/** Bun's console `Tag`. */
type ConsoleTag =
    | "StringPossiblyFormatted"
    | "String"
    | "Undefined"
    | "Double"
    | "Integer"
    | "Null"
    | "Boolean"
    | "Array"
    | "Object"
    | "Function"
    | "Class"
    | "Error"
    | "TypedArray"
    | "Map"
    | "MapIterator"
    | "SetIterator"
    | "Set"
    | "BigInt"
    | "Symbol"
    | "CustomFormattedObject"
    | "GlobalObject"
    | "Private"
    | "Promise"
    | "JSON"
    | "ToJSON"
    | "NativeCode"
    | "JSX"
    | "Event"
    | "GetterSetter"
    | "CustomGetterSetter"
    | "Proxy"
    | "RevokedProxy";

interface ConsoleTagResult {
    tag: ConsoleTag;
    cell: Cell;
    /** The `inspect.custom` function of a `CustomFormattedObject`. */
    custom?: Dynamic;
}

/** A JS accessor property as JSC hands it to the console formatter (its `GetterSetter` cell). */
class GetterSetter {
    constructor(
        readonly hasGetter: boolean,
        readonly hasSetter: boolean,
    ) {}
}

interface ConsoleTagOptions {
    /** `TagOptions::HIDE_GLOBAL`: the global object prints as `[Global Object]`. */
    hideGlobal: boolean;
    /** `TagOptions::DISABLE_INSPECT_CUSTOM`. */
    disableInspectCustom: boolean;
}

const NO_TAG_OPTIONS: ConsoleTagOptions = { hideGlobal: false, disableInspectCustom: false };

const REACT_TRANSITIONAL_ELEMENT = Symbol.for("react.transitional.element");

/** Bun's console `Tag::get_advanced`. */
function consoleTag(value: unknown, opts: ConsoleTagOptions): ConsoleTagResult {
    if (value === undefined) return { tag: "Undefined", cell: "None" };
    if (value === null) return { tag: "Null", cell: "None" };
    switch (typeof value) {
        case "number":
            return { tag: isInt32(value) ? "Integer" : "Double", cell: "None" };
        case "boolean":
            return { tag: "Boolean", cell: "None" };
        case "string":
            return { tag: "String", cell: "String" };
        case "symbol":
            return { tag: "Symbol", cell: "Symbol" };
        case "bigint":
            return { tag: "BigInt", cell: "BigInt" };
    }
    if (value instanceof GetterSetter) return { tag: "GetterSetter", cell: "GetterSetter" };
    const obj = value as Dynamic;
    if (isMockFunction(obj)) return { tag: "Class", cell: "Mock" };
    const proxy = isProxy(obj);
    if (!proxy && !opts.disableInspectCustom) {
        let custom: unknown;
        try {
            custom = obj[INSPECT_CUSTOM];
        } catch {
            return { tag: "RevokedProxy", cell: "None" };
        }
        if (typeof custom === "function") return { tag: "CustomFormattedObject", cell: "Object", custom };
    }
    if (isAsymmetricMatcher(obj) || isBunPrivate(obj) || isDomWrapper(obj)) return { tag: "Private", cell: "DOMWrapper" };
    if (proxy) return { tag: "Proxy", cell: "Proxy" };
    if (typeof obj === "function") return { tag: isClass(obj) ? "Class" : "Function", cell: "Function" };
    if (obj === globalThis) return opts.hideGlobal ? { tag: "GlobalObject", cell: "Object" } : { tag: "Object", cell: "Object" };
    let typeofSymbol: unknown;
    try {
        const desc = Object.getOwnPropertyDescriptor(obj, "$$typeof");
        typeofSymbol = desc === undefined ? undefined : "value" in desc ? desc.value : desc.get?.call(obj);
    } catch {
        typeofSymbol = undefined;
    }
    if (typeofSymbol === REACT_ELEMENT || typeofSymbol === REACT_TRANSITIONAL_ELEMENT || typeofSymbol === REACT_FRAGMENT) {
        return { tag: "JSX", cell: "Object" };
    }
    if (isErrorInstance(obj)) return { tag: "Error", cell: "Object" };
    if (isNumberObject(obj)) return { tag: "Double", cell: "Object" };
    if (Array.isArray(obj)) return { tag: "Array", cell: "Array" };
    if (isArgumentsObject(obj)) return { tag: "Array", cell: "Object" };
    if (isStringObject(obj)) return { tag: "String", cell: "StringObject" };
    if (isRegExp(obj)) return { tag: "String", cell: "RegExp" };
    if (isBooleanObject(obj)) return { tag: "Boolean", cell: "Object" };
    if (isMap(obj)) return { tag: "Map", cell: "Map" };
    if (isWeakMap(obj)) return { tag: "Map", cell: "WeakMap" };
    if (isMapIterator(obj)) return { tag: "MapIterator", cell: "Object" };
    if (isSetIterator(obj)) return { tag: "SetIterator", cell: "Object" };
    if (isSet(obj)) return { tag: "Set", cell: "Set" };
    if (isWeakSet(obj)) return { tag: "Set", cell: "WeakSet" };
    if (isDate(obj)) return { tag: "JSON", cell: "Date" };
    if (isPromise(obj)) return { tag: "Promise", cell: "Object" };
    const typed = typedArrayName(obj);
    if (typed !== undefined) return { tag: "TypedArray", cell: typed === "Uint8Array" ? "Uint8Array" : "TypedArray" };
    if (isEvent(obj)) return { tag: "Event", cell: "Event" };
    if (isGeneratorObject(obj)) return { tag: "JSON", cell: "Object" };
    return { tag: "Object", cell: "Object" };
}

/** Whether a property key is an array index (JSC keeps those out of the structure). */
function isIndexKey(key: string | symbol): boolean {
    return typeof key === "string" && /^(?:0|[1-9]\d*)$/.test(key) && Number(key) < 4294967295;
}

/**
 * JSC `canPerformFastPropertyEnumerationForIterationBun` for an ordinary object: no indexed
 * properties and no accessors.
 */
function fastEnumerable(obj: Dynamic): boolean {
    if (isProxy(obj)) return false;
    for (const key of Reflect.ownKeys(obj)) {
        if (isIndexKey(key)) return false;
        const desc = Object.getOwnPropertyDescriptor(obj, key);
        if (desc !== undefined && ("get" in desc || "set" in desc)) return false;
    }
    return true;
}

/** The descriptor `obj[key]` resolves to, searching the prototype chain. */
function findDescriptor(obj: Dynamic, key: string | symbol): PropertyDescriptor | undefined {
    let holder: Dynamic = obj;
    for (let hops = 0; holder !== null && holder !== undefined && hops < 1000; hops++) {
        const desc = Object.getOwnPropertyDescriptor(holder, key);
        if (desc !== undefined) return desc;
        holder = Object.getPrototypeOf(holder);
    }
    return undefined;
}

/** The value JSC reads for a property: a JS accessor's `GetterSetter`, a native accessor's result. */
function propertyValue(receiver: Dynamic, desc: PropertyDescriptor): unknown {
    if (!("get" in desc || "set" in desc)) return desc.value;
    const getter = desc.get;
    if (getter !== undefined && isNativeSource(sourceOf(getter))) {
        try {
            return getter.call(receiver);
        } catch {
            return undefined;
        }
    }
    return new GetterSetter(getter !== undefined, desc.set !== undefined);
}

interface ConsoleProperty {
    key: string | symbol;
    value: unknown;
}

const ObjectPrototype = Object.prototype;
const FunctionPrototype = Function.prototype;

/**
 * The members of WebCore's `Event.prototype` in the order Bun's walk meets them (attributes,
 * operations, constants); an `Event`'s only own property is `isTrusted`.
 */
const EVENT_MEMBERS = [
    "type",
    "target",
    "currentTarget",
    "eventPhase",
    "cancelBubble",
    "bubbles",
    "cancelable",
    "defaultPrevented",
    "composed",
    "timeStamp",
    "srcElement",
    "returnValue",
    "composedPath",
    "stopPropagation",
    "stopImmediatePropagation",
    "preventDefault",
    "initEvent",
    "NONE",
    "CAPTURING_PHASE",
    "AT_TARGET",
    "BUBBLING_PHASE",
];

/**
 * JSC `JSValue::forEachProperty` as Bun's console formatter walks it: the own properties
 * (enumerable or not) in order, then — while a level yields anything, or always when the object
 * is not a plain fast-enumerable one — the properties of up to five prototypes before
 * `Object.prototype`/`Function.prototype`, each name once; `constructor`, `__proto__` and
 * `Symbol.toStringTag` are skipped.
 */
function consoleProperties(value: Dynamic): ConsoleProperty[] {
    if (isDomWrapper(value)) return [];
    if (isEvent(value)) {
        const out: ConsoleProperty[] = [{ key: "isTrusted", value: value.isTrusted }];
        for (const key of EVENT_MEMBERS) out.push({ key, value: value[key] });
        return out;
    }
    const out: ConsoleProperty[] = [];
    const visited = new Set<string | symbol>();
    let level: Dynamic = value;
    let prototypeCount = 0;
    let fast = fastEnumerable(value);
    if (fast && Reflect.ownKeys(value).length === 0) {
        fast = false;
        const proto = Object.getPrototypeOf(value);
        if (proto !== null && proto !== undefined) {
            level = proto;
            // `Object.prototype`/`Function.prototype` hold lazily reified built-ins: not fast,
            // and the slow walk stops before them.
            fast = proto !== ObjectPrototype && proto !== FunctionPrototype && fastEnumerable(proto);
            prototypeCount = 1;
        }
    }
    while (fast) {
        let anyHits = false;
        for (const key of Reflect.ownKeys(level)) {
            if (key === "constructor" || key === "__proto__" || key === Symbol.toStringTag) continue;
            if (level !== value && key === "__esModule") continue;
            if (visited.has(key)) continue;
            visited.add(key);
            const desc = Object.getOwnPropertyDescriptor(level, key);
            if (desc === undefined) continue;
            anyHits = true;
            out.push({ key, value: propertyValue(level === value ? value : level, desc) });
        }
        if (!anyHits || prototypeCount++ >= 5) return out;
        const proto = Object.getPrototypeOf(level);
        if (proto === null || proto === undefined || proto === ObjectPrototype || proto === FunctionPrototype) return out;
        level = proto;
        fast = fastEnumerable(proto);
    }
    let iterating: Dynamic = level;
    while (
        iterating !== null &&
        iterating !== undefined &&
        iterating !== ObjectPrototype &&
        iterating !== FunctionPrototype &&
        prototypeCount++ < 5
    ) {
        const keys = Reflect.ownKeys(iterating);
        const indexed = keys.filter(isIndexKey).sort((a, b) => Number(a) - Number(b));
        const named = keys.filter((key) => typeof key === "string" && !isIndexKey(key));
        const symbols = keys.filter((key) => typeof key === "symbol");
        for (const key of [...indexed, ...named, ...symbols]) {
            if (key === "constructor") continue;
            const desc = findDescriptor(value, key);
            if (desc === undefined) continue;
            if (!desc.enumerable && (key === "__proto__" || key === Symbol.toStringTag || key === "__esModule")) continue;
            if (visited.has(key)) continue;
            visited.add(key);
            out.push({ key, value: propertyValue(value, desc) });
        }
        if (typeof iterating === "function" || iterating === globalThis) break;
        iterating = Object.getPrototypeOf(iterating);
    }
    return out;
}

/** JSC `forEachPropertyNonIndexed`: an array's own non-index properties other than `length`. */
function nonIndexedProperties(value: Dynamic): ConsoleProperty[] {
    const out: ConsoleProperty[] = [];
    for (const key of Reflect.ownKeys(value)) {
        if (key === "constructor" || key === "length" || isIndexKey(key)) continue;
        const desc = Object.getOwnPropertyDescriptor(value, key);
        if (desc === undefined) continue;
        if (!desc.enumerable && (key === "__proto__" || key === Symbol.toStringTag || key === "__esModule")) continue;
        out.push({ key, value: propertyValue(value, desc) });
    }
    return out;
}

/** Bun `JSValue::getName`: a function's display name, else `Symbol.toStringTag`. */
function getName(value: unknown): string {
    if (value === null || (typeof value !== "object" && typeof value !== "function")) return "";
    if (typeof value === "function") {
        const name = displayName(value);
        if (name !== "") return name;
    }
    const tag = stringTag(value);
    return tag;
}

/** Bun's console `get_object_name`: the class name unless `Object`; `[Object: null prototype]`. */
function getObjectName(value: Dynamic): string | undefined {
    const name = getClassName(value);
    if (name !== "Object") return name;
    if (Object.getPrototypeOf(value) === null) return "[Object: null prototype]";
    return undefined;
}

/** Options of `inspect`. */
export interface InspectOptions {
    /** ANSI colours. */
    colors?: boolean;
    /** Quote strings, the top-level value included (`Bun.inspect` and matcher messages do). */
    quoteStrings?: boolean;
    /** Depth below which objects print as `[Object ...]` (Bun's default 8). */
    depth?: number;
    /** Sort object keys (`sorted`). */
    sorted?: boolean;
    /** Everything on one line (`compact`/`singleLine`). */
    singleLine?: boolean;
}

class ConsoleFormatter implements MatcherPrinter, WebFormatter {
    out = "";
    indent = 0;
    depth = 0;
    maxDepth = 8;
    /** `max_depth` before an error property dump narrowed it. */
    outerMaxDepth: number | undefined;
    quoteStrings = false;
    quoteKeys = false;
    estimatedLineLength = 0;
    alwaysNewlineScope = false;
    singleLine = false;
    orderedProperties = false;
    disableInspectCustom = false;
    formatBufferAsText = false;
    private customFunction: Dynamic;
    private readonly visited: unknown[] = [];

    constructor(readonly colors: boolean) {}

    private c(template: string): string {
        return prettyFmt(template, this.colors);
    }

    goodTimeForANewLine(): boolean {
        if (this.estimatedLineLength > 80) {
            this.resetLine();
            return true;
        }
        return false;
    }

    resetLine(): void {
        this.estimatedLineLength = this.indent * 2;
    }

    addForNewLine(len: number): void {
        this.estimatedLineLength += len;
    }

    writeIndent(): void {
        this.out += "  ".repeat(this.indent);
    }

    printComma(): void {
        this.out += this.c("<r><d>,<r>");
        this.estimatedLineLength += 1;
    }

    private space(): void {
        this.estimatedLineLength += 1;
        this.out += " ";
    }

    private tagOpts(): ConsoleTagOptions {
        return { hideGlobal: true, disableInspectCustom: this.disableInspectCustom };
    }

    private errorChainMaxDepth(): number {
        return this.outerMaxDepth ?? this.maxDepth;
    }

    format(result: ConsoleTagResult, value: unknown): void {
        if (result.tag === "CustomFormattedObject") this.customFunction = result.custom;
        this.printAs(result.tag, value, result.cell);
    }

    printAs(tag: ConsoleTag, value: unknown, cell: Cell): void {
        const circular =
            tag === "Function" ||
            tag === "Array" ||
            tag === "Object" ||
            tag === "Map" ||
            tag === "Set" ||
            tag === "Class" ||
            tag === "Event" ||
            tag === "JSX";
        let marked = false;
        if (circular) {
            if (this.visited.includes(value)) {
                this.out += this.c("<r><cyan>[Circular]<r>");
                return;
            }
            this.visited.push(value);
            marked = true;
        }
        const unmark = () => {
            if (!marked) return;
            marked = false;
            const at = this.visited.lastIndexOf(value);
            if (at >= 0) this.visited.splice(at, 1);
        };
        try {
            this.printTag(tag, value as Dynamic, cell, unmark);
        } finally {
            unmark();
        }
    }

    private printTag(tag: ConsoleTag, value: Dynamic, cell: Cell, unmark: () => void): void {
        switch (tag) {
            case "StringPossiblyFormatted":
            case "String":
                return this.printString(value, cell);
            case "Integer": {
                const text = String(value);
                this.addForNewLine(text.length);
                this.out += this.c("<r><yellow>") + text + this.c("<r>");
                return;
            }
            case "BigInt": {
                const text = String(value);
                this.addForNewLine(text.length);
                this.out += `${this.c("<r><yellow>")}${text}n${this.c("<r>")}`;
                return;
            }
            case "Double":
                return this.printDouble(value);
            case "Undefined":
                this.addForNewLine(9);
                this.out += `${this.c("<r><d>")}undefined${this.c("<r>")}`;
                return;
            case "Null":
                this.addForNewLine(4);
                this.out += `${this.c("<r><yellow>")}null${this.c("<r>")}`;
                return;
            case "CustomFormattedObject":
                return this.printCustomFormattedObject(value);
            case "Symbol": {
                const description = (value as symbol).description ?? "";
                this.addForNewLine("Symbol".length);
                if (description !== "") {
                    this.addForNewLine(description.length + 2);
                    this.out += `${this.c("<r><blue>")}Symbol(${description})${this.c("<r>")}`;
                } else {
                    this.out += `${this.c("<r><blue>")}Symbol()${this.c("<r>")}`;
                }
                return;
            }
            case "Error":
                return this.printError(value);
            case "Class":
                return this.printClass(value);
            case "Function":
                return this.printFunction(value);
            case "GetterSetter":
            case "CustomGetterSetter": {
                const gs = value as GetterSetter;
                const label = gs.hasGetter && gs.hasSetter ? "[Getter/Setter]" : gs.hasGetter ? "[Getter]" : gs.hasSetter ? "[Setter]" : "";
                if (label !== "") this.out += this.c("<cyan>") + label + this.c("<r>");
                return;
            }
            case "Array":
                return this.printArray(value, cell);
            case "Private":
                return this.printPrivate(value, cell, unmark);
            case "NativeCode":
                this.addForNewLine("[native code]".length);
                this.out += "[native code]";
                return;
            case "Promise":
                return this.printPromise(value);
            case "Boolean":
                return this.printBoolean(value);
            case "GlobalObject":
                this.addForNewLine("[Global Object]".length);
                this.out += this.c("<cyan>[Global Object]<r>");
                return;
            case "Map":
                return this.printMap(value, cell);
            case "MapIterator":
                return this.printMapIterator(value, "MapIterator");
            case "SetIterator":
                return this.printMapIterator(value, "SetIterator");
            case "Set":
                return this.printSet(value, cell);
            case "ToJSON":
                return this.printToJson(value);
            case "JSON":
                return this.printJson(value, cell);
            case "Event":
                return this.printEvent(value, unmark);
            case "JSX":
                return this.printJsx(value);
            case "Object":
                return this.printObject(value, cell);
            case "TypedArray":
                return this.printTypedArray(value, cell);
            case "RevokedProxy":
                this.addForNewLine("<Revoked Proxy>".length);
                this.out += `${this.c("<r><cyan>")}<Revoked Proxy>${this.c("<r>")}`;
                return;
            case "Proxy":
                return this.printProxy(value);
        }
    }

    /**
     * `print_proxy` prints the proxy's target. JavaScript cannot reach the target of a proxy, so
     * the proxy is printed as the kind of object it presents (without running `inspect.custom`).
     */
    private printProxy(value: Dynamic): void {
        if (typeof value === "function") {
            this.printAs("Function", value, "Function");
            return;
        }
        const tag = Array.isArray(value) ? "Array" : "Object";
        this.printAs(tag, value, tag === "Array" ? "Array" : "Object");
    }

    private printString(value: Dynamic, cell: Cell): void {
        const str = cell === "StringObject" ? String(value.valueOf()) : String(value);
        this.addForNewLine(str.length);
        if (this.quoteStrings && cell !== "RegExp") {
            if (str.length === 0) {
                this.out += '""';
                return;
            }
            if (this.colors) this.out += this.c("<r><green>");
            // A 16-bit string goes through `JSON.stringify`; a Latin-1 one through Bun's writer.
            this.out += isLatin1(str) ? jsonQuoteLatin1(str) : jsonStringify(str, this.indent);
            if (this.colors) this.out += this.c("<r>");
            return;
        }
        if (cell === "StringObject") {
            if (this.colors) this.out += this.c("<r><green>");
            this.out += `[String: ${isLatin1(str) ? jsonQuoteLatin1(str) : jsonStringify(str, this.indent)}]`;
            if (this.colors) this.out += this.c("<r>");
            return;
        }
        if (cell === "RegExp" && this.colors) this.out += this.c("<r><red>");
        this.out += toWellFormed(str);
        if (cell === "RegExp" && this.colors) this.out += this.c("<r>");
    }

    private printDouble(value: Dynamic): void {
        if (typeof value === "object") {
            const name = getClassName(value);
            const text = String(value.valueOf());
            if (name !== "Number") {
                this.addForNewLine(name.length + text.length + "[Number ():]".length);
                this.out += `${this.c("<r><yellow>")}[Number (${name}): ${text}]${this.c("<r>")}`;
                return;
            }
            this.addForNewLine(name.length + text.length + 4);
            this.out += `${this.c("<r><yellow>")}[${name}: ${text}]${this.c("<r>")}`;
            return;
        }
        let text: string;
        if (value === Infinity) text = "Infinity";
        else if (value === -Infinity) text = "-Infinity";
        else if (Number.isNaN(value)) text = "NaN";
        else text = formatDouble(value);
        this.addForNewLine(text.length);
        this.out += this.c("<r><yellow>") + text + this.c("<r>");
    }

    private printBoolean(value: Dynamic): void {
        if (typeof value === "object") {
            const name = getClassName(value);
            const text = String(value.valueOf());
            if (name !== "Boolean") {
                this.addForNewLine(text.length + name.length + "[Boolean (): ]".length);
                this.out += `${this.c("<r><yellow>")}[Boolean (${name}): ${text}]${this.c("<r>")}`;
                return;
            }
            this.addForNewLine(text.length + "[Boolean: ]".length);
            this.out += `${this.c("<r><yellow>")}[Boolean: ${text}]${this.c("<r>")}`;
            return;
        }
        if (value) {
            this.addForNewLine(4);
            this.out += this.c("<r><yellow>true<r>");
        } else {
            this.addForNewLine(5);
            this.out += this.c("<r><yellow>false<r>");
        }
    }

    /** Calls `[util.inspect.custom](depth, options, inspect)` and prints what it returns. */
    private printCustomFormattedObject(value: Dynamic): void {
        const fn = this.customFunction;
        const colors = this.colors;
        const options = {
            depth: Math.max(this.maxDepth - this.depth, 0),
            colors,
            stylize: (text: string) => text,
        };
        const nested = (v: unknown, o?: Dynamic) => inspect(v, { colors: o?.colors ?? colors, quoteStrings: true });
        const result = fn.call(value, options.depth, options, nested);
        if (typeof result === "string") {
            this.out += result;
            return;
        }
        const tag = result === value ? consoleTag(result, { hideGlobal: false, disableInspectCustom: true }) : consoleTag(result, NO_TAG_OPTIONS);
        this.format(tag, result);
    }

    private printError(value: Dynamic): void {
        this.out += formatError(value, this.colors, {
            inspectProperty: (property: unknown) => this.errorProperty(property),
        });
    }

    /** Bun's `print_errorlike_object` for any thrown value: an error with its own properties and
     * nested errors, any other value after its message line. */
    thrown(value: Dynamic, options: { readonly hiddenRoot?: string; readonly githubWorkspace?: string }): string {
        return formatError(value, this.colors, {
            hiddenRoot: options.hiddenRoot,
            githubWorkspace: options.githubWorkspace,
            inspectProperty: (property: unknown) => this.errorProperty(property),
            dumpValue: (other: unknown) => inspect(other, { colors: this.colors }),
        });
    }

    /** An own property of an error, printed with Bun's error-property formatter settings. */
    private errorProperty(property: unknown): string {
        const saved = {
            out: this.out,
            depth: this.depth,
            maxDepth: this.maxDepth,
            outerMaxDepth: this.outerMaxDepth,
            quoteStrings: this.quoteStrings,
            disableInspectCustom: this.disableInspectCustom,
            formatBufferAsText: this.formatBufferAsText,
        };
        this.out = "";
        this.depth += 1;
        this.formatBufferAsText = true;
        this.outerMaxDepth = this.errorChainMaxDepth();
        this.maxDepth = this.depth;
        this.quoteStrings = true;
        this.disableInspectCustom = true;
        try {
            this.format(consoleTag(property, { hideGlobal: true, disableInspectCustom: true }), property);
            return this.out;
        } finally {
            this.out = saved.out;
            this.depth = saved.depth;
            this.maxDepth = saved.maxDepth;
            this.outerMaxDepth = saved.outerMaxDepth;
            this.quoteStrings = saved.quoteStrings;
            this.disableInspectCustom = saved.disableInspectCustom;
            this.formatBufferAsText = saved.formatBufferAsText;
        }
    }

    private printClass(value: Dynamic): void {
        // A mock's display name is its `mockName`, else its `Symbol.toStringTag` (`Mock`).
        const printable = isMockFunction(value) ? fnName(value) || stringTag(value) : getName(value);
        this.addForNewLine(printable.length);
        const proto = Object.getPrototypeOf(value);
        const protoIsClass = proto !== null && proto !== undefined && typeof proto === "function" && isClass(proto);
        const printableProto = protoIsClass ? getName(proto) : "";
        this.addForNewLine(printableProto.length);
        let text: string;
        if (printable === "") text = printableProto === "" ? "[class (anonymous)]" : `[class (anonymous) extends ${printableProto}]`;
        else text = printableProto === "" ? `[class ${printable}]` : `[class ${printable} extends ${printableProto}]`;
        this.out += this.c("<cyan>") + text + this.c("<r>");
    }

    private printFunction(value: Dynamic): void {
        const printable = getName(value);
        // "Function" | "AsyncFunction" | "GeneratorFunction" | "AsyncGeneratorFunction": the name of
        // the function's prototype (its `Symbol.toStringTag`).
        const kind = isProxy(value) ? "Function" : functionKind(value);
        const funcName = kind !== "Function" ? kind : getName(Object.getPrototypeOf(value));
        let text: string;
        if (printable === "" || funcName === printable) text = funcName === "" ? "[Function]" : `[${funcName}]`;
        else text = funcName === "" ? `[Function: ${printable}]` : `[${funcName}: ${printable}]`;
        this.out += this.c("<cyan>") + text + this.c("<r>");
    }

    private printPromise(value: Dynamic): void {
        if (!this.singleLine && this.goodTimeForANewLine()) {
            this.out += "\n";
            this.writeIndent();
        }
        this.out += "Promise { ";
        this.out += this.c("<r><cyan>");
        const status = promiseStatus(value);
        this.out += status === 0 ? "<pending>" : status === 1 ? "<resolved>" : "<rejected>";
        this.out += this.c("<r>");
        this.out += " }";
    }

    private printToJson(value: Dynamic): void {
        const toJSON = value.toJSON;
        if (toJSON !== undefined) {
            const result = toJSON.call(value);
            const prev = this.quoteKeys;
            this.quoteKeys = true;
            try {
                this.format(consoleTag(result, NO_TAG_OPTIONS), result);
            } finally {
                this.quoteKeys = prev;
            }
            return;
        }
        this.out += "{}";
    }

    private printJson(value: Dynamic, cell: Cell): void {
        const str = jsonStringify(value, this.indent);
        this.addForNewLine(str.length);
        if (cell === "Date") {
            let out = str.length <= 36 ? str : "";
            if (out === "null") out = "Invalid Date";
            else if (out.length > 2) out = out.slice(1, -1);
            this.out += this.c("<r><magenta>") + out + this.c("<r>");
            return;
        }
        this.out += str;
    }

    private depthExceededMarker(name: string): void {
        this.addForNewLine(name.length + 6);
        this.out += `${this.c("<r><cyan>")}[${name} ...]${this.c("<r>")}`;
    }

    private printArray(value: Dynamic, cell: Cell): void {
        const len = Number(value.length) >>> 0;
        if (len !== 0 && this.depth > this.maxDepth) {
            this.depthExceededMarker("Array");
            return;
        }
        const tagOpts = this.tagOpts();
        if (len === 0) {
            this.out += "[]";
            this.addForNewLine(2);
            return;
        }
        let wasGoodTime = this.alwaysNewlineScope || len > 10;
        const isArray = cell === "Array";
        this.indent += 1;
        this.depth += 1;
        const prevQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        try {
            let emptyStart: number | undefined;
            const present = (i: number) => Object.prototype.hasOwnProperty.call(value, i);
            {
                const element = value[0];
                const tag = consoleTag(element, tagOpts);
                wasGoodTime = wasGoodTime || !isPrimitiveConsoleTag(tag.tag) || this.goodTimeForANewLine();
                if (!this.singleLine && (this.orderedProperties || wasGoodTime)) {
                    this.resetLine();
                    this.out += "[\n";
                    this.writeIndent();
                    this.addForNewLine(1);
                } else {
                    this.out += "[ ";
                    this.addForNewLine(2);
                }
                if (!present(0)) {
                    emptyStart = 0;
                } else {
                    this.format(tag, element);
                    if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r>");
                }
            }
            let i = 1;
            let nonemptyCount = 1;
            const printEmpty = (count: number, empty: number) => {
                if (empty > 0) {
                    this.printComma();
                    if (!this.singleLine && (this.orderedProperties || this.goodTimeForANewLine())) {
                        wasGoodTime = true;
                        this.out += "\n";
                        this.writeIndent();
                    } else {
                        this.space();
                    }
                }
                if (count === 1) {
                    this.addForNewLine("empty item".length);
                    this.out += `${this.c("<r><d>")}empty item${this.c("<r>")}`;
                } else {
                    this.addForNewLine(String(count).length);
                    this.addForNewLine(" x empty items".length);
                    this.out += `${this.c("<r><d>")}${count} x empty items${this.c("<r>")}`;
                }
            };
            while (i < len) {
                if (!present(i)) {
                    if (emptyStart === undefined) emptyStart = i;
                    if (isArray) {
                        // Skip the whole run of holes at once.
                        let next = -1;
                        for (const key of Object.keys(value)) {
                            if (!isIndexKey(key)) continue;
                            const at = Number(key);
                            if (at > i && (next < 0 || at < next)) next = at;
                        }
                        if (next >= 0 && next < len) i = next;
                        else break;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if (nonemptyCount >= 100) {
                    this.printComma();
                    this.out += "\n";
                    this.estimatedLineLength = 0;
                    this.writeIndent();
                    this.addForNewLine("... N more items".length);
                    this.out += `${this.c("<r><d>")}... ${len - i} more items${this.c("<r>")}`;
                    break;
                }
                nonemptyCount += 1;
                if (emptyStart !== undefined) {
                    printEmpty(i - emptyStart, emptyStart);
                    emptyStart = undefined;
                }
                this.printComma();
                if (!this.singleLine && (this.orderedProperties || this.goodTimeForANewLine())) {
                    this.out += "\n";
                    wasGoodTime = true;
                    this.writeIndent();
                } else {
                    this.space();
                }
                const element = value[i];
                const tag = consoleTag(element, tagOpts);
                this.format(tag, element);
                if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r>");
                i += 1;
            }
            if (emptyStart !== undefined) printEmpty(len - emptyStart, emptyStart);
            if (isArray) {
                const alwaysNewline = !this.singleLine && (this.alwaysNewlineScope || this.goodTimeForANewLine());
                this.printProperties(nonIndexedProperties(value), value, i, alwaysNewline);
            }
        } finally {
            this.quoteStrings = prevQuoteStrings;
            this.indent = Math.max(0, this.indent - 1);
            this.depth = Math.max(0, this.depth - 1);
        }
        if (!this.singleLine && (this.orderedProperties || wasGoodTime || this.goodTimeForANewLine())) {
            this.resetLine();
            this.out += "\n";
            this.writeIndent();
            this.out += "]";
            this.resetLine();
            this.addForNewLine(1);
        } else {
            this.out += " ]";
            this.addForNewLine(2);
        }
    }

    /**
     * `PropertyIteratorCtx::for_each` over `properties` of `parent`, starting at count `start`
     * (arrays continue after their elements). Returns the final count and whether each property
     * went on its own line.
     */
    private printProperties(properties: ConsoleProperty[], parent: Dynamic, start: number, alwaysNewlineIn: boolean): [number, boolean] {
        let i = start;
        let alwaysNewline = alwaysNewlineIn;
        for (const { key, value } of properties) {
            const tag = consoleTag(value, this.tagOpts());
            if (i === 0) {
                if (typeof parent !== "function") {
                    const name = getObjectName(parent);
                    if (name !== undefined) this.out += `${name} `;
                }
                if (!this.singleLine) alwaysNewline = true;
                this.estimatedLineLength = this.indent * 2 + 1;
                this.indent += 1;
                this.depth += 1;
                if (this.singleLine) {
                    this.out += "{ ";
                } else {
                    this.out += "{\n";
                    this.writeIndent();
                }
            }
            if (i > 0) this.printComma();
            const before = i;
            i += 1;
            if (before > 0) {
                if (!this.singleLine && (alwaysNewline || this.alwaysNewlineScope || this.goodTimeForANewLine())) {
                    this.out += "\n";
                    this.writeIndent();
                    this.resetLine();
                } else {
                    this.space();
                }
            }
            this.writePropertyKey(key, isStringLike(tag.cell));
            this.format(tag, value);
            if (this.colors && isStringLike(tag.cell)) this.out += this.c("<r>");
        }
        return [i, alwaysNewline];
    }

    /** `PropertyIteratorCtx::write_property_key`. */
    private writePropertyKey(key: string | symbol, valueIsStringLike: boolean): void {
        if (typeof key === "symbol") {
            const name = key.description ?? "";
            this.addForNewLine(1 + "[Symbol()]:".length + name.length);
            this.out += `${this.c("<r><d>[<r><blue>")}Symbol(${name})${this.c("<r><d>]:<r> ")}`;
        } else if (!this.quoteKeys && isAsciiIdentifier(key)) {
            this.addForNewLine(key.length + 1);
            this.out += this.c("<r>") + key + this.c("<d>:<r> ");
        } else if (!isLatin1(key)) {
            this.addForNewLine(key.length + 2);
            if (this.colors) this.out += this.c("<r><green>");
            this.out += `"${toWellFormed(key)}${this.c('"<r><d>:<r> ')}`;
        } else {
            this.addForNewLine(key.length + 2);
            this.out += `${this.c("<r><green>")}${jsonQuoteLatin1(key)}${this.c("<r><d>:<r> ")}`;
        }
        if (valueIsStringLike && this.colors) this.out += this.c("<r><green>");
    }

    private printPrivate(value: Dynamic, cell: Cell, unmark: () => void): void {
        if (instanceOfGlobal(value, "Response")) return writeResponse(this, value);
        if (instanceOfGlobal(value, "Request")) return writeRequest(this, value);
        if (instanceOfGlobal(value, "Blob")) return writeBlob(this, value);
        if (instanceOfGlobal(value, "Headers")) {
            const toJSON = value.toJSON;
            if (toJSON !== undefined) {
                this.addForNewLine("Headers ".length);
                this.out += this.c("<r>Headers ");
                const result = toJSON.call(value);
                const prev = this.quoteKeys;
                this.quoteKeys = true;
                try {
                    this.printAs("Object", result, "Object");
                } finally {
                    this.quoteKeys = prev;
                }
                return;
            }
        }
        if (writeTimer(this, value)) return;
        if (printAsymmetricMatcher(this, value)) return;
        if (instanceOfGlobal(value, "FormData")) {
            const toJSON = value.toJSON;
            if (toJSON !== undefined) {
                const prev = this.quoteKeys;
                this.quoteKeys = true;
                try {
                    this.printAs("Object", toJSON.call(value), "Object");
                } finally {
                    this.quoteKeys = prev;
                }
                return;
            }
            this.printAs("Undefined", undefined, "None");
            return;
        }
        unmark();
        if (cell !== "DOMWrapper" && typeof value === "function") {
            this.printAs("Function", value, cell);
            return;
        }
        this.printAs("Object", value, cell === "DOMWrapper" ? "Event" : cell);
    }

    private printMap(value: Dynamic, cell: Cell): void {
        const size = cell === "WeakMap" ? undefined : value.size;
        const length = typeof size === "number" ? toInt32(size) : 0;
        const prevQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        try {
            const name = cell === "WeakMap" ? "WeakMap" : "Map";
            if (length === 0) {
                this.out += `${name} {}`;
                return;
            }
            if (this.depth > this.maxDepth) {
                this.depthExceededMarker(name);
                return;
            }
            this.out += this.singleLine ? `${name}(${length}) { ` : `${name}(${length}) {\n`;
            this.indent += 1;
            this.depth += 1;
            try {
                let count = 0;
                for (const [key, entry] of value.entries()) {
                    if (this.singleLine && count > 0) {
                        this.printComma();
                        this.out += " ";
                    }
                    if (!this.singleLine) this.writeIndent();
                    this.format(consoleTag(key, this.tagOpts()), key);
                    this.out += ": ";
                    this.format(consoleTag(entry, this.tagOpts()), entry);
                    count += 1;
                    if (!this.singleLine) {
                        this.printComma();
                        this.out += "\n";
                    }
                }
                if (this.singleLine && count > 0) this.out += " ";
            } finally {
                this.indent = Math.max(0, this.indent - 1);
                this.depth = Math.max(0, this.depth - 1);
            }
            if (!this.singleLine) this.writeIndent();
            this.out += "}";
        } finally {
            this.quoteStrings = prevQuoteStrings;
        }
    }

    private printMapIterator(value: Dynamic, label: "MapIterator" | "SetIterator"): void {
        if (this.depth > this.maxDepth) {
            this.depthExceededMarker(label);
            return;
        }
        const prevQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        try {
            this.out += `${label} { `;
            this.indent += 1;
            this.depth += 1;
            try {
                let count = 0;
                for (const entry of value) {
                    if (this.singleLine && count > 0) {
                        this.printComma();
                        this.out += " ";
                    }
                    if (!this.singleLine) {
                        this.out += "\n";
                        this.writeIndent();
                    }
                    this.format(consoleTag(entry, this.tagOpts()), entry);
                    count += 1;
                    if (!this.singleLine) this.printComma();
                }
                if (this.singleLine) {
                    if (count > 0 && label === "MapIterator") this.out += " ";
                } else if (count > 0) {
                    this.out += "\n";
                }
            } finally {
                this.indent = Math.max(0, this.indent - 1);
                this.depth = Math.max(0, this.depth - 1);
            }
            if (!this.singleLine) this.writeIndent();
            this.out += "}";
        } finally {
            this.quoteStrings = prevQuoteStrings;
        }
    }

    private printSet(value: Dynamic, cell: Cell): void {
        const size = cell === "WeakSet" ? undefined : value.size;
        const length = typeof size === "number" ? toInt32(size) : 0;
        const prevQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        try {
            const name = cell === "WeakSet" ? "WeakSet" : "Set";
            if (length === 0) {
                this.out += `${name} {}`;
                return;
            }
            if (this.depth > this.maxDepth) {
                this.depthExceededMarker(name);
                return;
            }
            this.out += this.singleLine ? `${name}(${length}) { ` : `${name}(${length}) {\n`;
            this.indent += 1;
            this.depth += 1;
            try {
                let first = true;
                for (const entry of value.values()) {
                    if (this.singleLine) {
                        if (!first) {
                            this.printComma();
                            this.out += " ";
                        }
                        first = false;
                    } else {
                        this.writeIndent();
                    }
                    this.format(consoleTag(entry, this.tagOpts()), entry);
                    if (!this.singleLine) {
                        this.printComma();
                        this.out += "\n";
                    }
                }
                if (this.singleLine && !first) this.out += " ";
            } finally {
                this.indent = Math.max(0, this.indent - 1);
                this.depth = Math.max(0, this.depth - 1);
            }
            if (!this.singleLine) this.writeIndent();
            this.out += "}";
        } finally {
            this.quoteStrings = prevQuoteStrings;
        }
    }

    private printEvent(value: Dynamic, unmark: () => void): void {
        const typeValue = value.type;
        const type = typeof typeValue === "string" ? typeValue : undefined;
        if (type !== "message" && type !== "error") {
            unmark();
            this.printAs("Object", value, "Event");
            return;
        }
        const name = type === "message" ? "MessageEvent" : "ErrorEvent";
        if (this.depth > this.maxDepth) {
            this.depthExceededMarker(name);
            return;
        }
        this.out += `${this.c("<r><cyan>")}${name}${this.c("<r>")} {\n`;
        this.indent += 1;
        this.depth += 1;
        const oldQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        try {
            this.writeIndent();
            this.out += `${this.c("<r>")}type: ${this.c("<green>")}"${type}"${this.c("<r>")}${this.c("<d>")},${this.c("<r>")}${this.singleLine ? " " : "\n"}`;
            const message = value.message;
            if (typeof message === "string") {
                if (!this.singleLine) this.writeIndent();
                this.out += `${this.c("<r><blue>")}message${this.c("<d>")}:${this.c("<r>")} `;
                this.format(consoleTag(message, this.tagOpts()), message);
                this.printComma();
                if (!this.singleLine) this.out += "\n";
            }
            if (type === "message") {
                if (!this.singleLine) this.writeIndent();
                this.out += `${this.c("<r><blue>")}data${this.c("<d>")}:${this.c("<r>")} `;
                const data = value.data;
                this.format(consoleTag(data, this.tagOpts()), data);
                this.printComma();
                if (!this.singleLine) this.out += "\n";
            } else {
                const error = value.error;
                if (error !== undefined) {
                    if (!this.singleLine) this.writeIndent();
                    this.out += `${this.c("<r><blue>")}error${this.c("<d>")}:${this.c("<r>")} `;
                    this.format(consoleTag(error, this.tagOpts()), error);
                    this.printComma();
                    if (!this.singleLine) this.out += "\n";
                }
            }
        } finally {
            this.quoteStrings = oldQuoteStrings;
            this.indent = Math.max(0, this.indent - 1);
            this.depth = Math.max(0, this.depth - 1);
        }
        if (!this.singleLine) this.writeIndent();
        this.out += "}";
    }

    private printJsx(value: Dynamic): void {
        const tagOpts = this.tagOpts();
        this.out += this.c("<r>");
        this.out += "<";
        let needsSpace: boolean;
        let tagName: string;
        let isTagKindPrimitive = false;
        const typeValue = value.type;
        if (typeValue !== undefined) {
            const typeTag = consoleTag(typeValue, tagOpts);
            if (typeTag.cell === "Symbol") {
                tagName = "";
            } else if (isStringLike(typeTag.cell)) {
                tagName = String(typeValue);
                isTagKindPrimitive = true;
            } else if ((typeof typeValue === "object" && typeValue !== null) || typeof typeValue === "function") {
                const name = getNameProperty(typeValue);
                tagName = name === "" ? "NoName" : name;
            } else {
                tagName = String(typeValue);
            }
            needsSpace = true;
        } else {
            tagName = "unknown";
            needsSpace = true;
        }
        this.out += this.c(isTagKindPrimitive ? "<green>" : "<cyan>");
        this.out += tagName;
        if (this.colors) this.out += this.c("<r>");

        const keyValue = value.key;
        if (keyValue !== undefined && keyValue !== null) {
            this.out += needsSpace ? " key=" : "key=";
            const old = this.quoteStrings;
            this.quoteStrings = true;
            try {
                this.format(consoleTag(keyValue, this.tagOpts()), keyValue);
            } finally {
                this.quoteStrings = old;
            }
            needsSpace = true;
        }

        const props = value.props;
        if (props !== undefined) {
            const prevQuoteStrings = this.quoteStrings;
            this.quoteStrings = true;
            try {
                if (props === null || (typeof props !== "object" && typeof props !== "function")) {
                    this.out += " />";
                    return;
                }
                const keys = Object.keys(props).filter((key) => key !== "");
                const hasChildren = "children" in props;
                const children = hasChildren ? props.children : undefined;
                if (keys.length > 0) {
                    this.indent += 1;
                    try {
                        const countWithoutChildren = keys.length - (hasChildren ? 1 : 0);
                        // `JSPropertyIterator::i` as the console printer reads it: the index of the
                        // current prop (the test runner's printer counts from one).
                        let propsI = -1;
                        for (const prop of keys) {
                            propsI += 1;
                            if (prop === "children") continue;
                            const propertyValue = props[prop];
                            const tag = consoleTag(propertyValue, tagOpts);
                            if (needsSpace) this.space();
                            needsSpace = false;
                            this.out += `${this.c("<r><blue>")}${prop.slice(0, 128)}${this.c("<d>")}=${this.c("<r>")}`;
                            if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r><green>");
                            this.format(tag, propertyValue);
                            if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r>");
                            if (!this.singleLine && propsI + 1 < countWithoutChildren && propsI > 3) {
                                this.out += "\n";
                                this.writeIndent();
                            } else if (propsI + 1 < countWithoutChildren) {
                                this.space();
                            }
                        }
                    } finally {
                        this.indent = Math.max(0, this.indent - 1);
                    }
                    if (hasChildren) {
                        const tag = consoleTag(children, NO_TAG_OPTIONS);
                        const printChildren = tag.tag === "String" || tag.tag === "JSX" || tag.tag === "Array";
                        if (printChildren && !this.singleLine) {
                            this.printJsxChildren(children, tag.tag, tagName, isTagKindPrimitive);
                            return;
                        }
                    }
                }
            } finally {
                this.quoteStrings = prevQuoteStrings;
            }
        }
        this.out += " />";
    }

    private printJsxChildren(children: Dynamic, tag: ConsoleTag, tagName: string, isTagKindPrimitive: boolean): void {
        printChildren: {
            if (tag === "String") {
                const text = String(children);
                if (text.length === 0) break printChildren;
                if (this.colors) this.out += this.c("<r>");
                this.out += ">";
                if (text.length < 128) {
                    this.out += text;
                } else {
                    this.indent += 1;
                    this.out += "\n";
                    this.writeIndent();
                    this.indent = Math.max(0, this.indent - 1);
                    this.out += `${text}\n`;
                    this.writeIndent();
                }
            } else if (tag === "JSX") {
                this.out += ">\n";
                this.indent += 1;
                this.writeIndent();
                try {
                    this.format(consoleTag(children, NO_TAG_OPTIONS), children);
                } finally {
                    this.indent = Math.max(0, this.indent - 1);
                }
                this.out += "\n";
                this.writeIndent();
            } else {
                const length = Number(children.length) >>> 0;
                if (length === 0) break printChildren;
                this.out += ">\n";
                this.indent += 1;
                this.writeIndent();
                const prev = this.quoteStrings;
                this.quoteStrings = false;
                try {
                    for (let j = 0; j < length; j++) {
                        const child = children[j];
                        this.format(consoleTag(child, this.tagOpts()), child);
                        if (j + 1 < length) {
                            this.out += "\n";
                            this.writeIndent();
                        }
                    }
                } finally {
                    this.quoteStrings = prev;
                    this.indent = Math.max(0, this.indent - 1);
                }
                this.out += "\n";
                this.writeIndent();
            }
            this.out += "</";
            this.out += this.c(isTagKindPrimitive ? "<r><green>" : "<r><cyan>");
            this.out += tagName;
            if (this.colors) this.out += this.c("<r>");
            this.out += ">";
        }
    }

    private printObject(value: Dynamic, cell: Cell): void {
        const prevQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        const prevAlwaysNewlineScope = this.alwaysNewlineScope;
        try {
            const alwaysNewline = !this.singleLine && (this.alwaysNewlineScope || this.goodTimeForANewLine());
            if (this.depth > this.maxDepth) {
                this.printObjectDepthExceeded(value);
                return;
            }
            let properties: ConsoleProperty[];
            if (cell === "Event" && isEvent(value)) {
                properties = consoleProperties(value);
            } else if (this.orderedProperties) {
                properties = orderedProperties(value).map((p) => ({ key: p.key, value: p.accessor ? new GetterSetter(true, false) : p.value }));
            } else {
                properties = consoleProperties(value);
            }
            const [count, iterAlwaysNewline] = this.printProperties(properties, value, 0, alwaysNewline);
            this.printObjectTail(value, cell, count, iterAlwaysNewline);
        } finally {
            this.alwaysNewlineScope = prevAlwaysNewlineScope;
            this.quoteStrings = prevQuoteStrings;
        }
    }

    private printObjectDepthExceeded(value: Dynamic): void {
        if (this.singleLine) {
            this.out += " ";
        } else if (this.alwaysNewlineScope || this.goodTimeForANewLine()) {
            this.out += "\n";
            this.writeIndent();
            this.resetLine();
        }
        let name = getName(value);
        if (name === "") name = "Object";
        this.out += `${this.c("<r><cyan>")}[${name} ...]${this.c("<r>")}`;
    }

    private printObjectTail(value: Dynamic, cell: Cell, count: number, iterAlwaysNewline: boolean): void {
        if (count === 0) {
            if (typeof value === "function") {
                this.printAs(isClass(value) ? "Class" : "Function", value, cell);
            } else {
                const name = getObjectName(value);
                if (name !== undefined) this.out += `${name} `;
                this.out += "{}";
            }
            return;
        }
        this.depth -= 1;
        if (iterAlwaysNewline) {
            this.indent = Math.max(0, this.indent - 1);
            this.printComma();
            this.out += "\n";
            this.writeIndent();
            this.out += "}";
            this.estimatedLineLength += 1;
        } else {
            this.estimatedLineLength += 2;
            this.out += " }";
        }
    }

    private printTypedArray(value: Dynamic, cell: Cell): void {
        const name = typedArrayName(value) ?? "Uint8Array";
        const bytes = byteView(value);
        if (this.formatBufferAsText && cell === "Uint8Array" && isValidUtf8(bytes)) {
            if (this.colors) this.out += this.c("<r><green>");
            this.out += JSON.stringify(new TextDecoder().decode(bytes));
            if (this.colors) this.out += this.c("<r>");
            return;
        }
        let label = name;
        if (cell === "Uint8Array" && instanceOfGlobal(value, "Buffer")) label = "Buffer";
        else if (name === "ArrayBuffer" && instanceOfGlobal(value, "SharedArrayBuffer")) label = "SharedArrayBuffer";
        const elements: ArrayLike<unknown> =
            name === "ArrayBuffer" || name === "DataView" || name === "Uint8ClampedArray" || name === "Uint8Array" ? bytes : (value as ArrayLike<unknown>);
        const len = name === "ArrayBuffer" || name === "DataView" ? bytes.length : elements.length;
        this.out += label;
        if (bytes.length === 0) {
            this.out += `(${len}) []`;
            return;
        }
        this.out += `(${len}) [ `;
        const suffix = name === "BigInt64Array" || name === "BigUint64Array" ? "n" : "";
        const max = 512;
        const shown = Math.min(elements.length, max + 1);
        for (let i = 0; i < shown; i++) {
            if (i > 0) {
                this.printComma();
                this.space();
            }
            this.out += this.c("<r><yellow>") + String(elements[i]) + suffix + this.c("<r>");
        }
        if (elements.length > max + 1) {
            this.out += `${this.c("<r><d>")}${suffix}, ... ${elements.length - max - 1} more${this.c("<r>")}`;
        }
        this.out += " ]";
    }
}

function isPrimitiveConsoleTag(tag: ConsoleTag): boolean {
    return (
        tag === "String" ||
        tag === "StringPossiblyFormatted" ||
        tag === "Undefined" ||
        tag === "Double" ||
        tag === "Integer" ||
        tag === "Null" ||
        tag === "Boolean" ||
        tag === "Symbol" ||
        tag === "BigInt"
    );
}

function isValidUtf8(bytes: Uint8Array): boolean {
    try {
        new TextDecoder("utf-8", { fatal: true }).decode(bytes);
        return true;
    } catch {
        return false;
    }
}

/**
 * A thrown value as Bun reports it outside a test callback's synchronous body (rejections,
 * uncaught errors, a file that fails to load): [`formatError`] with the error's own properties,
 * or the value itself for a non-error.
 */
export function formatThrown(
    value: unknown,
    colors: boolean,
    options: { readonly hiddenRoot?: string; readonly githubWorkspace?: string } = {},
): string {
    return new ConsoleFormatter(colors).thrown(value, options);
}

/**
 * Bun's console formatter for one value — what `Bun.inspect(value)` and `console.log` print and
 * what matcher messages show for received/expected values (`make_formatter`: quoted strings,
 * depth 8). Objects print one property per line, arrays inline until a line gets long, maps as
 * `Map(n) { key: value }`, errors as Bun's error report.
 */
export function inspect(value: unknown, options: InspectOptions = {}): string {
    const formatter = new ConsoleFormatter(options.colors === true);
    formatter.quoteStrings = options.quoteStrings === true;
    formatter.maxDepth = options.depth ?? 8;
    formatter.orderedProperties = options.sorted === true;
    formatter.singleLine = options.singleLine === true;
    formatter.format(consoleTag(value, NO_TAG_OPTIONS), value);
    return formatter.out;
}
