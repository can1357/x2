// internal:intl/common — the abstract operations every Intl component shares, ported from
// JavaScriptCore's IntlObject.cpp / IntlObjectInlines.h (oven-sh/WebKit d6375c72, the
// revision Bun 1.4.4 builds): locale lists, locale negotiation, option reading, and the
// constructor plumbing (legacy `call` behavior, property attributes). ICU work goes through
// `internal:icu` (crates/vm/src/js_runtime/intl), whose natives answer `undefined` when ICU
// fails; the messages thrown here are JSC's.

import * as icu from "internal:icu";
import { ObjectDefineProperty } from "internal:primordials";

/** A JS value whose shape is only known at run time. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
export type Dynamic = any;

/** Available-locale sets, as `bestAvailableLocale` numbers them. */
export const Available = { General: 0, Collator: 1, Segmenter: 2 } as const;
/** One of the [`Available`] sets. */
export type Available = (typeof Available)[keyof typeof Available];

/** `%Intl%.[[FallbackSymbol]]`: where legacy `Intl.X.call(obj)` stores the real instance. */
export const legacyConstructedSymbol = Symbol("IntlLegacyConstructedSymbol");

// ---------------------------------------------------------------------------------------
// Conversions with the specification's observable steps.
// ---------------------------------------------------------------------------------------

/** `ToString`. */
export function toStr(value: unknown): string {
	return `${value as string}`;
}

/** `ToNumber`. */
export function toNum(value: unknown): number {
	return +(value as number);
}

/** Whether `value` is an object (functions included). */
export function isObject(value: unknown): value is object {
	return (typeof value === "object" && value !== null) || typeof value === "function";
}

/** `ToObject`. */
export function toObject(value: unknown): Dynamic {
	if (value === undefined || value === null) throw new TypeError(`${value} is not an object`);
	return Object(value);
}

/** `ToLength`. */
export function toLength(value: unknown): number {
	const number = toNum(value);
	if (!(number > 0)) return 0;
	const integer = Math.floor(number);
	return integer > Number.MAX_SAFE_INTEGER ? Number.MAX_SAFE_INTEGER : integer;
}

// ---------------------------------------------------------------------------------------
// Options.
// ---------------------------------------------------------------------------------------

/** `GetOptionsObject`: `undefined` stays `undefined` (no reads), objects pass, else TypeError. */
export function getOptionsObject(options: unknown): Dynamic {
	if (options === undefined) return undefined;
	if (isObject(options)) return options;
	throw new TypeError("options argument is not an object or undefined");
}

/** `CoerceOptionsToObject`: `undefined` stays `undefined` (no reads), else `ToObject`. */
export function coerceOptionsToObject(options: unknown): Dynamic {
	if (options === undefined) return undefined;
	return toObject(options);
}

/** `GetOption(options, property, "string", values, fallback)` (`intlStringOption`/`intlOption`). */
export function stringOption<T extends string, F>(
	options: Dynamic,
	property: string,
	values: readonly T[] | undefined,
	notFound: string,
	fallback: F,
): T | F {
	if (options === undefined) return fallback;
	const value = options[property];
	if (value === undefined) return fallback;
	const text = toStr(value);
	if (values !== undefined && values.length !== 0 && !values.includes(text as T)) throw new RangeError(notFound);
	return text as T;
}

/** `GetOption(options, property, "boolean")` (`intlBooleanOption`): `undefined` when absent. */
export function booleanOption(options: Dynamic, property: string): boolean | undefined {
	if (options === undefined) return undefined;
	const value = options[property];
	if (value === undefined) return undefined;
	return Boolean(value);
}

/** `DefaultNumberOption(value, minimum, maximum, fallback)` (`intlDefaultNumberOption`). */
export function defaultNumberOption<F>(value: unknown, property: string, minimum: number, maximum: number, fallback: F): number | F {
	if (value === undefined) return fallback;
	const number = toNum(value);
	if (!(number >= minimum && number <= maximum)) throw new RangeError(`${property} is out of range`);
	return Math.trunc(number);
}

/** `GetNumberOption(options, property, minimum, maximum, fallback)` (`intlNumberOption`). */
export function numberOption<F>(options: Dynamic, property: string, minimum: number, maximum: number, fallback: F): number | F {
	if (options === undefined) return fallback;
	return defaultNumberOption(options[property], property, minimum, maximum, fallback);
}

/** `GetStringOrBooleanOption` (`intlStringOrBooleanOption`). */
export function stringOrBooleanOption<T, F>(
	options: Dynamic,
	property: string,
	trueValue: T,
	falsyValue: T,
	values: readonly [string, T][],
	notFound: string,
	fallback: F,
): T | F {
	if (options === undefined) return fallback;
	const value = options[property];
	if (value === undefined) return fallback;
	if (value === true) return trueValue;
	if (!value) return falsyValue;
	const text = toStr(value);
	if (text === "true" || text === "false") return fallback;
	for (const [name, result] of values) if (name === text) return result;
	throw new RangeError(notFound);
}

/** `localeMatcher`, read as every constructor reads it. */
export function localeMatcherOption(options: Dynamic): "lookup" | "best fit" {
	return stringOption(options, "localeMatcher", ["lookup", "best fit"], 'localeMatcher must be either "lookup" or "best fit"', "best fit");
}

// ---------------------------------------------------------------------------------------
// Locale lists.
// ---------------------------------------------------------------------------------------

/** `Intl.Locale`'s brand check and tag, installed by internal:intl/locale. */
let localeTag: (value: unknown) => string | undefined = () => undefined;

/** Lets `CanonicalizeLocaleList` read `Intl.Locale` objects' tags without a module cycle. */
export function registerLocaleTag(tag: (value: unknown) => string | undefined): void {
	localeTag = tag;
}

/** `CanonicalizeLocaleList(locales)`. */
export function canonicalizeLocaleList(locales: unknown): string[] {
	const seen: string[] = [];
	if (locales === undefined) return seen;
	const source: Dynamic = typeof locales === "string" || localeTag(locales) !== undefined ? [locales] : toObject(locales);
	const length = toLength(source.length);
	const unique = new Set<string>();
	for (let k = 0; k < length; k++) {
		if (!(k in source)) continue;
		const value = source[k];
		if (typeof value !== "string" && !isObject(value)) throw new TypeError("locale value must be a string or object");
		const tag = localeTag(value) ?? toStr(value);
		const canonical: string | undefined = icu.canonicalizeLocale(tag);
		if (canonical === undefined) throw new RangeError(`invalid language tag: ${tag}`);
		if (!unique.has(canonical)) {
			unique.add(canonical);
			seen.push(canonical);
		}
	}
	return seen;
}

/** `DefaultLocale()`. */
export function defaultLocale(): string {
	return icu.defaultLocale();
}

/** The locale without its Unicode extensions (`-u-…` outside private use). */
export function removeUnicodeLocaleExtension(locale: string): string {
	const parts = locale.split("-");
	let out = parts[0];
	let atPrivate = false;
	for (let index = 1; index < parts.length; ) {
		const part = parts[index];
		if (part === "x") atPrivate = true;
		if (!atPrivate && part === "u") {
			index++;
			while (index < parts.length && parts[index].length > 1) index++;
			continue;
		}
		out += `-${part}`;
		index++;
	}
	return out;
}

/** The extensions other than `-u-` and `-t-` (and private use), e.g. `-a-foo-x-bar`; `""` if none. */
export function extractNonUnicodeBCP47Extensions(locale: string): string {
	const parts = locale.split("-");
	let out = "";
	let atPrivate = false;
	for (let index = 1; index < parts.length; ) {
		const part = parts[index];
		if (part.length !== 1) {
			index++;
			continue;
		}
		if (part === "x") atPrivate = true;
		if (!atPrivate && (part === "u" || part === "t")) {
			index++;
			while (index < parts.length && parts[index].length > 1) index++;
			continue;
		}
		out += `-${part}`;
		index++;
		while (index < parts.length && (atPrivate || parts[index].length > 1)) {
			out += `-${parts[index]}`;
			index++;
		}
	}
	return out;
}

/** `BestAvailableLocale` over the given set; `undefined` when nothing matches. */
export function bestAvailableLocale(available: Available, locale: string): string | undefined {
	return icu.bestAvailableLocale(available, locale);
}

/** The components of a `-u-…` extension: attributes, then keys each followed by its value. */
export function unicodeExtensionComponents(extension: string): string[] {
	const length = extension.length;
	if (length < 3) return [];
	const subtags: string[] = [];
	let subtagStart = 3;
	let valueStart = 3;
	let leading = true;
	for (let index = subtagStart; index < length; index++) {
		if (extension.charCodeAt(index) === 0x2d) {
			if (index - subtagStart === 2) {
				if (subtagStart - valueStart > 1) subtags.push(extension.slice(valueStart, subtagStart - 1));
				subtags.push(extension.slice(subtagStart, index));
				valueStart = index + 1;
				leading = false;
			} else if (leading) {
				subtags.push(extension.slice(subtagStart, index));
				valueStart = index + 1;
			}
			subtagStart = index + 1;
		}
	}
	if (length - subtagStart === 2) {
		if (subtagStart - valueStart > 1) subtags.push(extension.slice(valueStart, subtagStart - 1));
		valueStart = subtagStart;
	}
	subtags.push(extension.slice(valueStart));
	return subtags;
}

/** The `-u-` extension of `locale`: its start and the extension text, if any. */
function unicodeExtension(locale: string): [number, string] | undefined {
	const start = locale.indexOf("-u-");
	if (start < 0) return undefined;
	let length = locale.length - start;
	let end = start + 3;
	while (end < locale.length) {
		end = locale.indexOf("-", end);
		if (end < 0) break;
		if (end + 2 < locale.length && locale.charCodeAt(end + 2) === 0x2d) {
			length = end - start;
			break;
		}
		end++;
	}
	return [start, locale.slice(start, start + length)];
}

interface MatcherResult {
	locale: string;
	extension: string | undefined;
	extensionIndex: number;
}

/** `LookupMatcher` (JSC's best-fit matcher is the same). */
function lookupMatcher(available: Available, requestedLocales: readonly string[]): MatcherResult {
	let locale = "";
	let noExtensionsLocale = "";
	let availableLocale: string | undefined;
	for (let i = 0; i < requestedLocales.length && availableLocale === undefined; i++) {
		locale = requestedLocales[i];
		noExtensionsLocale = removeUnicodeLocaleExtension(locale);
		availableLocale = bestAvailableLocale(available, noExtensionsLocale);
	}
	if (availableLocale === undefined || availableLocale === "") return { locale: defaultLocale(), extension: undefined, extensionIndex: 0 };
	const result: MatcherResult = { locale: availableLocale, extension: undefined, extensionIndex: 0 };
	if (locale !== noExtensionsLocale) {
		const found = unicodeExtension(locale);
		if (found !== undefined) {
			result.extensionIndex = found[0];
			result.extension = found[1];
		}
	}
	return result;
}

/** A relevant extension key's requested value: a string, `null` (removes the extension), or absent. */
export type ExtensionOptions = Partial<Record<string, string | null | undefined>>;

export interface ResolvedLocale {
	locale: string;
	dataLocale: string;
	/** Each relevant key's value; absent when neither the locale nor an option asked for one. */
	extensions: Partial<Record<string, string | null>>;
}

/**
 * `ResolveLocale`. As in JSC, a key that neither the `-u-` extension nor an option mentions is
 * left out (so callers can omit it when building ICU locales and resolve the locale default
 * lazily); `localeData(locale, key)` lists the supported values, the default first.
 */
export function resolveLocale(
	available: Available,
	requestedLocales: readonly string[],
	_localeMatcher: "lookup" | "best fit",
	options: ExtensionOptions,
	relevantExtensionKeys: readonly string[],
	localeData: (locale: string, key: string) => readonly string[],
): ResolvedLocale {
	const matcher = lookupMatcher(available, requestedLocales);
	let foundLocale = matcher.locale;
	const subtags = matcher.extension === undefined ? [] : unicodeExtensionComponents(matcher.extension);
	const resolved: ResolvedLocale = { locale: "", dataLocale: foundLocale, extensions: {} };
	let supportedExtension = "-u";
	for (const key of relevantExtensionKeys) {
		const keyPos = subtags.indexOf(key);
		const optionsValue = options[key];
		const hasOption = Object.hasOwn(options, key) && optionsValue !== undefined;
		if (keyPos < 0 && !hasOption) continue;
		const keyLocaleData = localeData(foundLocale, key);
		let value: string | null = keyLocaleData[0];
		let addition = "";
		if (keyPos >= 0) {
			if (keyPos + 1 < subtags.length && subtags[keyPos + 1].length > 2) {
				const requested = subtags[keyPos + 1];
				if (keyLocaleData.includes(requested)) {
					value = requested;
					addition = `-${key}-${value}`;
				}
			} else if (keyLocaleData.includes("true")) {
				value = "true";
				addition = `-${key}`;
			}
		}
		if (hasOption) {
			if ((optionsValue === null || keyLocaleData.includes(optionsValue as string)) && optionsValue !== value) {
				value = optionsValue as string | null;
				addition = "";
			}
		}
		resolved.extensions[key] = value;
		supportedExtension += addition;
	}
	if (supportedExtension.length > 2) {
		foundLocale = foundLocale.slice(0, matcher.extensionIndex) + supportedExtension + foundLocale.slice(matcher.extensionIndex);
	}
	resolved.locale = foundLocale;
	return resolved;
}

/** `SupportedLocales(availableLocales, requestedLocales, options)`. */
export function supportedLocales(available: Available, requestedLocales: readonly string[], options: unknown): string[] {
	localeMatcherOption(coerceOptionsToObject(options));
	const subset: string[] = [];
	for (const locale of requestedLocales) {
		if (bestAvailableLocale(available, removeUnicodeLocaleExtension(locale)) !== undefined) subset.push(locale);
	}
	return subset;
}

/** A `supportedLocalesOf(locales, options)` static for the given locale set. */
export function supportedLocalesOf(available: Available): (locales: unknown, options?: unknown) => string[] {
	return {
		// The default keeps `length` 1, as JSC's.
		supportedLocalesOf(locales: unknown, options: unknown = undefined): string[] {
			return supportedLocales(available, canonicalizeLocaleList(locales), options);
		},
	}.supportedLocalesOf;
}

// ---------------------------------------------------------------------------------------
// Constructors and prototypes.
// ---------------------------------------------------------------------------------------

const hidden = { writable: true, enumerable: false, configurable: true };

/**
 * Finishes a constructor function `ctor` whose instances come from the class `impl`:
 * `ctor.prototype` is `impl.prototype` (non-writable, non-configurable), the prototype's
 * `constructor` is `ctor`, `ctor.length`/`ctor.name` are set, the prototype's
 * `@@toStringTag` is `tag`, and `statics` become non-enumerable methods of `ctor`.
 */
export function finishConstructor(
	ctor: Dynamic,
	impl: Dynamic,
	name: string,
	length: number,
	tag: string,
	statics: Record<string, unknown>,
): void {
	const prototype = impl.prototype;
	ObjectDefineProperty(ctor, "length", { value: length, writable: false, enumerable: false, configurable: true });
	ObjectDefineProperty(ctor, "name", { value: name, writable: false, enumerable: false, configurable: true });
	ObjectDefineProperty(ctor, "prototype", { value: prototype, writable: false, enumerable: false, configurable: false });
	for (const key in statics) ObjectDefineProperty(ctor, key, { value: statics[key], ...hidden });
	// JSC's prototypes list `constructor` after their methods and accessors, just before
	// `@@toStringTag`; a class prototype starts with it, so it moves to the end.
	delete prototype.constructor;
	ObjectDefineProperty(prototype, "constructor", { value: ctor, ...hidden });
	ObjectDefineProperty(prototype, Symbol.toStringTag, { value: tag, writable: false, enumerable: false, configurable: true });
}

/** Whether `prototype` is on the prototype chain of the object `object` (`OrdinaryHasInstance`). */
function inherits(object: object, prototype: object): boolean {
	let current = Object.getPrototypeOf(object);
	while (current !== null) {
		if (current === prototype) return true;
		current = Object.getPrototypeOf(current);
	}
	return false;
}

/**
 * `constructIntlInstanceWithWorkaroundForLegacyIntlConstructor`: `Intl.X.call(obj)` on an
 * object inheriting from `Intl.X.prototype` stores `instance` on it under the fallback symbol
 * and returns `obj`; any other receiver gets `instance` itself.
 */
export function legacyConstruct(thisValue: unknown, ctor: Dynamic, instance: object): unknown {
	if (isObject(thisValue) && inherits(thisValue, ctor.prototype)) {
		Object.defineProperty(thisValue, legacyConstructedSymbol, {
			value: instance,
			writable: false,
			enumerable: false,
			configurable: false,
		});
		return thisValue;
	}
	return instance;
}

/**
 * `unwrapForLegacyIntlConstructor`: the receiver when `isInstance` accepts it, else the
 * instance a legacy call stored on an object inheriting from `ctor.prototype`, else
 * `undefined`.
 */
export function legacyUnwrap<T>(thisValue: unknown, ctor: Dynamic, isInstance: (value: unknown) => value is T): T | undefined {
	if (!isObject(thisValue)) return undefined;
	if (isInstance(thisValue)) return thisValue;
	if (!inherits(thisValue, ctor.prototype)) return undefined;
	const value = (thisValue as Dynamic)[legacyConstructedSymbol];
	return isInstance(value) ? value : undefined;
}

/** Creates the plain object `resolvedOptions()` returns, with `entries` as data properties in order. */
export function resolvedObject(entries: [string, unknown][]): Dynamic {
	const out: Dynamic = {};
	for (const [key, value] of entries) if (value !== undefined) out[key] = value;
	return out;
}
