// internal:util/parse-args — `util.parseArgs`.
//
// Ported from Node.js lib/internal/util/parse_args/parse_args.js and
// lib/internal/util/parse_args/utils.js. Without `config.args`, the arguments are
// `process.argv` after the script name (after the interpreter for `x2 -c`).
//
// Copyright Joyent, Inc. and other Node contributors.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit
// persons to whom the Software is furnished to do so, subject to the
// following conditions:
//
// The above copyright notice and this permission notice shall be included
// in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE
// USE OR OTHER DEALINGS IN THE SOFTWARE.

import * as sys from "py:sys";
import { codedError, invalidArgType, invalidArgValue } from "internal:errors";
import { validateArray, validateBoolean, validateObject, validateString, validateStringArray, validateUnion } from "internal:validators";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

interface Token {
	kind: "option" | "positional" | "option-terminator";
	index: number;
	name?: string;
	rawName?: string;
	value?: string;
	inlineValue?: boolean;
}

function invalidOptionValue(message: string): Error {
	return codedError("ERR_PARSE_ARGS_INVALID_OPTION_VALUE", message, TypeError);
}

function unknownOption(option: string, allowPositionals: boolean): Error {
	const suggestDashDash = allowPositionals
		? `. To specify a positional argument starting with a '-', place it at the end of the command after '--', as in '-- ${JSON.stringify(option)}`
		: "";
	return codedError("ERR_PARSE_ARGS_UNKNOWN_OPTION", `Unknown option '${option}'${suggestDashDash}`, TypeError);
}

function objectGetOwn(obj: Dynamic, prop: string): Dynamic {
	if (Object.hasOwn(obj, prop)) return obj[prop];
	return undefined;
}

function optionsGetOwn(options: Dynamic, longOption: string, prop: string): Dynamic {
	if (Object.hasOwn(options, longOption)) return objectGetOwn(options[longOption], prop);
	return undefined;
}

function isOptionLikeValue(value: string | undefined): boolean {
	return value !== undefined && value !== null && value.length > 1 && value.charAt(0) === "-";
}

function isLoneShortOption(arg: string): boolean {
	return arg.length === 2 && arg.charAt(0) === "-" && arg.charAt(1) !== "-";
}

function isLoneLongOption(arg: string): boolean {
	return arg.length > 2 && arg.startsWith("--") && !arg.includes("=", 3);
}

function isLongOptionAndValue(arg: string): boolean {
	return arg.length > 2 && arg.startsWith("--") && arg.includes("=", 3);
}

/** `-ab…`: a group of short options, unless the first one takes a value (`-fVALUE`). */
function isShortOptionGroup(arg: string, options: Dynamic): boolean {
	if (arg.length <= 2 || arg.charAt(0) !== "-" || arg.charAt(1) === "-") return false;
	const longOption = findLongOptionForShort(arg.charAt(1), options);
	return optionsGetOwn(options, longOption, "type") !== "string";
}

function isShortOptionAndValue(arg: string, options: Dynamic): boolean {
	validateObject(options, "options");
	if (arg.length <= 2 || arg.charAt(0) !== "-" || arg.charAt(1) === "-") return false;
	const longOption = findLongOptionForShort(arg.charAt(1), options);
	return optionsGetOwn(options, longOption, "type") === "string";
}

function findLongOptionForShort(shortOption: string, options: Dynamic): string {
	validateObject(options, "options");
	for (const longOption in options) {
		if (Object.hasOwn(options, longOption) && objectGetOwn(options[longOption], "short") === shortOption) return longOption;
	}
	return shortOption;
}

function getMainArgs(): string[] {
	const argv: string[] = (globalThis as Dynamic).process.argv;
	return argv.slice(sys.argv[0] === "-c" ? 1 : 2);
}

/** In strict mode, a value that looks like an option (`--foo --bar`) is ambiguous. */
function checkOptionLikeValue(token: Token): void {
	if (!token.inlineValue && isOptionLikeValue(token.value)) {
		const rawName = token.rawName as string;
		const example = rawName.startsWith("--") ? `'${rawName}=-XYZ'` : `'--${token.name}=-XYZ' or '${rawName}-XYZ'`;
		throw invalidOptionValue(
			`Option '${rawName}' argument is ambiguous.\nDid you forget to specify the option argument for '${rawName}'?\nTo specify an option argument starting with a dash use ${example}.`,
		);
	}
}

function checkOptionUsage(config: Dynamic, token: Token): void {
	let tokenName = token.name as string;
	if (!Object.hasOwn(config.options, tokenName)) {
		if (config.allowNegative && tokenName.startsWith("no-")) {
			tokenName = tokenName.slice(3);
			if (!Object.hasOwn(config.options, tokenName) || optionsGetOwn(config.options, tokenName, "type") !== "boolean") {
				throw unknownOption(token.rawName as string, config.allowPositionals);
			}
		} else {
			throw unknownOption(token.rawName as string, config.allowPositionals);
		}
	}
	const short = optionsGetOwn(config.options, tokenName, "short");
	const shortAndLong = `${short ? `-${short}, ` : ""}--${tokenName}`;
	const type = optionsGetOwn(config.options, tokenName, "type");
	if (type === "string" && typeof token.value !== "string") {
		throw invalidOptionValue(`Option '${shortAndLong} <value>' argument missing`);
	}
	if (type === "boolean" && token.value !== undefined && token.value !== null) {
		throw invalidOptionValue(`Option '${shortAndLong}' does not take an argument`);
	}
}

function storeOption(token: Token, options: Dynamic, values: Dynamic, allowNegative: boolean): void {
	let longOption = token.name as string;
	let optionValue: string | boolean | undefined = token.value;
	if (longOption === "__proto__") return;
	if (allowNegative && longOption.startsWith("no-") && optionValue === undefined) {
		longOption = longOption.slice(3);
		token.name = longOption;
		optionValue = false;
	}
	const newValue = optionValue ?? true;
	if (optionsGetOwn(options, longOption, "multiple")) {
		if (values[longOption]) values[longOption].push(newValue);
		else values[longOption] = [newValue];
	} else {
		values[longOption] = newValue;
	}
}

function argsToTokens(args: string[], options: Dynamic): Token[] {
	const tokens: Token[] = [];
	let index = -1;
	let groupCount = 0;
	const remainingArgs = args.slice();
	while (remainingArgs.length > 0) {
		const arg = remainingArgs.shift() as string;
		const nextArg = remainingArgs[0];
		if (groupCount > 0) groupCount--;
		else index++;

		if (arg === "--") {
			// Everything after a bare `--` is a positional argument.
			tokens.push({ kind: "option-terminator", index });
			for (const rest of remainingArgs) tokens.push({ kind: "positional", index: ++index, value: rest });
			break;
		}

		if (isLoneShortOption(arg)) {
			const shortOption = arg.charAt(1);
			const longOption = findLongOptionForShort(shortOption, options);
			let value: string | undefined;
			let inlineValue: boolean | undefined;
			if (optionsGetOwn(options, longOption, "type") === "string" && nextArg !== undefined && nextArg !== null) {
				value = remainingArgs.shift();
				inlineValue = false;
			}
			tokens.push({ kind: "option", name: longOption, rawName: arg, index, value, inlineValue });
			if (value !== undefined && value !== null) ++index;
			continue;
		}

		if (isShortOptionGroup(arg, options)) {
			// Expand -fXzy to -f -X -z -y.
			const expanded: string[] = [];
			for (let i = 1; i < arg.length; i++) {
				const shortOption = arg.charAt(i);
				const longOption = findLongOptionForShort(shortOption, options);
				if (optionsGetOwn(options, longOption, "type") !== "string" || i === arg.length - 1) {
					expanded.push(`-${shortOption}`);
				} else {
					// A string option inside the group takes the rest: -abfFILE is -a -b -fFILE.
					expanded.push(`-${arg.slice(i)}`);
					break;
				}
			}
			remainingArgs.unshift(...expanded);
			groupCount = expanded.length;
			continue;
		}

		if (isShortOptionAndValue(arg, options)) {
			const shortOption = arg.charAt(1);
			const longOption = findLongOptionForShort(shortOption, options);
			tokens.push({ kind: "option", name: longOption, rawName: `-${shortOption}`, index, value: arg.slice(2), inlineValue: true });
			continue;
		}

		if (isLoneLongOption(arg)) {
			const longOption = arg.slice(2);
			let value: string | undefined;
			let inlineValue: boolean | undefined;
			if (optionsGetOwn(options, longOption, "type") === "string" && nextArg !== undefined && nextArg !== null) {
				value = remainingArgs.shift();
				inlineValue = false;
			}
			tokens.push({ kind: "option", name: longOption, rawName: arg, index, value, inlineValue });
			if (value !== undefined && value !== null) ++index;
			continue;
		}

		if (isLongOptionAndValue(arg)) {
			const equalIndex = arg.indexOf("=");
			const longOption = arg.slice(2, equalIndex);
			tokens.push({ kind: "option", name: longOption, rawName: `--${longOption}`, index, value: arg.slice(equalIndex + 1), inlineValue: true });
			continue;
		}

		tokens.push({ kind: "positional", index, value: arg });
	}
	return tokens;
}

function validateBooleanArray(value: unknown, name: string): void {
	validateArray(value, name);
	const array = value as unknown[];
	for (let i = 0; i < array.length; ++i) {
		if (typeof array[i] !== "boolean") throw invalidArgType(`${name}[${i}]`, "boolean", array[i]);
	}
}

/** `util.parseArgs(config)`. */
export function parseArgs(config: Dynamic = {}): Dynamic {
	const args = objectGetOwn(config, "args") ?? getMainArgs();
	const strict = objectGetOwn(config, "strict") ?? true;
	const allowPositionals = objectGetOwn(config, "allowPositionals") ?? !strict;
	const returnTokens = objectGetOwn(config, "tokens") ?? false;
	const allowNegative = objectGetOwn(config, "allowNegative") ?? false;
	const options = objectGetOwn(config, "options") ?? Object.create(null);
	const parseConfig = { args, strict, options, allowPositionals, allowNegative };

	validateArray(args, "args");
	validateBoolean(strict, "strict");
	validateBoolean(allowPositionals, "allowPositionals");
	validateBoolean(returnTokens, "tokens");
	validateBoolean(allowNegative, "allowNegative");
	validateObject(options, "options");
	for (const longOption in options) {
		if (!Object.hasOwn(options, longOption)) continue;
		const optionConfig = options[longOption];
		validateObject(optionConfig, `options.${longOption}`);
		const optionType = objectGetOwn(optionConfig, "type");
		validateUnion(optionType, `options.${longOption}.type`, ["string", "boolean"]);
		if (Object.hasOwn(optionConfig, "short")) {
			const shortOption = optionConfig.short;
			validateString(shortOption, `options.${longOption}.short`);
			if (shortOption.length !== 1) {
				throw invalidArgValue(`options.${longOption}.short`, shortOption, "must be a single character");
			}
		}
		const multipleOption = objectGetOwn(optionConfig, "multiple");
		if (Object.hasOwn(optionConfig, "multiple")) validateBoolean(multipleOption, `options.${longOption}.multiple`);
		const defaultValue = objectGetOwn(optionConfig, "default");
		if (defaultValue !== undefined) {
			const name = `options.${longOption}.default`;
			if (optionType === "string") {
				if (multipleOption) validateStringArray(defaultValue, name);
				else validateString(defaultValue, name);
			} else if (multipleOption) {
				validateBooleanArray(defaultValue, name);
			} else {
				validateBoolean(defaultValue, name);
			}
		}
	}

	const tokens = argsToTokens(args, options);

	const result: Dynamic = { values: Object.create(null), positionals: [] };
	if (returnTokens) result.tokens = tokens;
	for (const token of tokens) {
		if (token.kind === "option") {
			if (strict) {
				checkOptionUsage(parseConfig, token);
				checkOptionLikeValue(token);
			}
			storeOption(token, options, result.values, allowNegative);
		} else if (token.kind === "positional") {
			if (!allowPositionals) {
				throw codedError(
					"ERR_PARSE_ARGS_UNEXPECTED_POSITIONAL",
					`Unexpected argument '${token.value}'. This command does not take positional arguments`,
					TypeError,
				);
			}
			result.positionals.push(token.value);
		}
	}

	for (const longOption in options) {
		if (!Object.hasOwn(options, longOption)) continue;
		const defaultValue = objectGetOwn(options[longOption], "default");
		if (defaultValue !== undefined && result.values[longOption] === undefined && longOption !== "__proto__") {
			result.values[longOption] = defaultValue;
		}
	}
	return result;
}

export default { parseArgs };
