// internal:bun/test/timers — `jest`/`vi` fake timers and `setSystemTime` (Bun's
// test_runner/timers/FakeTimers.rs, the timer objects of runtime/timer/ and JSMockFunction.cpp's
// `setSystemTime`/`now`).
//
// While fake timers are active, `setTimeout`/`setInterval` schedule on a fake monotonic clock
// that starts at 0 and moves only through the timer controls; `Date` reads `Date.now()` from the
// fake wall clock (`internal:bun-test-native` `setDateNow`), and `performance.now()`,
// `performance.timeOrigin`, `process.hrtime()` and `process.uptime()` read the fake monotonic
// clock (`internal:mock-clock`). `setImmediate`, `queueMicrotask` and `process.nextTick` stay
// real, as in Bun. The global timer functions are replaced once, when this module loads, by
// functions that schedule on the fake clock while it is active and on the event loop otherwise,
// so `setTimeout === globalThis.setTimeout` and every reference taken later keeps working across
// `useFakeTimers()`/`useRealTimers()`. `node:timers` exports the same functions (importing it
// loads this module), so its timers follow the fake clock whichever module loaded first.

import * as time from "py:time";
import * as loop from "internal:loop";
import { setDateNow, waitForPromise } from "internal:bun-test-native";
import { codedError } from "internal:errors";
import { mockClock } from "internal:mock-clock";
// Evaluated before the globals are replaced below: its timers stay on the event loop.
import * as timersPromises from "node:timers/promises";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const g = globalThis as Dynamic;

/** The runtime's own timer functions and clocks, captured before fake timers can replace them;
 * the runner schedules its timeouts and measures durations with these. */
export const real = {
    setTimeout: g.setTimeout as (callback: Dynamic, delay?: number, ...args: Dynamic[]) => Dynamic,
    clearTimeout: g.clearTimeout as (handle: Dynamic) => void,
    setInterval: g.setInterval as (callback: Dynamic, delay?: number, ...args: Dynamic[]) => Dynamic,
    clearInterval: g.clearInterval as (handle: Dynamic) => void,
    setImmediate: g.setImmediate as (callback: Dynamic, ...args: Dynamic[]) => Dynamic,
    clearImmediate: g.clearImmediate as (handle: Dynamic) => void,
    /** `Date.now()` of the real clock (whole milliseconds), whatever `Date` is told. */
    dateNow: (): number => Math.floor(time.time() * 1000),
    /** `performance.now()` of the real clock. */
    performanceNow: loop.now as () => number,
};

// ---------------------------------------------------------------------------------------
// Timer objects (TimerObjectInternals).
// ---------------------------------------------------------------------------------------

const KIND_TIMEOUT = 0;
const KIND_INTERVAL = 1;

const STATE_PENDING = 0;
const STATE_ACTIVE = 1;
const STATE_FIRED = 2;
const STATE_CANCELLED = 3;

/** Bun's largest timer delay (`i32::MAX`). */
const MAX_COUNTDOWN = 2147483647;

/** The state of one `Timeout` this module created (Bun's `TimerObjectInternals` and the
 * `EventLoopTimer` it embeds). */
interface TimerRecord {
    handle: Timeout;
    kind: number;
    /** The delay in whole milliseconds the timer is (re)armed with. */
    interval: number;
    /** The `callback`/`arguments`/`idleTimeout`/`repeat`/`idleStart` slots of the JS object. */
    callback: Dynamic;
    args: Dynamic[];
    idleTimeout: Dynamic;
    repeat: Dynamic;
    idleStart: Dynamic;
    state: number;
    /** `has_cleared_timer`. */
    cleared: boolean;
    inCallback: boolean;
    /** `has_js_ref` (`ref()`/`unref()`). */
    jsRef: boolean;
    /** `is_keeping_event_loop_alive`: `hasRef()`. */
    keepAlive: boolean;
    /** The id `+timer` returns, from the event loop's sequence of timer ids. */
    id: number;
    /** `has_accessed_primitive`: `+timer` was read, so the numeric `clearTimeout` finds it. */
    accessedPrimitive: boolean;
    /** The deadline: whole milliseconds and the nanoseconds past them. */
    deadlineMs: number;
    deadlineNs: number;
    /** Insertion order among timers due in the same millisecond. */
    epoch: number;
    /** The position in the fake heap; -1 when not in it. */
    heapIndex: number;
    /** The event-loop timer standing for this one when it is armed on the real clock. */
    realHandle: Dynamic;
}

/** Timers by the id their `[Symbol.toPrimitive]()` gave out (Bun's `All.maps`). */
const byId = new Map<number, TimerRecord>();

/** The own (non-enumerable) property of a `Timeout` holding its state. */
const kRecord = Symbol("kRecord");

/** The object `setTimeout`/`setInterval` return while fake timers are active; constructing it
 * directly throws, as Bun's does. */
function Timeout(): never {
    throw new TypeError("Illegal constructor");
}

type Timeout = { readonly [kRecord]: TimerRecord };

/** The state of `value` when it is a `Timeout` of this module (`clearTimeout`'s lookup). */
function findRecord(value: Dynamic): TimerRecord | undefined {
    return typeof value === "object" && value !== null && Object.hasOwn(value, kRecord) ? value[kRecord] : undefined;
}

function recordOf(value: Dynamic, method: string): TimerRecord {
    const record = findRecord(value);
    if (record === undefined) {
        throw new TypeError(`Timeout.prototype.${method} called on an object that is not a Timeout`);
    }
    return record;
}

/** `_destroyed` (`get_destroyed`). */
function isDestroyed(record: TimerRecord): boolean {
    if (record.cleared) return true;
    if (record.inCallback) return false;
    return record.state === STATE_FIRED || record.state === STATE_CANCELLED;
}

const timeoutProto = Timeout.prototype as Dynamic;
const methodDescriptor = (value: Dynamic) => ({ value, writable: true, enumerable: true, configurable: false });
const accessorDescriptor = (get: () => Dynamic, set?: (value: Dynamic) => void) => ({ get, set, enumerable: true, configurable: false });
const timeoutMembers: Record<string, PropertyDescriptor> = {
    _destroyed: accessorDescriptor(function (this: Dynamic) {
        return isDestroyed(recordOf(this, "_destroyed"));
    }),
    _idleStart: accessorDescriptor(
        function (this: Dynamic) {
            return recordOf(this, "_idleStart").idleStart;
        },
        function (this: Dynamic, value: Dynamic) {
            const record = recordOf(this, "_idleStart");
            if (typeof value === "number") setIdleStart(record, value);
            record.idleStart = value;
        },
    ),
    _idleTimeout: accessorDescriptor(
        function (this: Dynamic) {
            return recordOf(this, "_idleTimeout").idleTimeout;
        },
        function (this: Dynamic, value: Dynamic) {
            recordOf(this, "_idleTimeout").idleTimeout = value;
        },
    ),
    _onTimeout: accessorDescriptor(
        function (this: Dynamic) {
            return recordOf(this, "_onTimeout").callback;
        },
        function (this: Dynamic, value: Dynamic) {
            recordOf(this, "_onTimeout").callback = value;
        },
    ),
    _repeat: accessorDescriptor(
        function (this: Dynamic) {
            return recordOf(this, "_repeat").repeat;
        },
        function (this: Dynamic, value: Dynamic) {
            recordOf(this, "_repeat").repeat = value;
        },
    ),
    close: methodDescriptor(function close(this: Dynamic) {
        cancel(recordOf(this, "close"));
        return this;
    }),
    hasRef: methodDescriptor(function hasRef(this: Dynamic) {
        return recordOf(this, "hasRef").keepAlive;
    }),
    ref: methodDescriptor(function ref(this: Dynamic) {
        const record = recordOf(this, "ref");
        const hadRef = record.jsRef;
        record.jsRef = true;
        if (!hadRef && !isDestroyed(record)) setKeepAlive(record, true);
        return this;
    }),
    refresh: methodDescriptor(function refresh(this: Dynamic) {
        const record = recordOf(this, "refresh");
        if (!record.cleared) reschedule(record);
        return this;
    }),
    unref: methodDescriptor(function unref(this: Dynamic) {
        const record = recordOf(this, "unref");
        const hadRef = record.jsRef;
        record.jsRef = false;
        if (hadRef) setKeepAlive(record, false);
        return this;
    }),
};
Object.defineProperties(timeoutProto, timeoutMembers);
Object.defineProperty(timeoutProto, Symbol.dispose, {
    value: function (this: Dynamic) {
        cancel(recordOf(this, "[Symbol.dispose]"));
    },
    writable: true,
    enumerable: false,
    configurable: true,
});
Object.defineProperty(timeoutProto, Symbol.toPrimitive, {
    value: function (this: Dynamic) {
        const record = recordOf(this, "[Symbol.toPrimitive]");
        if (!record.accessedPrimitive) {
            record.accessedPrimitive = true;
            byId.set(record.id, record);
        }
        return record.id;
    },
    writable: true,
    enumerable: false,
    configurable: true,
});
Object.defineProperty(timeoutProto, Symbol.toStringTag, { value: "Timeout", writable: false, enumerable: false, configurable: true });

/** A timer id no event-loop timer has: the id of a real timer created and cleared at once, so
 * fake and real timers share one sequence of ids, as in Bun. */
function allocateId(): number {
    const probe = real.setTimeout(() => {}, MAX_COUNTDOWN);
    real.clearTimeout(probe);
    return +probe;
}

/** `set_enable_keeping_event_loop_alive`, mirrored onto the event-loop timer standing for an
 * armed timer. */
function setKeepAlive(record: TimerRecord, enable: boolean): void {
    record.keepAlive = enable;
    const handle = record.realHandle;
    if (handle !== undefined) {
        if (enable) handle.ref();
        else handle.unref();
    }
}

function newTimer(kind: number, interval: number, callback: Dynamic, args: Dynamic[]): Timeout {
    const record: TimerRecord = {
        handle: undefined as unknown as Timeout,
        kind,
        interval,
        callback,
        args,
        idleTimeout: interval,
        repeat: kind === KIND_INTERVAL ? interval : null,
        idleStart: undefined,
        state: STATE_PENDING,
        cleared: false,
        inCallback: false,
        jsRef: true,
        keepAlive: false,
        id: allocateId(),
        accessedPrimitive: false,
        deadlineMs: 0,
        deadlineNs: 0,
        epoch: 0,
        heapIndex: -1,
        realHandle: undefined,
    };
    const handle = Object.create(timeoutProto);
    Object.defineProperty(handle, kRecord, { value: record });
    record.handle = handle;
    reschedule(record);
    return handle;
}

/** `should_reschedule_timer`. */
function shouldReschedule(record: TimerRecord, repeat: Dynamic, idleTimeout: Dynamic): boolean {
    if (record.kind === KIND_INTERVAL && repeat === null) return false;
    return !(typeof idleTimeout === "number" && idleTimeout === -1);
}

/** `reschedule`: (re)arms the timer `interval` ms from now. */
function reschedule(record: TimerRecord): void {
    if (!shouldReschedule(record, record.repeat, record.idleTimeout)) return;
    const minDelay = fake.active && fake.firing > 0 ? 1 : 0;
    const [nowMs, nowNs] = currentTime();
    update(record, nowMs + Math.max(record.interval, minDelay), nowNs);
    record.cleared = false;
    record.idleStart = nowMs;
    if (record.jsRef) setKeepAlive(record, true);
}

/** `set_idle_start`: moves an armed timer to `idleStart + interval` on the clock. */
function setIdleStart(record: TimerRecord, idleStart: number): void {
    if (record.cleared || record.state !== STATE_ACTIVE || !Number.isFinite(idleStart)) return;
    update(record, Math.max(0, Math.trunc(idleStart) + record.interval), 0);
}

/** `cancel`: `clearTimeout`, `close()` and `[Symbol.dispose]()`. */
function cancel(record: TimerRecord): void {
    setKeepAlive(record, false);
    record.cleared = true;
    const wasActive = record.state === STATE_ACTIVE;
    record.state = STATE_CANCELLED;
    if (wasActive) unlink(record);
    if (byId.get(record.id) === record) byId.delete(record.id);
}

/** `convert_to_interval`: a timeout whose `_repeat` was set becomes an interval once it fired. */
function convertToInterval(record: TimerRecord, repeat: Dynamic): void {
    let interval = 1;
    if (typeof repeat === "number") {
        if (Number.isNaN(repeat)) interval = 0;
        else if (!(repeat < 1 || repeat > MAX_COUNTDOWN)) interval = Math.trunc(repeat);
    }
    record.idleTimeout = repeat;
    record.kind = KIND_INTERVAL;
    record.interval = interval;
    reschedule(record);
}

/** Runs a due timer (`TimerObjectInternals::fire`). */
function fire(record: TimerRecord): void {
    const hasBeenCleared = record.state === STATE_CANCELLED || record.cleared;
    record.state = STATE_FIRED;
    const callback = record.callback;
    if (hasBeenCleared || !callback) {
        setKeepAlive(record, false);
        record.cleared = true;
        return;
    }
    let beforeCallMs = 0;
    let beforeCallNs = 0;
    if (record.kind === KIND_INTERVAL) {
        const [nowMs, nowNs] = currentTime();
        beforeCallMs = nowMs + record.interval;
        beforeCallNs = nowNs;
    }
    fake.entered++;
    record.inCallback = true;
    try {
        callback.apply(record.handle, record.args);
    } catch (error) {
        reportUncaught(error);
    } finally {
        record.inCallback = false;
    }
    let done: boolean;
    if (record.kind === KIND_INTERVAL) {
        if (!shouldReschedule(record, record.repeat, record.idleTimeout)) done = true;
        else if (record.state === STATE_FIRED) {
            update(record, beforeCallMs, beforeCallNs);
            if (record.jsRef) setKeepAlive(record, true);
            done = false;
        } else if (record.state === STATE_ACTIVE) {
            // `refresh()` in the callback: the interval still keeps its period.
            update(record, beforeCallMs, beforeCallNs);
            done = false;
        } else done = true;
    } else {
        const repeat = record.repeat;
        const idleTimeout = record.idleTimeout;
        if (repeat !== null && typeof idleTimeout === "number" && idleTimeout !== -1) convertToInterval(record, repeat);
        done = record.state !== STATE_ACTIVE;
    }
    if (done) {
        setKeepAlive(record, false);
        if (byId.get(record.id) === record) byId.delete(record.id);
    }
    // The event loop's `exit()`: the outermost timer callback is followed by a microtask
    // drain, even inside a running microtask job, as JSC's nested `drainMicrotasks` does.
    fake.entered--;
    if (fake.entered === 0) drainMicrotasks();
}

/** Runs every queued microtask (and `process.nextTick` callback) now: waiting for a promise
 * that settles in a microtask runs a full checkpoint nested inside the running job. */
function drainMicrotasks(): void {
    waitForPromise(new Promise<void>((resolve) => loop.queueMicrotask(resolve)));
}

/** An error a timer callback threw goes where uncaught errors go, and the timers go on. */
function reportUncaught(error: unknown): void {
    loop.queueMicrotask(() => {
        throw error;
    });
}

// ---------------------------------------------------------------------------------------
// Clocks and the fake heap (FakeTimers).
// ---------------------------------------------------------------------------------------

const fake = {
    /** `now.is_some()`. */
    active: false,
    /** The fake monotonic clock: whole milliseconds and the nanoseconds past them. */
    nowMs: 0,
    nowNs: 0,
    /** `Date.now()` minus `nowMs`. */
    dateNowOffset: 0,
    /** Depth of `fireFake` calls on the stack. */
    firing: 0,
    /** Depth of timer callbacks on the stack (the event loop's `enter()` count). */
    entered: 0,
    /** Bumped by every insertion; orders timers due in the same millisecond. */
    epoch: 0,
    heap: [] as TimerRecord[],
};

/** The time a timer armed now counts from: the fake clock, or the event loop's. */
function currentTime(): [number, number] {
    if (fake.active) return [fake.nowMs, fake.nowNs];
    const now = loop.now();
    const ms = Math.floor(now);
    return [ms, Math.floor((now - ms) * 1e6)];
}

/** `set_now`: moves the fake clock, and with `js` re-bases the wall clock on it. */
function setNow(ms: number, ns: number, js?: number): void {
    fake.active = true;
    fake.nowMs = ms;
    fake.nowNs = ns;
    if (js !== undefined) fake.dateNowOffset = Math.floor(js) - ms;
    setDateNow(fake.dateNowOffset + ms);
    mockClock.active = true;
    mockClock.ms = ms;
    mockClock.ns = ns;
    mockClock.timeOrigin = fake.dateNowOffset;
}

/** `clear_now`: back to the real clocks. */
function clearNow(): void {
    fake.active = false;
    setDateNow(Number.NaN);
    mockClock.active = false;
    mockClock.ms = 0;
    mockClock.ns = 0;
    mockClock.timeOrigin = undefined;
}

/** `EventLoopTimer::less`: by deadline millisecond, then insertion order. */
function before(a: TimerRecord, b: TimerRecord): boolean {
    return a.deadlineMs !== b.deadlineMs ? a.deadlineMs < b.deadlineMs : a.epoch < b.epoch;
}

/** Whether `record` is due after the instant `ms`+`ns` (`Timespec::greater`, exact). */
function dueAfter(record: TimerRecord, ms: number, ns: number): boolean {
    return record.deadlineMs !== ms ? record.deadlineMs > ms : record.deadlineNs > ns;
}

function heapSwap(heap: TimerRecord[], i: number, j: number): void {
    const a = heap[i];
    const b = heap[j];
    heap[i] = b;
    heap[j] = a;
    b.heapIndex = i;
    a.heapIndex = j;
}

function siftUp(heap: TimerRecord[], index: number): void {
    let i = index;
    while (i > 0) {
        const parent = (i - 1) >> 1;
        if (!before(heap[i], heap[parent])) break;
        heapSwap(heap, i, parent);
        i = parent;
    }
}

function siftDown(heap: TimerRecord[], index: number): void {
    let i = index;
    const n = heap.length;
    for (;;) {
        const left = 2 * i + 1;
        if (left >= n) break;
        const right = left + 1;
        const child = right < n && before(heap[right], heap[left]) ? right : left;
        if (!before(heap[child], heap[i])) break;
        heapSwap(heap, i, child);
        i = child;
    }
}

function heapRemove(record: TimerRecord): void {
    const heap = fake.heap;
    const index = record.heapIndex;
    const last = heap.pop() as TimerRecord;
    record.heapIndex = -1;
    if (last === record) return;
    heap[index] = last;
    last.heapIndex = index;
    siftDown(heap, index);
    siftUp(heap, last.heapIndex);
}

function heapPopMin(): TimerRecord | undefined {
    const heap = fake.heap;
    if (heap.length === 0) return undefined;
    const min = heap[0];
    heapRemove(min);
    return min;
}

/** Takes an armed timer off whichever clock it is armed on. */
function unlink(record: TimerRecord): void {
    if (record.heapIndex >= 0) heapRemove(record);
    if (record.realHandle !== undefined) {
        real.clearTimeout(record.realHandle);
        record.realHandle = undefined;
    }
}

/** `All::update`: (re)arms the timer for the instant `ms`+`ns`, on the fake clock while it is
 * active and on the event loop otherwise. */
function update(record: TimerRecord, ms: number, ns: number): void {
    unlink(record);
    record.deadlineMs = ms;
    record.deadlineNs = ns;
    record.epoch = ++fake.epoch;
    record.state = STATE_ACTIVE;
    if (fake.active) {
        const heap = fake.heap;
        record.heapIndex = heap.length;
        heap.push(record);
        siftUp(heap, record.heapIndex);
        return;
    }
    const delay = ms + ns / 1e6 - loop.now();
    const handle = real.setTimeout(() => {
        record.realHandle = undefined;
        fire(record);
    }, delay);
    if (!record.keepAlive && !record.jsRef) handle.unref();
    record.realHandle = handle;
}

/** Drops every fake timer (`clear` + the release pass): each is cancelled. */
function clearFakeTimers(): void {
    for (;;) {
        const record = heapPopMin();
        if (record === undefined) return;
        record.state = STATE_CANCELLED;
        cancel(record);
    }
}

/** `FakeTimers::fire`: runs one popped fake timer at its deadline (or now, when an earlier
 * callback moved the clock past it). */
function fireFake(record: TimerRecord): void {
    if (dueAfter(record, fake.nowMs, fake.nowNs)) setNow(record.deadlineMs, record.deadlineNs);
    else setNow(fake.nowMs, fake.nowNs);
    fake.firing++;
    try {
        fire(record);
    } finally {
        fake.firing--;
    }
}

/** `execute_next`. */
function executeNext(): boolean {
    const record = heapPopMin();
    if (record === undefined) return false;
    fireFake(record);
    return true;
}

/** `execute_until`: fires the timers due at or before the instant `ms`+`ns`. */
function executeUntil(ms: number, ns: number): void {
    const heap = fake.heap;
    while (heap.length > 0 && !dueAfter(heap[0], ms, ns)) {
        fireFake(heapPopMin() as TimerRecord);
    }
}

// ---------------------------------------------------------------------------------------
// The global timer functions.
// ---------------------------------------------------------------------------------------

let warnedNegativeNumber = false;
let warnedNotNumber = false;

/** A number as Rust's `{}` prints an `f64`: no exponent. */
function plainNumber(value: number): string {
    const text = String(Math.abs(value));
    const e = text.indexOf("e");
    let digits = text;
    if (e >= 0) {
        const mantissa = text.slice(0, e);
        const exponent = Number(text.slice(e + 1));
        const dot = mantissa.indexOf(".");
        const all = mantissa.replace(".", "");
        const integerLength = (dot < 0 ? mantissa.length : dot) + exponent;
        if (integerLength <= 0) digits = `0.${"0".repeat(-integerLength)}${all}`;
        else if (integerLength >= all.length) digits = all + "0".repeat(integerLength - all.length);
        else digits = `${all.slice(0, integerLength)}.${all.slice(integerLength)}`;
    }
    return value < 0 ? `-${digits}` : digits;
}

function warnInvalidCountdown(countdown: number, type: string): void {
    const suffix = ".\nTimeout duration was set to 1.";
    let message: string;
    if (type === "TimeoutOverflowWarning") {
        message = Number.isFinite(countdown)
            ? `${plainNumber(countdown)} does not fit into a 32-bit signed integer${suffix}`
            : `Infinity does not fit into a 32-bit signed integer${suffix}`;
    } else if (type === "TimeoutNegativeWarning") {
        message = Number.isFinite(countdown) ? `${plainNumber(countdown)} is a negative number${suffix}` : `-Infinity is a negative number${suffix}`;
    } else {
        message = `NaN is not a number${suffix}`;
    }
    g.process.emitWarning(message, type);
}

/** `js_value_to_countdown` with the one-millisecond overflow behavior of `setTimeout`. */
function countdownOf(value: Dynamic): number {
    const countdown = +value;
    if (countdown >= 1 && countdown <= MAX_COUNTDOWN) return Math.trunc(countdown);
    if (countdown > MAX_COUNTDOWN) {
        warnInvalidCountdown(countdown, "TimeoutOverflowWarning");
    } else if (countdown < 0 && !warnedNegativeNumber) {
        warnedNegativeNumber = true;
        warnInvalidCountdown(countdown, "TimeoutNegativeWarning");
    } else if (typeof value === "number" && Number.isNaN(countdown) && !warnedNotNumber) {
        warnedNotNumber = true;
        warnInvalidCountdown(countdown, "TimeoutNaNWarning");
    }
    return 1;
}

function schedule(kind: number, name: string, callback: Dynamic, delay: Dynamic, args: Dynamic[]): Dynamic {
    if (typeof callback !== "function") {
        throw codedError("ERR_INVALID_ARG_TYPE", `${name} expects a function`, TypeError);
    }
    const countdown = countdownOf(delay);
    if (!fake.active) {
        if (kind === KIND_TIMEOUT) return real.setTimeout(callback, countdown, ...args);
        const handle = real.setInterval(callback, countdown, ...args);
        realIntervals.add(handle);
        return handle;
    }
    return newTimer(kind, countdown, callback, args);
}

/** The event loop's `setInterval` handles, which do not tell themselves apart from
 * `setTimeout`'s, for `timerInfo`. */
const realIntervals = new WeakSet<object>();

/** The prototypes of the event loop's own timer handles. */
const realTimeoutProto = (() => {
    const probe = real.setTimeout(() => {}, MAX_COUNTDOWN);
    real.clearTimeout(probe);
    return Object.getPrototypeOf(probe);
})();
const realImmediateProto = (() => {
    const probe = real.setImmediate(() => {});
    real.clearImmediate(probe);
    return Object.getPrototypeOf(probe);
})();

/** What Bun's formatter prints for a timer object (`Timeout (#1)`, `Timeout (#2, repeats)`,
 * `Immediate (#3)`): its kind and id, for the fake timers and the event loop's handles alike;
 * `undefined` for anything else. */
export function timerInfo(value: unknown): { kind: "timeout" | "interval" | "immediate"; id: number } | undefined {
    if (typeof value !== "object" || value === null) return undefined;
    const record = findRecord(value);
    if (record !== undefined) return { kind: record.kind === KIND_INTERVAL ? "interval" : "timeout", id: record.id };
    const proto = Object.getPrototypeOf(value);
    if (proto === realTimeoutProto) return { kind: realIntervals.has(value) ? "interval" : "timeout", id: +(value as Dynamic) };
    if (proto === realImmediateProto) return { kind: "immediate", id: +(value as Dynamic) };
    return undefined;
}

/** The timer a `clearTimeout`/`clearInterval` argument names, when this module created it. */
function namedRecord(value: Dynamic): TimerRecord | undefined {
    if (typeof value === "object" && value !== null) return findRecord(value);
    if (typeof value === "number") {
        return Number.isInteger(value) && value >= 1 ? byId.get(value) : undefined;
    }
    if (typeof value === "string" && /^[1-9][0-9]*$/.test(value)) return byId.get(Number(value));
    return undefined;
}

function clear(value: Dynamic, clearReal: (handle: Dynamic) => void): void {
    const record = namedRecord(value);
    if (record !== undefined) cancel(record);
    else clearReal(value);
}

/** `setTimeout`: on the fake clock while fake timers are active, else on the event loop. The
 * global and `node:timers` export are this function. */
export function setTimeout(callback: Dynamic, ...rest: Dynamic[]): Dynamic {
    return schedule(KIND_TIMEOUT, "setTimeout", callback, rest[0], rest.slice(1));
}

/** `setInterval`, fake-aware as `setTimeout`. */
export function setInterval(callback: Dynamic, ...rest: Dynamic[]): Dynamic {
    return schedule(KIND_INTERVAL, "setInterval", callback, rest[0], rest.slice(1));
}

/** `clearTimeout`: cancels a fake timer or an event-loop one. */
export function clearTimeout(timeout: Dynamic): void {
    clear(timeout, real.clearTimeout);
}

/** `clearInterval`, as `clearTimeout`. */
export function clearInterval(interval: Dynamic): void {
    clear(interval, real.clearInterval);
}

// `util.promisify(setTimeout)` is `timers/promises`' (Bun: an enumerable, non-configurable getter).
const promisifyCustom = Symbol.for("nodejs.util.promisify.custom");
Object.defineProperty(setTimeout, promisifyCustom, { get: () => timersPromises.setTimeout, enumerable: true, configurable: false });
Object.defineProperty(setInterval, promisifyCustom, { get: () => timersPromises.setInterval, enumerable: true, configurable: false });

g.setTimeout = setTimeout;
g.setInterval = setInterval;
g.clearTimeout = clearTimeout;
g.clearInterval = clearInterval;

// ---------------------------------------------------------------------------------------
// The jest/vi functions.
// ---------------------------------------------------------------------------------------

function invalidArguments(message: string): Error {
    return codedError("ERR_INVALID_ARG_TYPE", message, TypeError);
}

function errorUnlessFakeTimers(): void {
    if (!fake.active) throw new Error("Fake timers are not active. Call useFakeTimers() first.");
}

/** The time value of a `Date`, or `undefined` for anything else. */
function dateValue(value: Dynamic): number | undefined {
    if (typeof value !== "object" || value === null) return undefined;
    try {
        return Date.prototype.getTime.call(value);
    } catch {
        return undefined;
    }
}

/** `Object.hasOwn(setTimeout, "clock")` tells testing-library that fake timers are on. */
function setFakeTimerMarker(enabled: boolean): void {
    const target = g.setTimeout;
    if ((typeof target !== "object" && typeof target !== "function") || target === null) return;
    if (enabled) Reflect.defineProperty(target, "clock", { value: true, writable: true, enumerable: true, configurable: true });
    else Reflect.deleteProperty(target, "clock");
}

/** A number as Rust's `{:.0}` prints it: rounded half to even, `inf` for infinities. */
function roundedNumber(value: number): string {
    if (Number.isNaN(value)) return "NaN";
    if (value === Number.POSITIVE_INFINITY) return "inf";
    if (value === Number.NEGATIVE_INFINITY) return "-inf";
    let rounded = Math.round(value);
    if (rounded - value === 0.5 && rounded % 2 !== 0) rounded -= 1;
    const digits = BigInt(Math.abs(rounded)).toString();
    return value < 0 || Object.is(value, -0) ? `-${digits}` : digits;
}

/** `useFakeTimers(options?)`: timers created from now on run on a fake clock that starts at 0,
 * and `Date.now()` starts at `options.now` (default: the current time). Returns `this`. */
export function useFakeTimers(this: Dynamic, ...args: Dynamic[]): Dynamic {
    // The real wall clock with its fraction (`WallTime::now`), whatever `Date` is told.
    let jsNow = time.time() * 1000;
    const options = args[0];
    if (args.length > 0 && options !== undefined) {
        if (typeof options === "string") {
            // Jest 26 compat: useFakeTimers("modern" | "legacy").
        } else if ((typeof options !== "object" && typeof options !== "function") || options === null) {
            throw invalidArguments("useFakeTimers() expects an options object");
        } else {
            const now = options.now;
            if (now !== undefined) {
                const date = typeof now === "number" ? undefined : dateValue(now);
                if (typeof now === "number") jsNow = now;
                else if (date !== undefined) jsNow = date;
                else throw invalidArguments("'now' must be a number or Date");
                if (!Number.isFinite(jsNow)) throw invalidArguments("'now' must be a finite number or a valid Date");
            }
        }
    }
    setFakeTimerMarker(true);
    setNow(0, 0, jsNow);
    return this;
}

/** `useRealTimers()`: drops every fake timer and goes back to the real clocks. */
export function useRealTimers(this: Dynamic): Dynamic {
    clearFakeTimers();
    clearNow();
    setFakeTimerMarker(false);
    return this;
}

/** `advanceTimersToNextTimer()`: runs the next fake timer, moving the clock to it. */
export function advanceTimersToNextTimer(this: Dynamic): Dynamic {
    errorUnlessFakeTimers();
    executeNext();
    return this;
}

/** `advanceTimersByTime(ms)`: moves the fake clock `ms` forward, running the timers due. */
export function advanceTimersByTime(this: Dynamic, ms: Dynamic): Dynamic {
    errorUnlessFakeTimers();
    if (typeof ms !== "number") throw invalidArguments("advanceTimersByTime() expects a number of milliseconds");
    const maxAdvance = 4294967295;
    if (Number.isNaN(ms) || ms < 0 || ms > maxAdvance) {
        throw invalidArguments(
            `advanceTimersByTime() ms is out of range. It must be >= 0 and <= ${maxAdvance}. Received ${roundedNumber(ms)}`,
        );
    }
    // `setTimeout(fn, 0)` is armed 1ms ahead, and advanceTimersByTime(0) is expected to run it.
    const advance = ms === 0 ? 1 : ms;
    let targetMs = fake.nowMs + Math.floor(advance);
    let targetNs = fake.nowNs + Math.floor((advance * 1e6) % 1e6);
    if (targetNs >= 1e6) {
        targetMs += 1;
        targetNs -= 1e6;
    }
    try {
        executeUntil(targetMs, targetNs);
    } finally {
        // A callback can turn fake timers off or move the clock past the target.
        if (fake.active && !(fake.nowMs > targetMs || (fake.nowMs === targetMs && fake.nowNs > targetNs))) {
            setNow(targetMs, targetNs);
        }
    }
    return this;
}

/** `runOnlyPendingTimers()`: runs the timers due up to the latest one pending now. */
export function runOnlyPendingTimers(this: Dynamic): Dynamic {
    errorUnlessFakeTimers();
    const heap = fake.heap;
    if (heap.length > 0) {
        let last = heap[0];
        for (const record of heap) {
            if (before(last, record)) last = record;
        }
        executeUntil(last.deadlineMs, last.deadlineNs);
    }
    return this;
}

/** `runAllTimers()`: runs fake timers until none is left. */
export function runAllTimers(this: Dynamic): Dynamic {
    errorUnlessFakeTimers();
    while (executeNext()) {}
    return this;
}

/** `getTimerCount()`: the number of pending fake timers. */
export function getTimerCount(): number {
    errorUnlessFakeTimers();
    return fake.heap.length;
}

/** `clearAllTimers()`: drops every pending fake timer. */
export function clearAllTimers(this: Dynamic): Dynamic {
    errorUnlessFakeTimers();
    clearFakeTimers();
    return this;
}

/** `isFakeTimers()`: whether fake timers are active. */
export function isFakeTimers(): boolean {
    return fake.active;
}

/** `setSystemTime(time?)`: what `Date.now()` returns from now on (a number or a `Date`);
 * no argument, `NaN` or an invalid `Date` goes back to the real time. Works without fake
 * timers; with them, the fake clock keeps ticking from the new time. */
export function setSystemTime(this: Dynamic, ...args: Dynamic[]): Dynamic {
    const value = args[0];
    const date = dateValue(value);
    const ms = date !== undefined ? date : typeof value === "number" ? value : Number.NaN;
    if (ms === Number.POSITIVE_INFINITY || ms === Number.NEGATIVE_INFINITY) {
        throw invalidArguments("setSystemTime() expects a finite number or a Date");
    }
    setDateNow(ms);
    if (fake.active) {
        if (Number.isNaN(ms)) {
            mockClock.timeOrigin = undefined;
        } else {
            fake.dateNowOffset = ms - fake.nowMs;
            mockClock.timeOrigin = fake.dateNowOffset;
        }
    }
    return this;
}

/** `now()`: `Date.now()`. */
export function now(): number {
    return Date.now();
}
