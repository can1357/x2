// internal:intl/duration-format — `Intl.DurationFormat` as Bun 1.4.4 exposes it, ported from
// JavaScriptCore's IntlDurationFormat.cpp, IntlDurationFormatPrototype.cpp and
// IntlDurationFormatConstructor.cpp (oven-sh/WebKit d6375c72), with the duration record
// conversion of TemporalDuration.cpp / ISO8601.cpp (`ToTemporalDuration`,
// `ParseTemporalDurationString`, `IsValidDuration`). Each displayed unit is formatted by a
// per-unit ICU number formatter (skeletons as JSC builds them) and the unit strings are
// joined by ICU's unit list formatter; the natives live in
// crates/vm/src/js_runtime/intl/duration_format.rs, number_format.rs and list_format.rs.

import * as icu from "internal:icu";
import {
	Available,
	type Dynamic,
	canonicalizeLocaleList,
	finishConstructor,
	getOptionsObject,
	isObject,
	localeMatcherOption,
	numberOption,
	resolveLocale,
	resolvedObject,
	stringOption,
	supportedLocalesOf,
	toNum,
} from "internal:intl/common";
import { appendNumberParts, numberingSystemData, numberingSystemOption } from "internal:intl/number-format";

type Style = "long" | "short" | "narrow" | "digital";
type UnitStyle = "long" | "short" | "narrow" | "numeric" | "2-digit";
type Display = "always" | "auto";

/** The Temporal units in table order, by their plural (property) names. */
const pluralUnits = [
	"years",
	"months",
	"weeks",
	"days",
	"hours",
	"minutes",
	"seconds",
	"milliseconds",
	"microseconds",
	"nanoseconds",
] as const;

/** The singular unit names (ICU's `duration-…` measure units, and parts' `unit`). */
const singularUnits = ["year", "month", "week", "day", "hour", "minute", "second", "millisecond", "microsecond", "nanosecond"] as const;

const YEAR = 0;
const MONTH = 1;
const WEEK = 2;
const DAY = 3;
const HOUR = 4;
const MINUTE = 5;
const SECOND = 6;
const MILLISECOND = 7;
const MICROSECOND = 8;
const NANOSECOND = 9;

/** A duration record: the ten fields in table order. */
type Duration = number[];

// ---------------------------------------------------------------------------------------
// Duration records (`TemporalDuration::toTemporalDurationRecord`).
// ---------------------------------------------------------------------------------------

/** `ISO8601::isValidDuration`. */
function isValidDuration(duration: Duration): boolean {
	let sign = 0;
	for (const value of duration) {
		if (!Number.isFinite(value)) return false;
		if (value < 0 && sign > 0) return false;
		if (value > 0 && sign < 0) return false;
		if (sign === 0 && value !== 0) sign = value > 0 ? 1 : -1;
	}
	const limit = 2 ** 32;
	for (const index of [YEAR, MONTH, WEEK]) if (Math.abs(duration[index]) >= limit) return false;
	const total =
		BigInt(duration[DAY]) * 86400000000000n +
		BigInt(duration[HOUR]) * 3600000000000n +
		BigInt(duration[MINUTE]) * 60000000000n +
		BigInt(duration[SECOND]) * 1000000000n +
		BigInt(duration[MILLISECOND]) * 1000000n +
		BigInt(duration[MICROSECOND]) * 1000n +
		BigInt(duration[NANOSECOND]);
	const nanosecondsLimit = 2n ** 53n * 1000000000n;
	return total < nanosecondsLimit && total > -nanosecondsLimit;
}

/** `ToTemporalPartialDurationRecord` merged over zeros (properties read alphabetically). */
function durationFromObject(item: Dynamic): Duration {
	const duration: Duration = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
	let any = false;
	for (const unit of [DAY, HOUR, MICROSECOND, MILLISECOND, MINUTE, MONTH, NANOSECOND, SECOND, WEEK, YEAR]) {
		const value = item[pluralUnits[unit]];
		if (value === undefined) continue;
		any = true;
		const number = toNum(value) + 0;
		if (!Number.isInteger(number)) throw new RangeError("Temporal.Duration properties must be integers");
		duration[unit] = number;
	}
	if (!any) throw new TypeError("Object must contain at least one Temporal.Duration property");
	return duration;
}

/** `toASCIIUpper` of one character. */
function upper(character: string): string {
	return character >= "a" && character <= "z" ? String.fromCharCode(character.charCodeAt(0) - 0x20) : character;
}

/** `isASCIIDigit` of the character at `index` (false past the end). */
function digitAt(text: string, index: number): boolean {
	const code = text.charCodeAt(index);
	return code >= 0x30 && code <= 0x39;
}

/** `DurationHandleFractions` (ISO8601.cpp `handleFraction`). */
function handleFraction(duration: Duration, factor: number, fractionText: string, fractionType: number): void {
	let fraction = factor * Number(`${fractionText}000000000`.slice(0, 9));
	if (!fraction) return;
	const divisor = 1000000000;
	if (fractionType === HOUR) {
		fraction *= 60;
		duration[MINUTE] = Math.trunc(fraction / divisor) + 0;
		fraction %= divisor;
		if (!fraction) return;
	}
	if (fractionType !== SECOND) {
		fraction *= 60;
		duration[SECOND] = Math.trunc(fraction / divisor) + 0;
		fraction %= divisor;
		if (!fraction) return;
	}
	duration[MILLISECOND] = Math.trunc(fraction / 1000000) + 0;
	duration[MICROSECOND] = Math.trunc((fraction % 1000000) / 1000) + 0;
	duration[NANOSECOND] = (fraction % 1000) + 0;
}

/** `ISO8601::parseDuration` (`ParseTemporalDurationString`); `undefined` when malformed. */
function parseDuration(text: string): Duration | undefined {
	const length = text.length;
	if (length < 3) return undefined;
	const duration: Duration = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
	let index = 0;
	let factor = 1;
	if (text[index] === "+") index++;
	else if (text[index] === "-") {
		factor = -1;
		index++;
	}
	if (upper(text[index]) !== "P") return undefined;
	index++;
	for (let datePartIndex = 0; datePartIndex < 4 && index < length && digitAt(text, index); index++) {
		let digits = 1;
		while (digits < length - index && digitAt(text, index + digits)) digits++;
		const integer = factor * Number.parseInt(text.slice(index, index + digits), 10) + 0;
		index += digits;
		if (index >= length) return undefined;
		switch (upper(text[index])) {
			case "Y":
				if (datePartIndex) return undefined;
				duration[YEAR] = integer;
				datePartIndex = 1;
				break;
			case "M":
				if (datePartIndex >= 2) return undefined;
				duration[MONTH] = integer;
				datePartIndex = 2;
				break;
			case "W":
				if (datePartIndex >= 3) return undefined;
				duration[WEEK] = integer;
				datePartIndex = 3;
				break;
			case "D":
				duration[DAY] = integer;
				datePartIndex = 4;
				break;
			default:
				return undefined;
		}
	}
	if (index >= length) return duration;
	if (length - index < 3 || upper(text[index]) !== "T") return undefined;
	index++;
	for (let timePartIndex = 0; timePartIndex < 3 && index < length && digitAt(text, index); index++) {
		let digits = 1;
		while (digits < length - index && digitAt(text, index + digits)) digits++;
		const integer = factor * Number.parseInt(text.slice(index, index + digits), 10) + 0;
		index += digits;
		if (index >= length) return undefined;
		let fraction: string | undefined;
		if (text[index] === "." || text[index] === ",") {
			index++;
			digits = 0;
			while (digits < length - index && digitAt(text, index + digits)) digits++;
			if (!digits || digits > 9) return undefined;
			fraction = text.slice(index, index + digits);
			index += digits;
			if (index >= length) return undefined;
		}
		switch (upper(text[index])) {
			case "H":
				if (timePartIndex) return undefined;
				duration[HOUR] = integer;
				if (fraction !== undefined) {
					handleFraction(duration, factor, fraction, HOUR);
					timePartIndex = 3;
				} else timePartIndex = 1;
				break;
			case "M":
				if (timePartIndex >= 2) return undefined;
				duration[MINUTE] = integer;
				if (fraction !== undefined) {
					handleFraction(duration, factor, fraction, MINUTE);
					timePartIndex = 3;
				} else timePartIndex = 2;
				break;
			case "S":
				duration[SECOND] = integer;
				if (fraction !== undefined) handleFraction(duration, factor, fraction, SECOND);
				timePartIndex = 3;
				break;
			default:
				return undefined;
		}
	}
	if (index < length) return undefined;
	return duration;
}

/** `TemporalDuration::toTemporalDurationRecord(item)` (item is an object or a string). */
function toDurationRecord(item: unknown): Duration {
	let duration: Duration;
	if (isObject(item)) {
		duration = durationFromObject(item);
	} else {
		const text = item as string;
		const parsed = parseDuration(text);
		if (parsed === undefined) {
			const shown = text.length > 3090 ? `${text.slice(0, 3089)}…` : text;
			throw new RangeError(`'${shown}' is not a valid Duration string`);
		}
		duration = parsed;
	}
	if (!isValidDuration(duration)) throw new RangeError("Temporal.Duration properties must be finite and of consistent sign");
	return duration;
}

// ---------------------------------------------------------------------------------------
// Intl.DurationFormat.
// ---------------------------------------------------------------------------------------

interface UnitData {
	style: UnitStyle;
	display: Display;
}

/** An `IntlDurationFormat`'s internal slots. */
interface DurationFormatState {
	locale: string;
	dataLocale: string;
	/** Resolved lazily from the data locale when the locale did not ask for one. */
	numberingSystem: string | undefined;
	dataLocaleWithExtensions: string;
	style: Style;
	units: UnitData[];
	fractionalDigits: number | undefined;
	listFormatter: object;
	/** The per-unit number formatters, opened on first use (`FormatterCache`). */
	formatters: (object | undefined)[];
}

/** The unit styles each unit accepts (`styleLists`), with JSC's messages. */
const styleLists: [UnitStyle[], string][] = [
	[["long", "short", "narrow"], 'style must be either "long", "short", or "narrow"'],
	[["long", "short", "narrow", "numeric"], 'style must be either "long", "short", "narrow", or "numeric"'],
	[["long", "short", "narrow", "numeric", "2-digit"], 'style must be either "long", "short", "narrow" or "numeric", or "2-digit"'],
];
const styleListOfUnit = [0, 0, 0, 0, 2, 2, 2, 1, 1, 1];

/** `intlDurationUnitOptions` (GetDurationUnitOptions). */
function unitOptions(options: Dynamic, unit: number, baseStyle: Style, previousStyle: UnitStyle | undefined): UnitData {
	const [values, message] = styleLists[styleListOfUnit[unit]];
	const styleValue = stringOption(options, pluralUnits[unit], values, message, undefined);
	const previousNumeric = previousStyle === "numeric" || previousStyle === "2-digit";

	let displayDefault: Display = "always";
	let style: UnitStyle;
	if (styleValue !== undefined) {
		style = styleValue;
	} else if (baseStyle === "digital") {
		if (unit !== HOUR && unit !== MINUTE && unit !== SECOND) displayDefault = "auto";
		style = unit >= HOUR ? "numeric" : "short";
	} else if (previousNumeric) {
		if (unit !== MINUTE && unit !== SECOND) displayDefault = "auto";
		style = "numeric";
	} else {
		displayDefault = "auto";
		style = baseStyle;
	}

	const display = stringOption(
		options,
		`${pluralUnits[unit]}Display`,
		["auto", "always"] as Display[],
		'display name must be either "auto" or "always"',
		displayDefault,
	);

	if (previousNumeric) {
		if (style !== "numeric" && style !== "2-digit") throw new RangeError("style option is inconsistent");
		if (unit === MINUTE || unit === SECOND) style = "2-digit";
	}
	return { style, display };
}

/** `IntlDurationFormat::initializeDurationFormat`. */
function initializeDurationFormat(locales: unknown, optionsValue: unknown): DurationFormatState {
	const requestedLocales = canonicalizeLocaleList(locales);
	const options = getOptionsObject(optionsValue);
	const localeMatcher = localeMatcherOption(options);
	const numberingSystem = numberingSystemOption(options);

	const resolved = resolveLocale(Available.General, requestedLocales, localeMatcher, { nu: numberingSystem }, ["nu"], numberingSystemData);
	const locale = resolved.locale;
	const dataLocale = resolved.dataLocale;
	const resolvedNumberingSystem = resolved.extensions.nu ?? undefined;
	const dataLocaleWithExtensions = resolvedNumberingSystem === undefined ? dataLocale : `${dataLocale}-u-nu-${resolvedNumberingSystem}`;

	const style = stringOption(
		options,
		"style",
		["long", "short", "narrow", "digital"] as Style[],
		'style must be either "long", "short", "narrow", or "digital"',
		"short" as Style,
	);

	const units: UnitData[] = [];
	let previousStyle: UnitStyle | undefined;
	for (let unit = YEAR; unit <= NANOSECOND; unit++) {
		const data = unitOptions(options, unit, style, previousStyle);
		units[unit] = data;
		if (unit >= HOUR && unit <= MICROSECOND) previousStyle = data.style;
	}

	const fractionalDigits = numberOption(options, "fractionalDigits", 0, 9, undefined);

	// ULISTFMT_TYPE_UNITS; ULISTFMT_WIDTH_WIDE, ULISTFMT_WIDTH_SHORT ("digital" lists as
	// "short"), ULISTFMT_WIDTH_NARROW.
	const width = style === "long" ? 0 : style === "narrow" ? 2 : 1;
	const listFormatter: object | undefined = icu.listFormatOpen(locale, 2, width);
	if (listFormatter === undefined) throw new TypeError("failed to initialize DurationFormat");

	return {
		locale,
		dataLocale,
		numberingSystem: resolvedNumberingSystem,
		dataLocaleWithExtensions,
		style,
		units,
		fractionalDigits,
		listFormatter,
		formatters: [],
	};
}

/** `IntlDurationFormat::numberingSystem()`. */
function numberingSystemOf(state: DurationFormatState): string {
	if (state.numberingSystem === undefined) state.numberingSystem = icu.defaultNumberingSystem(state.dataLocale);
	return state.numberingSystem as string;
}

/** An element of the formatted duration: a formatted unit or a time separator. */
interface Element {
	literal: boolean;
	/** The sign bit of the unit's value. */
	sign: boolean;
	unit: number;
	text: string;
	/** The unit's field positions (a `numberFormatToParts` result), when parts are wanted. */
	positions: number[] | undefined;
}

/** `getDurationSign`: the sign of the first nonzero field. */
function durationIsNegative(duration: Duration): boolean {
	for (const value of duration) {
		if (value < 0) return true;
		if (value > 0) return false;
	}
	return false;
}

/** `Duration::totalNanoseconds<unit>()` for seconds, milliseconds or microseconds. */
function totalNanoseconds(duration: Duration, unit: number): bigint {
	let total = BigInt(duration[NANOSECOND]);
	if (unit <= MICROSECOND) total += BigInt(duration[MICROSECOND]) * 1000n;
	if (unit <= MILLISECOND) total += BigInt(duration[MILLISECOND]) * 1000000n;
	if (unit <= SECOND) total += BigInt(duration[SECOND]) * 1000000000n;
	return total;
}

/** `createNumberFormatterIfNecessary(unit, skeleton)`: one formatter per unit, opened once. */
function unitFormatter(state: DurationFormatState, unit: number, skeleton: string): object {
	let formatter = state.formatters[unit];
	if (formatter === undefined) {
		formatter = icu.numberFormatOpen(skeleton, state.dataLocaleWithExtensions) as object | undefined;
		if (formatter === undefined) throw new TypeError("Failed to initialize NumberFormat");
		state.formatters[unit] = formatter;
	}
	return formatter;
}

/** `collectElements` (PartitionDurationFormatPattern before list formatting). */
function collectElements(state: DurationFormatState, duration: Duration, withParts: boolean): Element[] {
	const units = state.units;
	let done = false;
	let needsSignDisplay = false;
	let separator: string | undefined;
	const elements: Element[] = [];
	let negativeDuration: boolean | undefined;
	for (let unit = YEAR; unit <= NANOSECOND && !done; unit++) {
		const unitData = units[unit];
		let value = duration[unit];
		let totalNs: bigint | undefined;
		let skeleton: string;

		if (unit === SECOND || unit === MILLISECOND || unit === MICROSECOND) {
			skeleton = "rounding-mode-down";
			if (units[unit + 1].style === "numeric") {
				totalNs = totalNanoseconds(duration, unit);
				skeleton += " .";
				skeleton += state.fractionalDigits === undefined ? "#########" : "0".repeat(state.fractionalDigits);
				done = true;
			}
		} else {
			skeleton = "rounding-mode-half-up";
		}

		const style = unitData.style;
		const numeric = style === "numeric" || style === "2-digit";
		skeleton += style === "2-digit" ? " integer-width/*00" : " integer-width/*0";
		if (numeric) skeleton += " group-off";

		const isZero = totalNs !== undefined ? totalNs === 0n : value === 0;
		if (!isZero || unitData.display !== "auto" || numeric) {
			const suppressSign = needsSignDisplay;

			const adjustSignDisplay = (): void => {
				if (!needsSignDisplay && !value) {
					if (negativeDuration === undefined) negativeDuration = durationIsNegative(duration);
					if (negativeDuration) {
						value = -0;
						needsSignDisplay = true;
					}
				}
			};

			const formatUnit = (unitSkeleton: string): Element => {
				const formatter = unitFormatter(state, unit, unitSkeleton);
				let operand: number | string;
				if (totalNs !== undefined) {
					const nanoseconds = suppressSign && totalNs < 0n ? -totalNs : totalNs;
					operand = `${nanoseconds}${unit === SECOND ? "E-9" : unit === MILLISECOND ? "E-6" : "E-3"}`;
				} else {
					operand = suppressSign ? Math.abs(value) : value;
				}
				const sign = value < 0 || Object.is(value, -0);
				if (withParts) {
					const positions: Dynamic[] | undefined = icu.numberFormatToParts(formatter, operand);
					if (positions === undefined) throw new TypeError("Failed to format a number.");
					return { literal: false, sign, unit, text: positions[0], positions: positions as number[] };
				}
				const text: string | undefined = icu.numberFormatFormat(formatter, operand);
				if (text === undefined) throw new TypeError("Failed to format a number.");
				return { literal: false, sign, unit, text, positions: undefined };
			};

			if (numeric) {
				let secondsValue = duration[SECOND];
				if (units[MILLISECOND].style === "numeric") {
					secondsValue = secondsValue + duration[MILLISECOND] / 1000 + duration[MICROSECOND] / 1000000 + duration[NANOSECOND] / 1000000000;
				}
				const needsFormatHours = duration[HOUR] !== 0 || units[HOUR].display !== "auto";
				const needsFormatSeconds = secondsValue !== 0 || units[SECOND].display !== "auto";
				const needsFormatMinutes = (needsFormatHours && needsFormatSeconds) || duration[MINUTE] !== 0 || units[MINUTE].display !== "auto";
				const needsFormat =
					(unit === HOUR && needsFormatHours) || (unit === MINUTE && needsFormatMinutes) || (unit === SECOND && needsFormatSeconds);
				const needsSeparator = (unit === HOUR && needsFormatHours && needsFormatMinutes) || (unit === MINUTE && needsFormatMinutes && needsFormatSeconds);

				if (needsFormat) {
					adjustSignDisplay();
					elements[elements.length] = formatUnit(skeleton);
				}
				if (needsSeparator) {
					if (separator === undefined) separator = icu.durationFormatSeparator(state.dataLocaleWithExtensions, numberingSystemOf(state)) as string;
					elements[elements.length] = { literal: true, sign: value < 0 || Object.is(value, -0), unit, text: separator, positions: undefined };
				}
			} else {
				adjustSignDisplay();
				let unitSkeleton = `${skeleton} measure-unit/duration-${singularUnits[unit]}`;
				if (style === "long") unitSkeleton += " unit-width-full-name";
				else if (style === "short") unitSkeleton += " unit-width-short";
				else unitSkeleton += " unit-width-narrow";
				elements[elements.length] = formatUnit(unitSkeleton);
			}
			if (value) needsSignDisplay = true;
		}
	}
	return elements;
}

/** Groups each element with the separators and elements chained after it (`h:mm:ss`). */
function groupElements(elements: Element[]): Element[][] {
	const groups: Element[][] = [];
	for (let index = 0; index < elements.length; index++) {
		const group = [elements[index]];
		while (index + 1 < elements.length && elements[index + 1].literal) {
			group[group.length] = elements[++index];
			if (!(index + 1 < elements.length) || elements[index + 1].literal) break;
			group[group.length] = elements[++index];
		}
		groups[groups.length] = group;
	}
	return groups;
}

/** The list items: each group's texts joined. */
function groupTexts(groups: Element[][]): string[] {
	const texts: string[] = [];
	for (const group of groups) {
		let text = "";
		for (const element of group) text += element.text;
		texts[texts.length] = text;
	}
	return texts;
}

/** `IntlDurationFormat::format`. */
function formatDuration(state: DurationFormatState, duration: Duration): string {
	const groups = groupElements(collectElements(state, duration, false));
	const result: string | undefined = icu.listFormatFormat(state.listFormatter, groupTexts(groups));
	if (result === undefined) throw new TypeError("failed to format list of strings");
	return result;
}

/** `IntlDurationFormat::formatToParts`. */
function formatDurationToParts(state: DurationFormatState, duration: Duration): Dynamic[] {
	const groups = groupElements(collectElements(state, duration, true));
	const result: Dynamic[] | undefined = icu.listFormatToParts(state.listFormatter, groupTexts(groups));
	if (result === undefined) throw new TypeError("failed to format list of strings");
	const formatted: string = result[0];
	const parts: Dynamic[] = [];
	let previousEnd = 0;
	let groupIndex = 0;
	for (let index = 1; index + 1 < result.length; index += 2) {
		const begin: number = result[index];
		const end: number = result[index + 1];
		if (previousEnd < begin) parts[parts.length] = { type: "literal", value: formatted.slice(previousEnd, begin) };
		previousEnd = end;
		if (groupIndex < groups.length) {
			for (const element of groups[groupIndex]) {
				if (element.literal) {
					parts[parts.length] = { type: "literal", value: element.text };
				} else {
					appendNumberParts(parts, "unit", element.sign, "integer", element.text, element.positions as number[], singularUnits[element.unit], undefined);
				}
			}
		}
		groupIndex++;
	}
	if (previousEnd < formatted.length) parts[parts.length] = { type: "literal", value: formatted.slice(previousEnd) };
	return parts;
}

/** `IntlDurationFormat::resolvedOptions`. */
function resolvedOptionsOf(state: DurationFormatState): Dynamic {
	const entries: [string, unknown][] = [
		["locale", state.locale],
		["numberingSystem", numberingSystemOf(state)],
		["style", state.style],
	];
	for (let unit = YEAR; unit <= NANOSECOND; unit++) {
		const data = state.units[unit];
		entries.push([pluralUnits[unit], data.style], [`${pluralUnits[unit]}Display`, data.display]);
	}
	entries.push(["fractionalDigits", state.fractionalDigits]);
	return resolvedObject(entries);
}

const notDurationFormat = (method: string): TypeError =>
	new TypeError(`Intl.DurationFormat.prototype.${method} called on value that's not a DurationFormat`);

/** The duration argument of `format` / `formatToParts`. */
function durationArgument(method: string, value: unknown): Duration {
	if (!isObject(value) && typeof value !== "string") {
		throw new TypeError(`Intl.DurationFormat.prototype.${method} argument needs to be an object or a string`);
	}
	return toDurationRecord(value);
}

/** The instances of `Intl.DurationFormat`; its prototype is `Intl.DurationFormat.prototype`. */
class DurationFormatImpl {
	#state: DurationFormatState;

	constructor(locales: unknown, options: unknown) {
		this.#state = initializeDurationFormat(locales, options);
	}

	/** The internal slots of a DurationFormat, or `undefined` for anything else. */
	static stateOf(value: unknown): DurationFormatState | undefined {
		return isObject(value) && #state in value ? (value as DurationFormatImpl).#state : undefined;
	}

	format(duration: unknown): string {
		const state = DurationFormatImpl.stateOf(this);
		if (state === undefined) throw notDurationFormat("format");
		return formatDuration(state, durationArgument("format", duration));
	}

	formatToParts(duration: unknown): Dynamic[] {
		const state = DurationFormatImpl.stateOf(this);
		if (state === undefined) throw notDurationFormat("formatToParts");
		return formatDurationToParts(state, durationArgument("formatToParts", duration));
	}

	resolvedOptions(): Dynamic {
		const state = DurationFormatImpl.stateOf(this);
		if (state === undefined) throw notDurationFormat("resolvedOptions");
		return resolvedOptionsOf(state);
	}
}

/** `Intl.DurationFormat(locales, options)`: constructor only. */
export function DurationFormat(locales: unknown, options: unknown): unknown {
	if (new.target === undefined) throw new TypeError("calling DurationFormat constructor without new is invalid");
	return Reflect.construct(DurationFormatImpl, [locales, options], new.target);
}

finishConstructor(DurationFormat, DurationFormatImpl, "DurationFormat", 0, "Intl.DurationFormat", {
	supportedLocalesOf: supportedLocalesOf(Available.General),
});
