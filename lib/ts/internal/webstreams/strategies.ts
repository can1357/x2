// internal:webstreams/strategies — `ByteLengthQueuingStrategy`, `CountQueuingStrategy` and the
// strategy-dictionary readers the stream constructors share.

import { type Dynamic, defineInspect, invalidThis, notEnoughArguments, webidl } from "internal:webstreams/util";

export type SizeAlgorithm = (chunk: unknown) => number;

/** `ExtractHighWaterMark`: the strategy's `highWaterMark`, or `defaultHWM` when absent. */
export function extractHighWaterMark(strategy: Dynamic, defaultHWM: number): number {
	const value = strategy.highWaterMark;
	if (value === undefined) return defaultHWM;
	const highWaterMark = Number(value);
	if (Number.isNaN(highWaterMark) || highWaterMark < 0) {
		throw new RangeError("The queuing strategy's highWaterMark must be a non-negative, non-NaN number");
	}
	return highWaterMark;
}

/** `ExtractSizeAlgorithm`: the strategy's `size` as a function of one chunk, or `undefined` (every chunk is 1). */
export function extractSizeAlgorithm(strategy: Dynamic): SizeAlgorithm | undefined {
	const size = strategy.size;
	if (size === undefined) return undefined;
	if (typeof size !== "function") throw new TypeError("The queuing strategy's 'size' property must be a function");
	return (chunk) => Number(size.call(undefined, chunk));
}

function readInit(init: Dynamic): number {
	if (init === undefined) throw notEnoughArguments();
	if (init === null || (typeof init !== "object" && typeof init !== "function")) {
		throw new TypeError("QueuingStrategyInit must be an object");
	}
	const value = init.highWaterMark;
	if (value === undefined) throw new TypeError("QueuingStrategyInit requires a 'highWaterMark' member");
	return Number(value);
}

/** The one `size` function of all `ByteLengthQueuingStrategy` objects. */
const byteLengthSize = {
	size(chunk: Dynamic): number {
		return chunk.byteLength;
	},
}.size;

/** The one `size` function of all `CountQueuingStrategy` objects. */
const countSize = {
	size(): number {
		return 1;
	},
}.size;

let byteLengthHWM: (value: unknown) => number | undefined;
let countHWM: (value: unknown) => number | undefined;

function isObject(value: unknown): value is object {
	return (typeof value === "object" && value !== null) || typeof value === "function";
}

export class ByteLengthQueuingStrategy {
	#highWaterMark: number;

	static {
		byteLengthHWM = (value) => (isObject(value) && #highWaterMark in value ? value.#highWaterMark : undefined);
	}

	constructor(init: Dynamic) {
		this.#highWaterMark = readInit(init);
	}

	get highWaterMark(): number {
		const value = byteLengthHWM(this);
		if (value === undefined) throw invalidThis("ByteLengthQueuingStrategy");
		return value;
	}

	get size(): (chunk: Dynamic) => number {
		if (byteLengthHWM(this) === undefined) throw invalidThis("ByteLengthQueuingStrategy");
		return byteLengthSize;
	}
}

export class CountQueuingStrategy {
	#highWaterMark: number;

	static {
		countHWM = (value) => (isObject(value) && #highWaterMark in value ? value.#highWaterMark : undefined);
	}

	constructor(init: Dynamic) {
		this.#highWaterMark = readInit(init);
	}

	get highWaterMark(): number {
		const value = countHWM(this);
		if (value === undefined) throw invalidThis("CountQueuingStrategy");
		return value;
	}

	get size(): () => number {
		if (countHWM(this) === undefined) throw invalidThis("CountQueuingStrategy");
		return countSize;
	}
}

webidl(ByteLengthQueuingStrategy, "ByteLengthQueuingStrategy", ["highWaterMark", "size"]);
webidl(CountQueuingStrategy, "CountQueuingStrategy", ["highWaterMark", "size"]);

defineInspect(ByteLengthQueuingStrategy, (self) => ({ highWaterMark: byteLengthHWM(self) }));
defineInspect(CountQueuingStrategy, (self) => ({ highWaterMark: countHWM(self) }));
