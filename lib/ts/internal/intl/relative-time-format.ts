// internal:intl/relative-time-format — `Intl.RelativeTimeFormat`, ported from
// JavaScriptCore's IntlRelativeTimeFormat.cpp, IntlRelativeTimeFormatConstructor.cpp and
// IntlRelativeTimeFormatPrototype.cpp (oven-sh/WebKit d6375c72, the revision Bun 1.4.4
// builds). The ICU work is in crates/vm/src/js_runtime/intl/relative_time_format.rs; the
// number parts come from NumberFormat's `formatToPartsInternal`.

import * as icu from "internal:icu";
import {
	Available,
	canonicalizeLocaleList,
	coerceOptionsToObject,
	type Dynamic,
	type ExtensionOptions,
	finishConstructor,
	isObject,
	localeMatcherOption,
	resolveLocale,
	stringOption,
	supportedLocalesOf,
	toNum,
	toStr,
} from "internal:intl/common";
import { appendNumberParts, numberingSystemData, numberingSystemOption } from "internal:intl/number-format";

type Style = "long" | "short" | "narrow";

/** `singularUnit`: plurals are the singular plus `s`. */
function singularUnit(unit: string): string {
	return unit.endsWith("s") ? unit.slice(0, -1) : unit;
}

/** `relativeTimeUnitType`: the `UDAT_REL_UNIT_*` of a (possibly plural) unit, or -1. */
function relativeTimeUnitType(unit: string): number {
	switch (singularUnit(unit)) {
		case "second":
			return 7;
		case "minute":
			return 6;
		case "hour":
			return 5;
		case "day":
			return 4;
		case "week":
			return 3;
		case "month":
			return 2;
		case "quarter":
			return 1;
		case "year":
			return 0;
		default:
			return -1;
	}
}

/** The unit type to format `value` in, or JSC's RangeError for a non-finite value or an unknown unit. */
function checkedUnitType(value: number, unit: string): number {
	if (!Number.isFinite(value)) throw new RangeError("number argument must be finite");
	const unitType = relativeTimeUnitType(unit);
	if (unitType < 0) throw new RangeError("unit argument is not a recognized unit type");
	return unitType;
}

/** `Intl.RelativeTimeFormat`'s brand check, set by the class's static block. */
let isRelativeTimeFormat: (value: unknown) => value is RelativeTimeFormatImpl;

/** The receiver as a RelativeTimeFormat, or JSC's TypeError for `Intl.RelativeTimeFormat.prototype.<name>`. */
function thisRelativeTimeFormat(value: unknown, name: string): RelativeTimeFormatImpl {
	if (!isRelativeTimeFormat(value)) {
		throw new TypeError(`Intl.RelativeTimeFormat.prototype.${name} called on value that's not a RelativeTimeFormat`);
	}
	return value;
}

/** The instances of `Intl.RelativeTimeFormat`. */
class RelativeTimeFormatImpl {
	#locale: string;
	#dataLocale: string;
	/** The resolved `nu`, or `undefined` for the data locale's default (resolved lazily). */
	#numberingSystem: string | undefined;
	#style: Style;
	/** `numeric: "always"`. */
	#numeric: boolean;
	/** The formatter with its reusable result and field position. */
	#formatter: unknown;

	/** `IntlRelativeTimeFormat::initializeRelativeTimeFormat`. */
	constructor(locales: unknown, optionsValue: unknown) {
		const requestedLocales = canonicalizeLocaleList(locales);
		const options = coerceOptionsToObject(optionsValue);
		const localeMatcher = localeMatcherOption(options);
		const numberingSystemRequested = numberingSystemOption(options);
		const localeOptions: ExtensionOptions = {};
		if (numberingSystemRequested !== undefined) localeOptions.nu = numberingSystemRequested;
		const resolved = resolveLocale(Available.General, requestedLocales, localeMatcher, localeOptions, ["nu"], numberingSystemData);
		const locale = resolved.locale;
		if (locale === "") throw new TypeError("failed to initialize RelativeTimeFormat due to invalid locale");
		const numberingSystem = resolved.extensions.nu ?? undefined;
		const dataLocale = resolved.dataLocale;
		const dataLocaleWithExtensions = numberingSystem === undefined ? dataLocale : `${dataLocale}-u-nu-${numberingSystem}`;

		const style = stringOption(options, "style", ["long", "short", "narrow"] as const, 'style must be either "long", "short", or "narrow"', "long");
		const numeric = stringOption(options, "numeric", ["always", "auto"] as const, 'numeric must be either "always" or "auto"', "always");

		// UDAT_STYLE_LONG / _SHORT / _NARROW.
		const formatter: unknown = icu.relativeTimeFormatOpen(dataLocaleWithExtensions, style === "long" ? 0 : style === "short" ? 1 : 2);
		if (formatter === undefined) throw new TypeError("failed to initialize RelativeTimeFormat");
		this.#locale = locale;
		this.#dataLocale = dataLocale;
		this.#numberingSystem = numberingSystem;
		this.#style = style;
		this.#numeric = numeric === "always";
		this.#formatter = formatter;
	}

	static {
		isRelativeTimeFormat = (value: unknown): value is RelativeTimeFormatImpl => isObject(value) && #locale in value;
	}

	/** `Intl.RelativeTimeFormat.prototype.format`. */
	format(value: unknown, unit: unknown): string {
		const self = thisRelativeTimeFormat(this, "format");
		const number = toNum(value);
		const unitString = toStr(unit);
		const unitType = checkedUnitType(number, unitString);
		const result: string | undefined = icu.relativeTimeFormatFormat(self.#formatter, number, unitType, self.#numeric);
		if (result === undefined) throw new TypeError("failed to format relative time");
		return result;
	}

	/** `Intl.RelativeTimeFormat.prototype.formatToParts`: literals around the number's parts, each with the singular unit. */
	formatToParts(value: unknown, unit: unknown): Dynamic[] {
		const self = thisRelativeTimeFormat(this, "formatToParts");
		const number = toNum(value);
		const unitString = toStr(unit);
		const unitType = checkedUnitType(number, unitString);
		const result: [string, ...number[]] | undefined = icu.relativeTimeFormatToParts(self.#formatter, number, unitType, self.#numeric);
		if (result === undefined) throw new TypeError("failed to format relative time");
		const text = result[0];
		const numberStart = result[1] as number;
		const numberEnd = result[2] as number;
		const parts: Dynamic[] = [];
		if (numberStart < 0) {
			parts[0] = { type: "literal", value: text };
			return parts;
		}
		if (numberStart > 0) parts[parts.length] = { type: "literal", value: text.slice(0, numberStart) };
		// From index 2, `[numberEnd, field, begin, end, …]`: the field triples start at index 1, as
		// `appendNumberParts` reads them. The number is formatted as its absolute value.
		const positions = result.slice(2) as number[];
		appendNumberParts(parts, "decimal", false, "integer", text.slice(numberStart, numberEnd), positions, singularUnit(unitString), undefined);
		if (numberEnd < text.length) parts[parts.length] = { type: "literal", value: text.slice(numberEnd) };
		return parts;
	}

	/** `Intl.RelativeTimeFormat.prototype.resolvedOptions`. */
	resolvedOptions(): Dynamic {
		const self = thisRelativeTimeFormat(this, "resolvedOptions");
		if (self.#numberingSystem === undefined) self.#numberingSystem = icu.defaultNumberingSystem(self.#dataLocale) as string;
		return {
			locale: self.#locale,
			style: self.#style,
			numeric: self.#numeric ? "always" : "auto",
			numberingSystem: self.#numberingSystem,
		};
	}
}

/** `Intl.RelativeTimeFormat(locales, options)`: constructible only. */
export function RelativeTimeFormat(locales: unknown, options: unknown): object {
	if (new.target === undefined) throw new TypeError("calling RelativeTimeFormat constructor without new is invalid");
	return Reflect.construct(RelativeTimeFormatImpl, [locales, options], new.target);
}

finishConstructor(RelativeTimeFormat, RelativeTimeFormatImpl, "RelativeTimeFormat", 0, "Intl.RelativeTimeFormat", {
	supportedLocalesOf: supportedLocalesOf(Available.General),
});
