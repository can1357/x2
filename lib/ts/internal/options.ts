// internal:options — Node's `getOptionValue` (lib/internal/options.js) over the options x2's
// JS library reads: the words of NODE_OPTIONS, then the runtime's own words of the command
// line (`process.execArgv`), so the command line wins, as in Node. Parsed once, on first use.
// `node:process` reads it while it loads, so it calls no intrinsic a program could replace:
// words are scanned by index and kept in null-prototype records.

// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

import * as builtins from "py:builtins";
import * as operator from "py:_operator";
import * as posix from "py:posix";
import * as sys from "py:sys";
import { standalone } from "internal:bun/embedded";
import { ArrayPrototypePush, ObjectCreate } from "internal:primordials";

/** The command line's runtime options: `sys.orig_argv` before the words `sys.argv` keeps. */
export function runtimeOptions(): string[] {
	const original = sys.orig_argv;
	const argv = sys.argv;
	// `x2 -c CODE args` leaves `["-c", args]` in `sys.argv`: CODE is an option word too.
	const end = original.length - argv.length + (argv.length > 0 && argv[0] === "-c" ? 1 : 0);
	const out: string[] = [];
	for (let i = 1; i < end; i++) out[out.length] = String(original[i]);
	return out;
}

/** The options that take a value, as `--name=value` or `--name value`; every name starts with
 * `--`, so no prototype key can match. */
const VALUE_OPTIONS: Record<string, true> = { "--disable-warning": true, "--redirect-warnings": true };
/** The value options that collect every occurrence in a list. */
const LIST_OPTIONS: Record<string, true> = { "--disable-warning": true };

let parsed: Record<string, Dynamic> | undefined;

/** The text of the environment variable `name` at start-up, or `undefined` when unset. */
export function environmentVariable(name: string): string | undefined {
	const environ = posix.environ;
	const key = builtins.bytes(name, "ascii");
	if (!operator.contains(environ, key)) return undefined;
	const value = operator.getitem(environ, key);
	return typeof value === "string" ? value : String(value.decode("utf-8", "surrogateescape"));
}

/** Whether `unit` is whitespace as `\s` matches it among the characters NODE_OPTIONS holds. */
function isSpace(unit: string): boolean {
	return unit === " " || unit === "\t" || unit === "\n" || unit === "\r" || unit === "\v" || unit === "\f";
}

/** Appends the words of `text`, split at whitespace, to `words`. */
function pushWords(words: string[], text: string): void {
	let word = "";
	for (let i = 0; i < text.length; i++) {
		const unit = text[i];
		if (isSpace(unit)) {
			if (word !== "") words[words.length] = word;
			word = "";
		} else {
			word += unit;
		}
	}
	if (word !== "") words[words.length] = word;
}

function parse(): Record<string, Dynamic> {
	const values: Record<string, Dynamic> = ObjectCreate(null);
	const words: string[] = [];
	const environment = environmentVariable("NODE_OPTIONS");
	if (environment !== undefined) pushWords(words, environment);
	const own = standalone?.execArgv ?? runtimeOptions();
	for (let i = 0; i < own.length; i++) words[words.length] = own[i];
	for (let i = 0; i < words.length; i++) {
		const word = words[i];
		if (word.length < 2 || word[0] !== "-" || word[1] !== "-") continue;
		// `--name=value` splits at the first `=`.
		let name = "";
		let value: string | undefined;
		for (let j = 0; j < word.length; j++) {
			if (word[j] === "=") {
				value = "";
				for (let k = j + 1; k < word.length; k++) value += word[k];
				break;
			}
			name += word[j];
		}
		if (VALUE_OPTIONS[name] === true) {
			if (value === undefined) {
				if (i + 1 >= words.length) continue;
				value = words[++i];
			}
			if (LIST_OPTIONS[name] === true) {
				const list = values[name];
				if (list === undefined) values[name] = [value];
				else ArrayPrototypePush(list, value);
			} else {
				values[name] = value;
			}
		} else if (value === undefined) {
			values[name] = true;
		}
	}
	return values;
}

/**
 * Node's `getOptionValue(name)`: a flag's `true` when given and `false` otherwise, a value
 * option's last value (`""` when absent), a list option's values in order (`[]`).
 */
export function getOptionValue(name: string): Dynamic {
	parsed ??= parse();
	const value = parsed[name];
	if (value !== undefined) return value;
	if (LIST_OPTIONS[name] === true) return [];
	return VALUE_OPTIONS[name] === true ? "" : false;
}
