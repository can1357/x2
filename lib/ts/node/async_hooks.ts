// The host captures one frame reference per continuation. Frames are persistent: changing a
// store never changes the value seen by earlier captures. disable() is the one exception:
// it masks a binding for all holders of the *current* frame, as in Bun 1.4.4.
import { getAsyncFrame, setAsyncFrame, setTickInitHook } from "internal:loop";
import { codedError } from "internal:errors";
import { validateFunction, validateObject, validateString } from "internal:validators";

type Callback = (...args: unknown[]) => unknown;
type Context = Frame | undefined;
type Mask = AsyncLocalStorage[] | undefined;
const apply = Reflect.apply;

class Frame {
	storage: AsyncLocalStorage;
	value: unknown;
	prev: Context;
	masked: Mask;

	constructor(storage: AsyncLocalStorage, value: unknown, prev: Context, masked: Mask) {
		this.storage = storage;
		this.value = value;
		this.prev = prev;
		this.masked = masked;
	}
}

function find(head: Context, storage: AsyncLocalStorage): Context {
	for (let frame = head; frame !== undefined; frame = frame.prev) {
		if (frame.storage === storage) return frame;
	}
	return undefined;
}

/** Cut out an old binding without retaining its store or mutating any shared frame. */
function without(head: Context, old: Context): Context {
	if (old === undefined) return head;
	let tail = old.prev;
	if (old === head) {
		if (tail !== undefined && tail.masked !== old.masked) {
			tail = new Frame(tail.storage, tail.value, tail.prev, old.masked);
		}
		return tail;
	}
	const prefix: Frame[] = [];
	for (let frame = head!; frame !== old; frame = frame.prev!) prefix.push(frame);
	for (let i = prefix.length - 1; i >= 0; i--) {
		const f = prefix[i];
		tail = new Frame(f.storage, f.value, tail, f.masked);
	}
	return tail;
}

function bindStore(head: Context, old: Context, storage: AsyncLocalStorage, value: unknown): Frame {
	const parent = without(head, old);
	let mask = parent?.masked;
	if (mask !== undefined && mask.includes(storage)) {
		mask = mask.length === 1 ? undefined : mask.filter(item => item !== storage);
	}
	return new Frame(storage, value, parent, mask);
}

let mutations = 0;

class RunScope {
	#storage: AsyncLocalStorage;
	#previous: unknown;
	#disposed = false;
	constructor(storage: AsyncLocalStorage, store: unknown) {
		this.#storage = storage;
		this.#previous = storage.getStore();
		storage.enterWith(store);
	}
	dispose() {
		if (this.#disposed) return;
		this.#disposed = true;
		this.#storage.enterWith(this.#previous);
	}
	[Symbol.dispose]() { this.dispose(); }
}

export class AsyncLocalStorage<T = unknown> {
	#defaultValue: T | undefined;
	#name = "";
	constructor(options?: { defaultValue?: T; name?: string }) {
		if (options !== undefined) {
			validateObject(options, "options");
			this.#defaultValue = options.defaultValue;
			const name = options.name;
			if (name !== undefined) this.#name = `${name}`;
		}
	}

	static bind(fn: Callback, ...args: unknown[]): Callback {
		validateFunction(fn, "fn");
		return this.snapshot().bind(null, fn, ...args);
	}
	static snapshot() {
		const frame = getAsyncFrame();
		return (fn: Callback, ...args: unknown[]) => {
			const prior = getAsyncFrame();
			setAsyncFrame(frame);
			try { return apply(fn, undefined, args); }
			finally { setAsyncFrame(prior); }
		};
	}
	enterWith(store: T) {
		const head = getAsyncFrame();
		setAsyncFrame(bindStore(head, find(head, this), this, store));
	}
	exit(fn: Callback, ...args: unknown[]) { return this.run(undefined, fn, ...args); }
	run(store: T | undefined, fn: Callback, ...args: unknown[]) {
		const prior: Context = getAsyncFrame();
		const old = find(prior, this);
		const before = old !== undefined && !prior?.masked?.includes(this) ? old.value : this.#defaultValue;
		// SameValue runs do not restore: enterWith inside the callback must survive.
		if (Object.is(before, store)) return apply(fn, undefined, args);
		const stamp = mutations;
		const frame = bindStore(prior, old, this, store);
		setAsyncFrame(frame);
		try { return apply(fn, undefined, args); }
		finally {
			const head: Context = getAsyncFrame();
			if (stamp === mutations && (head === frame ||
				(head !== undefined && head.storage === this && head.prev === frame.prev && head.masked === frame.masked))) {
				// A later disable() must not reach a capture made before this run.
				setAsyncFrame(prior === undefined ? undefined : new Frame(prior.storage, prior.value, prior.prev, prior.masked));
			} else {
				// Keep changes made to other storages by enterWith/disable in the callback.
				setAsyncFrame(bindStore(head, find(head, this), this, before));
			}
		}
	}
	disable() {
		const head: Context = getAsyncFrame();
		if (head !== undefined && !head.masked?.includes(this) && find(head, this) !== undefined) {
			head.masked = head.masked === undefined ? [this] : head.masked.concat(this);
			mutations++;
		}
	}
	get name(): string { return this.#name; }
	getStore(): T | undefined {
		const head: Context = getAsyncFrame();
		const binding = head?.masked?.includes(this) ? undefined : find(head, this);
		return binding === undefined ? this.#defaultValue : binding.value as T;
	}
	withScope(store: T) { return new RunScope(this, store); }
	// Node internal lifecycle methods are unobservable in Bun.
	_enable() {}
	_propagate(_resource: unknown, _triggerResource: unknown, _type: unknown) {}
}

export class AsyncResource {
	type: string;
	#frame: Context;
	#trigger: number;
	constructor(type: string, options?: number | { triggerAsyncId?: number }) {
		validateString(type, "type");
		const id = typeof options === "number" ? options : options?.triggerAsyncId === undefined ? 0 : options.triggerAsyncId;
		if (!Number.isSafeInteger(id) || id < -1) {
			throw codedError("ERR_INVALID_ASYNC_ID", `Invalid triggerAsyncId value: ${id}`, RangeError);
		}
		if (everEnabled && type === "") throw codedError("ERR_ASYNC_TYPE", 'Invalid name for async "type": ', TypeError);
		this.type = type;
		this.#trigger = id;
		this.#frame = getAsyncFrame();
	}
	emitBefore() { return true; }
	emitAfter() { return true; }
	asyncId() { return 0; }
	triggerAsyncId() { return this.#trigger; }
	emitDestroy() {}
	runInAsyncScope(fn: Callback, thisArg: unknown, ...args: unknown[]) {
		const previous = getAsyncFrame();
		setAsyncFrame(this.#frame);
		try { return apply(fn, thisArg, args); }
		finally { setAsyncFrame(previous); }
	}
	bind(fn: Callback, thisArg?: unknown): Callback {
		validateFunction(fn, "fn");
		const resource = this;
		const bound = thisArg === undefined ? function(this: unknown, ...args: unknown[]) {
			return resource.runInAsyncScope(fn, this, ...args);
		} : this.runInAsyncScope.bind(this, fn, thisArg);
		Object.defineProperty(bound, "length", { configurable: true, value: fn.length });
		return bound;
	}
	static bind(fn: Callback, type?: string, thisArg?: unknown): Callback {
		return new AsyncResource(type || fn.name || "bound-anonymous-fn").bind(fn, thisArg);
	}
}

// Bun emits init only for TickObject, never for native resources, promises or timers.
const tickHooks: Callback[] = [];
let nextId = 1;
let everEnabled = false;
const hookEnabled = Symbol("kHookEnabled");
function prepareTick(callback: Callback, ...args: unknown[]): Callback {
	const resource = { callback, args: args.length ? args : undefined, frame: getAsyncFrame() };
	const id = ++nextId;
	for (const init of tickHooks.slice()) {
		try { init(id, "TickObject", 0, resource); }
		catch (error) {
			try { console.error(typeof error?.stack === "string" ? error.stack : error); } catch {}
			process.exit(1);
		}
	}
	return () => {
		// The hook can retain and change the actual queued resource.
		setAsyncFrame(resource.frame);
		const cb = resource.callback;
		return resource.args === undefined ? cb() : apply(cb, undefined, resource.args);
	};
}

function warning(message: string) {
	let warned = false;
	return (hook?: Record<string, Callback>) => {
		if (warned) return;
		if (process.env.BUN_FEATURE_FLAG_VERBOSE_WARNINGS) {
			const stack = new Error().stack || "";
			if (stack.includes("zx/build/core.js") || stack.includes("datadog-core/src/storage/async_resource.js")) return;
			if (hook?.init && hook.promiseResolve && hook.destroy && /^function\(\)\s*\{\s*\}$/.test(String(hook.init)) &&
				/^function\(\)\s*\{\s*\}$/.test(String(hook.destroy))) return;
			console.warn("[bun] Warning:", message);
		}
		warned = true;
	};
}
const hookWarning = warning("async_hooks.createHook is not implemented in Bun. Hooks can still be created but will never be called.");
const idWarning = warning("async_hooks.executionAsyncId/triggerAsyncId are not implemented in Bun. It will return 0 every time.");
const resourceWarning = warning("async_hooks.executionAsyncResource is not implemented in Bun. It returns a reference to process.stdin every time.");

export function createHook(hook: Record<string, Callback>) {
	validateObject(hook, "hook");
	const { init, before, after, destroy, promiseResolve } = hook;
	for (const [key, fn] of [["init", init], ["before", before], ["after", after], ["destroy", destroy], ["promiseResolve", promiseResolve]]) {
		if (fn !== undefined && typeof fn !== "function") throw codedError("ERR_ASYNC_CALLBACK", `hook.${key} must be a function`, TypeError);
	}
	let handler: Callback | undefined;
	return {
		enable() {
			if (init !== undefined && handler === undefined) {
				handler = (id, type, trigger, resource) => init(id, type, trigger, resource);
				if (tickHooks.length === 0) setTickInitHook(prepareTick);
				tickHooks.push(handler);
			}
			if (before !== undefined || after !== undefined || destroy !== undefined || promiseResolve !== undefined) hookWarning(hook);
			everEnabled = true;
			this[hookEnabled] = true;
			return this;
		},
		disable() {
			if (handler !== undefined) {
				tickHooks.splice(tickHooks.indexOf(handler), 1);
				handler = undefined;
				if (tickHooks.length === 0) setTickInitHook(undefined);
			}
			if (this[hookEnabled]) this[hookEnabled] = false;
			return this;
		},
	};
}
export function executionAsyncId() { idWarning(); return 0; }
export function triggerAsyncId() { return 0; }
export function executionAsyncResource() { resourceWarning(); return process.stdin; }
export const asyncWrapProviders = {
	NONE: 0, DIRHANDLE: 1, DNSCHANNEL: 2, ELDHISTOGRAM: 3, FILEHANDLE: 4, FILEHANDLECLOSEREQ: 5,
	FIXEDSIZEBLOBCOPY: 6, FSEVENTWRAP: 7, FSREQCALLBACK: 8, FSREQPROMISE: 9, GETADDRINFOREQWRAP: 10,
	GETNAMEINFOREQWRAP: 11, HEAPSNAPSHOT: 12, HTTP2SESSION: 13, HTTP2STREAM: 14, HTTP2PING: 15,
	HTTP2SETTINGS: 16, HTTPINCOMINGMESSAGE: 17, HTTPCLIENTREQUEST: 18, JSSTREAM: 19, JSUDPWRAP: 20,
	MESSAGEPORT: 21, PIPECONNECTWRAP: 22, PIPESERVERWRAP: 23, PIPEWRAP: 24, PROCESSWRAP: 25,
	PROMISE: 26, QUERYWRAP: 27, SHUTDOWNWRAP: 28, SIGNALWRAP: 29, STATWATCHER: 30, STREAMPIPE: 31,
	TCPCONNECTWRAP: 32, TCPSERVERWRAP: 33, TCPWRAP: 34, TTYWRAP: 35, UDPSENDWRAP: 36, UDPWRAP: 37,
	SIGINTWATCHDOG: 38, WORKER: 39, WORKERHEAPSNAPSHOT: 40, WRITEWRAP: 41, ZLIB: 42, CHECKPRIMEREQUEST: 43,
	PBKDF2REQUEST: 44, KEYPAIRGENREQUEST: 45, KEYGENREQUEST: 46, KEYEXPORTREQUEST: 47, CIPHERREQUEST: 48,
	DERIVEBITSREQUEST: 49, HASHREQUEST: 50, RANDOMBYTESREQUEST: 51, RANDOMPRIMEREQUEST: 52, SCRYPTREQUEST: 53,
	SIGNREQUEST: 54, TLSWRAP: 55, VERIFYREQUEST: 56, INSPECTORJSBINDING: 57,
};

export default { AsyncLocalStorage, createHook, executionAsyncId, triggerAsyncId, executionAsyncResource, asyncWrapProviders, AsyncResource };
