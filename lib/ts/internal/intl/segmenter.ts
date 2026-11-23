// internal:intl/segmenter — `Intl.Segmenter`, its `%Segments%` objects and
// `%SegmentIterator%`s, ported from JavaScriptCore's IntlSegmenter*.cpp, IntlSegments*.cpp,
// IntlSegmentIterator*.cpp and IntlSegmentDataObject (oven-sh/WebKit d6375c72, the revision
// Bun 1.4.4 builds). The break iterators live in crates/vm/src/js_runtime/intl/segmenter.rs,
// which reports boundaries as `[start, end, ruleStatus]` in UTF-16 indices.

import * as icu from "internal:icu";
import {
	Available,
	type Dynamic,
	canonicalizeLocaleList,
	finishConstructor,
	getOptionsObject,
	isObject,
	localeMatcherOption,
	resolveLocale,
	resolvedObject,
	stringOption,
	supportedLocalesOf,
	toNum,
	toStr,
} from "internal:intl/common";

type Granularity = "grapheme" | "word" | "sentence";

/** `UBRK_CHARACTER`, `UBRK_WORD` and `UBRK_SENTENCE`, by granularity. */
const breakIteratorTypes: Record<Granularity, number> = { grapheme: 0, word: 1, sentence: 3 };

/** `UBRK_WORD_NONE` and `UBRK_WORD_NONE_LIMIT`: the rule statuses of non-word segments. */
const wordNone = 0;
const wordNoneLimit = 100;

/** `Intl.Segmenter([locales [, options]])`: requires `new`. */
export function Segmenter(this: unknown, locales?: unknown, options?: unknown): object {
	if (new.target === undefined) throw new TypeError("calling Segmenter constructor without new is invalid");
	return Reflect.construct(SegmenterImpl, [locales, options], new.target);
}

class SegmenterImpl {
	/** The `UBreakIterator` without text that every `segment()` call clones. */
	#segmenter: unknown;
	#locale: string;
	#granularity: Granularity;

	/** `IntlSegmenter::initializeSegmenter`. */
	constructor(locales: unknown, optionsValue: unknown) {
		const requestedLocales = canonicalizeLocaleList(locales);
		const options = getOptionsObject(optionsValue);
		const localeMatcher = localeMatcherOption(options);
		const resolved = resolveLocale(Available.Segmenter, requestedLocales, localeMatcher, {}, [], () => []);
		if (resolved.locale === "") throw new TypeError("failed to initialize Segmenter due to invalid locale");
		this.#locale = resolved.locale;
		this.#granularity = stringOption(
			options,
			"granularity",
			["grapheme", "word", "sentence"],
			'granularity must be either "grapheme", "word", or "sentence"',
			"grapheme",
		) as Granularity;
		const segmenter = icu.segmenterOpen(breakIteratorTypes[this.#granularity], this.#locale);
		if (segmenter === undefined) throw new TypeError("failed to initialize Segmenter");
		this.#segmenter = segmenter;
	}

	/** Whether `value` is a Segmenter. */
	static is(value: unknown): value is SegmenterImpl {
		return isObject(value) && #segmenter in value;
	}

	/** `Intl.Segmenter.prototype.segment(string)`. */
	segment(string: unknown): Dynamic {
		if (!SegmenterImpl.is(this)) throw new TypeError("Intl.Segmenter.prototype.segment called on value that's not a Segmenter");
		const input = toStr(string);
		const segments = icu.segmentsCreate(this.#segmenter, input);
		if (segments === undefined) throw new TypeError("failed to initialize Segments");
		return new SegmentsImpl(segments, input, this.#granularity);
	}

	/** `Intl.Segmenter.prototype.resolvedOptions()`. */
	resolvedOptions(): Dynamic {
		if (!SegmenterImpl.is(this)) {
			throw new TypeError("Intl.Segmenter.prototype.resolvedOptions called on value that's not a Segmenter");
		}
		return resolvedObject([
			["locale", this.#locale],
			["granularity", this.#granularity],
		]);
	}
}

/** `CreateSegmentDataObject`: `segment`, `index`, `input`, and `isWordLike` for words. */
function segmentData(input: string, boundaries: number[], granularity: Granularity): Dynamic {
	const start = boundaries[0];
	const end = boundaries[1];
	if (granularity === "word") {
		const status = boundaries[2];
		return { segment: input.slice(start, end), index: start, input, isWordLike: !(status >= wordNone && status < wordNoneLimit) };
	}
	return { segment: input.slice(start, end), index: start, input };
}

/** `ToIntegerOrInfinity`. */
function toIntegerOrInfinity(value: unknown): number {
	const number = toNum(value);
	if (number !== number) return 0;
	return Math.trunc(number);
}

/** `%Segments%` (`IntlSegments`): the result of `segment()`. */
class SegmentsImpl {
	/** The break iterator over the input, which `containing()` moves. */
	#segments: unknown;
	#input: string;
	#granularity: Granularity;

	constructor(segments: unknown, input: string, granularity: Granularity) {
		this.#segments = segments;
		this.#input = input;
		this.#granularity = granularity;
	}

	/** Whether `value` is a Segments object. */
	static is(value: unknown): value is SegmentsImpl {
		return isObject(value) && #segments in value;
	}

	/** `%Segments.prototype%.containing(index)` (`IntlSegments::containing`). */
	containing(index: unknown): Dynamic {
		if (!SegmentsImpl.is(this)) throw new TypeError("%Segments.prototype%.containing called on value that's not a Segments");
		const value = toIntegerOrInfinity(index);
		if (value < 0 || value >= this.#input.length) return undefined;
		return segmentData(this.#input, icu.segmentsContaining(this.#segments, value), this.#granularity);
	}

	/** `%Segments.prototype%[@@iterator]()` (`IntlSegments::createSegmentIterator`). */
	[Symbol.iterator](): Dynamic {
		if (!SegmentsImpl.is(this)) throw new TypeError("%Segments.prototype%[@@iterator] called on value that's not a Segments");
		const iterator = icu.segmentIteratorCreate(this.#segments);
		if (iterator === undefined) throw new TypeError("failed to initialize SegmentIterator");
		return new SegmentIteratorImpl(iterator, this.#input, this.#granularity);
	}
}

/** `%SegmentIterator%` (`IntlSegmentIterator`). */
class SegmentIteratorImpl {
	/** The iterator's own break iterator, sharing the input's UTF-16 text. */
	#iterator: unknown;
	#input: string;
	#granularity: Granularity;

	constructor(iterator: unknown, input: string, granularity: Granularity) {
		this.#iterator = iterator;
		this.#input = input;
		this.#granularity = granularity;
	}

	/** `%SegmentIteratorPrototype%.next()` (`IntlSegmentIterator::next`). */
	next(): Dynamic {
		if (!(isObject(this) && #iterator in this)) {
			throw new TypeError("Intl.SegmentIterator.prototype.next called on value that's not a SegmentIterator");
		}
		const boundaries: number[] | undefined = icu.segmentIteratorNext(this.#iterator);
		if (boundaries === undefined) return { value: undefined, done: true };
		return { value: segmentData(this.#input, boundaries, this.#granularity), done: false };
	}
}

// %SegmentsPrototype% has only `containing` and @@iterator; %SegmentIteratorPrototype% has
// `next` and its tag, and inherits from %IteratorPrototype%. Neither exposes a constructor.
delete (SegmentsImpl.prototype as Dynamic).constructor;
delete (SegmentIteratorImpl.prototype as Dynamic).constructor;
Object.setPrototypeOf(SegmentIteratorImpl.prototype, Object.getPrototypeOf(Object.getPrototypeOf([][Symbol.iterator]())));
Object.defineProperty(SegmentIteratorImpl.prototype, Symbol.toStringTag, {
	value: "Segment String Iterator",
	writable: false,
	enumerable: false,
	configurable: true,
});

finishConstructor(Segmenter, SegmenterImpl, "Segmenter", 0, "Intl.Segmenter", {
	supportedLocalesOf: supportedLocalesOf(Available.Segmenter),
});
