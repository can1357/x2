import { EventEmitter } from "internal:node/events";
import * as natives from "internal:modules";
import { ObjectDefineProperty, SymbolCtor } from "internal:primordials";

// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type Listener = ((event: Event) => void) | { handleEvent(event: Event): void };
type ListenerOptions = boolean | { capture?: boolean; once?: boolean; passive?: boolean; signal?: AbortSignal };
type EventOptions = { bubbles?: boolean; cancelable?: boolean; composed?: boolean };

type Subscription = {
    callback: Listener;
    capture: boolean;
    once: boolean;
    passive: boolean;
    removed: boolean;
    disconnect?: () => void;
};

type EventState = {
    target: EventTarget | null;
    current: EventTarget | null;
    dispatching: boolean;
    stopped: boolean;
    immediate: boolean;
    prevented: boolean;
    passive: boolean;
};

const eventStateKey = Symbol("Event.state");

/** An event dispatched to listeners registered on an EventTarget. */
export class Event {
    static readonly NONE = 0;
    static readonly CAPTURING_PHASE = 1;
    static readonly AT_TARGET = 2;
    static readonly BUBBLING_PHASE = 3;
    readonly type: string;
    readonly bubbles: boolean;
    readonly cancelable: boolean;
    readonly composed: boolean;
    readonly timeStamp: number;
    readonly isTrusted = false;
    readonly [eventStateKey]: EventState;

    constructor(type: string, options: EventOptions = {}) {
        if (arguments.length === 0) throw new TypeError("Event requires a type");
        this.type = String(type);
        this.bubbles = Boolean(options?.bubbles);
        this.cancelable = Boolean(options?.cancelable);
        this.composed = Boolean(options?.composed);
        this.timeStamp = performance.now();
        this[eventStateKey] = {
            target: null, current: null, dispatching: false, stopped: false,
            immediate: false, prevented: false, passive: false,
        };
    }

    get target(): EventTarget | null { return eventState(this).target; }
    get currentTarget(): EventTarget | null { return eventState(this).current; }
    get srcElement(): EventTarget | null { return this.target; }
    get eventPhase(): number { return eventState(this).dispatching ? Event.AT_TARGET : Event.NONE; }
    get defaultPrevented(): boolean { return eventState(this).prevented; }
    get cancelBubble(): boolean { return eventState(this).stopped; }
    set cancelBubble(value: boolean) { if (value) this.stopPropagation(); }
    get returnValue(): boolean { return !this.defaultPrevented; }
    set returnValue(value: boolean) { if (!value) this.preventDefault(); }

    /** Stops dispatch to any later target. */
    stopPropagation(): void { eventState(this).stopped = true; }

    /** Stops dispatch to any remaining listener on the current target. */
    stopImmediatePropagation(): void {
        const state = eventState(this);
        state.stopped = true;
        state.immediate = true;
    }

    /** Cancels a cancelable event unless the active listener is passive. */
    preventDefault(): void {
        const state = eventState(this);
        if (this.cancelable && !state.passive) state.prevented = true;
    }

    /** Returns the dispatch path; these event targets have no parent. */
    composedPath(): EventTarget[] {
        const current = eventState(this).current;
        return current === null ? [] : [current];
    }
}

function eventState(event: Event): EventState {
    const state = event?.[eventStateKey];
    if (state === undefined) throw new TypeError("Expected an Event");
    return state;
}

/** An Event carrying application-defined data. */
export class CustomEvent<T = unknown> extends Event {
    readonly detail: T | null;

    constructor(type: string, options: EventOptions & { detail?: T } = {}) {
        super(type, options);
        this.detail = options?.detail ?? null;
    }
}

/** A message from a `Worker`, a worker's global scope or a port; `ports` is frozen. */
export class MessageEvent<T = unknown> extends Event {
    readonly data: T | null;
    readonly origin: string;
    readonly lastEventId: string;
    readonly source: unknown;
    readonly ports: readonly unknown[];

    constructor(
        type: string,
        options: EventOptions & { data?: T; origin?: string; lastEventId?: string; source?: unknown; ports?: Iterable<unknown> } = {},
    ) {
        super(type, options);
        this.data = options?.data ?? null;
        this.origin = String(options?.origin ?? "");
        this.lastEventId = String(options?.lastEventId ?? "");
        this.source = options?.source ?? null;
        this.ports = Object.freeze([...(options?.ports ?? [])]);
    }
}

/** An uncaught error, as a `Worker` and a worker's global scope report it. */
export class ErrorEvent extends Event {
    readonly message: string;
    readonly filename: string;
    readonly lineno: number;
    readonly colno: number;
    readonly error: unknown;

    constructor(
        type: string,
        options: EventOptions & { message?: string; filename?: string; lineno?: number; colno?: number; error?: unknown } = {},
    ) {
        super(type, options);
        this.message = String(options?.message ?? "");
        this.filename = String(options?.filename ?? "");
        this.lineno = Number(options?.lineno) >>> 0;
        this.colno = Number(options?.colno) >>> 0;
        this.error = options?.error ?? null;
    }
}

/** The `error` event reporting the uncaught `reason`, with its text as the message (a
 * generic one when `String` throws on it). */
export function uncaughtErrorEvent(reason: unknown, options: EventOptions = {}): ErrorEvent {
    let message: string;
    try {
        message = String(reason);
    } catch {
        message = "Uncaught error";
    }
    return new ErrorEvent("error", { ...options, error: reason, message });
}

/** The end of a connection or a `Worker`: `code` is a `Worker`'s exit code. */
export class CloseEvent extends Event {
    readonly wasClean: boolean;
    readonly code: number;
    readonly reason: string;

    constructor(type: string, options: EventOptions & { wasClean?: boolean; code?: number; reason?: string } = {}) {
        super(type, options);
        this.wasClean = Boolean(options?.wasClean);
        this.code = Number(options?.code) & 0xffff;
        this.reason = String(options?.reason ?? "");
    }
}

/** Defines `on<type>` handler attributes on `object`, a prototype of EventTargets or a scope
 * standing in for `targetOf(scope)`: assigning a function makes it that type's handler
 * listener, assigning anything else removes it. */
export function defineEventHandlers(
    object: object,
    types: readonly string[],
    targetOf: (self: Dynamic) => EventTarget = self => self,
): void {
    for (let i = 0; i < types.length; i++) {
        const type = types[i];
        const key = SymbolCtor(`on${type}`);
        ObjectDefineProperty(object, `on${type}`, {
            configurable: true,
            get(this: Dynamic) { return (targetOf(this) as Dynamic)[key] ?? null; },
            set(this: Dynamic, handler: unknown) {
                const target: Dynamic = targetOf(this);
                target.removeEventListener(type, target[key] ?? null);
                target[key] = typeof handler === "function" ? handler : null;
                target.addEventListener(type, target[key]);
            },
        });
    }
}

/** Node's per-target listener limit and whether its leak warning was given (`events`'s
 * `setMaxListeners`/`getMaxListeners` read and write them). */
const kMaxEventTargetListeners: symbol = EventEmitter.kMaxEventTargetListeners;
const kMaxEventTargetListenersWarned: symbol = EventEmitter.kMaxEventTargetListenersWarned;

/** The listeners of `target` for `type`, in order (Node's `getEventListeners` of a target). */
export let eventTargetListeners: (target: EventTarget, type: string) => Listener[];

/** Whether `value` is an EventTarget (Node's `isEventTarget`). */
export let isEventTarget: (value: unknown) => boolean;

/** A standalone target with ordered, removable listeners and abort integration. */
export class EventTarget {
    /** Made by the first listener: most targets (every `AbortController`'s signal) never get one. */
    #subscriptions: Map<string, Subscription[]> | undefined = undefined;

    static {
        eventTargetListeners = (target, type) =>
            (target.#subscriptions?.get(String(type)) ?? []).map(entry => entry.callback);
        isEventTarget = value => typeof value === "object" && value !== null && #subscriptions in value;
    }

    constructor() {
        (this as Dynamic)[kMaxEventTargetListeners] = EventEmitter.defaultMaxListeners;
        (this as Dynamic)[kMaxEventTargetListenersWarned] = false;
    }

    /** Adds a listener identified by event type, callback identity and capture flag. */
    addEventListener(type: string, callback: Listener | null, options: ListenerOptions = false): void {
        if (callback == null) return;
        if (typeof callback !== "function" && typeof callback !== "object") {
            throw new TypeError("Listener must be a function or an object");
        }
        type = String(type);
        const capture = typeof options === "boolean" ? options : Boolean(options?.capture);
        const signal = typeof options === "object" ? options?.signal : undefined;
        if (signal !== undefined && !(signal instanceof AbortSignal)) {
            throw new TypeError("The signal option must be an AbortSignal");
        }
        if (signal?.aborted) return;
        const subscriptions = (this.#subscriptions ??= new Map());
        let entries = subscriptions.get(type);
        if (entries === undefined) {
            entries = [];
            subscriptions.set(type, entries);
        }
        if (entries.some(entry => entry.callback === callback && entry.capture === capture)) return;
        const entry: Subscription = {
            callback, capture, removed: false,
            once: typeof options === "object" && Boolean(options?.once),
            passive: typeof options === "object" && Boolean(options?.passive),
        };
        if (signal !== undefined) {
            entry.disconnect = subscribeAbort(signal, () => this.#remove(type, entry));
        }
        entries.push(entry);
        this.#checkLeak(type, entries.length);
    }

    /** Node's leak warning once a type has more listeners than the target's limit. */
    #checkLeak(type: string, size: number): void {
        const self = this as Dynamic;
        const max = self[kMaxEventTargetListeners];
        if (!(max > 0) || size <= max || self[kMaxEventTargetListenersWarned]) return;
        self[kMaxEventTargetListenersWarned] = true;
        // `internal:util/inspect` loads only for the warning: `node:events` (and with it every
        // `process`) imports this module.
        const { inspect } = natives.builtin("internal:util/inspect");
        const warning: Dynamic = new Error(
            `Possible EventTarget memory leak detected. ${size} ${type} listeners added to ${inspect(this, { depth: -1 })}. ` +
                `MaxListeners is ${max}. Use events.setMaxListeners() to increase limit`,
        );
        warning.name = "MaxListenersExceededWarning";
        warning.target = this;
        warning.type = type;
        warning.count = size;
        (globalThis as Dynamic).process?.emitWarning(warning);
    }

    #remove(type: string, entry: Subscription): void {
        if (entry.removed) return;
        entry.removed = true;
        entry.disconnect?.();
        const entries = this.#subscriptions?.get(type);
        if (entries === undefined) return;
        const index = entries.indexOf(entry);
        if (index >= 0) entries.splice(index, 1);
        if (entries.length === 0) this.#subscriptions?.delete(type);
    }

    /** Removes the matching listener, if registered. */
    removeEventListener(type: string, callback: Listener | null, options: ListenerOptions = false): void {
        type = String(type);
        const capture = typeof options === "boolean" ? options : Boolean(options?.capture);
        const entry = this.#subscriptions?.get(type)?.find(
            entry => entry.callback === callback && entry.capture === capture,
        );
        if (entry !== undefined) this.#remove(type, entry);
    }

    /** Synchronously dispatches listeners; returns false if the event was canceled. */
    dispatchEvent(event: Event): boolean {
        const state = eventState(event);
        if (state.dispatching) throw new DOMException("Event is already being dispatched", "InvalidStateError");
        state.dispatching = true;
        state.target = this;
        state.current = this;
        try {
            const entries = this.#subscriptions?.get(event.type)?.slice() ?? [];
            for (const capture of [true, false]) {
                for (const entry of entries) {
                    if (state.immediate) break;
                    if (entry.removed || entry.capture !== capture) continue;
                    if (entry.once) this.#remove(event.type, entry);
                    state.passive = entry.passive;
                    try {
                        const listener = entry.callback;
                        if (typeof listener === "function") listener.call(this, event);
                        else listener.handleEvent?.(event);
                    } catch (error) {
                        queueMicrotask(() => { throw error; });
                    }
                }
            }
        } finally {
            state.dispatching = false;
            state.current = null;
            state.passive = false;
            state.stopped = false;
            state.immediate = false;
        }
        return !state.prevented;
    }
}

type AbortState = {
    aborted: boolean;
    reason: unknown;
    /** Run before the abort event; made by the first one (a listener's `signal` option). */
    algorithms: Set<() => void> | undefined;
    /** Of a signal `AbortSignal.any` made: the signals it follows, none of them such a signal. */
    sources: AbortSignal[] | undefined;
    /** The `AbortSignal.any` signals following this one. */
    dependents: Set<AbortSignal> | undefined;
};

const abortStateKey = Symbol("AbortSignal.state");
const signalToken = Symbol("AbortSignal constructor");

function abortState(signal: AbortSignal): AbortState {
    const state = signal?.[abortStateKey];
    if (state === undefined) throw new TypeError("Expected an AbortSignal");
    return state;
}

function subscribeAbort(signal: AbortSignal, algorithm: () => void): () => void {
    const algorithms = (abortState(signal).algorithms ??= new Set());
    algorithms.add(algorithm);
    return () => { algorithms.delete(algorithm); };
}

function abort(signal: AbortSignal, reason: unknown): void {
    const state = abortState(signal);
    if (state.aborted) return;
    state.aborted = true;
    state.reason = reason === undefined ? new DOMException("This operation was aborted", "AbortError") : reason;
    // Every follower is aborted before any algorithm or listener runs, and its own steps
    // run after this signal's (DOM "signal abort").
    const followers: AbortSignal[] = [];
    if (state.dependents !== undefined) {
        for (const dependent of state.dependents) {
            const other = abortState(dependent);
            if (other.aborted) continue;
            other.aborted = true;
            other.reason = state.reason;
            for (const source of other.sources ?? []) {
                if (source !== signal) abortState(source).dependents?.delete(dependent);
            }
            other.sources = undefined;
            followers.push(dependent);
        }
        state.dependents = undefined;
    }
    runAbortSteps(signal, state);
    for (const follower of followers) runAbortSteps(follower, abortState(follower));
}

function runAbortSteps(signal: AbortSignal, state: AbortState): void {
    const algorithms = state.algorithms;
    if (algorithms !== undefined) {
        state.algorithms = undefined;
        for (const algorithm of Array.from(algorithms)) algorithm();
    }
    signal.dispatchEvent(new Event("abort"));
}

/** A cancellation signal containing a stable reason and one abort event. */
export class AbortSignal extends EventTarget {
    declare readonly [abortStateKey]: AbortState;
    declare onabort: ((event: Event) => void) | null;

    constructor(token: symbol) {
        super();
        if (token !== signalToken) throw new TypeError("Illegal constructor");
        this[abortStateKey] = { aborted: false, reason: undefined, algorithms: undefined, sources: undefined, dependents: undefined };
    }

    get aborted(): boolean { return abortState(this).aborted; }
    get reason(): unknown { return abortState(this).reason; }

    /** Throws the reason when cancellation has been requested. */
    throwIfAborted(): void { if (this.aborted) throw this.reason; }

    /** Returns a signal already aborted with the supplied reason. */
    static abort(reason?: unknown): AbortSignal {
        const signal = new AbortSignal(signalToken);
        abort(signal, reason);
        return signal;
    }

    /** Returns a signal canceled by a one-shot host timer. */
    static timeout(milliseconds: number): AbortSignal {
        const delay = Number(milliseconds);
        if (!Number.isInteger(delay) || delay < 0 || delay > Number.MAX_SAFE_INTEGER) {
            throw new RangeError("Invalid abort timeout");
        }
        const signal = new AbortSignal(signalToken);
        setTimeout(() => abort(signal, new DOMException("The operation was aborted due to timeout", "TimeoutError")), delay).unref();
        return signal;
    }

    /** Aborts when the first input signal aborts, retaining that signal's reason. */
    static any(signals: Iterable<AbortSignal>): AbortSignal {
        const sources = Array.from(signals);
        for (const source of sources) {
            if (!(source instanceof AbortSignal)) throw new TypeError("Expected an AbortSignal");
        }
        const first = sources.find(source => source.aborted);
        if (first !== undefined) return AbortSignal.abort(first.reason);
        const signal = new AbortSignal(signalToken);
        const followed: AbortSignal[] = [];
        for (const source of sources) {
            // A signal `any` made stands for the signals it follows.
            for (const root of abortState(source).sources ?? [source]) {
                if (followed.includes(root)) continue;
                followed.push(root);
                (abortState(root).dependents ??= new Set()).add(signal);
            }
        }
        abortState(signal).sources = followed;
        return signal;
    }
}

defineEventHandlers(AbortSignal.prototype, ["abort"]);

/** Owns an AbortSignal and can request its cancellation. */
export class AbortController {
    readonly signal = new AbortSignal(signalToken);

    /** Aborts the signal once, preserving the first reason. */
    abort(reason?: unknown): void { abort(this.signal, reason); }
}

// The phase constants are frozen, enumerable members of `Event` and its prototype, and each
// interface brands its instances with its name (WebIDL, as Node's `event_target.js` defines them).
const phases = [["NONE", 0], ["CAPTURING_PHASE", 1], ["AT_TARGET", 2], ["BUBBLING_PHASE", 3]] as const;
for (let i = 0; i < phases.length; i++) {
    const name = phases[i][0];
    const value = phases[i][1];
    ObjectDefineProperty(Event, name, { value, writable: false, enumerable: true, configurable: false });
    ObjectDefineProperty(Event.prototype, name, { value, writable: false, enumerable: true, configurable: false });
}
const brands = [
    [Event, "Event"], [CustomEvent, "CustomEvent"], [EventTarget, "EventTarget"],
    [AbortSignal, "AbortSignal"], [AbortController, "AbortController"],
] as const;
for (let i = 0; i < brands.length; i++) {
    ObjectDefineProperty(brands[i][0].prototype, Symbol.toStringTag, { value: brands[i][1], writable: false, enumerable: false, configurable: true });
}
