// internal:intl/date-time-format — `Intl.DateTimeFormat` and the formats behind
// `Date.prototype.toLocaleString` / `toLocaleDateString` / `toLocaleTimeString`, ported from
// JavaScriptCore's IntlDateTimeFormat.cpp, IntlDateTimeFormatPrototype.cpp,
// IntlDateTimeFormatConstructor.cpp and DatePrototype.cpp (oven-sh/WebKit d6375c72, the
// revision Bun 1.4.4 builds). Option reading, the skeleton JSC builds, its hour-cycle rewriting
// of ICU's patterns and the part objects are here; the ICU calls (pattern generator, style
// patterns, `UDateFormat`, `UDateIntervalFormat`) are the `dtf*` natives of `internal:icu`.
// x2 has no Temporal, so every formattable value is a Number (JSC's `TemporalFieldKind::None`).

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
	legacyConstruct,
	legacyUnwrap,
	localeMatcherOption,
	numberOption,
	resolveLocale,
	stringOption,
	supportedLocalesOf,
	toNum,
	toStr,
} from "internal:intl/common";

type HourCycle = "h11" | "h12" | "h23" | "h24";
type Width = "narrow" | "short" | "long";
type Digits = "2-digit" | "numeric";
type MonthStyle = Digits | Width;
type TimeZoneName = "short" | "long" | "shortOffset" | "longOffset" | "shortGeneric" | "longGeneric";
type Style = "full" | "long" | "medium" | "short";
/** `RequiredComponent`. */
type Required = "any" | "date" | "time";
/** `Defaults`. */
type Defaults = "date" | "time" | "all";

/** `IntlDateTimeFormatImpl`: the resolved state, shared by instances made from the same cache key. */
interface Impl {
	locale: string;
	dataLocale: string;
	dataLocaleWithExtensions: string;
	/** `undefined` until needed when neither the locale nor an option chose one (JSC's null). */
	calendar: string | undefined;
	numberingSystem: string | undefined;
	/** The zone as ICU takes it (`TimeZone::toICUString`). */
	timeZone: string;
	timeZoneForResolvedOptions: string;
	hourCycle: HourCycle | undefined;
	weekday: Width | undefined;
	era: Width | undefined;
	year: Digits | undefined;
	month: MonthStyle | undefined;
	day: Digits | undefined;
	dayPeriod: Width | undefined;
	hour: Digits | undefined;
	minute: Digits | undefined;
	second: Digits | undefined;
	fractionalSecondDigits: number;
	timeZoneName: TimeZoneName | undefined;
	dateStyle: Style | undefined;
	timeStyle: Style | undefined;
	/** The `UDateFormat`. */
	format: Dynamic;
}

/** `%Date.now%` as it was when Intl loaded (JSC calls its own `dateNowImpl`). */
const dateNow = Date.now;

const UDAT_ERA_FIELD = 0;
const UDAT_YEAR_FIELD = 1;
const UFIELD_CATEGORY_DATE = 1;
const UFIELD_CATEGORY_DATE_INTERVAL_SPAN = 0x1005;

// ---------------------------------------------------------------------------------------
// Small helpers.
// ---------------------------------------------------------------------------------------

/** `isUnicodeLocaleIdentifierType`: `alphanum{3,8} ("-" alphanum{3,8})*`. */
function isUnicodeType(text: string): boolean {
	return /^[0-9A-Za-z]{3,8}(-[0-9A-Za-z]{3,8})*$/.test(text);
}

/** `mapICUCalendarKeywordToBCP47`. */
function calendarToBCP47(calendar: string): string | undefined {
	if (calendar === "gregorian") return "gregory";
	if (calendar === "ethiopic-amete-alem") return "ethioaa";
	return undefined;
}

let calendarIndex: Set<string> | undefined;

/** Whether `intlAvailableCalendarIndex()` (case-insensitive) contains `calendar`. */
function isAvailableCalendar(calendar: string): boolean {
	if (calendarIndex === undefined) {
		calendarIndex = new Set<string>();
		for (const name of icu.supportedValues("calendar") as string[]) calendarIndex.add(name);
		calendarIndex.add("islamicc");
		calendarIndex.add("ethiopic-amete-alem");
	}
	return calendarIndex.has(calendar.toLowerCase());
}

/** `TimeClip`. */
function timeClip(time: number): number {
	if (!Number.isFinite(time) || Math.abs(time) > 8.64e15) return Number.NaN;
	return Math.trunc(time) + 0;
}

function pad2(value: number): string {
	return value < 10 ? `0${value}` : `${value}`;
}

/** `ISO8601::parseUTCOffsetInMinutes`: `±HH`, `±HHMM` or `±HH:MM`, nothing else. */
function parseUTCOffsetInMinutes(text: string): number | undefined {
	const length = text.length;
	if (length < 3) return undefined;
	let sign = 1;
	const first = text.charCodeAt(0);
	if (first === 0x2d) sign = -1;
	else if (first !== 0x2b) return undefined;
	const h1 = text.charCodeAt(1);
	const h2 = text.charCodeAt(2);
	if (!(h1 >= 0x30 && h1 <= 0x32)) return undefined;
	if (!(h2 >= 0x30 && h2 <= 0x39)) return undefined;
	const hour = (h1 - 0x30) * 10 + (h2 - 0x30);
	if (hour >= 24) return undefined;
	let index = 3;
	if (index === length) return hour * 60 * sign;
	const separator = text.charCodeAt(index);
	if (separator === 0x3a) index++;
	else if (!(separator >= 0x30 && separator <= 0x35)) return undefined;
	if (length - index < 2) return undefined;
	const m1 = text.charCodeAt(index);
	const m2 = text.charCodeAt(index + 1);
	if (!(m1 >= 0x30 && m1 <= 0x35)) return undefined;
	if (!(m2 >= 0x30 && m2 <= 0x39)) return undefined;
	index += 2;
	if (index !== length) return undefined;
	return (hour * 60 + (m1 - 0x30) * 10 + (m2 - 0x30)) * sign;
}

/** `TimeZone::toICUString` of an offset zone: `GMT±HHMM`. */
function offsetForICU(minutes: number): string {
	const absolute = Math.abs(minutes);
	return `GMT${minutes < 0 ? "-" : "+"}${pad2(Math.trunc(absolute / 60))}${pad2(absolute % 60)}`;
}

/** `ISO8601::formatTimeZoneOffsetString` of whole minutes: `±HH:MM`. */
function offsetForResolvedOptions(minutes: number): string {
	const absolute = Math.abs(minutes);
	return `${minutes < 0 ? "-" : "+"}${pad2(Math.trunc(absolute / 60))}:${pad2(absolute % 60)}`;
}

/** `WTF::isUnicodeWhitespace`. */
function isUnicodeWhitespace(unit: number): boolean {
	return (
		(unit >= 0x09 && unit <= 0x0d) ||
		unit === 0x20 ||
		unit === 0x85 ||
		unit === 0xa0 ||
		unit === 0x1680 ||
		(unit >= 0x2000 && unit <= 0x200a) ||
		unit === 0x2028 ||
		unit === 0x2029 ||
		unit === 0x202f ||
		unit === 0x205f ||
		unit === 0x3000
	);
}

// ---------------------------------------------------------------------------------------
// Patterns and skeletons.
// ---------------------------------------------------------------------------------------

/** `skipLiteralText`: the index of the quote closing the literal opened at `start`. */
function skipLiteralText(text: string | string[], start: number, length: number): number {
	let index = start + 1;
	if (!(index < length)) return length - 1;
	for (; index < length; index++) {
		if (text[index] === "'") return index;
	}
	return length - 1;
}

/** `hourCycleFromSymbol`. */
function hourCycleFromSymbol(symbol: string): HourCycle | undefined {
	switch (symbol) {
		case "K":
			return "h11";
		case "h":
			return "h12";
		case "H":
			return "h23";
		case "k":
			return "h24";
	}
	return undefined;
}

/** `hourCycleFromPattern`: the cycle of the pattern's first hour field. */
function hourCycleFromPattern(pattern: string): HourCycle | undefined {
	for (let i = 0, length = pattern.length; i < length; i++) {
		const character = pattern[i];
		if (character === "'") {
			i = skipLiteralText(pattern, i, length);
			continue;
		}
		switch (character) {
			case "K":
			case "h":
			case "H":
			case "k":
				return hourCycleFromSymbol(character);
		}
	}
	return undefined;
}

function isHour12(hourCycle: HourCycle): boolean {
	return hourCycle === "h11" || hourCycle === "h12";
}

function isHourChar(character: string): boolean {
	return character === "h" || character === "H" || character === "k" || character === "K";
}

/** `replaceHourCycleInSkeleton`: every `h`, `H` and `j` outside literals becomes `h` or `H`. */
function replaceHourCycleInSkeleton(skeleton: string, hour12: boolean): string {
	const replacement = hour12 ? "h" : "H";
	const characters = skeleton.split("");
	for (let i = 0, length = characters.length; i < length; i++) {
		const character = characters[i];
		if (character === "'") {
			i = skipLiteralText(characters, i, length);
			continue;
		}
		if (character === "h" || character === "H" || character === "j") characters[i] = replacement;
	}
	return characters.join("");
}

/** `hourCharForCycle`. */
function hourCharForCycle(hourCycle: HourCycle): string {
	switch (hourCycle) {
		case "h11":
			return "K";
		case "h12":
			return "h";
		case "h23":
			return "H";
		case "h24":
			return "k";
	}
}

/**
 * `replaceHourCycleInPattern`: every hour field outside literals takes the cycle's symbol; a
 * lone 12-hour symbol switching to a 24-hour cycle is doubled.
 */
function replaceHourCycleInPattern(pattern: string, hourCycle: HourCycle): string {
	const target = hourCharForCycle(hourCycle);
	const toTwentyFour = hourCycle === "h23" || hourCycle === "h24";
	const characters = pattern.split("");
	for (let i = 0, length = characters.length; i < length; i++) {
		const character = characters[i];
		if (character === "'") {
			i = skipLiteralText(characters, i, length);
			continue;
		}
		if (!isHourChar(character)) continue;
		characters[i] = target;
		const fromTwelve = character === "h" || character === "K";
		const previousIsHour = i > 0 && isHourChar(characters[i - 1]);
		const nextIsHour = i + 1 < length && isHourChar(characters[i + 1]);
		if (toTwentyFour && fromTwelve && !previousIsHour && !nextIsHour) {
			characters.splice(i + 1, 0, target);
			length++;
			i++;
		}
	}
	return characters.join("");
}

interface Fields {
	weekday: Width | undefined;
	era: Width | undefined;
	year: Digits | undefined;
	month: MonthStyle | undefined;
	day: Digits | undefined;
	hour12: boolean | undefined;
	hourCycle: HourCycle | undefined;
	hour: Digits | undefined;
	dayPeriod: Width | undefined;
	minute: Digits | undefined;
	second: Digits | undefined;
	fractionalSecondDigits: number;
	timeZoneName: TimeZoneName | undefined;
}

function widthSymbols(width: Width | undefined, symbol: string): string {
	switch (width) {
		case "narrow":
			return symbol.repeat(5);
		case "short":
			return symbol.repeat(3);
		case "long":
			return symbol.repeat(4);
	}
	return "";
}

function digitSymbols(digits: Digits | undefined, symbol: string): string {
	switch (digits) {
		case "2-digit":
			return symbol + symbol;
		case "numeric":
			return symbol;
	}
	return "";
}

/** `buildSkeleton`, with SpiderMonkey's hour12/hourCycle handling as JSC implements it. */
function buildSkeleton(fields: Fields): string {
	let skeleton = widthSymbols(fields.weekday, "E");
	skeleton += widthSymbols(fields.era, "G");
	skeleton += digitSymbols(fields.year, "y");
	switch (fields.month) {
		case "2-digit":
			skeleton += "MM";
			break;
		case "numeric":
			skeleton += "M";
			break;
		case "narrow":
			skeleton += "MMMMM";
			break;
		case "short":
			skeleton += "MMM";
			break;
		case "long":
			skeleton += "MMMM";
			break;
	}
	skeleton += digitSymbols(fields.day, "d");
	let hourSymbol = "j";
	if (fields.hour12 === undefined) {
		if (fields.hourCycle !== undefined) hourSymbol = isHour12(fields.hourCycle) ? "h" : "H";
	} else {
		hourSymbol = fields.hour12 ? "h" : "H";
	}
	skeleton += digitSymbols(fields.hour, hourSymbol);
	// dayPeriod must follow the hour (ICU-20731).
	switch (fields.dayPeriod) {
		case "narrow":
			skeleton += "BBBBB";
			break;
		case "short":
			skeleton += "B";
			break;
		case "long":
			skeleton += "BBBB";
			break;
	}
	skeleton += digitSymbols(fields.minute, "m");
	skeleton += digitSymbols(fields.second, "s");
	skeleton += "S".repeat(fields.fractionalSecondDigits);
	switch (fields.timeZoneName) {
		case "short":
			skeleton += "z";
			break;
		case "long":
			skeleton += "zzzz";
			break;
		case "shortOffset":
			skeleton += "O";
			break;
		case "longOffset":
			skeleton += "OOOO";
			break;
		case "shortGeneric":
			skeleton += "v";
			break;
		case "longGeneric":
			skeleton += "vvvv";
			break;
	}
	return skeleton;
}

/** `setFormatsFromPattern`: the fields (and hour cycle) the final pattern actually shows. */
function setFormatsFromPattern(impl: Impl, pattern: string): void {
	const length = pattern.length;
	for (let i = 0; i < length; i++) {
		const character = pattern[i];
		if (character === "'") {
			i = skipLiteralText(pattern, i, length);
			continue;
		}
		if (!((character >= "a" && character <= "z") || (character >= "A" && character <= "Z"))) continue;
		let count = 1;
		while (i + 1 < length && pattern[i + 1] === character) {
			count++;
			i++;
		}
		switch (character) {
			case "G":
				if (count <= 3) impl.era = "short";
				else if (count === 4) impl.era = "long";
				else if (count === 5) impl.era = "narrow";
				break;
			case "y":
				if (count === 1) impl.year = "numeric";
				else if (count === 2) impl.year = "2-digit";
				break;
			case "M":
			case "L":
				if (count === 1) impl.month = "numeric";
				else if (count === 2) impl.month = "2-digit";
				else if (count === 3) impl.month = "short";
				else if (count === 4) impl.month = "long";
				else if (count === 5) impl.month = "narrow";
				break;
			case "E":
			case "e":
			case "c":
				if (count <= 3) impl.weekday = "short";
				else if (count === 4) impl.weekday = "long";
				else if (count === 5) impl.weekday = "narrow";
				break;
			case "d":
				if (count === 1) impl.day = "numeric";
				else if (count === 2) impl.day = "2-digit";
				break;
			case "b":
			case "B":
				if (count <= 3) impl.dayPeriod = "short";
				else if (count === 4) impl.dayPeriod = "long";
				else if (count === 5) impl.dayPeriod = "narrow";
				break;
			case "h":
			case "H":
			case "k":
			case "K":
				impl.hourCycle = hourCycleFromSymbol(character);
				if (count === 1) impl.hour = "numeric";
				else if (count === 2) impl.hour = "2-digit";
				break;
			case "m":
				if (count === 1) impl.minute = "numeric";
				else if (count === 2) impl.minute = "2-digit";
				break;
			case "s":
				if (count === 1) impl.second = "numeric";
				else if (count === 2) impl.second = "2-digit";
				break;
			case "z":
				if (count === 1) impl.timeZoneName = "short";
				else if (count === 4) impl.timeZoneName = "long";
				break;
			case "O":
				if (count === 1) impl.timeZoneName = "shortOffset";
				else if (count === 4) impl.timeZoneName = "longOffset";
				break;
			case "v":
			case "V":
				if (count === 1) impl.timeZoneName = "shortGeneric";
				else if (count === 4) impl.timeZoneName = "longGeneric";
				break;
			case "S":
				impl.fractionalSecondDigits = count;
				break;
		}
	}
}

// ---------------------------------------------------------------------------------------
// InitializeDateTimeFormat.
// ---------------------------------------------------------------------------------------

/** `IntlDateTimeFormat::localeData`. */
function localeData(locale: string, key: string): readonly string[] {
	switch (key) {
		case "ca": {
			const out: string[] = [];
			for (const calendar of icu.dtfCalendars(locale) as string[]) {
				// "islamicc" stays accepted for backward compatibility.
				if (calendar === "islamic-civil") out.push("islamicc");
				const mapped = calendarToBCP47(calendar);
				if (mapped !== undefined) {
					out.push(calendar, mapped);
				} else if (isUnicodeType(calendar)) {
					out.push(calendar);
				}
			}
			return out;
		}
		case "hc":
			// A null default: the pattern then uses the locale's own cycle ('j').
			return [null as unknown as string, "h11", "h12", "h23", "h24"];
		default:
			return icu.numberingSystemsForLocale(locale) as string[];
	}
}

/** `UDateFormatStyle` of a style option (`UDAT_NONE` when absent). */
function udatStyle(style: Style | undefined): number {
	switch (style) {
		case "full":
			return 0;
		case "long":
			return 1;
		case "medium":
			return 2;
		case "short":
			return 3;
	}
	return -1;
}

function initFailure(): TypeError {
	return new TypeError("failed to initialize DateTimeFormat");
}

/** `IntlCache`'s four most recent impls for option-less constructions, newest last. */
const implCache: [string, Impl][] = [];
const IMPL_CACHE_CAPACITY = 4;

/** `initializeDateTimeFormat`. */
function initialize(locales: unknown, originalOptions: unknown, required: Required, defaults: Defaults): Impl {
	let cacheKey: string | undefined;
	if (originalOptions === undefined && (locales === undefined || typeof locales === "string")) {
		cacheKey = `${required}\u0000${defaults}\u0000${icu.defaultTimeZone()}\u0000${locales === undefined ? "\u0001" : `=${locales}`}`;
		for (let i = 0; i < implCache.length; i++) {
			if (implCache[i][0] === cacheKey) {
				const entry = implCache[i];
				implCache.splice(i, 1);
				implCache.push(entry);
				return entry[1];
			}
		}
	}

	const requestedLocales = canonicalizeLocaleList(locales);
	const options = coerceOptionsToObject(originalOptions);
	const localeOptions: ExtensionOptions = {};

	const localeMatcher = localeMatcherOption(options);

	const calendarOption = stringOption(options, "calendar", undefined, "", undefined);
	if (calendarOption !== undefined) {
		if (!isUnicodeType(calendarOption)) throw new RangeError("calendar is not a well-formed calendar value");
		localeOptions.ca = calendarOption.toLowerCase();
	}

	const numberingSystemOption = stringOption(options, "numberingSystem", undefined, "", undefined);
	if (numberingSystemOption !== undefined) {
		if (!isUnicodeType(numberingSystemOption)) {
			throw new RangeError("numberingSystem is not a well-formed numbering system value");
		}
		localeOptions.nu = numberingSystemOption;
	}

	const hour12 = booleanOption(options, "hour12");
	const hourCycleOption = stringOption<HourCycle, undefined>(
		options,
		"hourCycle",
		["h11", "h12", "h23", "h24"],
		'hourCycle must be "h11", "h12", "h23", or "h24"',
		undefined,
	);
	if (hour12 === undefined) {
		if (hourCycleOption !== undefined) localeOptions.hc = hourCycleOption;
	} else {
		// hour12 wins over hourCycle: a null request drops any `hc` the locale carries.
		localeOptions.hc = null;
	}

	const resolved = resolveLocale(Available.General, requestedLocales, localeMatcher, localeOptions, ["ca", "hc", "nu"], localeData);
	if (resolved.locale === "") throw new TypeError("failed to initialize DateTimeFormat due to invalid locale");

	let calendar: string | undefined;
	const resolvedCalendar = resolved.extensions.ca;
	if (resolvedCalendar !== undefined && resolvedCalendar !== null) {
		calendar = calendarToBCP47(resolvedCalendar) ?? resolvedCalendar;
		if (calendar === "islamicc") calendar = "islamic-civil";
		if (calendar === "islamic") calendar = "islamic-tbla";
		if (!isAvailableCalendar(calendar)) calendar = icu.defaultCalendar(resolved.dataLocale) as string;
	}

	const resolvedHourCycle = resolved.extensions.hc;
	const hourCycle: HourCycle | undefined =
		resolvedHourCycle === "h11" || resolvedHourCycle === "h12" || resolvedHourCycle === "h23" || resolvedHourCycle === "h24"
			? resolvedHourCycle
			: undefined;
	const resolvedNumberingSystem = resolved.extensions.nu;
	const numberingSystem = resolvedNumberingSystem === undefined || resolvedNumberingSystem === null ? undefined : resolvedNumberingSystem;
	const dataLocale = resolved.dataLocale;

	let dataLocaleWithExtensions = dataLocale;
	if (calendar !== undefined || numberingSystem !== undefined) {
		dataLocaleWithExtensions += "-u";
		if (calendar !== undefined) dataLocaleWithExtensions += `-ca-${calendar}`;
		if (numberingSystem !== undefined) dataLocaleWithExtensions += `-nu-${numberingSystem}`;
	}

	const tzValue = options === undefined ? undefined : options.timeZone;
	let timeZone: string;
	let timeZoneForResolvedOptions: string;
	if (tzValue !== undefined) {
		const original = toStr(tzValue);
		const minutes = parseUTCOffsetInMinutes(original);
		if (minutes !== undefined) {
			timeZone = offsetForICU(minutes);
			timeZoneForResolvedOptions = offsetForResolvedOptions(minutes);
		} else {
			const named: string[] | undefined = icu.resolveTimeZone(original);
			if (named === undefined) throw new RangeError(`invalid time zone: ${original}`);
			timeZone = named[0];
			timeZoneForResolvedOptions = named[0];
		}
	} else {
		timeZone = icu.defaultTimeZone();
		timeZoneForResolvedOptions = timeZone;
	}

	const fields: Fields = {
		weekday: stringOption<Width, undefined>(options, "weekday", ["narrow", "short", "long"], 'weekday must be "narrow", "short", or "long"', undefined),
		era: stringOption<Width, undefined>(options, "era", ["narrow", "short", "long"], 'era must be "narrow", "short", or "long"', undefined),
		year: stringOption<Digits, undefined>(options, "year", ["2-digit", "numeric"], 'year must be "2-digit" or "numeric"', undefined),
		month: stringOption<MonthStyle, undefined>(
			options,
			"month",
			["2-digit", "numeric", "narrow", "short", "long"],
			'month must be "2-digit", "numeric", "narrow", "short", or "long"',
			undefined,
		),
		day: stringOption<Digits, undefined>(options, "day", ["2-digit", "numeric"], 'day must be "2-digit" or "numeric"', undefined),
		hour12,
		hourCycle,
		hour: undefined,
		dayPeriod: undefined,
		minute: undefined,
		second: undefined,
		fractionalSecondDigits: 0,
		timeZoneName: undefined,
	};
	fields.dayPeriod = stringOption<Width, undefined>(
		options,
		"dayPeriod",
		["narrow", "short", "long"],
		'dayPeriod must be "narrow", "short", or "long"',
		undefined,
	);
	fields.hour = stringOption<Digits, undefined>(options, "hour", ["2-digit", "numeric"], 'hour must be "2-digit" or "numeric"', undefined);
	fields.minute = stringOption<Digits, undefined>(options, "minute", ["2-digit", "numeric"], 'minute must be "2-digit" or "numeric"', undefined);
	fields.second = stringOption<Digits, undefined>(options, "second", ["2-digit", "numeric"], 'second must be "2-digit" or "numeric"', undefined);
	fields.fractionalSecondDigits = numberOption(options, "fractionalSecondDigits", 1, 3, 0);
	fields.timeZoneName = stringOption<TimeZoneName, undefined>(
		options,
		"timeZoneName",
		["short", "long", "shortOffset", "longOffset", "shortGeneric", "longGeneric"],
		'timeZoneName must be "short", "long", "shortOffset", "longOffset", "shortGeneric", or "longGeneric"',
		undefined,
	);
	stringOption(options, "formatMatcher", ["basic", "best fit"], 'formatMatcher must be either "basic" or "best fit"', "best fit");

	const dateStyle = stringOption<Style, undefined>(
		options,
		"dateStyle",
		["full", "long", "medium", "short"],
		'dateStyle must be "full", "long", "medium", or "short"',
		undefined,
	);
	const timeStyle = stringOption<Style, undefined>(
		options,
		"timeStyle",
		["full", "long", "medium", "short"],
		'timeStyle must be "full", "long", "medium", or "short"',
		undefined,
	);

	let pattern: string | undefined;
	if (dateStyle !== undefined || timeStyle !== undefined) {
		if (
			fields.weekday !== undefined ||
			fields.era !== undefined ||
			fields.year !== undefined ||
			fields.month !== undefined ||
			fields.day !== undefined ||
			fields.dayPeriod !== undefined ||
			fields.hour !== undefined ||
			fields.minute !== undefined ||
			fields.second !== undefined ||
			fields.fractionalSecondDigits !== 0 ||
			fields.timeZoneName !== undefined
		) {
			throw new TypeError("dateStyle and timeStyle may not be used with other DateTimeFormat options");
		}
		if (required === "date" && timeStyle !== undefined) {
			throw new TypeError("timeStyle is specified while formatting date is requested");
		}
		if (required === "time" && dateStyle !== undefined) {
			throw new TypeError("dateStyle is specified while formatting time is requested");
		}
		pattern = icu.dtfStylePattern(udatStyle(timeStyle), udatStyle(dateStyle), dataLocaleWithExtensions, timeZone);
		if (pattern === undefined) throw initFailure();
		// A time style whose cycle disagrees with hour12/hourCycle is regenerated from its
		// skeleton with the requested cycle, so ICU drops or adds the day period.
		if (timeStyle !== undefined && (hourCycle !== undefined || hour12 !== undefined)) {
			const specifiedHour12 = hour12 !== undefined ? hour12 : hourCycle !== undefined && isHour12(hourCycle);
			const extracted = hourCycleFromPattern(pattern);
			if (extracted !== undefined && isHour12(extracted) !== specifiedHour12) {
				const skeleton: string | undefined = icu.dtfSkeleton(pattern);
				if (skeleton === undefined) throw initFailure();
				pattern = icu.dtfBestPattern(dataLocaleWithExtensions, replaceHourCycleInSkeleton(skeleton, specifiedHour12));
				if (pattern === undefined) throw initFailure();
			}
		}
	} else {
		let needDefaults = true;
		if (
			(required === "date" || required === "any") &&
			(fields.weekday !== undefined || fields.year !== undefined || fields.month !== undefined || fields.day !== undefined)
		) {
			needDefaults = false;
		}
		if (
			(required === "time" || required === "any") &&
			(fields.dayPeriod !== undefined ||
				fields.hour !== undefined ||
				fields.minute !== undefined ||
				fields.second !== undefined ||
				fields.fractionalSecondDigits !== 0)
		) {
			needDefaults = false;
		}
		if (needDefaults && (defaults === "date" || defaults === "all")) {
			fields.year = "numeric";
			fields.month = "numeric";
			fields.day = "numeric";
		}
		if (needDefaults && (defaults === "time" || defaults === "all")) {
			fields.hour = "numeric";
			fields.minute = "numeric";
			fields.second = "numeric";
		}
		pattern = icu.dtfBestPattern(dataLocaleWithExtensions, buildSkeleton(fields));
		if (pattern === undefined) throw initFailure();
	}

	if (hourCycle !== undefined) pattern = replaceHourCycleInPattern(pattern, hourCycle);

	const impl: Impl = {
		locale: resolved.locale,
		dataLocale,
		dataLocaleWithExtensions,
		calendar,
		numberingSystem,
		timeZone,
		timeZoneForResolvedOptions,
		hourCycle: undefined,
		weekday: undefined,
		era: undefined,
		year: undefined,
		month: undefined,
		day: undefined,
		dayPeriod: undefined,
		hour: undefined,
		minute: undefined,
		second: undefined,
		fractionalSecondDigits: 0,
		timeZoneName: undefined,
		dateStyle,
		timeStyle,
		format: undefined,
	};
	setFormatsFromPattern(impl, pattern);

	impl.format = icu.dtfOpen(dataLocaleWithExtensions, timeZone, pattern);
	if (impl.format === undefined) throw initFailure();

	if (cacheKey !== undefined) {
		if (implCache.length >= IMPL_CACHE_CAPACITY) implCache.shift();
		implCache.push([cacheKey, impl]);
	}
	return impl;
}

// ---------------------------------------------------------------------------------------
// Formatting.
// ---------------------------------------------------------------------------------------

/** The era text JSC substitutes where ICU cannot name the era (rdar://182953351). */
interface EraOverride {
	text: string;
	needsYearFlip: boolean;
}

/** `proposalEraOverrideString`. */
function eraOverrideFor(calendar: string | undefined, epochMs: number): EraOverride | undefined {
	if (calendar === "islamic-civil" || calendar === "islamic-umalqura") {
		return epochMs < -42521558822000 ? { text: "Before Hijra", needsYearFlip: true } : undefined;
	}
	if (calendar === "islamic-tbla") {
		return epochMs < -42521645222000 ? { text: "Before Hijra", needsYearFlip: true } : undefined;
	}
	if (calendar === "coptic") {
		return epochMs < -53184182822000 ? { text: "Anno Martyrum", needsYearFlip: false } : undefined;
	}
	return undefined;
}

/** `flippedEraOverrideYear`: `1 - year` of the formatter's calendar, two digits when asked. */
function flippedEraOverrideYear(format: Dynamic, value: number, yearIsTwoDigit: boolean): string | undefined {
	const year: number | undefined = icu.dtfCalendarYear(format, value);
	if (year === undefined) return undefined;
	const flipped = 1 - year;
	if (!yearIsTwoDigit) return `${flipped}`;
	return pad2((((flipped % 100) + 100) % 100) | 0);
}

/** `formatWithEraOverride`. */
function formatWithEraOverride(format: Dynamic, value: number, override: EraOverride, yearIsTwoDigit: boolean): string {
	const result: Dynamic[] | undefined = icu.dtfFormatToParts(format, value);
	if (result === undefined) throw new TypeError("failed to format date value");
	const text: string = result[0];
	let eraBegin = -1;
	let eraEnd = -1;
	let yearBegin = -1;
	let yearEnd = -1;
	for (let k = 1; k < result.length; k += 3) {
		const field: number = result[k];
		if (field === UDAT_ERA_FIELD) {
			eraBegin = result[k + 1];
			eraEnd = result[k + 2];
		} else if (override.needsYearFlip && field === UDAT_YEAR_FIELD) {
			yearBegin = result[k + 1];
			yearEnd = result[k + 2];
		}
	}
	if (eraBegin < 0) {
		const separator = text.length === 0 || !isUnicodeWhitespace(text.charCodeAt(text.length - 1)) ? " " : "";
		return `${text}${separator}${override.text}`;
	}
	let yearReplacement: string | undefined;
	if (yearBegin >= 0) yearReplacement = flippedEraOverrideYear(format, value, yearIsTwoDigit);
	const spans: [number, number, string][] = [
		[eraBegin, eraEnd, override.text],
		yearReplacement === undefined ? [-1, -1, ""] : [yearBegin, yearEnd, yearReplacement],
	];
	if (spans[1][0] >= 0 && spans[1][0] < spans[0][0]) spans.reverse();
	let out = "";
	let cursor = 0;
	for (const [begin, end, replacement] of spans) {
		if (begin < 0) continue;
		out += text.slice(cursor, begin) + replacement;
		cursor = end;
	}
	return out + text.slice(cursor);
}

/** `IntlDateTimeFormat::format(double)`. */
function formatTime(impl: Impl, value: number): string {
	if (!Number.isFinite(value)) throw new RangeError("date value is not finite in DateTimeFormat format()");
	const override = impl.era !== undefined ? eraOverrideFor(impl.calendar, value) : undefined;
	if (override !== undefined) return formatWithEraOverride(impl.format, value, override, impl.year === "2-digit");
	const text: string | undefined = icu.dtfFormat(impl.format, value);
	if (text === undefined) throw new TypeError("failed to format date value");
	return text;
}

/** `handleDateTimeValue` for non-Temporal values: `undefined` is now, else `TimeClip(ToNumber(x))`. */
function dateTimeValue(x: unknown): number {
	if (x === undefined) return dateNow();
	return timeClip(toNum(x));
}

/** `partTypeString`. */
function partType(field: number): string {
	switch (field) {
		case 0:
			return "era";
		case 1:
		case 20:
			return "year";
		case 30:
			return "yearName";
		case 2:
		case 26:
			return "month";
		case 3:
			return "day";
		case 4:
		case 5:
		case 15:
		case 16:
			return "hour";
		case 6:
			return "minute";
		case 7:
			return "second";
		case 8:
			return "fractionalSecond";
		case 9:
		case 19:
		case 25:
			return "weekday";
		case 14:
		case 35:
		case 36:
			return "dayPeriod";
		case 17:
		case 23:
		case 24:
		case 29:
		case 31:
		case 32:
		case 33:
			return "timeZoneName";
		case 34:
			return "relatedYear";
	}
	return "unknown";
}

/** `createIntlPartObject` / `createIntlPartObjectWithSource`. */
function part(type: string, value: string, source: string | undefined): object {
	return source === undefined ? { type, value } : { type, value, source };
}

/** `buildFormattedDateTimeParts`. */
function formatTimeToParts(
	format: Dynamic,
	value: number,
	source: string | undefined,
	override: EraOverride | undefined,
	yearIsTwoDigit: boolean,
): object[] {
	if (!Number.isFinite(value)) throw new RangeError("date value is not finite in DateTimeFormat formatToParts()");
	const result: Dynamic[] | undefined = icu.dtfFormatToParts(format, value);
	if (result === undefined) throw new TypeError("failed to format date value");
	const text: string = result[0];
	const parts: object[] = [];
	const length = text.length;
	let previousEnd = 0;
	let next = 1;
	let sawEra = false;
	while (previousEnd < length) {
		let field = -1;
		let begin = length;
		let end = length;
		if (next < result.length) {
			field = result[next];
			begin = result[next + 1];
			end = result[next + 2];
			next += 3;
		}
		if (previousEnd < begin) parts.push(part("literal", text.slice(previousEnd, begin), source));
		previousEnd = end;
		if (field >= 0) {
			let fieldText: string;
			if (override !== undefined && field === UDAT_ERA_FIELD) {
				fieldText = override.text;
				sawEra = true;
			} else if (override !== undefined && override.needsYearFlip && field === UDAT_YEAR_FIELD) {
				fieldText = flippedEraOverrideYear(format, value, yearIsTwoDigit) ?? text.slice(begin, end);
			} else {
				fieldText = text.slice(begin, end);
			}
			parts.push(part(partType(field), fieldText, source));
		}
	}
	if (override !== undefined && !sawEra) {
		if (length === 0 || !isUnicodeWhitespace(text.charCodeAt(length - 1))) parts.push(part("literal", " ", source));
		parts.push(part("era", override.text, source));
	}
	return parts;
}

/** `buildFormattedDateIntervalParts` over `dtfFormatRange`'s positions. */
function formatIntervalToParts(result: Dynamic[]): object[] {
	const text: string = result[0];
	const parts: object[] = [];
	let startBegin = -1;
	let startEnd = -1;
	let endBegin = -1;
	let endEnd = -1;
	const sourceOf = (index: number): string => {
		if (startBegin <= index && index < startEnd) return "startRange";
		if (endBegin <= index && index < endEnd) return "endRange";
		return "shared";
	};
	const push = (type: string, begin: number, length: number): void => {
		parts.push({ type, value: text.slice(begin, begin + length), source: sourceOf(begin) });
	};
	let previousEnd = 0;
	for (let k = 2; k < result.length; k += 4) {
		const category: number = result[k];
		const field: number = result[k + 1];
		const begin: number = result[k + 2];
		const end: number = result[k + 3];
		if (category !== UFIELD_CATEGORY_DATE && category !== UFIELD_CATEGORY_DATE_INTERVAL_SPAN) continue;
		if (category === UFIELD_CATEGORY_DATE && field < 0) continue;
		if (previousEnd < begin) {
			push("literal", previousEnd, begin - previousEnd);
			previousEnd = begin;
		}
		if (category === UFIELD_CATEGORY_DATE_INTERVAL_SPAN) {
			if (field === 0) {
				startBegin = begin;
				startEnd = end;
			} else {
				endBegin = begin;
				endEnd = end;
			}
			continue;
		}
		push(partType(field), begin, end - begin);
		previousEnd = end;
	}
	if (previousEnd < text.length) push("literal", previousEnd, text.length - previousEnd);
	return parts;
}

// ---------------------------------------------------------------------------------------
// The class.
// ---------------------------------------------------------------------------------------

const formatMessage = "Intl.DateTimeFormat.prototype.format called on value that's not a DateTimeFormat";

/** The internal class whose instances `Intl.DateTimeFormat` creates. */
class DateTimeFormatImpl {
	#impl: Impl;
	#boundFormat: ((date?: unknown) => string) | undefined;
	/** The `UDateIntervalFormat`, opened on first `formatRange`. */
	#intervalFormat: Dynamic;

	constructor(locales: unknown, options: unknown) {
		this.#impl = initialize(locales, options, "any", "date");
	}

	/** Brand check. */
	static is(value: unknown): value is DateTimeFormatImpl {
		return isObject(value) && #impl in value;
	}

	get format(): (date?: unknown) => string {
		const dtf = legacyUnwrap(this, DateTimeFormat, DateTimeFormatImpl.is);
		if (dtf === undefined) throw new TypeError(formatMessage);
		if (dtf.#boundFormat === undefined) {
			const impl = dtf.#impl;
			const bound = (date?: unknown): string => formatTime(impl, dateTimeValue(date));
			Object.defineProperty(bound, "name", { value: "", writable: false, enumerable: false, configurable: true });
			dtf.#boundFormat = bound;
		}
		return dtf.#boundFormat;
	}

	formatRange(startDate: unknown, endDate: unknown): string {
		const dtf = checkedReceiver(this, "formatRange");
		const result = dtf.#range(startDate, endDate);
		if (result[1]) return formatTime(dtf.#impl, result[2]);
		return result[0];
	}

	formatRangeToParts(startDate: unknown, endDate: unknown): object[] {
		const dtf = checkedReceiver(this, "formatRangeToParts");
		const result = dtf.#range(startDate, endDate);
		if (result[1]) return formatTimeToParts(dtf.#impl.format, result[2], "shared", undefined, false);
		return formatIntervalToParts(result[3]);
	}

	formatToParts(date?: unknown): object[] {
		const dtf = checkedReceiver(this, "formatToParts");
		const value = dateTimeValue(date);
		const impl = dtf.#impl;
		const override = impl.era !== undefined ? eraOverrideFor(impl.calendar, value) : undefined;
		return formatTimeToParts(impl.format, value, undefined, override, impl.year === "2-digit");
	}

	resolvedOptions(): object {
		const dtf = legacyUnwrap(this, DateTimeFormat, DateTimeFormatImpl.is);
		if (dtf === undefined) {
			throw new TypeError("Intl.DateTimeFormat.prototype.resolvedOptions called on value that's not a DateTimeFormat");
		}
		const impl = dtf.#impl;
		if (impl.calendar === undefined) impl.calendar = icu.defaultCalendar(impl.dataLocale) as string;
		if (impl.numberingSystem === undefined) impl.numberingSystem = icu.defaultNumberingSystem(impl.dataLocale) as string;
		const options: Dynamic = {};
		options.locale = impl.locale;
		options.calendar = impl.calendar;
		options.numberingSystem = impl.numberingSystem;
		options.timeZone = impl.timeZoneForResolvedOptions;
		if (impl.hourCycle !== undefined) {
			options.hourCycle = impl.hourCycle;
			options.hour12 = isHour12(impl.hourCycle);
		}
		if (impl.dateStyle === undefined && impl.timeStyle === undefined) {
			if (impl.weekday !== undefined) options.weekday = impl.weekday;
			if (impl.era !== undefined) options.era = impl.era;
			if (impl.year !== undefined) options.year = impl.year;
			if (impl.month !== undefined) options.month = impl.month;
			if (impl.day !== undefined) options.day = impl.day;
			if (impl.dayPeriod !== undefined) options.dayPeriod = impl.dayPeriod;
			if (impl.hour !== undefined) options.hour = impl.hour;
			if (impl.minute !== undefined) options.minute = impl.minute;
			if (impl.second !== undefined) options.second = impl.second;
			if (impl.fractionalSecondDigits !== 0) options.fractionalSecondDigits = impl.fractionalSecondDigits;
			if (impl.timeZoneName !== undefined) options.timeZoneName = impl.timeZoneName;
		} else {
			if (impl.dateStyle !== undefined) options.dateStyle = impl.dateStyle;
			if (impl.timeStyle !== undefined) options.timeStyle = impl.timeStyle;
		}
		return options;
	}

	/**
	 * The shared steps of `formatRange` / `formatRangeToParts` (`partitionDateTimeRangePattern`
	 * and `prepareDateRange`): `[text, practicallyEqual, start, ICU result]`.
	 */
	#range(startDate: unknown, endDate: unknown): [string, boolean, number, Dynamic[]] {
		if (startDate === undefined || endDate === undefined) throw new TypeError("startDate or endDate is undefined");
		// ToNumber both (in order), then HandleDateTimeValue's TimeClip.
		const start = timeClip(toNum(startDate));
		const end = timeClip(toNum(endDate));
		if (Number.isNaN(start) || Number.isNaN(end)) throw new RangeError("Passed date is out of range");
		const impl = this.#impl;
		if (this.#intervalFormat === undefined) {
			// The pattern carries the hour cycle but the interval formatter does not follow it:
			// the locale passes it as `-hc-`.
			let locale = impl.dataLocale;
			if (impl.calendar !== undefined || impl.numberingSystem !== undefined || impl.hourCycle !== undefined) {
				locale += "-u";
				if (impl.calendar !== undefined) locale += `-ca-${impl.calendar}`;
				if (impl.numberingSystem !== undefined) locale += `-nu-${impl.numberingSystem}`;
				if (impl.hourCycle !== undefined) locale += `-hc-${impl.hourCycle}`;
			}
			const interval = icu.dtfIntervalOpen(impl.format, locale, impl.timeZone);
			if (interval === undefined) throw new TypeError("failed to initialize DateIntervalFormat");
			this.#intervalFormat = interval;
		}
		const result: Dynamic[] | undefined = icu.dtfFormatRange(this.#intervalFormat, impl.format, start, end);
		if (result === undefined) throw new TypeError("Failed to format date interval");
		return [result[0], result[1], start, result];
	}
}

/** The receiver of `formatToParts` / `formatRange*`: a DateTimeFormat itself (no legacy unwrapping). */
function checkedReceiver(value: unknown, method: string): DateTimeFormatImpl {
	if (!DateTimeFormatImpl.is(value)) {
		throw new TypeError(`Intl.DateTimeFormat.prototype.${method} called on value that's not a DateTimeFormat`);
	}
	return value;
}

/** `Intl.DateTimeFormat(locales, options)`: legacy-callable without `new`. */
export function DateTimeFormat(this: unknown, locales?: unknown, options?: unknown): unknown {
	if (new.target === undefined) return legacyConstruct(this, DateTimeFormat, new DateTimeFormatImpl(locales, options));
	return Reflect.construct(DateTimeFormatImpl, [locales, options], new.target);
}

finishConstructor(DateTimeFormat, DateTimeFormatImpl, "DateTimeFormat", 0, "Intl.DateTimeFormat", {
	supportedLocalesOf: supportedLocalesOf(Available.General),
});

// ---------------------------------------------------------------------------------------
// Date.prototype.toLocale{,Date,Time}String (DatePrototype.cpp).
// ---------------------------------------------------------------------------------------

/** The global object's default formats (`m_defaultDateTimeFormat` …): made once, kept. */
let defaultDateTimeFormat: Impl | undefined;
let defaultDateFormat: Impl | undefined;
let defaultTimeFormat: Impl | undefined;

/** `Date.prototype.toLocaleString` of the (non-NaN) time value `time`. */
export function toLocaleString(time: number, locales: unknown, options: unknown): string {
	let impl: Impl;
	if (locales === undefined && options === undefined) {
		defaultDateTimeFormat ??= initialize(undefined, undefined, "any", "all");
		impl = defaultDateTimeFormat;
	} else {
		impl = initialize(locales, options, "any", "all");
	}
	return formatTime(impl, time);
}

/** `Date.prototype.toLocaleDateString` of the (non-NaN) time value `time`. */
export function toLocaleDateString(time: number, locales: unknown, options: unknown): string {
	let impl: Impl;
	if (locales === undefined && options === undefined) {
		defaultDateFormat ??= initialize(undefined, undefined, "date", "date");
		impl = defaultDateFormat;
	} else {
		impl = initialize(locales, options, "date", "date");
	}
	return formatTime(impl, time);
}

/** `Date.prototype.toLocaleTimeString` of the (non-NaN) time value `time`. */
export function toLocaleTimeString(time: number, locales: unknown, options: unknown): string {
	let impl: Impl;
	if (locales === undefined && options === undefined) {
		defaultTimeFormat ??= initialize(undefined, undefined, "time", "time");
		impl = defaultTimeFormat;
	} else {
		impl = initialize(locales, options, "time", "time");
	}
	return formatTime(impl, time);
}
