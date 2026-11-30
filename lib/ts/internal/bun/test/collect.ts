// internal:bun/test/collect — the collection phase of `bun test` (Bun's bun_test.rs,
// ScopeFunctions.rs, Collection.rs): the describe/test tree a file builds while it loads, the
// `test`/`describe` scope functions with their modifiers, and the lifecycle hooks.

import { inspect } from "internal:bun/inspect";
import { ObjectCreate, ObjectDefineProperty, ObjectGetOwnPropertyDescriptor } from "internal:primordials";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

export const MODE_NORMAL = 0;
export const MODE_SKIP = 1;
export const MODE_TODO = 2;
export const MODE_FAILING = 3;
export const MODE_FILTERED_OUT = 4;
/** Bun's `ScopeMode`. */
export type Mode = 0 | 1 | 2 | 3 | 4;

const MODE_TAGS = ["normal", "skip", "todo", "failing", "filtered_out"];

export const ONLY_NO = 0;
export const ONLY_CONTAINS = 1;
export const ONLY_YES = 2;
/** Bun's `Only`. */
export type Only = 0 | 1 | 2;

const CONCURRENT_INHERIT = 0;
const CONCURRENT_NO = 1;
const CONCURRENT_YES = 2;
type ConcurrentMode = 0 | 1 | 2;

/** Bun's `BaseScopeCfg`: what a modifier chain (`test.skip.concurrent`) sets on a scope. */
interface ScopeCfg {
    readonly concurrent: ConcurrentMode;
    readonly mode: Mode;
    readonly only: boolean;
}

const DEFAULT_CFG: ScopeCfg = { concurrent: CONCURRENT_INHERIT, mode: MODE_NORMAL, only: false };

/** `BaseScopeCfg::extend`: `undefined` when `other` sets something `cfg` already set. */
function extendCfg(cfg: ScopeCfg, other: Partial<ScopeCfg>): ScopeCfg | undefined {
    let { concurrent, mode, only } = cfg;
    if (other.concurrent !== undefined && other.concurrent !== CONCURRENT_INHERIT) {
        if (concurrent !== CONCURRENT_INHERIT) return undefined;
        concurrent = other.concurrent;
    }
    if (other.mode !== undefined && other.mode !== MODE_NORMAL) {
        if (mode !== MODE_NORMAL) return undefined;
        mode = other.mode;
    }
    if (other.only) {
        if (only) return undefined;
        only = true;
    }
    return { concurrent, mode, only };
}

/** Where an entry was added: preload hooks run for every file; execution-phase entries are
 * removed again when a sequence is retried. */
export type AddedIn = "preload" | "collection" | "execution";

/** Bun's `BaseScope`, shared by describe scopes and entries. */
abstract class BaseScope {
    parent: DescribeScope | undefined;
    name: string | undefined;
    concurrent: boolean;
    mode: Mode;
    only: Only;
    hasCallback: boolean;
    /** The line of the `describe`/`test` call; 0 unless the JUnit reporter asked for lines. */
    line = 0;

    constructor(cfg: ScopeCfg, name: string | undefined, parent: DescribeScope | undefined, hasCallback: boolean) {
        this.parent = parent;
        this.name = name;
        this.concurrent =
            cfg.concurrent === CONCURRENT_YES ? true : cfg.concurrent === CONCURRENT_NO ? false : (parent?.concurrent ?? false);
        this.mode = parent !== undefined && parent.mode !== MODE_NORMAL ? parent.mode : cfg.mode;
        this.only = cfg.only ? ONLY_YES : ONLY_NO;
        this.hasCallback = hasCallback;
    }

    /** `BaseScope::propagate`: marks the ancestors as containing `.only` / a callback. */
    propagate(hasCallback: boolean): void {
        this.hasCallback = hasCallback;
        const parent = this.parent;
        if (parent === undefined) return;
        if (this.only !== ONLY_NO) {
            for (let scope: DescribeScope | undefined = parent; scope !== undefined; scope = scope.parent) {
                if (scope.only === ONLY_CONTAINS) break;
                scope.only = ONLY_CONTAINS;
            }
        }
        if (this.hasCallback) {
            for (let scope: DescribeScope | undefined = parent; scope !== undefined; scope = scope.parent) {
                if (scope.hasCallback) break;
                scope.hasCallback = true;
            }
        }
    }
}

/** Options of one test or hook (Bun's `ExecutionEntryCfg`). */
export interface EntryCfg {
    /** Milliseconds; 0 is unlimited. */
    timeout: number;
    hasDone: boolean;
    retry: number;
    repeats: number;
}

/** A test or hook (Bun's `ExecutionEntry`). */
export class Entry extends BaseScope {
    callback: Dynamic;
    timeout: number;
    hasDone: boolean;
    added: AddedIn;
    retry: number;
    repeats: number;
    readonly isTest: boolean;

    constructor(
        name: string | undefined,
        callback: Dynamic,
        cfg: EntryCfg,
        parent: DescribeScope | undefined,
        scope: ScopeCfg,
        added: AddedIn,
        isTest: boolean,
    ) {
        super(scope, name, parent, callback !== undefined);
        this.timeout = cfg.timeout;
        this.hasDone = cfg.hasDone;
        this.added = added;
        this.retry = cfg.retry;
        this.repeats = cfg.repeats;
        this.isTest = isTest;
        this.callback =
            callback === undefined || this.mode === MODE_SKIP || (this.mode === MODE_TODO && !runner.runTodo)
                ? undefined
                : callback;
    }
}

/** A `describe` scope (Bun's `DescribeScope`). */
export class DescribeScope extends BaseScope {
    readonly entries: (DescribeScope | Entry)[] = [];
    readonly beforeAll: Entry[] = [];
    readonly beforeEach: Entry[] = [];
    readonly afterEach: Entry[] = [];
    readonly afterAll: Entry[] = [];
    /** The describe callback threw: none of its tests are scheduled. */
    failed = false;

    appendDescribe(name: string | undefined, cfg: ScopeCfg): DescribeScope {
        const child = new DescribeScope(cfg, name, this, false);
        child.propagate(false);
        this.entries.push(child);
        return child;
    }

    appendTest(name: string | undefined, callback: Dynamic, cfg: EntryCfg, scope: ScopeCfg, added: AddedIn): Entry {
        const entry = new Entry(name, callback, cfg, this, scope, added, true);
        entry.propagate(entry.callback !== undefined);
        this.entries.push(entry);
        return entry;
    }

    appendHook(tag: HookTag, callback: Dynamic, cfg: EntryCfg, added: AddedIn): Entry {
        const entry = new Entry(undefined, callback, cfg, this, DEFAULT_CFG, added, false);
        this[tag].push(entry);
        return entry;
    }
}

/** The four describe-level hook lists. */
export type HookTag = "beforeAll" | "beforeEach" | "afterEach" | "afterAll";

/** A describe callback waiting to run (Bun's `QueuedDescribe`). */
interface QueuedDescribe {
    callback: Dynamic;
    activeScope: DescribeScope;
    newScope: DescribeScope;
}

/** What the execution phase hands back for the hooks and runtime registrations it owns. */
export interface ExecutionHooks {
    /** `afterEach`/`afterAll`/`onTestFinished` called while a test runs; throws Bun's errors. */
    addRuntimeHook(tag: HookTag | "onTestFinished", callback: Dynamic, cfg: EntryCfg): void;
}

/** One test file being collected and run (Bun's `BunTest`). */
export class FileRun {
    phase: "collection" | "execution" | "done" = "collection";
    readonly root: DescribeScope;
    active: DescribeScope;
    readonly describeQueue: QueuedDescribe[] = [];
    readonly currentQueue: QueuedDescribe[] = [];
    execution: ExecutionHooks | undefined;

    constructor(
        readonly path: string,
        readonly defaultConcurrent: boolean,
        readonly first: boolean,
        readonly last: boolean,
    ) {
        const root = new DescribeScope(DEFAULT_CFG, undefined, runner.hookScope, false);
        root.only = runner.only ? ONLY_CONTAINS : ONLY_NO;
        this.root = root;
        this.active = root;
    }
}

/** Process-wide runner options and state (Bun's `TestRunner`). */
export const runner = {
    /** Whether `x2 test` is running (Bun's `Jest.runner`). */
    active: false,
    /** While preloads load: hooks go to `hookScope`, tests are refused. */
    inPreload: false,
    /** The hooks preloads registered; the parent of every file's root scope. */
    hookScope: new DescribeScope(DEFAULT_CFG, undefined, undefined, false),
    file: undefined as FileRun | undefined,
    /** `--only`. */
    only: false,
    /** `--todo`. */
    runTodo: false,
    /** `-t`/`--test-name-pattern`. */
    filter: undefined as RegExp | undefined,
    /** `--timeout` (default 5000). */
    defaultTimeout: 5000,
    /** `jest.setTimeout`/`setDefaultTimeout` for the current file; -1 when unset. */
    timeoutOverride: -1,
    /** `--retry`. */
    retry: 0,
    /** `--concurrent`. */
    concurrent: false,
    /** `--max-concurrency`. */
    maxConcurrency: 20,
    /** `--randomize`'s seed; tests within each file are shuffled when set. */
    randomizeSeed: undefined as number | undefined,
    /** Whether CI is detected (`.only` is refused). */
    ci: false,
    /** Whether registrations record their caller's line (the JUnit reporter's `line`). */
    captureLines: false,
    /** Root of x2's library sources when they load from disk (their frames are not callers). */
    hiddenRoot: undefined as string | undefined,
};

/** `capture_test_line_number`: the line of the user code calling a scope function. */
function callerLine(): number {
    if (!runner.captureLines) return 0;
    const stack = new Error().stack ?? "";
    for (const text of stack.split("\n")) {
        const match = /\(?([^()\s]+):(\d+):\d+\)?\s*$/.exec(text);
        if (match === null || !/^\s*at /.test(text)) continue;
        const file = match[1];
        if (file.startsWith("internal:") || file.startsWith("bun:") || file.startsWith("node:")) continue;
        if (runner.hiddenRoot !== undefined && file.startsWith(runner.hiddenRoot)) continue;
        return Number(match[2]);
    }
    return 0;
}

/** Bun's `Signature`: how a scope function or hook names itself in errors. */
type Signature = string;

function throwError(message: string): never {
    throw new Error(message);
}

/** `get_test_root` + `clone_active_strong`: the file the call registers into. */
function activeFile(signature: Signature): FileRun {
    if (!runner.active) {
        throwError(`Cannot use ${signature} outside of the test runner. Run "bun test" to run tests.`);
    }
    if (runner.inPreload) throwError(`Cannot use ${signature} during preload.`);
    const file = runner.file;
    if (file === undefined) throwError(`Cannot use ${signature} outside of a test file.`);
    return file;
}

/** `get_description`. */
function getDescription(description: Dynamic, signature: Signature): string {
    if (typeof description === "function") {
        const name = description.name;
        if (typeof name === "string" && name.length > 0) return name;
        if (isClass(description)) return typeof name === "string" ? name : "";
    }
    if (typeof description === "number" || typeof description === "string") return String(description);
    throwError(`${signature}() expects first argument to be a named class, named function, number, or string`);
}

function isClass(value: Dynamic): boolean {
    return typeof value === "function" && /^class[\s{]/.test(Function.prototype.toString.call(value));
}

function isNullish(value: Dynamic): boolean {
    return value === undefined || value === null;
}

interface ParsedArguments {
    description: string | undefined;
    callback: Dynamic;
    options: EntryCfg;
}

/** `parse_arguments`: `(description?, callback?, options?)` in any of Bun's accepted orders. */
function parseArguments(
    args: readonly Dynamic[],
    signature: Signature,
    callbackRequired: boolean,
    hook: boolean,
): ParsedArguments {
    const [a1, a2, a3] = args;
    let description: Dynamic;
    let callback: Dynamic;
    let options: Dynamic;
    if (!isNullish(a3)) {
        if (typeof a2 === "function") [description, callback, options] = [a1, a2, a3];
        else [description, callback, options] = [a1, a3, a2];
    } else if (!isNullish(a2)) {
        if (typeof a1 === "function" && typeof a2 !== "function") [callback, options] = [a1, a2];
        else [description, callback] = [a1, a2];
    } else if (!isNullish(a1)) {
        if (typeof a1 === "function") callback = a1;
        else description = a1;
    }

    let resultCallback: Dynamic;
    if (!callbackRequired && isNullish(callback)) {
        resultCallback = undefined;
    } else if (typeof callback === "function") {
        resultCallback = callback;
    } else {
        throwError(`${signature} expects a function as the ${hook ? "first" : "second"} argument`);
    }

    const parsed: EntryCfg = { timeout: 0, hasDone: false, retry: -1, repeats: 0 };
    let timeoutOption: number | undefined;
    if (typeof options === "number") {
        timeoutOption = options;
    } else if (typeof options === "function") {
        throwError(`${signature}() expects options to be a number or object, not a function`);
    } else if (options !== null && typeof options === "object") {
        if (options.timeout !== undefined) {
            if (typeof options.timeout !== "number") throwError(`${signature}() expects timeout to be a number`);
            timeoutOption = options.timeout;
        }
        if (options.retry !== undefined) {
            if (typeof options.retry !== "number") throwError(`${signature}() expects retry to be a number`);
            parsed.retry = toU32(options.retry);
        }
        if (options.repeats !== undefined) {
            if (typeof options.repeats !== "number") throwError(`${signature}() expects repeats to be a number`);
            if (parsed.retry > 0) throwError(`${signature}(): Cannot set both retry and repeats`);
            parsed.repeats = toU32(options.repeats);
        }
    } else if (!isNullish(options)) {
        throwError(`${signature}() expects a number, object, or undefined as the third argument`);
    }

    const resultDescription = isNullish(description) ? undefined : getDescription(description, signature);
    if (parsed.retry < 0) parsed.retry = runner.active ? runner.retry : 0;
    if (parsed.retry !== 0 && parsed.repeats !== 0) throwError(`${signature}(): Cannot set both retry and repeats`);

    if (timeoutOption !== undefined) parsed.timeout = toU32(timeoutOption);
    else if (runner.timeoutOverride >= 0) parsed.timeout = runner.timeoutOverride;
    else if (runner.active && runner.defaultTimeout !== 0) parsed.timeout = runner.defaultTimeout;
    return { description: resultDescription, callback: resultCallback, options: parsed };
}

/** Rust's saturating `f64 as u32`. */
function toU32(value: number): number {
    if (Number.isNaN(value) || value <= 0) return 0;
    if (value >= 4294967295) return 4294967295;
    return Math.trunc(value);
}

/** The JS-visible `length` of a callback. */
function callbackLength(callback: Dynamic): number {
    const length = callback?.length;
    return typeof length === "number" ? length : 0;
}

// ---------------------------------------------------------------------------------------
// Scope functions: `test`, `describe` and their modifier chains.
// ---------------------------------------------------------------------------------------

type ScopeKind = "test" | "describe";

/** The data behind one scope function (Bun's `ScopeFunctions`). */
interface ScopeData {
    readonly kind: ScopeKind;
    readonly cfg: ScopeCfg;
    /** The `.each(array)` table; `undefined` when not an each. */
    readonly each: Dynamic[] | undefined;
    /** Getter results, so `test.skip === test.skip` as in Bun. */
    readonly cache: Map<string, Dynamic>;
}

/** The key the scope-function proxies answer with their [`ScopeData`]; never an own property. */
const kScopeData = Symbol("bun:test.scopeData");

/** `impl Display for ScopeFunctions`. */
function describeSignature(data: ScopeData): string {
    let text: string = data.kind;
    if (data.cfg.concurrent === CONCURRENT_YES) text += ".concurrent";
    else if (data.cfg.concurrent === CONCURRENT_NO) text += ".serial";
    if (data.cfg.mode !== MODE_NORMAL) text += `.${MODE_TAGS[data.cfg.mode]}`;
    if (data.cfg.only) text += ".only";
    if (data.each !== undefined) text += ".each()";
    return text;
}

function dataOf(value: Dynamic): ScopeData {
    const data: ScopeData | undefined = typeof value === "function" ? value[kScopeData] : undefined;
    if (data === undefined) throwError("Expected callee to be ScopeFunctions");
    return data;
}

/** `ScopeFunctions.prototype`: the getters and methods every scope function inherits. */
const ScopeFunctionsPrototype: Dynamic = ObjectCreate(Function.prototype);
ObjectDefineProperty(ScopeFunctionsPrototype, Symbol.toStringTag, { value: "ScopeFunctions", configurable: true });

function defineGetter(name: string, cfg: Partial<ScopeCfg>): void {
    const getter = {
        get [name]() {
            const data = dataOf(this);
            const cached = data.cache.get(name);
            if (cached !== undefined) return cached;
            const value = genericExtend(data, cfg, `get .${name}`, name);
            data.cache.set(name, value);
            return value;
        },
    };
    const descriptor = ObjectGetOwnPropertyDescriptor(getter, name) as PropertyDescriptor;
    ObjectDefineProperty(ScopeFunctionsPrototype, name, { get: descriptor.get, enumerable: true, configurable: false });
}

function defineMethod(name: string, body: (this: Dynamic, ...args: Dynamic[]) => Dynamic, length: number): void {
    ObjectDefineProperty(body, "name", { value: name });
    ObjectDefineProperty(body, "length", { value: length });
    ObjectDefineProperty(ScopeFunctionsPrototype, name, { value: body, writable: true, enumerable: true, configurable: false });
}

/** `generic_extend`. */
function genericExtend(data: ScopeData, cfg: Partial<ScopeCfg>, what: string, fnName: string): Dynamic {
    if (cfg.mode === MODE_FAILING && data.kind === "describe") {
        throwError(`Cannot ${what} on ${describeSignature(data)}`);
    }
    if (cfg.only) errorInCi(".only");
    const extended = extendCfg(data.cfg, cfg);
    if (extended === undefined) throwError(`Cannot ${what} on ${describeSignature(data)}`);
    return createBound(data.kind, data.each, extended, fnName);
}

/** `generic_if`. */
function genericIf(
    data: ScopeData,
    args: readonly Dynamic[],
    cfg: Partial<ScopeCfg>,
    what: string,
    invert: boolean,
    fnName: string,
): Dynamic {
    if (args.length === 0) throwError("Expected condition to be a boolean");
    if (Boolean(args[0]) !== invert) return genericExtend(data, cfg, what, fnName);
    return createBound(data.kind, data.each, data.cfg, fnName);
}

function errorInCi(signature: string): void {
    if (runner.ci) {
        throwError(
            `${signature} is disabled in CI environments to prevent accidentally skipping tests. To override, set the environment variable CI=false.`,
        );
    }
}

defineGetter("concurrent", { concurrent: CONCURRENT_YES });
defineMethod(
    "concurrentIf",
    function (this: Dynamic, ...args: Dynamic[]) {
        return genericIf(dataOf(this), args, { concurrent: CONCURRENT_YES }, "call .concurrentIf()", false, "concurrentIf");
    },
    1,
);
defineMethod(
    "each",
    function (this: Dynamic, array: Dynamic) {
        const data = dataOf(this);
        if (!Array.isArray(array)) throwError(`Expected array, got ${inspect(array)}`);
        if (data.each !== undefined) throwError(`Cannot each on ${describeSignature(data)}`);
        return createBound(data.kind, array, data.cfg, "each");
    },
    1,
);
defineGetter("failing", { mode: MODE_FAILING });
defineMethod(
    "failingIf",
    function (this: Dynamic, ...args: Dynamic[]) {
        return genericIf(dataOf(this), args, { mode: MODE_FAILING }, "call .failingIf()", false, "failingIf");
    },
    1,
);
defineMethod(
    "if",
    function (this: Dynamic, ...args: Dynamic[]) {
        return genericIf(dataOf(this), args, { mode: MODE_SKIP }, "call .if()", true, "if");
    },
    1,
);
defineGetter("only", { only: true });
defineGetter("serial", { concurrent: CONCURRENT_NO });
defineMethod(
    "serialIf",
    function (this: Dynamic, ...args: Dynamic[]) {
        return genericIf(dataOf(this), args, { concurrent: CONCURRENT_NO }, "call .serialIf()", false, "serialIf");
    },
    1,
);
defineGetter("skip", { mode: MODE_SKIP });
defineMethod(
    "skipIf",
    function (this: Dynamic, ...args: Dynamic[]) {
        return genericIf(dataOf(this), args, { mode: MODE_SKIP }, "call .skipIf()", false, "skipIf");
    },
    1,
);
defineGetter("todo", { mode: MODE_TODO });
defineMethod(
    "todoIf",
    function (this: Dynamic, ...args: Dynamic[]) {
        return genericIf(dataOf(this), args, { mode: MODE_TODO }, "call .todoIf()", false, "todoIf");
    },
    1,
);

/** `create_bound`: a callable whose prototype is `ScopeFunctions.prototype` and whose own
 * properties are only `length` and `name` (`bound <fnName>`), as Bun's bound functions. */
function createBound(kind: ScopeKind, each: Dynamic[] | undefined, cfg: ScopeCfg, fnName: string): Dynamic {
    const data: ScopeData = { kind, cfg, each, cache: new Map() };
    const target = (..._args: Dynamic[]) => undefined;
    ObjectDefineProperty(target, "length", { value: 1, configurable: true });
    ObjectDefineProperty(target, "name", { value: `bound ${fnName}`, configurable: true });
    const scopeFunction = new Proxy(target, {
        apply(_target: Dynamic, _this: Dynamic, args: Dynamic[]) {
            callScopeFunction(data, args);
            return undefined;
        },
        getPrototypeOf() {
            return ScopeFunctionsPrototype;
        },
        get(own: Dynamic, key: Dynamic, receiver: Dynamic) {
            if (key === kScopeData) return data;
            if (Object.hasOwn(own, key)) return own[key];
            return Reflect.get(ScopeFunctionsPrototype, key, receiver);
        },
        has(own: Dynamic, key: Dynamic) {
            return key in own || key in ScopeFunctionsPrototype;
        },
    });
    return scopeFunction;
}

/** `call_as_function`: registers a test or describe (once per row for `.each`). */
function callScopeFunction(data: ScopeData, args: Dynamic[]): void {
    const signature = describeSignature(data);
    const file = activeFile(signature);
    const callbackRequired = data.cfg.mode !== MODE_SKIP && data.cfg.mode !== MODE_TODO;
    const parsed = parseArguments(args, signature, callbackRequired, false);
    const length = parsed.callback !== undefined ? callbackLength(parsed.callback) : 0;
    if (data.each === undefined) {
        enqueue(file, data, parsed.callback, parsed.description, parsed.options, length);
        return;
    }
    const table = data.each;
    for (let index = 0; index < table.length; index++) {
        const item = table[index];
        const rowArgs: Dynamic[] = Array.isArray(item) ? [...item] : [item];
        const label = parsed.description === undefined ? undefined : formatLabel(parsed.description, rowArgs, index);
        const callback = parsed.callback;
        const bound =
            callback === undefined
                ? undefined
                : function (this: Dynamic, ...rest: Dynamic[]) {
                      return callback.call(item, ...rowArgs, ...rest);
                  };
        if (bound !== undefined) Object.defineProperty(bound, "length", { value: Math.max(0, length - rowArgs.length) });
        enqueue(file, data, bound, label, parsed.options, Math.max(0, length - rowArgs.length));
    }
}

/** `enqueue_describe_or_test_callback`. */
function enqueue(
    file: FileRun,
    data: ScopeData,
    callback: Dynamic,
    description: string | undefined,
    options: EntryCfg,
    length: number,
): void {
    if (file.phase === "execution") {
        throwError(`Cannot call ${describeSignature(data)}() inside a test. Call it inside describe() instead.`);
    }
    if (file.phase === "done") {
        throwError(`Cannot call ${describeSignature(data)}() after the test run has completed`);
    }
    let cfg = data.cfg;
    if ((file.defaultConcurrent || runner.concurrent) && cfg.concurrent === CONCURRENT_INHERIT) {
        cfg = { ...cfg, concurrent: CONCURRENT_YES };
    }
    const hasDone = callback !== undefined && length >= 1;
    const line = callerLine();
    if (data.kind === "describe") {
        const scope = file.active.appendDescribe(description, cfg);
        scope.line = line;
        if (callback !== undefined) {
            file.currentQueue.push({ callback, activeScope: file.active, newScope: scope });
        }
        return;
    }
    let matches = true;
    const filter = runner.filter;
    if (filter !== undefined) {
        const names: string[] = [description ?? ""];
        for (let scope: DescribeScope | undefined = file.active; scope !== undefined; scope = scope.parent) {
            if (scope.name !== undefined) names.push(scope.name);
        }
        filter.lastIndex = 0;
        matches = filter.test(names.reverse().join(" "));
    }
    if (!matches) cfg = { ...cfg, mode: MODE_FILTERED_OUT };
    const entry = file.active.appendTest(
        description,
        matches ? callback : undefined,
        { timeout: options.timeout, hasDone, retry: options.retry, repeats: options.repeats },
        cfg,
        "collection",
    );
    entry.line = line;
}

/** Bun's `format_label`: printf-style `%s %i %d %f %j %o %p %# %%` and `$path` from the row. */
export function formatLabel(label: string, args: readonly Dynamic[], testIndex: number): string {
    let out = "";
    let argIndex = 0;
    let index = 0;
    while (index < label.length) {
        const char = label[index];
        if (char === "$" && index + 1 < label.length && args.length > 0 && isObject(args[0])) {
            const start = index + 1;
            let end = start;
            if (isIdentifierStart(label[end])) {
                end++;
                while (end < label.length) {
                    const c = label[end];
                    if (c === ".") {
                        if (end + 1 < label.length && isIdentifierContinue(label[end + 1])) end++;
                        else break;
                    } else if (isIdentifierContinue(c)) {
                        end++;
                    } else {
                        break;
                    }
                }
                const value = propertyPath(args[0], label.slice(start, end));
                if (value !== undefined && value !== null) {
                    out += typeof value === "string" ? value : inspect(value);
                    index = end;
                    continue;
                }
            } else {
                while (end < label.length && isIdentifierContinue(label[end]) && label[end] !== "$") end++;
            }
            out += `$${label.slice(start, end)}`;
            index = end;
        } else if (char === "%" && index + 1 < label.length && argIndex < args.length) {
            const arg = args[argIndex];
            const consume = (ok: boolean, fallback: string) => {
                out += ok ? String(arg) : fallback;
                index++;
                argIndex++;
            };
            switch (label[index + 1]) {
                case "s":
                    consume(typeof arg === "string", "%s");
                    break;
                case "i":
                    consume(typeof arg === "number" && Number.isInteger(arg), "%i");
                    break;
                case "d":
                    consume(typeof arg === "number", "%d");
                    break;
                case "f":
                    consume(typeof arg === "number", "%f");
                    break;
                case "j":
                case "o":
                    out += jsonStringify(arg);
                    index++;
                    argIndex++;
                    break;
                case "p":
                    out += inspect(arg);
                    index++;
                    argIndex++;
                    break;
                case "#":
                    out += String(testIndex);
                    index++;
                    break;
                case "%":
                    out += "%";
                    index++;
                    break;
                default:
                    break;
            }
        } else {
            out += char;
        }
        index++;
    }
    return out;
}

/** `jsonStringifyFast`: `JSON.stringify`, with `undefined` for values it cannot represent. */
function jsonStringify(value: Dynamic): string {
    const text = JSON.stringify(value);
    return text === undefined ? "undefined" : text;
}

function isObject(value: Dynamic): boolean {
    return (typeof value === "object" && value !== null) || typeof value === "function";
}

/** `get_if_property_exists_from_path`: `a.b.c` read one own-or-inherited property at a time. */
function propertyPath(root: Dynamic, path: string): Dynamic {
    let value = root;
    for (const part of path.split(".")) {
        if (!isObject(value) || !(part in value)) return undefined;
        value = value[part];
    }
    return value;
}

/** `js_lexer::is_identifier_start` (ID_Start as its general categories, plus `$` and `_`). */
const IDENTIFIER_START = /[\p{L}\p{Nl}$_]/u;
/** `js_lexer::is_identifier_continue`. */
const IDENTIFIER_CONTINUE = /[\p{L}\p{Nl}\p{Mn}\p{Mc}\p{Nd}\p{Pc}$\u200c\u200d]/u;

function isIdentifierStart(c: string): boolean {
    return IDENTIFIER_START.test(c);
}

function isIdentifierContinue(c: string): boolean {
    return IDENTIFIER_CONTINUE.test(c);
}

// ---------------------------------------------------------------------------------------
// Hooks.
// ---------------------------------------------------------------------------------------

/** The hook functions (`generic_hook`). */
export function hook(tag: HookTag | "onTestFinished"): (...args: Dynamic[]) => void {
    const signature = `${tag}()`;
    const fn = {
        [tag](...args: Dynamic[]) {
            const parsed = parseArguments(args, signature, true, true);
            const cfg: EntryCfg = {
                timeout: parsed.options.timeout,
                hasDone: callbackLength(parsed.callback) > 0,
                retry: 0,
                repeats: 0,
            };
            if (!runner.active) {
                throwError(`Cannot use ${signature} outside of the test runner. Run "bun test" to run tests.`);
            }
            const file = runner.inPreload ? undefined : runner.file;
            if (file === undefined) {
                if (tag === "onTestFinished") {
                    throwError(`Cannot call ${tag}() in preload. It can only be called inside a test.`);
                }
                runner.hookScope.appendHook(tag, parsed.callback, cfg, "preload");
                return undefined;
            }
            switch (file.phase) {
                case "collection":
                    if (tag === "onTestFinished") {
                        throwError(`Cannot call ${tag}() outside of a test. It can only be called inside a test.`);
                    }
                    file.active.appendHook(tag, parsed.callback, cfg, "collection");
                    return undefined;
                case "execution":
                    (file.execution as ExecutionHooks).addRuntimeHook(tag, parsed.callback, cfg);
                    return undefined;
                default:
                    throwError(`Cannot call ${tag}() after the test run has completed`);
            }
        },
    }[tag];
    ObjectDefineProperty(fn, "length", { value: 1 });
    return fn;
}

/** `test`/`it`. */
export const test: Dynamic = createBound("test", undefined, DEFAULT_CFG, "test");
/** `describe`. */
export const describe: Dynamic = createBound("describe", undefined, DEFAULT_CFG, "describe");
/** `xtest`/`xit`. */
export const xtest: Dynamic = createBound("test", undefined, { ...DEFAULT_CFG, mode: MODE_SKIP }, "xtest");
/** `xdescribe`. */
export const xdescribe: Dynamic = createBound("describe", undefined, { ...DEFAULT_CFG, mode: MODE_SKIP }, "xdescribe");

/** `setDefaultTimeout(ms)` / `jest.setTimeout(ms)` (Bun's `js_set_default_timeout`). */
export function setDefaultTimeout(timeout: Dynamic): undefined {
    if (typeof timeout !== "number") throwError("setTimeout() expects a number (milliseconds)");
    const ms = Number.isFinite(timeout) ? Math.max(0, Math.trunc(timeout) | 0) : 0;
    if (runner.active) runner.timeoutOverride = ms;
    return undefined;
}

// ---------------------------------------------------------------------------------------
// The collection step (Collection.rs).
// ---------------------------------------------------------------------------------------

/** Moves the describe callbacks queued by the last callback onto the run stack, in order. */
export function takeQueued(file: FileRun): void {
    for (let i = file.currentQueue.length - 1; i >= 0; i--) {
        const item = file.currentQueue[i];
        if (!item.newScope.failed) file.describeQueue.push(item);
    }
    file.currentQueue.length = 0;
}

/** The next describe callback to run, with the scope made active; `undefined` when done. */
export function nextDescribe(file: FileRun): QueuedDescribe | undefined {
    while (file.describeQueue.length > 0) {
        const item = file.describeQueue.pop() as QueuedDescribe;
        if (item.activeScope.failed) continue;
        file.active = item.newScope;
        return item;
    }
    return undefined;
}
