// node:perf_hooks — the User Timing timeline (marks, measures), PerformanceObserver,
// `timerify` and HdrHistogram-compatible histograms (Node.js lib/perf_hooks.js,
// lib/internal/perf/{performance,usertiming,observe,timerify}.js, lib/internal/histogram.js).
//
// The clock is the event loop's monotonic clock (`internal:loop` `now()`, milliseconds
// since the runtime started), so `performance.now()` agrees with timer deadlines;
// `timeOrigin` is the wall-clock time of that start. While `bun:test`'s fake timers run, both
// come from the fake clock (`internal:mock-clock`). Histograms reproduce HdrHistogram_c's
// bucket layout (`lowest`, `highest`, `figures`), so `min`/`max`/`mean`/`stddev`/
// `percentile(s)` match Node for the same recorded values.
//
// Not provided: `performance.nodeTiming`, `eventLoopUtilization` (the loop does not
// measure its idle time), resource timing entries (`markResourceTiming`), and GC/HTTP/DNS
// entry producers. `detail` values are stored as given (no `structuredClone` yet).

import * as time from "py:time";
import { now as realLoopNow } from "internal:loop";
import { mockClock, mockedPerformanceNow } from "internal:mock-clock";
import { EventTarget } from "internal:event-target";
import { codedError, invalidArgType, invalidArgValue, missingArgs, outOfRange } from "internal:errors";
import { validateFunction, validateInteger, validateNumber, validateObject } from "internal:validators";
import { ObjectFreeze } from "internal:primordials";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const kConstruct = Symbol("kConstruct");
const kSupportedEntryTypes = ObjectFreeze(["dns", "function", "gc", "http", "http2", "mark", "measure", "net", "resource"]);

const timeOrigin: number = time.time() * 1000 - realLoopNow();

/** The performance clock: the loop's monotonic clock, or the fake timers' clock. */
function loopNow(): number {
	return mockClock.active ? mockedPerformanceNow() : realLoopNow();
}

/** `performance.timeOrigin`: the fake clock's origin while one is set. */
function currentTimeOrigin(): number {
	return mockClock.timeOrigin ?? timeOrigin;
}

function illegalConstructor(): Error {
	return codedError("ERR_ILLEGAL_CONSTRUCTOR", "Illegal constructor", TypeError);
}

function invalidTimestamp(value: unknown): Error {
	return codedError("ERR_PERFORMANCE_INVALID_TIMESTAMP", `${value} is not a valid timestamp`, TypeError);
}

function invalidMeasureOptions(message: string): Error {
	return codedError("ERR_PERFORMANCE_MEASURE_INVALID_OPTIONS", message, TypeError);
}

export class PerformanceEntry {
	#name: string;
	#type: string;
	#start: number;
	#duration: number;
	#detail: unknown;

	constructor(token?: unknown, name?: string, type?: string, start?: number, duration?: number, detail?: unknown) {
		if (token !== kConstruct) throw illegalConstructor();
		this.#name = name as string;
		this.#type = type as string;
		this.#start = start as number;
		this.#duration = duration as number;
		this.#detail = detail;
	}

	get name(): string {
		return this.#name;
	}

	get entryType(): string {
		return this.#type;
	}

	get startTime(): number {
		return this.#start;
	}

	get duration(): number {
		return this.#duration;
	}

	get detail(): unknown {
		return this.#detail;
	}

	toJSON(): Dynamic {
		return { name: this.#name, entryType: this.#type, startTime: this.#start, duration: this.#duration, detail: this.#detail };
	}

	get [Symbol.toStringTag](): string {
		return "PerformanceEntry";
	}
}

/** Name → startTime of the latest mark with that name (what `measure` resolves). */
const markTimings = new Map<string, number>();
let markBuffer: PerformanceEntry[] = [];
let measureBuffer: PerformanceEntry[] = [];

export class PerformanceMark extends PerformanceEntry {
	constructor(name: string, options?: { startTime?: number; detail?: unknown } | null) {
		if (arguments.length === 0) throw missingArgs("name");
		const text = `${name}`;
		const opts = options ?? {};
		validateObject(opts, "options");
		const startTime = opts.startTime ?? loopNow();
		validateNumber(startTime, "startTime");
		if (startTime < 0) throw invalidTimestamp(startTime);
		markTimings.set(text, startTime);
		super(kConstruct, text, "mark", startTime, 0, opts.detail ?? null);
	}

	get [Symbol.toStringTag](): string {
		return "PerformanceMark";
	}
}

export class PerformanceMeasure extends PerformanceEntry {
	constructor(token?: unknown, name?: string, start?: number, duration?: number, detail?: unknown) {
		if (token !== kConstruct) throw illegalConstructor();
		super(kConstruct, name, "measure", start, duration, detail);
	}

	get [Symbol.toStringTag](): string {
		return "PerformanceMeasure";
	}
}

/** An entry of a type this module only forwards to observers (`function`). */
class PerformanceNodeEntry extends PerformanceEntry {}

function sortByStart(entries: PerformanceEntry[]): PerformanceEntry[] {
	return entries.slice().sort((a, b) => a.startTime - b.startTime);
}

function filterEntries(entries: PerformanceEntry[], name?: string, type?: string): PerformanceEntry[] {
	return entries.filter((e) => (name === undefined || e.name === name) && (type === undefined || e.entryType === type));
}

export class PerformanceObserverEntryList {
	#entries: PerformanceEntry[];

	constructor(token?: unknown, entries?: PerformanceEntry[]) {
		if (token !== kConstruct) throw illegalConstructor();
		this.#entries = sortByStart(entries as PerformanceEntry[]);
	}

	getEntries(): PerformanceEntry[] {
		return this.#entries.slice();
	}

	getEntriesByType(type: string): PerformanceEntry[] {
		if (arguments.length === 0) throw missingArgs("type");
		return filterEntries(this.#entries, undefined, `${type}`);
	}

	getEntriesByName(name: string, type?: string): PerformanceEntry[] {
		if (arguments.length === 0) throw missingArgs("name");
		return filterEntries(this.#entries, `${name}`, type === undefined ? undefined : `${type}`);
	}
}

const observers = new Set<PerformanceObserver>();
const pendingObservers = new Set<PerformanceObserver>();
let dispatchQueued = false;

/** Delivers observer buffers from the check phase, as Node does. */
function queueDispatch(): void {
	if (dispatchQueued) return;
	dispatchQueued = true;
	(globalThis as Dynamic).setImmediate(() => {
		dispatchQueued = false;
		const pending = [...pendingObservers];
		pendingObservers.clear();
		for (const observer of pending) observer._dispatch();
	});
}

function enqueue(entry: PerformanceEntry): void {
	for (const observer of observers) observer._maybeBuffer(entry);
}

const kTypeSingle = 1;
const kTypeMultiple = 2;

export class PerformanceObserver {
	#callback: (list: PerformanceObserverEntryList, observer: PerformanceObserver) => void;
	#buffer: PerformanceEntry[] = [];
	#entryTypes = new Set<string>();
	#type: number | undefined = undefined;

	constructor(callback: (list: PerformanceObserverEntryList, observer: PerformanceObserver) => void) {
		validateFunction(callback, "callback");
		this.#callback = callback;
	}

	static get supportedEntryTypes(): readonly string[] {
		return kSupportedEntryTypes;
	}

	observe(options: { entryTypes?: string[]; type?: string; buffered?: boolean } = {}): void {
		validateObject(options, "options");
		const { entryTypes, type, buffered } = options;
		if (entryTypes === undefined && type === undefined) throw missingArgs("options.entryTypes", "options.type");
		if (entryTypes != null && type != null) {
			throw invalidArgValue("options.entryTypes", entryTypes, "options.entryTypes can not set with options.type together");
		}
		switch (this.#type) {
			case undefined:
				if (entryTypes !== undefined) this.#type = kTypeMultiple;
				if (type !== undefined) this.#type = kTypeSingle;
				break;
			case kTypeSingle:
				if (entryTypes !== undefined) throw new DOMException("PerformanceObserver can not change to multiple observations", "InvalidModificationError");
				break;
			case kTypeMultiple:
				if (type !== undefined) throw new DOMException("PerformanceObserver can not change to single observation", "InvalidModificationError");
				break;
		}
		if (this.#type === kTypeMultiple) {
			if (!Array.isArray(entryTypes)) throw invalidArgType("options.entryTypes", "string[]", entryTypes);
			this.#entryTypes.clear();
			for (const entryType of entryTypes) {
				if (kSupportedEntryTypes.includes(entryType)) this.#entryTypes.add(entryType);
			}
		} else {
			if (!kSupportedEntryTypes.includes(type as string)) return;
			this.#entryTypes.add(type as string);
			if (buffered) {
				const buffer = type === "mark" ? markBuffer : type === "measure" ? measureBuffer : [];
				this.#buffer.push(...buffer);
				pendingObservers.add(this);
				queueDispatch();
			}
		}
		if (this.#entryTypes.size > 0) observers.add(this);
		else this.disconnect();
	}

	disconnect(): void {
		observers.delete(this);
		pendingObservers.delete(this);
		this.#buffer = [];
		this.#entryTypes.clear();
		this.#type = undefined;
	}

	takeRecords(): PerformanceEntry[] {
		const list = this.#buffer;
		this.#buffer = [];
		return list;
	}

	/** Buffers `entry` when this observer watches its type. */
	_maybeBuffer(entry: PerformanceEntry): void {
		if (!this.#entryTypes.has(entry.entryType)) return;
		this.#buffer.push(entry);
		pendingObservers.add(this);
		queueDispatch();
	}

	/** Whether this observer watches entries of `type`. */
	_observes(type: string): boolean {
		return this.#entryTypes.has(type);
	}

	/** Calls the callback with the buffered entries. */
	_dispatch(): void {
		this.#callback(new PerformanceObserverEntryList(kConstruct, this.takeRecords()), this);
	}
}

/** A mark's time, a timestamp, or a `DOMException` SyntaxError for an unknown mark. */
function getMark(name: unknown): number | undefined {
	if (name === undefined) return undefined;
	if (typeof name === "number") {
		if (name < 0) throw invalidTimestamp(name);
		return name;
	}
	const text = `${name}`;
	const ts = markTimings.get(text);
	if (ts === undefined) throw new DOMException(`The "${text}" performance mark has not been set`, "SyntaxError");
	return ts;
}

type MeasureOptions = { start?: string | number; end?: string | number; duration?: number; detail?: unknown };

function calculateStartDuration(startOrMeasureOptions: Dynamic, endMark: unknown): { start: number; duration: number } {
	if (startOrMeasureOptions === null) startOrMeasureOptions = undefined;
	const isOptions = typeof startOrMeasureOptions === "object" && Object.keys(startOrMeasureOptions).length > 0;
	if (isOptions) {
		const { start, end, duration } = startOrMeasureOptions as MeasureOptions;
		if (endMark !== undefined) throw invalidMeasureOptions("endMark must not be specified");
		if (start !== undefined && end !== undefined && duration !== undefined) {
			throw invalidMeasureOptions("Must not have options.start, options.end, and options.duration specified");
		}
	}
	const options: MeasureOptions | undefined = isOptions ? startOrMeasureOptions : undefined;
	let endTime: number;
	if (endMark !== undefined) endTime = getMark(endMark) as number;
	else if (options?.end !== undefined) endTime = getMark(options.end) as number;
	else if (options?.start !== undefined && options?.duration !== undefined) {
		endTime = (getMark(options.start) as number) + (getMark(options.duration) as number);
	} else endTime = loopNow();
	let start: number;
	if (options?.start !== undefined) start = getMark(options.start) as number;
	else if (options?.duration !== undefined) start = endTime - (getMark(options.duration) as number);
	else if (typeof startOrMeasureOptions === "string") start = getMark(startOrMeasureOptions) as number;
	else start = 0;
	return { start, duration: endTime - start };
}

let resourceTimingBufferSize = 250;

export class Performance extends EventTarget {
	constructor(token?: unknown) {
		if (token !== kConstruct) throw illegalConstructor();
		super();
	}

	get timeOrigin(): number {
		return currentTimeOrigin();
	}

	now(): number {
		return loopNow();
	}

	mark(name: string, options?: { startTime?: number; detail?: unknown }): PerformanceMark {
		if (arguments.length === 0) throw missingArgs("name");
		const mark = new PerformanceMark(name, options);
		markBuffer.push(mark);
		enqueue(mark);
		return mark;
	}

	measure(name: string, startOrMeasureOptions?: string | MeasureOptions, endMark?: string): PerformanceMeasure {
		if (arguments.length === 0) throw missingArgs("name");
		const { start, duration } = calculateStartDuration(startOrMeasureOptions, endMark);
		let detail: unknown = null;
		if (startOrMeasureOptions !== null && typeof startOrMeasureOptions === "object") detail = startOrMeasureOptions.detail ?? null;
		const measure = new PerformanceMeasure(kConstruct, `${name}`, start, duration, detail);
		measureBuffer.push(measure);
		enqueue(measure);
		return measure;
	}

	clearMarks(name?: string): void {
		if (name === undefined) {
			markBuffer = [];
			markTimings.clear();
			return;
		}
		const text = `${name}`;
		markTimings.delete(text);
		markBuffer = markBuffer.filter((e) => e.name !== text);
	}

	clearMeasures(name?: string): void {
		if (name === undefined) {
			measureBuffer = [];
			return;
		}
		const text = `${name}`;
		measureBuffer = measureBuffer.filter((e) => e.name !== text);
	}

	/** No resource entries are ever buffered here, so there is nothing to clear. */
	clearResourceTimings(): void {}

	setResourceTimingBufferSize(maxSize: number): void {
		if (arguments.length === 0) throw missingArgs("maxSize");
		validateInteger(maxSize, "maxSize", 0);
		resourceTimingBufferSize = maxSize;
	}

	getEntries(): PerformanceEntry[] {
		return sortByStart([...markBuffer, ...measureBuffer]);
	}

	getEntriesByName(name: string, type?: string): PerformanceEntry[] {
		if (arguments.length === 0) throw missingArgs("name");
		const text = `${name}`;
		if (type !== undefined) {
			const kind = `${type}`;
			if (kind === "mark") return sortByStart(filterEntries(markBuffer, text));
			if (kind === "measure") return sortByStart(filterEntries(measureBuffer, text));
			return [];
		}
		return sortByStart(filterEntries([...markBuffer, ...measureBuffer], text));
	}

	getEntriesByType(type: string): PerformanceEntry[] {
		if (arguments.length === 0) throw missingArgs("type");
		const kind = `${type}`;
		if (kind === "mark") return sortByStart(markBuffer);
		if (kind === "measure") return sortByStart(measureBuffer);
		return [];
	}

	timerify<F extends (...args: Dynamic[]) => Dynamic>(fn: F, options: { histogram?: RecordableHistogram } = {}): F {
		return timerify(fn, options);
	}

	toJSON(): Dynamic {
		return { timeOrigin: currentTimeOrigin() };
	}
}

export const performance = new Performance(kConstruct);

/** Whether an observer watches entries of `type` (Node's internal `hasObserver`); producers
 * such as `node:net` time their work only then. */
export function hasObserver(type: string): boolean {
	for (const observer of observers) {
		if (observer._observes(type)) return true;
	}
	return false;
}

/** Node's internal `startPerf`: stamps `target[key]` with `context` and the start time. */
export function startPerf(target: Dynamic, key: symbol, context: Dynamic): void {
	target[key] = { ...context, startTime: loopNow() };
}

/** Node's internal `stopPerf`: an entry for observers from the context `startPerf` stamped,
 * its detail joined by the one `end` adds. */
export function stopPerf(target: Dynamic, key: symbol, end: Dynamic = {}): void {
	const context = target[key];
	if (!context) return;
	const { startTime } = context;
	enqueue(new PerformanceNodeEntry(kConstruct, context.name, context.type, startTime, loopNow() - startTime, { ...context.detail, ...end.detail }));
}

/** Wraps `fn` so every call adds a `function` entry for observers (and its duration in ns to `histogram`). */
export function timerify<F extends (...args: Dynamic[]) => Dynamic>(fn: F, options: { histogram?: RecordableHistogram } = {}): F {
	validateFunction(fn, "fn");
	validateObject(options, "options");
	const { histogram } = options;
	if (histogram !== undefined && !(histogram instanceof RecordableHistogram)) {
		throw invalidArgType("options.histogram", "RecordableHistogram", histogram);
	}
	const complete = (start: number, args: Dynamic[]) => {
		const duration = loopNow() - start;
		if (histogram !== undefined) histogram.record(Math.max(1, Math.ceil(duration * 1e6)));
		const entry: Dynamic = new PerformanceNodeEntry(kConstruct, fn.name, "function", start, duration, args);
		for (let n = 0; n < args.length; n++) entry[n] = args[n];
		enqueue(entry);
	};
	const wrapped = function (this: unknown, ...args: Dynamic[]): Dynamic {
		const start = loopNow();
		const result = new.target !== undefined ? new (fn as Dynamic)(...args) : fn.apply(this, args);
		if (new.target === undefined && result !== null && typeof result === "object" && typeof result.finally === "function") {
			return result.finally(() => complete(start, args));
		}
		complete(start, args);
		return result;
	};
	Object.defineProperty(wrapped, "name", { value: `timerified ${fn.name}`, configurable: true });
	Object.defineProperty(wrapped, "length", { value: fn.length, configurable: true });
	return wrapped as Dynamic;
}

// ---------------------------------------------------------------------------------------
// Histograms (HdrHistogram_c layout).
// ---------------------------------------------------------------------------------------

const INT64_MAX_NUMBER = 2 ** 63;
const INT64_MAX_BIGINT = 9223372036854775807n;

/** Bits needed for the non-negative integer `x` (exact up to 2^53). */
function bitLength(x: number): number {
	if (x < 1) return 0;
	let n = Math.floor(Math.log2(x));
	if (2 ** n > x) n--;
	else if (2 ** (n + 1) <= x) n++;
	return n + 1;
}

/** HdrHistogram's value ↔ counts-index arithmetic and sparse counts. */
class HdrCore {
	unitMagnitude: number;
	subBucketHalfCountMagnitude: number;
	subBucketCount: number;
	subBucketHalfCount: number;
	subBucketMaskBits: number;
	countsLen: number;
	counts = new Map<number, number>();
	totalCount = 0;
	minValue = INT64_MAX_NUMBER;
	maxValue = 0;

	constructor(lowest: number, highest: number, figures: number) {
		const largestSingleUnit = 2 * 10 ** figures;
		const subBucketCountMagnitude = Math.ceil(Math.log2(largestSingleUnit));
		this.subBucketHalfCountMagnitude = (subBucketCountMagnitude > 1 ? subBucketCountMagnitude : 1) - 1;
		this.unitMagnitude = bitLength(lowest) - 1;
		this.subBucketCount = 2 ** (this.subBucketHalfCountMagnitude + 1);
		this.subBucketHalfCount = this.subBucketCount / 2;
		this.subBucketMaskBits = bitLength((this.subBucketCount - 1) * 2 ** this.unitMagnitude);
		let smallestUntrackable = this.subBucketCount * 2 ** this.unitMagnitude;
		let buckets = 1;
		while (smallestUntrackable <= highest) {
			if (smallestUntrackable > INT64_MAX_NUMBER / 2) {
				buckets++;
				break;
			}
			smallestUntrackable *= 2;
			buckets++;
		}
		this.countsLen = (buckets + 1) * this.subBucketHalfCount;
	}

	bucketIndex(value: number): number {
		return Math.max(bitLength(value), this.subBucketMaskBits) - this.unitMagnitude - (this.subBucketHalfCountMagnitude + 1);
	}

	subBucketIndex(value: number, bucket: number): number {
		return Math.floor(value / 2 ** (bucket + this.unitMagnitude));
	}

	countsIndexFor(value: number): number {
		const bucket = this.bucketIndex(value);
		const sub = this.subBucketIndex(value, bucket);
		return (bucket + 1) * 2 ** this.subBucketHalfCountMagnitude + (sub - this.subBucketHalfCount);
	}

	valueAtIndex(index: number): number {
		let bucket = Math.floor(index / 2 ** this.subBucketHalfCountMagnitude) - 1;
		let sub = (index % this.subBucketHalfCount) + this.subBucketHalfCount;
		if (bucket < 0) {
			sub -= this.subBucketHalfCount;
			bucket = 0;
		}
		return sub * 2 ** (bucket + this.unitMagnitude);
	}

	lowestEquivalent(value: number): number {
		const bucket = this.bucketIndex(value);
		const sub = this.subBucketIndex(value, bucket);
		return sub * 2 ** (bucket + this.unitMagnitude);
	}

	rangeSize(value: number): number {
		const bucket = this.bucketIndex(value);
		const sub = this.subBucketIndex(value, bucket);
		return 2 ** (this.unitMagnitude + (sub >= this.subBucketCount ? bucket + 1 : bucket));
	}

	highestEquivalent(value: number): number {
		return this.lowestEquivalent(value) + this.rangeSize(value) - 1;
	}

	medianEquivalent(value: number): number {
		return this.lowestEquivalent(value) + Math.floor(this.rangeSize(value) / 2);
	}

	record(value: number, count = 1): boolean {
		if (value < 0) return false;
		const index = this.countsIndexFor(value);
		if (index < 0 || index >= this.countsLen) return false;
		this.counts.set(index, (this.counts.get(index) ?? 0) + count);
		this.totalCount += count;
		if (value < this.minValue && value !== 0) this.minValue = value;
		if (value > this.maxValue) this.maxValue = value;
		return true;
	}

	reset(): void {
		this.counts.clear();
		this.totalCount = 0;
		this.minValue = INT64_MAX_NUMBER;
		this.maxValue = 0;
	}

	/** `[index, count]` of the recorded buckets in index order. */
	recorded(): [number, number][] {
		return [...this.counts.entries()].sort((a, b) => a[0] - b[0]);
	}

	min(): number {
		if ((this.counts.get(0) ?? 0) > 0) return 0;
		return this.minValue === INT64_MAX_NUMBER ? INT64_MAX_NUMBER : this.lowestEquivalent(this.minValue);
	}

	max(): number {
		return this.maxValue === 0 ? 0 : this.highestEquivalent(this.maxValue);
	}

	mean(): number {
		let total = 0;
		for (const [index, count] of this.recorded()) total += count * this.medianEquivalent(this.valueAtIndex(index));
		return total / this.totalCount;
	}

	stddev(): number {
		const mean = this.mean();
		let geometric = 0;
		for (const [index, count] of this.recorded()) {
			const dev = this.medianEquivalent(this.valueAtIndex(index)) - mean;
			geometric += dev * dev * count;
		}
		return Math.sqrt(geometric / this.totalCount);
	}

	valueAtPercentile(percentile: number): number {
		const requested = percentile < 100 ? percentile : 100;
		const target = Math.max(Math.trunc((requested / 100) * this.totalCount + 0.5), 1);
		let cumulative = 0;
		let value = 0;
		for (const [index, count] of this.recorded()) {
			cumulative += count;
			if (cumulative >= target) {
				value = this.valueAtIndex(index);
				break;
			}
		}
		return percentile === 0 ? this.lowestEquivalent(value) : this.highestEquivalent(value);
	}

	/** HdrHistogram's percentile iteration with one tick per half distance. */
	percentiles(): [number, number][] {
		const out: [number, number][] = [];
		const recorded = this.recorded();
		const total = this.totalCount;
		let position = -1;
		let cumulative = 0;
		let count = 0;
		let value = 0;
		let toIterate = 0;
		let seenLast = false;
		const next = (): boolean => {
			if (!(cumulative < total) || ++position >= recorded.length) return false;
			count = recorded[position][1];
			cumulative += count;
			value = this.valueAtIndex(recorded[position][0]);
			return true;
		};
		for (;;) {
			if (!(cumulative < total)) {
				if (seenLast) break;
				seenLast = true;
				out.push([100, value]);
				continue;
			}
			if (position === -1 && !next()) break;
			do {
				if (count !== 0 && toIterate <= (100 * cumulative) / total) {
					const reported = toIterate;
					const halfDistance = 2 ** (Math.trunc(Math.log(100 / (100 - toIterate)) / Math.log(2)) + 1);
					toIterate += 100 / halfDistance;
					out.push([reported, value]);
					break;
				}
			} while (next());
		}
		return out;
	}
}

class Histogram {
	_core: HdrCore;
	_count = 0;
	_exceeds = 0;
	_prev = 0;

	constructor(token?: unknown, lowest = 1, highest = Number.MAX_SAFE_INTEGER, figures = 3) {
		if (token !== kConstruct) throw illegalConstructor();
		this._core = new HdrCore(lowest, highest, figures);
	}

	get count(): number {
		return this._count;
	}

	get countBigInt(): bigint {
		return BigInt(this._count);
	}

	get min(): number {
		return this._core.min();
	}

	get minBigInt(): bigint {
		const min = this._core.min();
		return min === INT64_MAX_NUMBER ? INT64_MAX_BIGINT : BigInt(min);
	}

	get max(): number {
		return this._core.max();
	}

	get maxBigInt(): bigint {
		return BigInt(this._core.max());
	}

	get mean(): number {
		return this._core.mean();
	}

	get exceeds(): number {
		return this._exceeds;
	}

	get exceedsBigInt(): bigint {
		return BigInt(this._exceeds);
	}

	get stddev(): number {
		return this._core.stddev();
	}

	percentile(percentile: number): number {
		validateNumber(percentile, "percentile");
		if (!(percentile > 0 && percentile <= 100)) throw outOfRange("percentile", "> 0 && <= 100", percentile);
		return this._core.valueAtPercentile(percentile);
	}

	percentileBigInt(percentile: number): bigint {
		return BigInt(this.percentile(percentile));
	}

	get percentiles(): Map<number, number> {
		return new Map(this._core.percentiles());
	}

	get percentilesBigInt(): Map<number, bigint> {
		return new Map(this._core.percentiles().map(([key, value]) => [key, BigInt(value)]));
	}

	reset(): void {
		this._core.reset();
		this._count = 0;
		this._exceeds = 0;
		this._prev = 0;
	}

	toJSON(): Dynamic {
		const percentiles: Dynamic = {};
		for (const [key, value] of this._core.percentiles()) percentiles[key] = value;
		return { count: this.count, min: this.min, max: this.max, mean: this.mean, exceeds: this.exceeds, stddev: this.stddev, percentiles };
	}

	_record(value: number): void {
		if (this._core.record(value)) this._count++;
		else this._exceeds++;
	}

	_recordDelta(): void {
		const stamp: number = time.monotonic_ns();
		if (this._prev > 0) {
			const delta = stamp - this._prev;
			if (delta > 0) this._record(delta);
		}
		this._prev = stamp;
	}
}

export class RecordableHistogram extends Histogram {
	constructor(token?: unknown, lowest?: number, highest?: number, figures?: number) {
		if (token !== kConstruct) throw illegalConstructor();
		super(kConstruct, lowest, highest, figures);
	}

	record(val: number | bigint): void {
		if (typeof val === "bigint") {
			if (val < 1n) throw outOfRange("val", ">= 1 && <= 9007199254740991", val);
			this._record(Number(val));
			return;
		}
		validateInteger(val, "val", 1);
		this._record(val);
	}

	recordDelta(): void {
		this._recordDelta();
	}

	add(other: RecordableHistogram): void {
		if (!(other instanceof RecordableHistogram)) throw invalidArgType("other", "RecordableHistogram", other);
		for (const [index, count] of other._core.recorded()) {
			if (!this._core.record(other._core.valueAtIndex(index), count)) this._exceeds += count;
		}
		this._count += other._count;
		this._exceeds += other._exceeds;
	}
}

/** `monitorEventLoopDelay`: records the time between loop-timer ticks while enabled. */
export class IntervalHistogram extends Histogram {
	#resolution: number;
	#timer: Dynamic = null;

	constructor(token?: unknown, resolution?: number) {
		if (token !== kConstruct) throw illegalConstructor();
		super(kConstruct);
		this.#resolution = resolution as number;
	}

	enable(): boolean {
		if (this.#timer !== null) return false;
		this._prev = 0;
		this.#timer = (globalThis as Dynamic).setInterval(() => this._recordDelta(), this.#resolution);
		this.#timer.unref();
		return true;
	}

	disable(): boolean {
		if (this.#timer === null) return false;
		(globalThis as Dynamic).clearInterval(this.#timer);
		this.#timer = null;
		return true;
	}
}

export function createHistogram(options: { lowest?: number | bigint; highest?: number | bigint; figures?: number } = {}): RecordableHistogram {
	validateObject(options, "options");
	const { lowest = 1, highest = Number.MAX_SAFE_INTEGER, figures = 3 } = options;
	if (typeof lowest !== "bigint") validateInteger(lowest, "options.lowest", 1, Number.MAX_SAFE_INTEGER);
	const low = Number(lowest);
	if (typeof highest !== "bigint") validateInteger(highest, "options.highest", 2 * low, Number.MAX_SAFE_INTEGER);
	else if (highest < 2n * BigInt(lowest)) throw invalidArgValue("options.highest", highest, "is invalid", RangeError);
	validateInteger(figures, "options.figures", 1, 5);
	return new RecordableHistogram(kConstruct, low, Number(highest), figures);
}

export function monitorEventLoopDelay(options: { resolution?: number } = {}): IntervalHistogram {
	validateObject(options, "options");
	const { resolution = 10 } = options;
	validateInteger(resolution, "options.resolution", 1);
	return new IntervalHistogram(kConstruct, resolution);
}

export const constants = {
	NODE_PERFORMANCE_GC_MAJOR: 4,
	NODE_PERFORMANCE_GC_MINOR: 1,
	NODE_PERFORMANCE_GC_INCREMENTAL: 8,
	NODE_PERFORMANCE_GC_WEAKCB: 16,
	NODE_PERFORMANCE_GC_FLAGS_NO: 0,
	NODE_PERFORMANCE_GC_FLAGS_CONSTRUCT_RETAINED: 2,
	NODE_PERFORMANCE_GC_FLAGS_FORCED: 4,
	NODE_PERFORMANCE_GC_FLAGS_SYNCHRONOUS_PHANTOM_PROCESSING: 8,
	NODE_PERFORMANCE_GC_FLAGS_ALL_AVAILABLE_GARBAGE: 16,
	NODE_PERFORMANCE_GC_FLAGS_ALL_EXTERNAL_MEMORY: 32,
	NODE_PERFORMANCE_GC_FLAGS_SCHEDULE_IDLE: 64,
};

export default {
	Performance,
	PerformanceEntry,
	PerformanceMark,
	PerformanceMeasure,
	PerformanceObserver,
	PerformanceObserverEntryList,
	createHistogram,
	monitorEventLoopDelay,
	timerify,
	performance,
	constants,
};
