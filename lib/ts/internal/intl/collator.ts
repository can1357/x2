// internal:intl/collator — `Intl.Collator`, ported from JavaScriptCore's IntlCollator*.cpp
// (oven-sh/WebKit d6375c72, the revision Bun 1.4.4 builds). The `UCollator` and JSC's string
// comparison (with its ASCII DUCET fast path) live in crates/vm/src/js_runtime/intl/collator.rs;
// `String.prototype.localeCompare` gets its collators from `localeCompareCollator`.

import * as icu from "internal:icu";
import {
	Available,
	type Dynamic,
	type ExtensionOptions,
	booleanOption,
	canonicalizeLocaleList,
	coerceOptionsToObject,
	finishConstructor,
	isObject,
	localeMatcherOption,
	resolveLocale,
	resolvedObject,
	stringOption,
	supportedLocalesOf,
	toStr,
} from "internal:intl/common";

type Usage = "sort" | "search";
type Sensitivity = "base" | "accent" | "case" | "variant";
type CaseFirst = "upper" | "lower" | "false";

const sensitivities: readonly Sensitivity[] = ["base", "accent", "case", "variant"];
const caseFirsts: readonly CaseFirst[] = ["false", "lower", "upper"];

/** `IsWellFormedUnicodeLocaleIdentifierType`: `(3*8alphanum) *("-" (3*8alphanum))`. */
function isUnicodeLocaleIdentifierType(value: string): boolean {
	return /^[0-9A-Za-z]{3,8}(?:-[0-9A-Za-z]{3,8})*$/.test(value);
}

/** `[[SortLocaleData]][locale][key]`: `co` starts with `null`; the default comes first. */
function sortLocaleData(locale: string, key: string): readonly string[] {
	switch (key) {
		case "co":
			return [null as unknown as string, ...(icu.collatorCollations(locale) as string[])];
		case "kf":
			return ["false", "lower", "upper"];
		default:
			return ["false", "true"];
	}
}

/** `[[SearchLocaleData]][locale][key]`: no collations besides `null`. */
function searchLocaleData(_locale: string, key: string): readonly string[] {
	switch (key) {
		case "co":
			return [null as unknown as string];
		case "kf":
			return ["false", "lower", "upper"];
		default:
			return ["false", "true"];
	}
}

/** `Intl.Collator([locales [, options]])`: constructs with or without `new`. */
export function Collator(this: unknown, locales?: unknown, options?: unknown): object {
	return Reflect.construct(CollatorImpl, [locales, options], new.target ?? Collator);
}

class CollatorImpl {
	/** The `UCollator` payload. */
	#collator: unknown;
	#locale: string;
	#usage: Usage;
	#sensitivity: Sensitivity;
	#ignorePunctuation: boolean;
	#collation: string;
	#numeric: boolean;
	#caseFirst: CaseFirst;
	#boundCompare: Dynamic = undefined;

	/** `InitializeCollator` (`IntlCollator::initializeCollator`). */
	constructor(locales: unknown, optionsValue: unknown) {
		const requestedLocales = canonicalizeLocaleList(locales);
		const options = coerceOptionsToObject(optionsValue);
		const usage: Usage = stringOption(options, "usage", ["sort", "search"], 'usage must be either "sort" or "search"', "sort");
		const localeData = usage === "sort" ? sortLocaleData : searchLocaleData;
		const localeOptions: ExtensionOptions = {};
		const localeMatcher = localeMatcherOption(options);
		const collationOption: string | undefined = stringOption(options, "collation", undefined, "", undefined);
		if (collationOption !== undefined) {
			if (!isUnicodeLocaleIdentifierType(collationOption)) throw new RangeError("collation is not a well-formed collation value");
			localeOptions.co = collationOption;
		}
		const numericOption = booleanOption(options, "numeric");
		if (numericOption !== undefined) localeOptions.kn = numericOption ? "true" : "false";
		const caseFirstOption: CaseFirst | undefined = stringOption(
			options,
			"caseFirst",
			["upper", "lower", "false"],
			'caseFirst must be either "upper", "lower", or "false"',
			undefined,
		);
		if (caseFirstOption !== undefined) localeOptions.kf = caseFirstOption;

		const resolved = resolveLocale(Available.Collator, requestedLocales, localeMatcher, localeOptions, ["co", "kf", "kn"], localeData);
		if (resolved.locale === "") throw new TypeError("failed to initialize Collator due to invalid locale");
		this.#locale = resolved.locale;
		this.#usage = usage;

		const collation = resolved.extensions.co;
		this.#collation = collation === undefined || collation === null ? "default" : collation;
		this.#numeric = resolved.extensions.kn === "true";
		const caseFirst = resolved.extensions.kf;
		this.#caseFirst = caseFirst === "lower" ? "lower" : caseFirst === "upper" ? "upper" : "false";

		this.#sensitivity = stringOption(
			options,
			"sensitivity",
			sensitivities,
			'sensitivity must be either "base", "accent", "case", or "variant"',
			"variant",
		);
		const ignorePunctuation = booleanOption(options, "ignorePunctuation");

		// ICU takes the usage (and the collation) through the locale.
		let dataLocaleWithExtensions: string;
		if (usage === "sort") {
			dataLocaleWithExtensions =
				collation === undefined || collation === null ? resolved.dataLocale : `${resolved.dataLocale}-u-co-${this.#collation}`;
		} else {
			dataLocaleWithExtensions = `${resolved.dataLocale}-u-co-search`;
		}
		const collator = icu.collatorOpen(
			dataLocaleWithExtensions,
			sensitivities.indexOf(this.#sensitivity),
			caseFirsts.indexOf(this.#caseFirst),
			this.#numeric,
			ignorePunctuation,
			usage === "sort" && this.#collation === "default",
		);
		if (collator === undefined) throw new TypeError("failed to initialize Collator");
		this.#collator = collator;
		this.#ignorePunctuation = icu.collatorIgnoresPunctuation(collator);
	}

	/** Whether `value` is a Collator. */
	static is(value: unknown): value is CollatorImpl {
		return isObject(value) && #collator in value;
	}

	/** The `UCollator` payload of a Collator. */
	static icuCollator(collator: CollatorImpl): unknown {
		return collator.#collator;
	}

	/** `get Intl.Collator.prototype.compare`: the bound compare function, made once. */
	get compare(): Dynamic {
		if (!CollatorImpl.is(this)) throw new TypeError("Intl.Collator.prototype.compare called on value that's not a Collator");
		let bound = this.#boundCompare;
		if (bound === undefined) {
			bound = Function.prototype.bind.call(compareFunction, this);
			Object.defineProperty(bound, "name", { value: "", writable: false, enumerable: false, configurable: true });
			this.#boundCompare = bound;
		}
		return bound;
	}

	/** `Intl.Collator.prototype.resolvedOptions()`. */
	resolvedOptions(): Dynamic {
		if (!CollatorImpl.is(this)) throw new TypeError("Intl.Collator.prototype.resolvedOptions called on value that's not a Collator");
		return resolvedObject([
			["locale", this.#locale],
			["usage", this.#usage],
			["sensitivity", this.#sensitivity],
			["ignorePunctuation", this.#ignorePunctuation],
			["collation", this.#collation],
			["numeric", this.#numeric],
			["caseFirst", this.#caseFirst],
		]);
	}
}

/** The target of the bound compare function (`intlCollatorFuncCompare`, length 2). */
const compareFunction = {
	compare(this: unknown, x: unknown, y: unknown): number {
		if (!CollatorImpl.is(this)) throw new TypeError("Intl.Collator.prototype.compare called on value that's not a Collator");
		const left = typeof x === "string" ? x : toStr(x);
		const right = typeof y === "string" ? y : toStr(y);
		return icu.collatorCompare(CollatorImpl.icuCollator(this), left, right);
	},
}.compare;

finishConstructor(Collator, CollatorImpl, "Collator", 0, "Intl.Collator", {
	supportedLocalesOf: supportedLocalesOf(Available.Collator),
});

/** The locales `localeCompareCollator` last saw as a string, and their collator. */
let cachedLocales: string | undefined;
let cachedCollator: unknown;

/**
 * The `UCollator` payload `String.prototype.localeCompare` compares with: a new collator for
 * `locales`/`options` (`IntlCollator::initializeCollator`), except that string `locales`
 * without options reuse the last such collator (`cachedLocaleCompareCollator`). The VM
 * caches the default collator (no locales, no options) itself.
 */
export function localeCompareCollator(locales: unknown, options: unknown): unknown {
	if (typeof locales === "string" && options === undefined) {
		if (cachedLocales !== locales) {
			cachedCollator = CollatorImpl.icuCollator(new CollatorImpl(locales, undefined));
			cachedLocales = locales;
		}
		return cachedCollator;
	}
	return CollatorImpl.icuCollator(new CollatorImpl(locales, options));
}
