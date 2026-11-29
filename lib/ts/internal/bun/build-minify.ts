import { minifyBundle as emit } from "internal:transpiler";
import type { BuildConfig } from "internal:bun/build";

/** Compact linked JS before hashing and before attaching its source map. */
export function minifyBundle(code: string, minify: BuildConfig["minify"], preserveLines: boolean): string {
	const flags = minify === true ? 7 : minify ? (minify.whitespace ? 1 : 0) | (minify.syntax ? 2 : 0) |
		(minify.identifiers ? 4 : 0) | (minify.keepNames ? 8 : 0) : 0;
	return flags & 7 ? emit(code, flags | (preserveLines ? 16 : 0)) : code;
}
