// internal:bun/errors — the error shapes of Bun's native APIs (bun_jsc's
// `throw_invalid_arguments`, `ErrorCode` errors and `SystemError`).

import { codedError, uvErrmapGet } from "internal:errors";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** `throw_invalid_arguments`: a `TypeError` with code `ERR_INVALID_ARG_TYPE`. */
export function invalidArguments(message: string): Error {
	return codedError("ERR_INVALID_ARG_TYPE", message, TypeError);
}

/** An `ERR_INVALID_ARG_VALUE` `TypeError` with Bun's full message. */
export function invalidArgValue(message: string): Error {
	return codedError("ERR_INVALID_ARG_VALUE", message, TypeError);
}

/** `throw_invalid_argument_type_value(name, expected, value)`. */
export function invalidArgumentTypeValue(name: string, expected: string, value: unknown): Error {
	return invalidArguments(`The "${name}" argument must be of type ${expected}. Received ${describeReceived(value)}`);
}

/** Node's `Received …` tail of an argument type error. */
export function describeReceived(value: unknown): string {
	if (value === null) return "null";
	if (value === undefined) return "undefined";
	if (typeof value === "function") return `function ${(value as Dynamic).name || "anonymous"}`;
	if (typeof value === "object") {
		const name = (value as Dynamic).constructor?.name;
		return name ? `an instance of ${name}` : "an instance of Object";
	}
	let shown = typeof value === "string" ? `'${value}'` : String(value);
	if (typeof value === "bigint") shown += "n";
	if (shown.length > 28) shown = `${shown.slice(0, 25)}...`;
	return `type ${typeof value} (${shown})`;
}

/**
 * Bun's `SystemError` for a POSIX errno (positive): `${code}: ${message}, ${syscall} '${path}'`
 * with `code`, `path`, `syscall` and a negative `errno`, in that property order.
 */
export function systemError(errnoValue: number, syscall?: string, path?: string): Error {
	const [code, text] = uvErrmapGet(errnoValue);
	let message = `${code}: ${text}`;
	if (syscall !== undefined) message += `, ${syscall}`;
	if (path !== undefined) message += ` '${path}'`;
	const err: Dynamic = new Error(message);
	err.code = code;
	if (path !== undefined) err.path = path;
	if (syscall !== undefined) err.syscall = syscall;
	err.errno = -errnoValue;
	return err;
}

/** An `ERR_OUT_OF_RANGE` `RangeError`: `The value of "${name}" is out of range. It must be ${range}. Received ${value}`. */
export function outOfRange(name: string, range: string, value: unknown): Error {
	return codedError("ERR_OUT_OF_RANGE", `The value of "${name}" is out of range. It must be ${range}. Received ${String(value)}`, RangeError);
}

export default { invalidArguments, invalidArgValue, invalidArgumentTypeValue, describeReceived, systemError, outOfRange };
