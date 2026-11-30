// internal:intl — the `Intl` namespace object (ECMA-402) as Bun 1.4.4 exposes it: JSC's
// IntlObject with its two functions and ten constructors, in JSC's property order. The
// global `Intl` resolves to this module's default export on first use (lazy_globals.rs).

import * as icu from "internal:icu";
import { Collator } from "internal:intl/collator";
import { canonicalizeLocaleList, toStr } from "internal:intl/common";
import { DateTimeFormat } from "internal:intl/date-time-format";
import { DisplayNames } from "internal:intl/display-names";
import { DurationFormat } from "internal:intl/duration-format";
import { ListFormat } from "internal:intl/list-format";
import { Locale } from "internal:intl/locale";
import { NumberFormat } from "internal:intl/number-format";
import { PluralRules } from "internal:intl/plural-rules";
import { RelativeTimeFormat } from "internal:intl/relative-time-format";
import { Segmenter } from "internal:intl/segmenter";
import { ObjectDefineProperty } from "internal:primordials";

const functions = {
	/** `Intl.getCanonicalLocales(locales)`. */
	getCanonicalLocales(locales: unknown): string[] {
		return canonicalizeLocaleList(locales);
	},
	/** `Intl.supportedValuesOf(key)`. */
	supportedValuesOf(key: unknown): string[] {
		const values: string[] | null | undefined = icu.supportedValues(toStr(key));
		if (values === undefined) throw new RangeError("Unknown key for Intl.supportedValuesOf");
		if (values === null) throw new TypeError(`failed to enumerate available ${enumerationName(toStr(key))}`);
		return values;
	},
};

/** The noun of JSC's "failed to enumerate available …" messages. */
function enumerationName(key: string): string {
	switch (key) {
		case "collation":
			return "collations";
		case "currency":
			return "currencies";
		default:
			return "numbering systems";
	}
}

const Intl: object = {};
const members: [string, unknown][] = [
	["getCanonicalLocales", functions.getCanonicalLocales],
	["supportedValuesOf", functions.supportedValuesOf],
	["Collator", Collator],
	["DateTimeFormat", DateTimeFormat],
	["DisplayNames", DisplayNames],
	["DurationFormat", DurationFormat],
	["ListFormat", ListFormat],
	["Locale", Locale],
	["NumberFormat", NumberFormat],
	["PluralRules", PluralRules],
	["RelativeTimeFormat", RelativeTimeFormat],
	["Segmenter", Segmenter],
];
for (let index = 0; index < members.length; index++) {
	const name = members[index][0], value = members[index][1];
	ObjectDefineProperty(Intl, name, { value, writable: true, enumerable: false, configurable: true });
}
ObjectDefineProperty(Intl, Symbol.toStringTag, { value: "Intl", writable: false, enumerable: false, configurable: true });

export default Intl;
