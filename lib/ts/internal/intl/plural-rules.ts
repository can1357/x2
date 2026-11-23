// internal:intl/plural-rules — `Intl.PluralRules` as Bun 1.4.4 exposes it, ported from
// JavaScriptCore's IntlPluralRules.cpp, IntlPluralRulesPrototype.cpp and
// IntlPluralRulesConstructor.cpp (oven-sh/WebKit d6375c72). Selection formats the number
// with the instance's own number (range) formatter, built from the digit options as JSC
// builds it, then asks ICU's plural rules; the natives live in
// crates/vm/src/js_runtime/intl/plural_rules.rs and answer `undefined` when ICU fails.

import * as icu from "internal:icu";
import {
	Available,
	type Dynamic,
	canonicalizeLocaleList,
	coerceOptionsToObject,
	finishConstructor,
	isObject,
	localeMatcherOption,
	resolveLocale,
	resolvedObject,
	stringOption,
	supportedLocalesOf,
} from "internal:intl/common";
import {
	type DigitOptions,
	type MathValue,
	compactDisplayOption,
	decimalText,
	digitEntries,
	digitOptionsSkeleton,
	initialDigitOptions,
	notationOption,
	notationSkeleton,
	numberTypeOf,
	rangeOperands,
	roundingPriorityOf,
	setNumberFormatDigitOptions,
	toMathematicalValue,
} from "internal:intl/number-format";

type PluralType = "cardinal" | "ordinal";

/** An `IntlPluralRules`' internal slots. */
interface PluralRulesState extends DigitOptions {
	locale: string;
	type: PluralType;
	rules: object;
	formatter: object;
	rangeFormatter: object;
}

/** `IntlPluralRules::initializePluralRules`. */
function initializePluralRules(locales: unknown, optionsValue: unknown): PluralRulesState {
	const requestedLocales = canonicalizeLocaleList(locales);
	const options = coerceOptionsToObject(optionsValue);
	const localeMatcher = localeMatcherOption(options);
	const resolved = resolveLocale(Available.General, requestedLocales, localeMatcher, {}, [], () => []);
	const locale = resolved.locale;

	const type = stringOption(options, "type", ["cardinal", "ordinal"] as PluralType[], 'type must be "cardinal" or "ordinal"', "cardinal" as PluralType);
	const digits = initialDigitOptions();
	digits.notation = notationOption(options);
	const compactDisplay = compactDisplayOption(options);
	if (digits.notation === "compact") digits.compactDisplay = compactDisplay;

	setNumberFormatDigitOptions(digits, options, 0, 3, digits.notation);

	const skeleton = digitOptionsSkeleton(digits) + notationSkeleton(digits);
	const formatter: object | undefined = icu.numberFormatOpen(skeleton, locale);
	if (formatter === undefined) throw new TypeError("failed to initialize PluralRules");
	// UNUM_RANGE_COLLAPSE_NONE, UNUM_IDENTITY_FALLBACK_RANGE.
	const rangeFormatter: object | undefined = icu.numberFormatRangeOpen(skeleton, 1, 3, locale);
	if (rangeFormatter === undefined) throw new TypeError("failed to initialize PluralRules");
	const rules: object | undefined = icu.pluralRulesOpen(locale, type === "ordinal");
	if (rules === undefined) throw new TypeError("failed to initialize PluralRules");

	return { ...digits, locale, type, rules, formatter, rangeFormatter };
}

/** `IntlPluralRules::select`: non-finite values are "other" without asking ICU. */
function selectValue(state: PluralRulesState, value: MathValue): string {
	if (numberTypeOf(value) !== "integer") return "other";
	const keyword: string | undefined = icu.pluralRulesSelect(state.rules, state.formatter, typeof value === "number" ? value : value.digits);
	if (keyword === undefined) throw new TypeError("failed to select plural value");
	return keyword;
}

/** `IntlPluralRules::selectRange`. */
function selectRangeValues(state: PluralRulesState, start: MathValue, end: MathValue): string {
	const doubles = rangeOperands(start, end);
	const first = doubles === undefined ? decimalText(start) : doubles[0];
	const second = doubles === undefined ? decimalText(end) : doubles[1];
	const keyword: string | undefined = icu.pluralRulesSelectRange(state.rules, state.rangeFormatter, first, second);
	if (keyword === undefined) throw new TypeError("failed to select plural value");
	return keyword;
}

/** The plural categories in ECMA-402's order. */
const categoryOrder = ["zero", "one", "two", "few", "many", "other"];

/** `IntlPluralRules::resolvedOptions`. */
function resolvedOptionsOf(state: PluralRulesState): Dynamic {
	const entries: [string, unknown][] = [
		["locale", state.locale],
		["type", state.type],
		["notation", state.notation],
	];
	if (state.notation === "compact") entries.push(["compactDisplay", state.compactDisplay]);
	entries.push(["minimumIntegerDigits", state.minimumIntegerDigits], ...digitEntries(state));
	const keywords: string[] = icu.pluralRulesKeywords(state.rules) ?? [];
	const categories: string[] = [];
	for (const candidate of categoryOrder) if (keywords.includes(candidate)) categories[categories.length] = candidate;
	entries.push(
		["pluralCategories", categories],
		["roundingIncrement", state.roundingIncrement],
		["roundingMode", state.roundingMode],
		["roundingPriority", roundingPriorityOf(state.roundingType)],
		["trailingZeroDisplay", state.trailingZeroDisplay],
	);
	return resolvedObject(entries);
}

const notPluralRules = (method: string): TypeError =>
	new TypeError(`Intl.PluralRules.prototype.${method} called on value that's not a PluralRules`);

/** The instances of `Intl.PluralRules`; its prototype is `Intl.PluralRules.prototype`. */
class PluralRulesImpl {
	#state: PluralRulesState;

	constructor(locales: unknown, options: unknown) {
		this.#state = initializePluralRules(locales, options);
	}

	/** The internal slots of a PluralRules, or `undefined` for anything else. */
	static stateOf(value: unknown): PluralRulesState | undefined {
		return isObject(value) && #state in value ? (value as PluralRulesImpl).#state : undefined;
	}

	select(value: unknown): string {
		const state = PluralRulesImpl.stateOf(this);
		if (state === undefined) throw notPluralRules("select");
		return selectValue(state, toMathematicalValue(value));
	}

	selectRange(start: unknown, end: unknown): string {
		const state = PluralRulesImpl.stateOf(this);
		if (state === undefined) throw notPluralRules("selectRange");
		if (start === undefined || end === undefined) throw new TypeError("start or end is undefined");
		const first = toMathematicalValue(start);
		const second = toMathematicalValue(end);
		return selectRangeValues(state, first, second);
	}

	resolvedOptions(): Dynamic {
		const state = PluralRulesImpl.stateOf(this);
		if (state === undefined) throw notPluralRules("resolvedOptions");
		return resolvedOptionsOf(state);
	}
}

/** `Intl.PluralRules(locales, options)`: constructor only. */
export function PluralRules(locales: unknown, options: unknown): unknown {
	if (new.target === undefined) throw new TypeError("calling PluralRules constructor without new is invalid");
	return Reflect.construct(PluralRulesImpl, [locales, options], new.target);
}

finishConstructor(PluralRules, PluralRulesImpl, "PluralRules", 0, "Intl.PluralRules", {
	supportedLocalesOf: supportedLocalesOf(Available.General),
});
