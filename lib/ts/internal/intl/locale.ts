// internal:intl/locale — `Intl.Locale`, ported from JavaScriptCore's IntlLocale.cpp,
// IntlLocaleConstructor.cpp and IntlLocalePrototype.cpp (oven-sh/WebKit d6375c72, the
// revision Bun 1.4.4 builds). An instance holds its ICU locale ID; the ICU work (parsing,
// canonicalization, keywords, likely subtags, locale info) is in
// crates/vm/src/js_runtime/intl/locale_object.rs. JSC's `LocaleIDBuilder` override of the
// language, script, region and variants (ICU's C API cannot set them) is done here on the ID.

import * as icu from "internal:icu";
import {
	booleanOption,
	coerceOptionsToObject,
	extractNonUnicodeBCP47Extensions,
	finishConstructor,
	isObject,
	registerLocaleTag,
	stringOption,
	toStr,
} from "internal:intl/common";

// ---------------------------------------------------------------------------------------
// Subtag grammar (UTS 35), as JSC's `isUnicode*Subtag` checks it.
// ---------------------------------------------------------------------------------------

/** Whether the UTF-16 unit `c` is an ASCII letter. */
function isAlpha(c: number): boolean {
	return (c >= 0x41 && c <= 0x5a) || (c >= 0x61 && c <= 0x7a);
}

/** Whether the UTF-16 unit `c` is an ASCII digit. */
function isDigit(c: number): boolean {
	return c >= 0x30 && c <= 0x39;
}

/** Whether the UTF-16 unit `c` is an ASCII letter or digit. */
function isAlnum(c: number): boolean {
	return isAlpha(c) || isDigit(c);
}

/** Whether every unit of `text` from `start` passes `test`. */
function every(text: string, test: (c: number) => boolean, start = 0): boolean {
	for (let i = start; i < text.length; i++) if (!test(text.charCodeAt(i))) return false;
	return true;
}

/** `unicode_language_subtag = alpha{2,3} | alpha{5,8}`. */
function isLanguageSubtag(text: string): boolean {
	return text.length >= 2 && text.length <= 8 && text.length !== 4 && every(text, isAlpha);
}

/** `unicode_script_subtag = alpha{4}`. */
function isScriptSubtag(text: string): boolean {
	return text.length === 4 && every(text, isAlpha);
}

/** `unicode_region_subtag = alpha{2} | digit{3}`. */
function isRegionSubtag(text: string): boolean {
	return (text.length === 2 && every(text, isAlpha)) || (text.length === 3 && every(text, isDigit));
}

/** `unicode_variant_subtag = alphanum{5,8} | digit alphanum{3}`. */
function isVariantSubtag(text: string): boolean {
	if (text.length >= 5 && text.length <= 8) return every(text, isAlnum);
	return text.length === 4 && isDigit(text.charCodeAt(0)) && every(text, isAlnum, 1);
}

/** `type = alphanum{3,8} (sep alphanum{3,8})*` (`isUnicodeLocaleIdentifierType`). */
function isUnicodeType(text: string): boolean {
	let start = 0;
	for (;;) {
		let end = start;
		while (end < text.length && isAlnum(text.charCodeAt(end))) end++;
		const length = end - start;
		if (length < 3 || length > 8) return false;
		if (end === text.length) return true;
		if (text.charCodeAt(end) !== 0x2d) return false;
		start = end + 1;
	}
}

/** `weekdayToString`: `firstDayOfWeek` digits to the `fw` keyword's day names. */
function weekdayToString(fw: string): string {
	switch (fw) {
		case "0":
		case "7":
			return "sun";
		case "1":
			return "mon";
		case "2":
			return "tue";
		case "3":
			return "wed";
		case "4":
			return "thu";
		case "5":
			return "fri";
		case "6":
			return "sat";
		default:
			return fw;
	}
}

/**
 * `LocaleIDBuilder::overrideLanguageScriptRegionVariants`: replaces (or inserts) the given
 * subtags of the `_`-separated part of an ICU locale ID, keeping its `@` keywords.
 */
function overrideSubtags(
	localeID: string,
	language: string | undefined,
	script: string | undefined,
	region: string | undefined,
	variants: string | undefined,
): string {
	let end = localeID.indexOf("@");
	if (end < 0) end = localeID.length;
	const subtags = localeID.slice(0, end).split("_");
	if (language !== undefined) subtags[0] = language;
	let hasScript = subtags.length > 1 && subtags[1].length === 4;
	if (script !== undefined) {
		if (hasScript) subtags[1] = script;
		else {
			subtags.splice(1, 0, script);
			hasScript = true;
		}
	}
	if (region !== undefined) {
		const index = hasScript ? 2 : 1;
		const hasRegion = subtags.length > index && subtags[index].length < 4;
		if (hasRegion) subtags[index] = region;
		else subtags.splice(index, 0, region);
	}
	if (variants !== undefined) {
		while (subtags.length > 1) {
			const last = subtags[subtags.length - 1];
			const isVariant = (last.length >= 5 && last.length <= 8) || (last.length === 4 && isDigit(last.charCodeAt(0)));
			if (!isVariant) break;
			subtags.pop();
		}
		if (variants !== "") for (const variant of variants.split("-")) subtags.push(variant);
	}
	return subtags.join("_") + localeID.slice(end);
}

/** Sets an ICU keyword on the ID, throwing `message` as a RangeError when `value` is not a Unicode `type` or ICU rejects it. */
function setTypeKeyword(localeID: string, key: string, value: string, message: string): string {
	const next: string | undefined = isUnicodeType(value) ? icu.localeSetKeyword(localeID, key, value) : undefined;
	if (next === undefined) throw new RangeError(message);
	return next;
}

// ---------------------------------------------------------------------------------------
// The class.
// ---------------------------------------------------------------------------------------

/** `Intl.Locale`'s brand check, set by the class's static block. */
let isLocale: (value: unknown) => value is LocaleImpl;

/** A Locale's tag (`IntlLocale::toString`), set by the class's static block. */
let tagOf: (locale: LocaleImpl) => string;

/** The receiver as a Locale, or JSC's TypeError for `Intl.Locale.prototype.<name>`. */
function thisLocale(value: unknown, name: string): LocaleImpl {
	if (!isLocale(value)) throw new TypeError(`Intl.Locale.prototype.${name} called on value that's not a Locale`);
	return value;
}

/** The instances of `Intl.Locale`: the ICU locale ID and the tag's non-Unicode extensions. */
class LocaleImpl {
	/** The canonical ICU locale ID (`m_localeID`). */
	#id: string;
	/** The original tag's extensions other than `-u-`/`-t-` (`m_nonUnicodeExtensions`). */
	#extensions: string;
	/** The cached `toString()` (`m_fullString`). */
	#string: string | undefined = undefined;

	/** `IntlLocale::initializeLocale`. */
	constructor(tag: unknown, optionsValue: unknown) {
		if (typeof tag !== "string" && !isObject(tag)) throw new TypeError("First argument to Intl.Locale must be a string or an object");
		const text = isLocale(tag) ? tagOf(tag) : toStr(tag);
		const options = coerceOptionsToObject(optionsValue);

		let localeID: string | undefined = icu.localeInitialize(text);
		if (localeID === undefined) throw new RangeError("invalid language tag");
		const extensions = extractNonUnicodeBCP47Extensions(text);

		const language = stringOption(options, "language", undefined, "", undefined);
		if (language !== undefined && !isLanguageSubtag(language)) throw new RangeError("language is not a well-formed language value");

		const script = stringOption(options, "script", undefined, "", undefined);
		if (script !== undefined && !isScriptSubtag(script)) throw new RangeError("script is not a well-formed script value");

		const region = stringOption(options, "region", undefined, "", undefined);
		if (region !== undefined && !isRegionSubtag(region)) throw new RangeError("region is not a well-formed region value");

		const variants = stringOption(options, "variants", undefined, "", undefined);
		if (variants !== undefined) {
			const message = "variants is not a well-formed variants value";
			if (variants === "" || variants.startsWith("-") || variants.endsWith("-") || variants.includes("--")) throw new RangeError(message);
			const variantList = variants.split("-");
			if (variantList.length === 1) {
				if (!isVariantSubtag(variantList[0])) throw new RangeError(message);
			} else {
				const seen = new Set<string>();
				for (const variant of variantList) {
					if (!isVariantSubtag(variant)) throw new RangeError(message);
					const lower = variant.toLowerCase();
					if (seen.has(lower)) throw new RangeError(message);
					seen.add(lower);
				}
			}
		}

		if (language !== undefined || script !== undefined || region !== undefined || variants !== undefined) {
			const canonical: string | undefined = icu.localeCanonicalize(localeID);
			if (canonical === undefined) throw new TypeError("failed to initialize Locale");
			localeID = overrideSubtags(canonical, language, script, region, variants);
		}

		const calendar = stringOption(options, "calendar", undefined, "", undefined);
		if (calendar !== undefined) localeID = setTypeKeyword(localeID, "calendar", calendar, "calendar is not a well-formed calendar value");

		const collation = stringOption(options, "collation", undefined, "", undefined);
		if (collation !== undefined) localeID = setTypeKeyword(localeID, "collation", collation, "collation is not a well-formed collation value");

		const firstDayOfWeek = stringOption(options, "firstDayOfWeek", undefined, "", undefined);
		if (firstDayOfWeek !== undefined) {
			localeID = setTypeKeyword(localeID, "fw", weekdayToString(firstDayOfWeek), "firstDayOfWeek is not a well-formed firstDayOfWeek value");
		}

		const hourCycle = stringOption(options, "hourCycle", ["h11", "h12", "h23", "h24"], 'hourCycle must be "h11", "h12", "h23", or "h24"', undefined);
		if (hourCycle !== undefined) localeID = icu.localeSetKeyword(localeID, "hours", hourCycle) ?? localeID;

		const caseFirst = stringOption(options, "caseFirst", ["upper", "lower", "false"], 'caseFirst must be either "upper", "lower", or "false"', undefined);
		if (caseFirst !== undefined) localeID = icu.localeSetKeyword(localeID, "colcasefirst", caseFirst) ?? localeID;

		const numeric = booleanOption(options, "numeric");
		if (numeric !== undefined) localeID = icu.localeSetKeyword(localeID, "colnumeric", numeric ? "yes" : "no") ?? localeID;

		const numberingSystem = stringOption(options, "numberingSystem", undefined, "", undefined);
		if (numberingSystem !== undefined) {
			localeID = setTypeKeyword(localeID, "numbers", numberingSystem, "numberingSystem is not a well-formed numbering system value");
		}

		const canonical: string | undefined = icu.localeCanonicalize(localeID);
		if (canonical === undefined) throw new TypeError("failed to initialize Locale");
		this.#id = canonical;
		this.#extensions = extensions;
	}

	static {
		isLocale = (value: unknown): value is LocaleImpl => isObject(value) && #id in value;
		tagOf = (locale: LocaleImpl): string => {
			if (locale.#string === undefined) locale.#string = icu.localeToString(locale.#id, locale.#extensions) as string;
			return locale.#string;
		};
	}

	/** `Intl.Locale.prototype.maximize`. */
	maximize(): LocaleImpl {
		const locale = thisLocale(this, "maximize");
		return Reflect.construct(LocaleImpl, [icu.localeMaximize(locale.#id, locale.#extensions), undefined], Locale);
	}

	/** `Intl.Locale.prototype.minimize`. */
	minimize(): LocaleImpl {
		const locale = thisLocale(this, "minimize");
		return Reflect.construct(LocaleImpl, [icu.localeMinimize(locale.#id, locale.#extensions), undefined], Locale);
	}

	/** `Intl.Locale.prototype.toString`. */
	toString(): string | undefined {
		const tag = tagOf(thisLocale(this, "toString"));
		return tag === "" ? undefined : tag;
	}

	/** `Intl.Locale.prototype.getCalendars`. */
	getCalendars(): string[] {
		const locale = thisLocale(this, "getCalendars");
		const preferred: string | undefined = icu.localeKeyword(locale.#id, "calendar", false);
		if (preferred) return [preferred];
		const calendars: string[] | undefined = icu.localeCalendars(locale.#id);
		if (calendars === undefined) throw new TypeError("invalid locale");
		return calendars;
	}

	/** `Intl.Locale.prototype.getCollations`. */
	getCollations(): string[] {
		const locale = thisLocale(this, "getCollations");
		const preferred: string | undefined = icu.localeKeyword(locale.#id, "collation", false);
		if (preferred) return [preferred];
		const collations: string[] | undefined = icu.localeCollations(locale.#id);
		if (collations === undefined) throw new TypeError("invalid locale");
		return collations;
	}

	/** `Intl.Locale.prototype.getHourCycles`. */
	getHourCycles(): string[] {
		const locale = thisLocale(this, "getHourCycles");
		const preferred: string | undefined = icu.localeKeyword(locale.#id, "hours", false);
		if (preferred) return [preferred];
		const hourCycle: string | undefined = icu.localeHourCycle(locale.#id);
		if (hourCycle === undefined) throw new TypeError("invalid locale");
		return hourCycle === "" ? [] : [hourCycle];
	}

	/** `Intl.Locale.prototype.getNumberingSystems`. */
	getNumberingSystems(): string[] {
		const locale = thisLocale(this, "getNumberingSystems");
		const preferred: string | undefined = icu.localeKeyword(locale.#id, "numbers", false);
		if (preferred) return [preferred];
		const system: string | undefined = icu.defaultNumberingSystem(locale.#id);
		if (system === undefined) throw new TypeError("invalid locale");
		return [system];
	}

	/** `Intl.Locale.prototype.getTimeZones`: `undefined` without a region. */
	getTimeZones(): string[] | undefined {
		const locale = thisLocale(this, "getTimeZones");
		const region: string = icu.localeSubtag(locale.#id, 2);
		if (region === "") return undefined;
		const zones: string[] | undefined = icu.localeTimeZones(region);
		if (zones === undefined) throw new TypeError("invalid locale");
		return zones;
	}

	/** `Intl.Locale.prototype.getTextInfo`. */
	getTextInfo(): { direction: string } {
		const locale = thisLocale(this, "getTextInfo");
		const direction: string | undefined = icu.localeTextDirection(locale.#id);
		if (direction === undefined) throw new TypeError("invalid locale");
		return { direction };
	}

	/** `Intl.Locale.prototype.getWeekInfo`. */
	getWeekInfo(): { firstDay: number; weekend: number[] } {
		const locale = thisLocale(this, "getWeekInfo");
		const info: number[] | undefined = icu.localeWeekInfo(locale.#id);
		if (info === undefined) throw new TypeError("invalid locale");
		return { firstDay: info[0], weekend: info.slice(1) };
	}

	/** `Intl.Locale.prototype.baseName`. */
	get baseName(): string | undefined {
		const locale = thisLocale(this, "baseName");
		const baseName: string | undefined = icu.localeBaseName(locale.#id);
		return baseName === "" ? undefined : baseName;
	}

	/** `Intl.Locale.prototype.calendar`. */
	get calendar(): string | undefined {
		return icu.localeKeyword(thisLocale(this, "calendar").#id, "calendar", false);
	}

	/** `Intl.Locale.prototype.caseFirst`. */
	get caseFirst(): string | undefined {
		return icu.localeKeyword(thisLocale(this, "caseFirst").#id, "colcasefirst", false);
	}

	/** `Intl.Locale.prototype.collation`. */
	get collation(): string | undefined {
		return icu.localeKeyword(thisLocale(this, "collation").#id, "collation", false);
	}

	/** `Intl.Locale.prototype.firstDayOfWeek`. */
	get firstDayOfWeek(): string | undefined {
		return icu.localeKeyword(thisLocale(this, "firstDayOfWeek").#id, "fw", false);
	}

	/** `Intl.Locale.prototype.hourCycle`. */
	get hourCycle(): string | undefined {
		return icu.localeKeyword(thisLocale(this, "hourCycle").#id, "hours", false);
	}

	/** `Intl.Locale.prototype.numeric`. */
	get numeric(): boolean {
		return icu.localeKeyword(thisLocale(this, "numeric").#id, "colnumeric", true) === "yes";
	}

	/** `Intl.Locale.prototype.numberingSystem`. */
	get numberingSystem(): string | undefined {
		return icu.localeKeyword(thisLocale(this, "numberingSystem").#id, "numbers", false);
	}

	/** `Intl.Locale.prototype.language`. */
	get language(): string | undefined {
		const language: string = icu.localeSubtag(thisLocale(this, "language").#id, 0);
		return language === "" ? undefined : language;
	}

	/** `Intl.Locale.prototype.script`. */
	get script(): string | undefined {
		const script: string = icu.localeSubtag(thisLocale(this, "script").#id, 1);
		return script === "" ? undefined : script;
	}

	/** `Intl.Locale.prototype.region`. */
	get region(): string | undefined {
		const region: string = icu.localeSubtag(thisLocale(this, "region").#id, 2);
		return region === "" ? undefined : region;
	}

	/** `Intl.Locale.prototype.variants`: the variant subtags of the base name, lowercased. */
	get variants(): string | undefined {
		const locale = thisLocale(this, "variants");
		const baseName: string | undefined = icu.localeBaseName(locale.#id);
		if (!baseName) return undefined;
		const parts = baseName.split("-");
		let variants = "";
		for (let i = 1; i < parts.length; i++) {
			if (!isVariantSubtag(parts[i])) continue;
			if (variants !== "") variants += "-";
			variants += parts[i].toLowerCase();
		}
		return variants === "" ? undefined : variants;
	}
}

/** `Intl.Locale(tag, options)`: constructible only. */
export function Locale(tag: unknown, options?: unknown): object {
	if (new.target === undefined) throw new TypeError("calling Locale constructor without new is invalid");
	return Reflect.construct(LocaleImpl, [tag, options], new.target);
}

finishConstructor(Locale, LocaleImpl, "Locale", 1, "Intl.Locale", {});
registerLocaleTag((value) => (isLocale(value) ? tagOf(value) : undefined));
