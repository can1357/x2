// internal:intl/display-names — `Intl.DisplayNames`, ported from JavaScriptCore's
// IntlDisplayNames.cpp, IntlDisplayNamesConstructor.cpp and IntlDisplayNamesPrototype.cpp
// (oven-sh/WebKit d6375c72, the revision Bun 1.4.4 builds). The ICU work is in
// crates/vm/src/js_runtime/intl/display_names.rs.

import * as icu from "internal:icu";
import {
	Available,
	canonicalizeLocaleList,
	type Dynamic,
	finishConstructor,
	getOptionsObject,
	isObject,
	localeMatcherOption,
	resolvedObject,
	resolveLocale,
	stringOption,
	supportedLocalesOf,
	toStr,
} from "internal:intl/common";
import { SafeMapOf } from "internal:primordials";

type Style = "narrow" | "short" | "long";
type Type = "language" | "region" | "script" | "currency" | "calendar" | "dateTimeField";

/** The `UDATPG_*_FIELD` of each `dateTimeField` code (`isValidDateTimeFieldCode`); a Map so user codes never reach `Object.prototype`. */
const dateTimeFields = SafeMapOf<string, number>([
	["era", 0],
	["year", 1],
	["quarter", 2],
	["month", 3],
	["weekOfYear", 4],
	["weekday", 6],
	["day", 9],
	["dayPeriod", 10],
	["hour", 11],
	["minute", 12],
	["second", 13],
	["timeZoneName", 15],
]);

/** The `displayNamesCanonicalCode`/`displayNamesOf` kind of each `ULocaleDisplayNames` type, with JSC's message for a malformed code. */
const displayNameKinds: Record<"language" | "region" | "script" | "calendar", [number, string]> = {
	language: [0, "argument is not a language id"],
	region: [1, "argument is not a region subtag"],
	script: [2, "argument is not a script subtag"],
	calendar: [3, "argument is not a calendar code"],
};

/** `Intl.DisplayNames`'s brand check, set by the class's static block. */
let isDisplayNames: (value: unknown) => value is DisplayNamesImpl;

/** The receiver as a DisplayNames, or JSC's TypeError for `Intl.DisplayNames.prototype.<name>`. */
function thisDisplayNames(value: unknown, name: string): DisplayNamesImpl {
	if (!isDisplayNames(value)) throw new TypeError(`Intl.DisplayNames.prototype.${name} called on value that's not a DisplayNames`);
	return value;
}

/** The instances of `Intl.DisplayNames`. */
class DisplayNamesImpl {
	#locale: string;
	#style: Style;
	#type: Type;
	#fallback: "code" | "none";
	#languageDisplay: "dialect" | "standard";
	/** The `ULocaleDisplayNames`. */
	#displayNames: unknown;

	/** `IntlDisplayNames::initializeDisplayNames`. */
	constructor(locales: unknown, optionsValue: unknown) {
		const requestedLocales = canonicalizeLocaleList(locales);
		const options = getOptionsObject(optionsValue);
		const localeMatcher = localeMatcherOption(options);
		const resolved = resolveLocale(Available.General, requestedLocales, localeMatcher, {}, [], () => []);
		const locale = resolved.locale;
		if (locale === "") throw new TypeError("failed to initialize DisplayNames due to invalid locale");

		const style = stringOption(options, "style", ["narrow", "short", "long"] as const, 'style must be either "narrow", "short", or "long"', "long");
		const type = stringOption(
			options,
			"type",
			["language", "region", "script", "currency", "calendar", "dateTimeField"] as const,
			'type must be either "language", "region", "script", "currency", "calendar", or "dateTimeField"',
			undefined,
		);
		if (type === undefined) throw new TypeError("type must not be undefined");
		const fallback = stringOption(options, "fallback", ["code", "none"] as const, 'fallback must be either "code" or "none"', "code");
		const languageDisplay = stringOption(
			options,
			"languageDisplay",
			["dialect", "standard"] as const,
			'languageDisplay must be either "dialect" or "standard"',
			"dialect",
		);

		const displayNames: unknown = icu.displayNamesOpen(locale, type === "language" && languageDisplay === "standard", style === "long");
		if (displayNames === undefined) throw new TypeError("failed to initialize DisplayNames");
		this.#locale = locale;
		this.#style = style;
		this.#type = type;
		this.#fallback = fallback;
		this.#languageDisplay = languageDisplay;
		this.#displayNames = displayNames;
	}

	static {
		isDisplayNames = (value: unknown): value is DisplayNamesImpl => isObject(value) && #locale in value;
	}

	/** `Intl.DisplayNames.prototype.of`. */
	of(codeValue: unknown): string | undefined {
		const self = thisDisplayNames(this, "of");
		const code = toStr(codeValue);
		const none = self.#fallback === "none";
		const style = self.#style;
		switch (self.#type) {
			case "currency": {
				let wellFormed = code.length === 3;
				for (let i = 0; wellFormed && i < 3; i++) {
					const c = code.charCodeAt(i) | 0x20;
					wellFormed = c >= 0x61 && c <= 0x7a;
				}
				if (!wellFormed) throw new RangeError("argument is not a well-formed currency code");
				const upper = code.toUpperCase();
				// UCURR_LONG_NAME, UCURR_SYMBOL_NAME, UCURR_NARROW_SYMBOL_NAME.
				const name: string | null | undefined = icu.displayNamesCurrency(self.#locale, upper, style === "long" ? 1 : style === "short" ? 0 : 2);
				if (name === undefined) throw new TypeError("Failed to query a display name.");
				if (name === null) return none ? undefined : upper;
				return name;
			}
			case "dateTimeField": {
				const field = dateTimeFields.get(code);
				if (field === undefined) throw new RangeError("argument is not a dateTimeField code");
				// UDATPG_WIDE, UDATPG_ABBREVIATED, UDATPG_NARROW.
				const name: string | undefined = icu.displayNamesDateTimeField(self.#locale, field, style === "long" ? 0 : style === "short" ? 1 : 2);
				if (name === undefined) return none ? undefined : code;
				return name;
			}
			default: {
				const [kind, message] = displayNameKinds[self.#type];
				const canonical: string | false = icu.displayNamesCanonicalCode(kind, code);
				if (canonical === false) throw new RangeError(message);
				const name: string | null | undefined = icu.displayNamesOf(self.#displayNames, kind, canonical);
				if (name === null) return none ? undefined : canonical;
				if (name === undefined) throw new TypeError("Failed to query a display name.");
				return name;
			}
		}
	}

	/** `Intl.DisplayNames.prototype.resolvedOptions`. */
	resolvedOptions(): Dynamic {
		const self = thisDisplayNames(this, "resolvedOptions");
		return resolvedObject([
			["locale", self.#locale],
			["style", self.#style],
			["type", self.#type],
			["fallback", self.#fallback],
			["languageDisplay", self.#type === "language" ? self.#languageDisplay : undefined],
		]);
	}
}

/** `Intl.DisplayNames(locales, options)`: constructible only. */
export function DisplayNames(locales: unknown, options: unknown): object {
	if (new.target === undefined) throw new TypeError("calling DisplayNames constructor without new is invalid");
	return Reflect.construct(DisplayNamesImpl, [locales, options], new.target);
}

finishConstructor(DisplayNames, DisplayNamesImpl, "DisplayNames", 2, "Intl.DisplayNames", {
	supportedLocalesOf: supportedLocalesOf(Available.General),
});
