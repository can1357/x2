// Terminal display operations from Bun 1.4.4's stringWidth.cpp and stripANSI.cpp.
import * as icu from "internal:icu";

function text(value: unknown): string {
	if (typeof value === "symbol") throw new TypeError("Cannot convert a symbol to a string");
	return typeof value === "string" ? value : String(value);
}

/** Bun's option reader accepts inherited options, but not properties added to Object.prototype. */
function option(options: object, key: string, fallback: boolean): boolean {
	for (let owner: object | null = options; owner !== null && owner !== Object.prototype; owner = Object.getPrototypeOf(owner)) {
		if (!Object.prototype.hasOwnProperty.call(owner, key)) continue;
		const value = (options as Record<string, unknown>)[key];
		return value == null || value === "" ? fallback : Boolean(value);
	}
	return fallback;
}

export function stringWidth(input?: unknown, options?: unknown): number {
	if (input === undefined) return 0;
	const str = text(input);
	if (str === "") return 0;
	if (options == null || (typeof options !== "object" && typeof options !== "function")) {
		return icu.displayWidth(str, false, false, false);
	}
	const direct = icu.tryDisplayWidth(str, options);
	if (direct !== undefined) return direct;
	const countAnsi = option(options, "countAnsiEscapeCodes", false);
	const wide = !option(options, "ambiguousIsNarrow", true);
	return icu.displayWidth(str, countAnsi, wide, option(options, "perCodePoint", false));
}

export function stripANSI(input?: unknown): string {
	return icu.stripANSI(text(input));
}
