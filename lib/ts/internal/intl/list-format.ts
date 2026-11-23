// internal:intl/list-format — `Intl.ListFormat`, ported from JavaScriptCore's
// IntlListFormat.cpp, IntlListFormatConstructor.cpp and IntlListFormatPrototype.cpp
// (oven-sh/WebKit d6375c72, the revision Bun 1.4.4 builds). The ICU work is in
// crates/vm/src/js_runtime/intl/list_format.rs.

import * as icu from "internal:icu";
import {
	Available,
	canonicalizeLocaleList,
	type Dynamic,
	finishConstructor,
	getOptionsObject,
	isObject,
	localeMatcherOption,
	resolveLocale,
	stringOption,
	supportedLocalesOf,
} from "internal:intl/common";

type Type = "conjunction" | "disjunction" | "unit";
type Style = "long" | "short" | "narrow";

/**
 * `iteratorClose` with an exception pending: calls the iterator's `return` if it has one,
 * dropping whatever that throws (the pending exception wins).
 */
function closeIterator(iterator: Dynamic): void {
	try {
		const method = iterator.return;
		if (method !== undefined && method !== null) method.call(iterator);
	} catch {}
}

/**
 * `stringListFromIterable`: the strings of an iterable (none for `undefined`), through
 * JSC's `forEachInIterable` with its messages; a non-string element closes the iterator.
 */
function stringListFromIterable(iterable: Dynamic): string[] {
	const result: string[] = [];
	if (iterable === undefined) return result;
	const method = iterable[Symbol.iterator];
	if (typeof method !== "function") throw new TypeError("Type error");
	const iterator = method.call(iterable);
	if (!isObject(iterator)) throw new TypeError("Type error");
	const next = (iterator as Dynamic).next;
	for (;;) {
		if (typeof next !== "function") throw new TypeError("Type error");
		const step = next.call(iterator);
		if (!isObject(step)) throw new TypeError("Iterator result interface is not an object.");
		if ((step as Dynamic).done) return result;
		const value = (step as Dynamic).value;
		if (typeof value !== "string") {
			const error = new TypeError("Iterable passed to ListFormat includes non String");
			closeIterator(iterator);
			throw error;
		}
		result[result.length] = value;
	}
}

/** `Intl.ListFormat`'s brand check, set by the class's static block. */
let isListFormat: (value: unknown) => value is ListFormatImpl;

/** The receiver as a ListFormat, or JSC's TypeError for `Intl.ListFormat.prototype.<name>`. */
function thisListFormat(value: unknown, name: string): ListFormatImpl {
	if (!isListFormat(value)) throw new TypeError(`Intl.ListFormat.prototype.${name} called on value that's not a ListFormat`);
	return value;
}

/** The instances of `Intl.ListFormat`. */
class ListFormatImpl {
	#locale: string;
	#type: Type;
	#style: Style;
	/** The `UListFormatter`. */
	#formatter: unknown;

	/** `IntlListFormat::initializeListFormat`. */
	constructor(locales: unknown, optionsValue: unknown) {
		const requestedLocales = canonicalizeLocaleList(locales);
		const options = getOptionsObject(optionsValue);
		const localeMatcher = localeMatcherOption(options);
		const resolved = resolveLocale(Available.General, requestedLocales, localeMatcher, {}, [], () => []);
		const locale = resolved.locale;
		if (locale === "") throw new TypeError("failed to initialize ListFormat due to invalid locale");

		const type = stringOption(options, "type", ["conjunction", "disjunction", "unit"] as const, 'type must be either "conjunction", "disjunction", or "unit"', "conjunction");
		const style = stringOption(options, "style", ["long", "short", "narrow"] as const, 'style must be either "long", "short", or "narrow"', "long");

		// ULISTFMT_TYPE_AND / _OR / _UNITS and ULISTFMT_WIDTH_WIDE / _SHORT / _NARROW.
		const kind = type === "conjunction" ? 0 : type === "disjunction" ? 1 : 2;
		const width = style === "long" ? 0 : style === "short" ? 1 : 2;
		const formatter: unknown = icu.listFormatOpen(locale, kind, width);
		if (formatter === undefined) throw new TypeError("failed to initialize ListFormat");
		this.#locale = locale;
		this.#type = type;
		this.#style = style;
		this.#formatter = formatter;
	}

	static {
		isListFormat = (value: unknown): value is ListFormatImpl => isObject(value) && #locale in value;
	}

	/** `Intl.ListFormat.prototype.format`. */
	format(list: unknown): string {
		const self = thisListFormat(this, "format");
		const strings = stringListFromIterable(list);
		const result: string | undefined = icu.listFormatFormat(self.#formatter, strings);
		if (result === undefined) throw new TypeError("failed to format list of strings");
		return result;
	}

	/** `Intl.ListFormat.prototype.formatToParts`: the elements and the literals between them. */
	formatToParts(list: unknown): Dynamic[] {
		const self = thisListFormat(this, "formatToParts");
		const strings = stringListFromIterable(list);
		const result: [string, ...number[]] | undefined = icu.listFormatToParts(self.#formatter, strings);
		if (result === undefined) throw new TypeError("failed to format list of strings");
		const text = result[0];
		const parts: Dynamic[] = [];
		let previousEnd = 0;
		for (let index = 1; index + 1 < result.length; index += 2) {
			const begin = result[index] as number;
			const end = result[index + 1] as number;
			if (previousEnd < begin) parts[parts.length] = { type: "literal", value: text.slice(previousEnd, begin) };
			previousEnd = end;
			parts[parts.length] = { type: "element", value: text.slice(begin, end) };
		}
		if (previousEnd < text.length) parts[parts.length] = { type: "literal", value: text.slice(previousEnd) };
		return parts;
	}

	/** `Intl.ListFormat.prototype.resolvedOptions`. */
	resolvedOptions(): Dynamic {
		const self = thisListFormat(this, "resolvedOptions");
		return { locale: self.#locale, type: self.#type, style: self.#style };
	}
}

/** `Intl.ListFormat(locales, options)`: constructible only. */
export function ListFormat(locales: unknown, options: unknown): object {
	if (new.target === undefined) throw new TypeError("calling ListFormat constructor without new is invalid");
	return Reflect.construct(ListFormatImpl, [locales, options], new.target);
}

finishConstructor(ListFormat, ListFormatImpl, "ListFormat", 0, "Intl.ListFormat", {
	supportedLocalesOf: supportedLocalesOf(Available.General),
});
