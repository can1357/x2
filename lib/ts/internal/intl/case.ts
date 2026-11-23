// internal:intl/case — the locale `String.prototype.toLocaleUpperCase` / `toLocaleLowerCase`
// map with, ported from JavaScriptCore's `toLocaleCase` (StringPrototype.cpp, oven-sh/WebKit
// d6375c72). The VM calls `caseMappingLocale` when `locales` is not `undefined` and maps the
// text with ICU (crates/vm/src/js_runtime/intl/case_mapping.rs).

import { canonicalizeLocaleList, defaultLocale, removeUnicodeLocaleExtension } from "internal:intl/common";

/** The languages whose case mappings are language sensitive (Unicode's SpecialCasing). */
const caseMappingLocales: readonly string[] = ["az", "el", "lt", "tr"];

/**
 * Steps 4–12 of `toLocaleCase`: the first requested locale (or the default) without its
 * Unicode extensions, narrowed by `BestAvailableLocale` over `az`, `el`, `lt` and `tr`;
 * `undefined` when none applies (the root conversion).
 */
export function caseMappingLocale(locales: unknown): string | undefined {
	const requestedLocales = canonicalizeLocaleList(locales);
	const requestedLocale = requestedLocales.length > 0 ? requestedLocales[0] : defaultLocale();
	let candidate = removeUnicodeLocaleExtension(requestedLocale);
	while (candidate.length > 0) {
		if (caseMappingLocales.includes(candidate)) return candidate;
		let position = candidate.lastIndexOf("-");
		if (position < 0) return undefined;
		if (position >= 2 && candidate.charCodeAt(position - 2) === 0x2d) position -= 2;
		candidate = candidate.slice(0, position);
	}
	return undefined;
}
