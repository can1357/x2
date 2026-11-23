// internal:intl/number-format — `Intl.NumberFormat` as Bun 1.4.4 exposes it, ported from
// JavaScriptCore's IntlNumberFormat.cpp, IntlNumberFormatInlines.h,
// IntlNumberFormatPrototype.cpp and IntlNumberFormatConstructor.cpp (oven-sh/WebKit
// d6375c72): option reading in JSC's order, the ICU number skeleton JSC builds, and the
// parts JSC derives from ICU's field positions. It also exports what JSC shares with
// IntlPluralRules and IntlDurationFormat (digit options, `ToIntlMathematicalValue`, parts),
// and the entry points of `Number.prototype.toLocaleString` / `BigInt.prototype.toLocaleString`.
// ICU work goes through `internal:icu` (crates/vm/src/js_runtime/intl/number_format.rs),
// whose natives answer `undefined` when ICU fails; the messages thrown here are JSC's.

import * as icu from "internal:icu";
import {
	Available,
	type Dynamic,
	canonicalizeLocaleList,
	coerceOptionsToObject,
	defaultNumberOption,
	finishConstructor,
	isObject,
	legacyConstruct,
	legacyUnwrap,
	localeMatcherOption,
	numberOption,
	resolveLocale,
	resolvedObject,
	stringOption,
	stringOrBooleanOption,
	supportedLocalesOf,
	toNum,
} from "internal:intl/common";

// ---------------------------------------------------------------------------------------
// Mathematical values (`IntlMathematicalValue`).
// ---------------------------------------------------------------------------------------

/** A number JSC keeps as decimal text: a BigInt, a huge radix literal or a numeric string. */
export interface Decimal {
	/** `IntlMathematicalValue::sign()`. */
	negative: boolean;
	/** The ASCII decimal text handed to ICU (`unumf_formatDecimal`). */
	digits: string;
}

/** `IntlMathematicalValue`: a double, or decimal text (whose number type is always integer). */
export type MathValue = number | Decimal;

/** `IntlMathematicalValue::NumberType`, named as the integer part's type. */
export type NumberType = "integer" | "infinity" | "nan";

/** `ToPrimitive(value, number)`, with JSC's messages. */
function toPrimitiveNumber(value: unknown): unknown {
	if (!isObject(value)) return value;
	const object = value as Dynamic;
	const exotic = object[Symbol.toPrimitive];
	if (exotic !== undefined && exotic !== null) {
		if (typeof exotic !== "function") throw new TypeError("Symbol.toPrimitive is not a function, undefined, or null");
		const result = exotic.call(object, "number");
		if (isObject(result)) throw new TypeError("Symbol.toPrimitive returned an object");
		return result;
	}
	for (const name of ["valueOf", "toString"]) {
		const method = object[name];
		if (typeof method === "function") {
			const result = method.call(object);
			if (!isObject(result)) return result;
		}
	}
	throw new TypeError("No default value");
}

/** Decimal literals WTF's `parseDouble` consumes entirely. */
const decimalLiteral = /^[+-]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$/;

/** `IntlMathematicalValue::parseString`. */
function parseMathematicalString(text: string): MathValue {
	const trimmed = text.trim();
	if (trimmed.length === 0) return 0;
	if (trimmed.length > 2 && trimmed.charCodeAt(0) === 0x30) {
		const marker = trimmed[1];
		const remaining = trimmed.slice(2);
		let radix = 0;
		let prefix = "";
		if (marker === "b" || marker === "B") {
			radix = 2;
			prefix = "0b";
			if (!/^[01]+$/.test(remaining)) return Number.NaN;
		} else if (marker === "o" || marker === "O") {
			radix = 8;
			prefix = "0o";
			if (!/^[0-7]+$/.test(remaining)) return Number.NaN;
		} else if (marker === "x" || marker === "X") {
			radix = 16;
			prefix = "0x";
			if (!/^[0-9A-Fa-f]+$/.test(remaining)) return Number.NaN;
		}
		if (radix !== 0) {
			const result = Number.parseInt(remaining, radix);
			if (result <= Number.MAX_SAFE_INTEGER) return result;
			return { negative: false, digits: `${BigInt(prefix + remaining)}` };
		}
	}
	if (trimmed === "Infinity" || trimmed === "+Infinity") return Number.POSITIVE_INFINITY;
	if (trimmed === "-Infinity") return Number.NEGATIVE_INFINITY;
	if (!decimalLiteral.test(trimmed)) return Number.NaN;
	const result = Number(trimmed);
	if (!Number.isFinite(result)) return result;
	return { negative: trimmed.charCodeAt(0) === 0x2d, digits: trimmed };
}

/** `ToIntlMathematicalValue(value)`: BigInts become their decimal text. */
export function toMathematicalValue(value: unknown): MathValue {
	if (typeof value === "number") return value;
	const primitive = toPrimitiveNumber(value);
	if (typeof primitive === "bigint") return { negative: primitive < 0n, digits: `${primitive}` };
	if (typeof primitive !== "string") return toNum(primitive);
	return parseMathematicalString(primitive);
}

/** `IntlMathematicalValue::numberType()`. */
export function numberTypeOf(value: MathValue): NumberType {
	if (typeof value !== "number") return "integer";
	if (value !== value) return "nan";
	if (value === Number.POSITIVE_INFINITY || value === Number.NEGATIVE_INFINITY) return "infinity";
	return "integer";
}

/** `IntlMathematicalValue::sign()` (the sign bit of a double; `NaN` counts as positive). */
export function signOf(value: MathValue): boolean {
	if (typeof value !== "number") return value.negative;
	return value < 0 || Object.is(value, -0);
}

/** `IntlMathematicalValue::ensureNonDouble()`: the decimal text ICU receives. */
export function decimalText(value: MathValue): string {
	if (typeof value !== "number") return value.digits;
	if (value !== value) return "nan";
	if (value === Number.POSITIVE_INFINITY) return "infinity";
	if (value === Number.NEGATIVE_INFINITY) return "-infinity";
	if (Object.is(value, -0)) return "-0";
	return `${value}`;
}

/**
 * The operands of a range as JSC passes them to ICU: both doubles when both are, else both
 * decimal text. A `NaN` endpoint is a RangeError.
 */
export function rangeOperands(start: MathValue, end: MathValue): [number | string, number | string] | undefined {
	if (numberTypeOf(start) === "nan" || numberTypeOf(end) === "nan") throw new RangeError("Passed numbers are out of range");
	if (typeof start === "number" && typeof end === "number") return [start, end];
	return undefined;
}

// ---------------------------------------------------------------------------------------
// Digit options (`setNumberFormatDigitOptions` and the skeleton stems JSC derives).
// ---------------------------------------------------------------------------------------

export type RoundingMode = "ceil" | "floor" | "expand" | "trunc" | "halfCeil" | "halfFloor" | "halfExpand" | "halfTrunc" | "halfEven";
export type RoundingType = "fractionDigits" | "significantDigits" | "morePrecision" | "lessPrecision";
export type Notation = "standard" | "scientific" | "engineering" | "compact";
export type CompactDisplay = "short" | "long";
export type TrailingZeroDisplay = "auto" | "stripIfInteger";

/** The fields `setNumberFormatDigitOptions` and the skeleton stems read and write. */
export interface DigitOptions {
	minimumIntegerDigits: number;
	minimumFractionDigits: number;
	maximumFractionDigits: number;
	minimumSignificantDigits: number;
	maximumSignificantDigits: number;
	roundingIncrement: number;
	roundingMode: RoundingMode;
	roundingType: RoundingType;
	trailingZeroDisplay: TrailingZeroDisplay;
	notation: Notation;
	compactDisplay: CompactDisplay;
}

/** JSC's initial values of the digit fields. */
export function initialDigitOptions(): DigitOptions {
	return {
		minimumIntegerDigits: 1,
		minimumFractionDigits: 0,
		maximumFractionDigits: 3,
		minimumSignificantDigits: 0,
		maximumSignificantDigits: 0,
		roundingIncrement: 1,
		roundingMode: "halfExpand",
		roundingType: "fractionDigits",
		trailingZeroDisplay: "auto",
		notation: "standard",
		compactDisplay: "short",
	};
}

const roundingIncrements = [1, 2, 5, 10, 20, 25, 50, 100, 200, 250, 500, 1000, 2000, 2500, 5000];
const roundingModes: RoundingMode[] = ["ceil", "floor", "expand", "trunc", "halfCeil", "halfFloor", "halfExpand", "halfTrunc", "halfEven"];

/** `notation`, read as NumberFormat and PluralRules read it. */
export function notationOption(options: Dynamic): Notation {
	return stringOption(
		options,
		"notation",
		["standard", "scientific", "engineering", "compact"] as Notation[],
		'notation must be either "standard", "scientific", "engineering", or "compact"',
		"standard" as Notation,
	);
}

/** `compactDisplay`, read as NumberFormat and PluralRules read it. */
export function compactDisplayOption(options: Dynamic): CompactDisplay {
	return stringOption(options, "compactDisplay", ["short", "long"] as CompactDisplay[], 'compactDisplay must be either "short" or "long"', "short" as CompactDisplay);
}

/** `setNumberFormatDigitOptions(intlInstance, options, mnfdDefault, mxfdDefault, notation)`. */
export function setNumberFormatDigitOptions(
	target: DigitOptions,
	options: Dynamic,
	minimumFractionDigitsDefault: number,
	maximumFractionDigitsDefault: number,
	notation: Notation,
): void {
	const minimumIntegerDigits = numberOption(options, "minimumIntegerDigits", 1, 21, 1);

	let minimumFractionDigitsValue: unknown;
	let maximumFractionDigitsValue: unknown;
	let minimumSignificantDigitsValue: unknown;
	let maximumSignificantDigitsValue: unknown;
	if (options !== undefined) {
		minimumFractionDigitsValue = options.minimumFractionDigits;
		maximumFractionDigitsValue = options.maximumFractionDigits;
		minimumSignificantDigitsValue = options.minimumSignificantDigits;
		maximumSignificantDigitsValue = options.maximumSignificantDigits;
	}

	target.minimumIntegerDigits = minimumIntegerDigits;

	const roundingIncrement = numberOption(options, "roundingIncrement", 1, 5000, 1);
	if (!roundingIncrements.includes(roundingIncrement)) {
		throw new RangeError("roundingIncrement must be one of 1, 2, 5, 10, 20, 25, 50, 100, 200, 250, 500, 1000, 2000, 2500, 5000");
	}

	const roundingMode = stringOption(
		options,
		"roundingMode",
		roundingModes,
		'roundingMode must be either "ceil", "floor", "expand", "trunc", "halfCeil", "halfFloor", "halfExpand", "halfTrunc", or "halfEven"',
		"halfExpand" as RoundingMode,
	);
	const roundingPriority = stringOption(
		options,
		"roundingPriority",
		["auto", "morePrecision", "lessPrecision"],
		'roundingPriority must be either "auto", "morePrecision", or "lessPrecision"',
		"auto",
	);
	const trailingZeroDisplay = stringOption(
		options,
		"trailingZeroDisplay",
		["auto", "stripIfInteger"] as TrailingZeroDisplay[],
		'trailingZeroDisplay must be either "auto" or "stripIfInteger"',
		"auto" as TrailingZeroDisplay,
	);

	if (roundingIncrement !== 1) maximumFractionDigitsDefault = minimumFractionDigitsDefault;

	target.roundingIncrement = roundingIncrement;
	target.roundingMode = roundingMode;
	target.trailingZeroDisplay = trailingZeroDisplay;

	const hasSd = minimumSignificantDigitsValue !== undefined || maximumSignificantDigitsValue !== undefined;
	const hasFd = minimumFractionDigitsValue !== undefined || maximumFractionDigitsValue !== undefined;

	let needSd = true;
	let needFd = true;
	if (roundingPriority === "auto") {
		needSd = hasSd;
		if (hasSd || (!hasFd && notation === "compact")) needFd = false;
	}

	if (needSd) {
		if (hasSd) {
			const minimumSignificantDigits = defaultNumberOption(minimumSignificantDigitsValue, "minimumSignificantDigits", 1, 21, 1);
			const maximumSignificantDigits = defaultNumberOption(
				maximumSignificantDigitsValue,
				"maximumSignificantDigits",
				minimumSignificantDigits,
				21,
				21,
			);
			target.minimumSignificantDigits = minimumSignificantDigits;
			target.maximumSignificantDigits = maximumSignificantDigits;
		} else {
			target.minimumSignificantDigits = 1;
			target.maximumSignificantDigits = 21;
		}
	}

	if (needFd) {
		if (hasFd) {
			let minimumFractionDigits = defaultNumberOption(minimumFractionDigitsValue, "minimumFractionDigits", 0, 100, undefined);
			let maximumFractionDigits = defaultNumberOption(maximumFractionDigitsValue, "maximumFractionDigits", 0, 100, undefined);
			if (minimumFractionDigits === undefined) {
				minimumFractionDigits = Math.min(minimumFractionDigitsDefault, maximumFractionDigits as number);
			} else if (maximumFractionDigits === undefined) {
				maximumFractionDigits = Math.max(maximumFractionDigitsDefault, minimumFractionDigits);
			} else if (minimumFractionDigits > maximumFractionDigits) {
				throw new RangeError("Computed minimumFractionDigits is larger than maximumFractionDigits");
			}
			target.minimumFractionDigits = minimumFractionDigits;
			target.maximumFractionDigits = maximumFractionDigits as number;
		} else {
			target.minimumFractionDigits = minimumFractionDigitsDefault;
			target.maximumFractionDigits = maximumFractionDigitsDefault;
		}
	}

	if (needSd || needFd) {
		if (roundingPriority === "morePrecision") target.roundingType = "morePrecision";
		else if (roundingPriority === "lessPrecision") target.roundingType = "lessPrecision";
		else if (hasSd) target.roundingType = "significantDigits";
		else target.roundingType = "fractionDigits";
	} else {
		target.roundingType = "morePrecision";
		target.minimumFractionDigits = 0;
		target.maximumFractionDigits = 0;
		target.minimumSignificantDigits = 1;
		target.maximumSignificantDigits = 2;
	}

	if (roundingIncrement !== 1) {
		if (target.roundingType !== "fractionDigits") {
			throw new TypeError("rounding type is not fraction-digits while roundingIncrement is specified");
		}
		if (target.maximumFractionDigits !== target.minimumFractionDigits) {
			throw new RangeError("maximumFractionDigits and minimumFractionDigits are different while roundingIncrement is specified");
		}
	}
}

/** The skeleton stem of each rounding mode. */
function roundingModeStem(mode: RoundingMode): string {
	switch (mode) {
		case "ceil":
			return " rounding-mode-ceiling";
		case "floor":
			return " rounding-mode-floor";
		case "expand":
			return " rounding-mode-up";
		case "trunc":
			return " rounding-mode-down";
		case "halfCeil":
			return " rounding-mode-half-ceiling";
		case "halfFloor":
			return " rounding-mode-half-floor";
		case "halfExpand":
			return " rounding-mode-half-up";
		case "halfTrunc":
			return " rounding-mode-half-down";
		case "halfEven":
			return " rounding-mode-half-even";
	}
}

/** `appendNumberFormatDigitOptionsToSkeleton`. */
export function digitOptionsSkeleton(options: DigitOptions): string {
	let skeleton = roundingModeStem(options.roundingMode);
	skeleton += ` integer-width/*${"0".repeat(options.minimumIntegerDigits)}`;
	if (options.roundingIncrement !== 1) {
		skeleton += " precision-increment/";
		const increment = `${options.roundingIncrement}`;
		const maximumFractionDigits = options.maximumFractionDigits;
		if (maximumFractionDigits >= increment.length) {
			skeleton += `0.${"0".repeat(maximumFractionDigits - increment.length)}${increment}`;
		} else {
			const nonFraction = increment.length - maximumFractionDigits;
			skeleton += `${increment.slice(0, nonFraction)}.${increment.slice(nonFraction)}`;
		}
	} else {
		const fraction = `${"0".repeat(options.minimumFractionDigits)}${"#".repeat(options.maximumFractionDigits - options.minimumFractionDigits)}`;
		const significant = `${"@".repeat(options.minimumSignificantDigits)}${"#".repeat(options.maximumSignificantDigits - options.minimumSignificantDigits)}`;
		switch (options.roundingType) {
			case "fractionDigits":
				skeleton += ` .${fraction}`;
				break;
			case "significantDigits":
				skeleton += ` ${significant}`;
				break;
			case "morePrecision":
			case "lessPrecision":
				skeleton += ` .${fraction}/${significant}${options.roundingType === "morePrecision" ? "r" : "s"}`;
				break;
		}
	}
	if (options.trailingZeroDisplay === "stripIfInteger") skeleton += "/w";
	return skeleton;
}

/** `appendNumberFormatNotationOptionsToSkeleton`. */
export function notationSkeleton(options: DigitOptions): string {
	switch (options.notation) {
		case "standard":
			return "";
		case "scientific":
			return " scientific";
		case "engineering":
			return " engineering";
		case "compact":
			return options.compactDisplay === "long" ? " compact-long" : " compact-short";
	}
}

/** `roundingPriorityString(roundingType)`. */
export function roundingPriorityOf(roundingType: RoundingType): string {
	return roundingType === "morePrecision" || roundingType === "lessPrecision" ? roundingType : "auto";
}

/** The digit entries of `resolvedOptions()`, in JSC's order, for the rounding type. */
export function digitEntries(options: DigitOptions): [string, unknown][] {
	const fraction: [string, unknown][] = [
		["minimumFractionDigits", options.minimumFractionDigits],
		["maximumFractionDigits", options.maximumFractionDigits],
	];
	const significant: [string, unknown][] = [
		["minimumSignificantDigits", options.minimumSignificantDigits],
		["maximumSignificantDigits", options.maximumSignificantDigits],
	];
	switch (options.roundingType) {
		case "fractionDigits":
			return fraction;
		case "significantDigits":
			return significant;
		default:
			return [...fraction, ...significant];
	}
}

// ---------------------------------------------------------------------------------------
// Parts (`formatToPartsInternal`, `flattenFields`, `partTypeString`).
// ---------------------------------------------------------------------------------------

export type Style = "decimal" | "percent" | "currency" | "unit";

/** A field of formatted text: an ICU field (or `-1`, literal) and its span. */
interface Field {
	field: number;
	begin: number;
	end: number;
}

const literalField = -1;

/** `partTypeString(field, style, sign, numberType)` over ICU's `UNumberFormatFields`. */
function partType(field: number, style: Style, sign: boolean, numberType: NumberType): string {
	switch (field) {
		case literalField:
			return "literal";
		case 0:
			return numberType;
		case 1:
			return "fraction";
		case 2:
			return "decimal";
		case 3:
			return "exponentSeparator";
		case 4:
			return "exponentMinusSign";
		case 5:
			return "exponentInteger";
		case 6:
			return "group";
		case 7:
			return "currency";
		case 8:
			return style === "unit" ? "unit" : "percentSign";
		case 10:
			return sign ? "minusSign" : "plusSign";
		case 11:
			return "unit";
		case 12:
			return "compact";
		case 13:
			return "approximatelySign";
		default:
			return "unknown";
	}
}

/** `flattenFields`: ICU's nested fields as the non-overlapping sequence ECMA-402 wants. */
function flattenFields(fields: Field[], length: number): Field[] {
	fields.sort((lhs, rhs) => {
		if (lhs.begin !== rhs.begin) return lhs.begin - rhs.begin;
		if (lhs.end !== rhs.end) return rhs.end - lhs.end;
		return lhs.field - rhs.field;
	});
	const flatten: Field[] = [];
	const stack: Field[] = [{ field: literalField, begin: 0, end: length }];
	let cursor = 0;
	let begin = 0;
	while (cursor < fields.length) {
		const field = fields[cursor];
		while (stack[stack.length - 1].end < field.begin) {
			const top = stack[stack.length - 1];
			if (begin < top.end) {
				flatten[flatten.length] = { field: top.field, begin, end: top.end };
				begin = top.end;
			}
			stack.length--;
		}
		if (begin === field.begin) {
			stack[stack.length] = field;
			cursor++;
			continue;
		}
		if (begin < field.begin) {
			flatten[flatten.length] = { field: stack[stack.length - 1].field, begin, end: field.begin };
			stack[stack.length] = field;
			begin = field.begin;
			cursor++;
		}
	}
	while (stack.length !== 0) {
		const top = stack[stack.length - 1];
		if (begin < top.end) {
			flatten[flatten.length] = { field: top.field, begin, end: top.end };
			begin = top.end;
		}
		stack.length--;
	}
	return flatten;
}

/** A part object: `{ type, value }`, then `unit` and `source` when given (JSC's shapes). */
function partObject(type: string, value: string, unit: string | undefined, source: string | undefined): Dynamic {
	if (unit !== undefined && source !== undefined) return { type, value, unit, source };
	if (unit !== undefined) return { type, value, unit };
	if (source !== undefined) return { type, value, source };
	return { type, value };
}

/**
 * `IntlNumberFormat::formatToPartsInternal`: appends to `parts` the parts of `formatted`,
 * whose field positions are the triples of `positions` from index 1 (a
 * `numberFormatToParts` result).
 */
export function appendNumberParts(
	parts: Dynamic[],
	style: Style,
	sign: boolean,
	numberType: NumberType,
	formatted: string,
	positions: number[],
	unit: string | undefined,
	source: string | undefined,
): void {
	const fields: Field[] = [];
	for (let index = 1; index + 2 < positions.length; index += 3) {
		fields[fields.length] = { field: positions[index], begin: positions[index + 1], end: positions[index + 2] };
	}
	for (const field of flattenFields(fields, formatted.length)) {
		const type = partType(field.field, style, sign, numberType);
		parts[parts.length] = partObject(type, formatted.slice(field.begin, field.end), unit, source);
	}
}

// ---------------------------------------------------------------------------------------
// Intl.NumberFormat.
// ---------------------------------------------------------------------------------------

type CurrencyDisplay = "code" | "symbol" | "narrowSymbol" | "name";
type CurrencySign = "standard" | "accounting";
type UnitDisplay = "short" | "narrow" | "long";
type SignDisplay = "auto" | "never" | "always" | "exceptZero" | "negative";
type UseGrouping = false | "min2" | "auto" | "always";

/** An `IntlNumberFormat`'s internal slots. */
interface NumberFormatState extends DigitOptions {
	locale: string;
	dataLocale: string;
	/** Resolved lazily from the data locale when the locale did not ask for one. */
	numberingSystem: string | undefined;
	style: Style;
	currency: string;
	currencyDisplay: CurrencyDisplay;
	currencySign: CurrencySign;
	unit: string;
	unitDisplay: UnitDisplay;
	signDisplay: SignDisplay;
	useGrouping: UseGrouping;
	formatter: object;
	rangeFormatter: object | undefined;
	skeleton: string;
	dataLocaleWithExtensions: string;
	boundFormat: Dynamic;
}

/** `computeCurrencyDigits`: ISO 4217 minor units, 2 when not listed. */
const currencyMinorUnits: Record<string, number> = {
	BHD: 3,
	BIF: 0,
	BYR: 0,
	CLF: 4,
	CLP: 0,
	DJF: 0,
	GNF: 0,
	IQD: 3,
	ISK: 0,
	JOD: 3,
	JPY: 0,
	KMF: 0,
	KRW: 0,
	KWD: 3,
	LYD: 3,
	OMR: 3,
	PYG: 0,
	RWF: 0,
	TND: 3,
	UGX: 0,
	UYI: 0,
	VND: 0,
	VUV: 0,
	XAF: 0,
	XOF: 0,
	XPF: 0,
};

/** ECMA-402's sanctioned simple unit identifiers. */
const simpleUnits = [
	"acre",
	"bit",
	"byte",
	"celsius",
	"centimeter",
	"day",
	"degree",
	"fahrenheit",
	"fluid-ounce",
	"foot",
	"gallon",
	"gigabit",
	"gigabyte",
	"gram",
	"hectare",
	"hour",
	"inch",
	"kilobit",
	"kilobyte",
	"kilogram",
	"kilometer",
	"liter",
	"megabit",
	"megabyte",
	"meter",
	"microsecond",
	"mile",
	"mile-scandinavian",
	"milliliter",
	"millimeter",
	"millisecond",
	"minute",
	"month",
	"nanosecond",
	"ounce",
	"percent",
	"petabyte",
	"pound",
	"second",
	"stone",
	"terabit",
	"terabyte",
	"week",
	"yard",
	"year",
];

/** `wellFormedUnitIdentifier`: the skeleton's unit (`unit/…`), or `undefined`. */
function wellFormedUnit(unit: string): string | undefined {
	if (simpleUnits.includes(unit)) return unit;
	const position = unit.indexOf("-per-");
	if (position < 0 || unit.indexOf("-per-", position + 5) >= 0) return undefined;
	const numerator = unit.slice(0, position);
	const denominator = unit.slice(position + 5);
	if (!simpleUnits.includes(numerator) || !simpleUnits.includes(denominator)) return undefined;
	return `${numerator}-per-${denominator}`;
}

/**
 * `numberingSystem`, read and checked as NumberFormat and DurationFormat do: a
 * `isUnicodeLocaleIdentifierType` value, `alphanum{3,8} ("-" alphanum{3,8})*`.
 */
export function numberingSystemOption(options: Dynamic): string | undefined {
	const numberingSystem = stringOption(options, "numberingSystem", undefined, "", undefined);
	if (numberingSystem !== undefined && !/^[0-9A-Za-z]{3,8}(?:-[0-9A-Za-z]{3,8})*$/.test(numberingSystem)) {
		throw new RangeError("numberingSystem is not a well-formed numbering system value");
	}
	return numberingSystem;
}

/** The numbering systems of `locale` (the `nu` locale data). */
export function numberingSystemData(locale: string, _key: string): string[] {
	return icu.numberingSystemsForLocale(locale);
}

/** `IntlNumberFormat::initializeNumberFormat`. */
function initializeNumberFormat(locales: unknown, optionsValue: unknown): NumberFormatState {
	const requestedLocales = canonicalizeLocaleList(locales);
	const options = coerceOptionsToObject(optionsValue);
	const localeMatcher = localeMatcherOption(options);
	const numberingSystem = numberingSystemOption(options);

	const resolved = resolveLocale(Available.General, requestedLocales, localeMatcher, { nu: numberingSystem }, ["nu"], numberingSystemData);
	const locale = resolved.locale;
	const dataLocale = resolved.dataLocale;
	const resolvedNumberingSystem = resolved.extensions.nu ?? undefined;

	const style = stringOption(
		options,
		"style",
		["decimal", "percent", "currency", "unit"] as Style[],
		'style must be either "decimal", "percent", "currency", or "unit"',
		"decimal" as Style,
	);

	let currency = stringOption(options, "currency", undefined, "", undefined);
	if (currency !== undefined && !/^[A-Za-z]{3}$/.test(currency)) {
		throw new RangeError("currency is not a well-formed currency code");
	}
	let digitsOfCurrency = 0;
	let resolvedCurrency = "";
	if (style === "currency") {
		if (currency === undefined) throw new TypeError("currency must be a string");
		currency = currency.toUpperCase();
		resolvedCurrency = currency;
		digitsOfCurrency = Object.hasOwn(currencyMinorUnits, currency) ? currencyMinorUnits[currency] : 2;
	}

	const currencyDisplay = stringOption(
		options,
		"currencyDisplay",
		["code", "symbol", "narrowSymbol", "name"] as CurrencyDisplay[],
		'currencyDisplay must be either "code", "symbol", or "name"',
		"symbol" as CurrencyDisplay,
	);
	const currencySign = stringOption(
		options,
		"currencySign",
		["standard", "accounting"] as CurrencySign[],
		'currencySign must be either "standard" or "accounting"',
		"standard" as CurrencySign,
	);

	const unit = stringOption(options, "unit", undefined, "", undefined);
	let unitStem: string | undefined;
	if (unit !== undefined) {
		unitStem = wellFormedUnit(unit);
		if (unitStem === undefined) throw new RangeError("unit is not a well-formed unit identifier");
	} else if (style === "unit") {
		throw new TypeError("unit must be a string");
	}

	const unitDisplay = stringOption(
		options,
		"unitDisplay",
		["short", "narrow", "long"] as UnitDisplay[],
		'unitDisplay must be either "short", "narrow", or "long"',
		"short" as UnitDisplay,
	);
	const notation = notationOption(options);

	let minimumFractionDigitsDefault: number;
	let maximumFractionDigitsDefault: number;
	if (style === "currency" && notation === "standard") {
		minimumFractionDigitsDefault = digitsOfCurrency;
		maximumFractionDigitsDefault = digitsOfCurrency;
	} else {
		minimumFractionDigitsDefault = 0;
		maximumFractionDigitsDefault = style === "percent" ? 0 : 3;
	}

	const digits = initialDigitOptions();
	digits.notation = notation;
	setNumberFormatDigitOptions(digits, options, minimumFractionDigitsDefault, maximumFractionDigitsDefault, notation);
	digits.compactDisplay = compactDisplayOption(options);

	const useGrouping = stringOrBooleanOption<UseGrouping, UseGrouping>(
		options,
		"useGrouping",
		"always",
		false,
		[
			["min2", "min2"],
			["auto", "auto"],
			["always", "always"],
		],
		'useGrouping must be either true, false, "min2", "auto", or "always"',
		notation === "compact" ? "min2" : "auto",
	);

	const signDisplay = stringOption(
		options,
		"signDisplay",
		["auto", "never", "always", "exceptZero", "negative"] as SignDisplay[],
		'signDisplay must be either "auto", "never", "always", "exceptZero", or "negative"',
		"auto" as SignDisplay,
	);

	const dataLocaleWithExtensions = resolvedNumberingSystem === undefined ? dataLocale : `${dataLocale}-u-nu-${resolvedNumberingSystem}`;

	let skeleton = "";
	switch (style) {
		case "decimal":
			break;
		case "percent":
			skeleton += " percent scale/100";
			break;
		case "currency":
			skeleton += ` currency/${resolvedCurrency}`;
			switch (currencyDisplay) {
				case "code":
					skeleton += " unit-width-iso-code";
					break;
				case "symbol":
					break;
				case "narrowSymbol":
					skeleton += " unit-width-narrow";
					break;
				case "name":
					skeleton += " unit-width-full-name";
					break;
			}
			break;
		case "unit":
			skeleton += ` unit/${unitStem as string}`;
			switch (unitDisplay) {
				case "short":
					skeleton += " unit-width-short";
					break;
				case "narrow":
					skeleton += " unit-width-narrow";
					break;
				case "long":
					skeleton += " unit-width-full-name";
					break;
			}
			break;
	}

	skeleton += digitOptionsSkeleton(digits);
	skeleton += notationSkeleton(digits);

	const useAccounting = style === "currency" && currencySign === "accounting";
	switch (signDisplay) {
		case "auto":
			skeleton += useAccounting ? " sign-accounting" : " sign-auto";
			break;
		case "never":
			skeleton += " sign-never";
			break;
		case "always":
			skeleton += useAccounting ? " sign-accounting-always" : " sign-always";
			break;
		case "exceptZero":
			skeleton += useAccounting ? " sign-accounting-except-zero" : " sign-except-zero";
			break;
		case "negative":
			skeleton += useAccounting ? " sign-accounting-negative" : " sign-negative";
			break;
	}

	switch (useGrouping) {
		case false:
			skeleton += " group-off";
			break;
		case "min2":
			skeleton += " group-min2";
			break;
		case "auto":
			skeleton += " group-auto";
			break;
		case "always":
			skeleton += " group-on-aligned";
			break;
	}

	const formatter: object | undefined = icu.numberFormatOpen(skeleton, dataLocaleWithExtensions);
	if (formatter === undefined) throw new TypeError("Failed to initialize NumberFormat");

	return {
		...digits,
		locale,
		dataLocale,
		numberingSystem: resolvedNumberingSystem,
		style,
		currency: resolvedCurrency,
		currencyDisplay,
		currencySign,
		unit: unit ?? "",
		unitDisplay,
		signDisplay,
		useGrouping,
		formatter,
		rangeFormatter: undefined,
		skeleton,
		dataLocaleWithExtensions,
		boundFormat: undefined,
	};
}

/** `IntlNumberFormat::format`: a double, or decimal text. */
function formatValue(state: NumberFormatState, value: MathValue): string {
	if (typeof value === "number") {
		const result: string | undefined = icu.numberFormatFormat(state.formatter, value);
		if (result === undefined) throw new TypeError("Failed to format a number.");
		return result;
	}
	const result: string | undefined = icu.numberFormatFormat(state.formatter, value.digits);
	if (result === undefined) throw new TypeError("Failed to format a BigInt.");
	return result;
}

/** `IntlNumberFormat::formatToParts`. */
function formatValueToParts(state: NumberFormatState, value: MathValue): Dynamic[] {
	const result: Dynamic[] | undefined = icu.numberFormatToParts(state.formatter, typeof value === "number" ? value : value.digits);
	if (result === undefined) throw new TypeError("Failed to format a number.");
	const parts: Dynamic[] = [];
	appendNumberParts(parts, state.style, signOf(value), numberTypeOf(value), result[0], result, undefined, undefined);
	return parts;
}

/** `createNumberRangeFormatterIfNecessary`. */
function rangeFormatterOf(state: NumberFormatState): object {
	if (state.rangeFormatter === undefined) {
		// UNUM_RANGE_COLLAPSE_AUTO, UNUM_IDENTITY_FALLBACK_APPROXIMATELY.
		const formatter: object | undefined = icu.numberFormatRangeOpen(state.skeleton, 0, 2, state.dataLocaleWithExtensions);
		if (formatter === undefined) throw new TypeError("failed to initialize NumberFormat");
		state.rangeFormatter = formatter;
	}
	return state.rangeFormatter;
}

/** The ICU operands of a range (doubles, or both as decimal text). */
function rangeArguments(start: MathValue, end: MathValue, state: NumberFormatState): [object, number | string, number | string] {
	const doubles = rangeOperands(start, end);
	const formatter = rangeFormatterOf(state);
	if (doubles !== undefined) return [formatter, doubles[0], doubles[1]];
	return [formatter, decimalText(start), decimalText(end)];
}

/** `IntlNumberFormat::formatRange`. */
function formatRangeValues(state: NumberFormatState, start: MathValue, end: MathValue): string {
	const [formatter, first, second] = rangeArguments(start, end, state);
	const result: string | undefined = icu.numberFormatRange(formatter, first, second);
	if (result === undefined) throw new TypeError("failed to format a range");
	return result;
}

/** `IntlNumberFormat::formatRangeToParts` (`formatRangeToPartsInternal`). */
function formatRangeValuesToParts(state: NumberFormatState, start: MathValue, end: MathValue): Dynamic[] {
	const [formatter, first, second] = rangeArguments(start, end, state);
	const result: Dynamic[] | undefined = icu.numberFormatRangeToParts(formatter, first, second);
	if (result === undefined) throw new TypeError("failed to format a range");
	const formatted: string = result[0];
	let startBegin = -1;
	let startEnd = -1;
	let endBegin = -1;
	let endEnd = -1;
	const fields: Field[] = [];
	for (let index = 1; index + 3 < result.length; index += 4) {
		const category: number = result[index];
		const field: number = result[index + 1];
		const begin: number = result[index + 2];
		const end: number = result[index + 3];
		// UFIELD_CATEGORY_NUMBER_RANGE_SPAN: field 0 spans the start, 1 the end.
		if (category === 0x1002) {
			if (field === 0) {
				startBegin = begin;
				startEnd = end;
			} else {
				endBegin = begin;
				endEnd = end;
			}
			continue;
		}
		fields[fields.length] = { field, begin, end };
	}
	const parts: Dynamic[] = [];
	for (const field of flattenFields(fields, formatted.length)) {
		const fromStart = startBegin <= field.begin && field.begin < startEnd;
		const source = fromStart ? "startRange" : endBegin <= field.begin && field.begin < endEnd ? "endRange" : "shared";
		const operand = fromStart ? start : end;
		const type = partType(field.field, state.style, signOf(operand), numberTypeOf(operand));
		parts[parts.length] = partObject(type, formatted.slice(field.begin, field.end), undefined, source);
	}
	return parts;
}

/** `IntlNumberFormat::resolvedOptions`. */
function resolvedOptionsOf(state: NumberFormatState): Dynamic {
	if (state.numberingSystem === undefined) state.numberingSystem = icu.defaultNumberingSystem(state.dataLocale);
	const entries: [string, unknown][] = [
		["locale", state.locale],
		["numberingSystem", state.numberingSystem],
		["style", state.style],
	];
	if (state.style === "currency") {
		entries.push(["currency", state.currency], ["currencyDisplay", state.currencyDisplay], ["currencySign", state.currencySign]);
	} else if (state.style === "unit") {
		entries.push(["unit", state.unit], ["unitDisplay", state.unitDisplay]);
	}
	entries.push(["minimumIntegerDigits", state.minimumIntegerDigits], ...digitEntries(state));
	entries.push(["useGrouping", state.useGrouping], ["notation", state.notation]);
	if (state.notation === "compact") entries.push(["compactDisplay", state.compactDisplay]);
	entries.push(
		["signDisplay", state.signDisplay],
		["roundingIncrement", state.roundingIncrement],
		["roundingMode", state.roundingMode],
		["roundingPriority", roundingPriorityOf(state.roundingType)],
		["trailingZeroDisplay", state.trailingZeroDisplay],
	);
	return resolvedObject(entries);
}

const notNumberFormat = (method: string): TypeError =>
	new TypeError(`Intl.NumberFormat.prototype.${method} called on value that's not a NumberFormat`);

/** The target of the bound `format` functions (`intlNumberFormatFuncFormat`). */
const formatFunction = {
	format(this: unknown, value: unknown): string {
		const state = NumberFormatImpl.stateOf(this);
		if (state === undefined) throw notNumberFormat("format");
		return formatValue(state, toMathematicalValue(value));
	},
}.format;

/** The instances of `Intl.NumberFormat`; its prototype is `Intl.NumberFormat.prototype`. */
class NumberFormatImpl {
	#state: NumberFormatState;

	constructor(locales: unknown, options: unknown) {
		this.#state = initializeNumberFormat(locales, options);
	}

	/** The internal slots of a NumberFormat, or `undefined` for anything else. */
	static stateOf(value: unknown): NumberFormatState | undefined {
		return isObject(value) && #state in value ? (value as NumberFormatImpl).#state : undefined;
	}

	get format(): Dynamic {
		const numberFormat = legacyUnwrap(this, NumberFormat, isNumberFormat);
		if (numberFormat === undefined) throw notNumberFormat("format");
		const state = numberFormat.#state;
		if (state.boundFormat === undefined) {
			const bound = formatFunction.bind(numberFormat);
			Object.defineProperty(bound, "name", { value: "", writable: false, enumerable: false, configurable: true });
			state.boundFormat = bound;
		}
		return state.boundFormat;
	}

	formatRange(start: unknown, end: unknown): string {
		const state = NumberFormatImpl.stateOf(this);
		if (state === undefined) throw notNumberFormat("formatRange");
		if (start === undefined || end === undefined) throw new TypeError("start or end is undefined");
		const first = toMathematicalValue(start);
		const second = toMathematicalValue(end);
		return formatRangeValues(state, first, second);
	}

	formatRangeToParts(start: unknown, end: unknown): Dynamic[] {
		const state = NumberFormatImpl.stateOf(this);
		if (state === undefined) throw notNumberFormat("formatRangeToParts");
		if (start === undefined || end === undefined) throw new TypeError("start or end is undefined");
		const first = toMathematicalValue(start);
		const second = toMathematicalValue(end);
		return formatRangeValuesToParts(state, first, second);
	}

	formatToParts(value: unknown): Dynamic[] {
		const state = NumberFormatImpl.stateOf(this);
		if (state === undefined) throw notNumberFormat("formatToParts");
		return formatValueToParts(state, toMathematicalValue(value));
	}

	resolvedOptions(): Dynamic {
		const numberFormat = legacyUnwrap(this, NumberFormat, isNumberFormat);
		if (numberFormat === undefined) throw notNumberFormat("resolvedOptions");
		return resolvedOptionsOf(numberFormat.#state);
	}
}

/** Whether `value` is a NumberFormat (has the internal slots). */
function isNumberFormat(value: unknown): value is NumberFormatImpl {
	return NumberFormatImpl.stateOf(value) !== undefined;
}

/** `Intl.NumberFormat(locales, options)`: legacy-callable (ECMA-402 1.0 `call` patterns). */
export function NumberFormat(this: unknown, locales: unknown, options: unknown): unknown {
	if (new.target === undefined) return legacyConstruct(this, NumberFormat, new NumberFormatImpl(locales, options));
	return Reflect.construct(NumberFormatImpl, [locales, options], new.target);
}

finishConstructor(NumberFormat, NumberFormatImpl, "NumberFormat", 0, "Intl.NumberFormat", {
	supportedLocalesOf: supportedLocalesOf(Available.General),
});

// ---------------------------------------------------------------------------------------
// Number.prototype.toLocaleString / BigInt.prototype.toLocaleString.
// ---------------------------------------------------------------------------------------

/** `JSGlobalObject::defaultNumberFormat()`. */
let defaultFormat: NumberFormatState | undefined;
/** `JSGlobalObject::cachedToLocaleStringNumberFormat(locale)`: the locale and its formatter. */
let cachedLocale: string | undefined;
let cachedFormat: NumberFormatState | undefined;

/** The formatter for a string `locales` and no options, cached for the last locale. */
function cachedLocaleFormat(locale: string): NumberFormatState {
	if (cachedFormat !== undefined && cachedLocale === locale) return cachedFormat;
	const state = initializeNumberFormat(locale, undefined);
	cachedLocale = locale;
	cachedFormat = state;
	return state;
}

/** `Number.prototype.toLocaleString` past its `this` check: `x` is the number. */
export function numberToLocaleString(x: number, locales: unknown, options: unknown): string {
	let state: NumberFormatState;
	if (locales === undefined && options === undefined) {
		if (defaultFormat === undefined) defaultFormat = initializeNumberFormat(undefined, undefined);
		state = defaultFormat;
	} else if (typeof locales === "string" && options === undefined) {
		state = cachedLocaleFormat(locales);
	} else {
		state = initializeNumberFormat(locales, options);
	}
	return formatValue(state, x);
}

/** `BigInt.prototype.toLocaleString` past its `this` check: `x` is the BigInt. */
export function bigIntToLocaleString(x: bigint, locales: unknown, options: unknown): string {
	const state = typeof locales === "string" && options === undefined ? cachedLocaleFormat(locales) : initializeNumberFormat(locales, options);
	return formatValue(state, toMathematicalValue(x));
}
