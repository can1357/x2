// Argument conversions shared by the path and FileHandle metadata operations.
import { codedError, invalidArgType, invalidArgValue } from "internal:errors";
import { validateInteger, validateUint32 } from "internal:validators";

export function modeOf(mode: unknown): number {
	if (typeof mode === "string") {
		if (mode.length === 0 || /[^0-7]/.test(mode)) {
			throw invalidArgValue("mode", mode, "must be a 32-bit unsigned integer or an octal string");
		}
		mode = Number.parseInt(mode, 8);
	}
	if (mode === null || mode === undefined) {
		throw codedError("ERR_INVALID_ARG_TYPE", `The "mode" property must be of type number, got ${typeof mode}`, TypeError);
	}
	validateUint32(mode, "mode");
	return mode as number;
}

export function ownerId(value: unknown, name: string): number {
	validateInteger(value, name, -1, 0xffffffff);
	return value as number;
}

export function lengthOf(len = 0): number {
	validateInteger(len, "len");
	return Math.max(0, len);
}

/**
 * Seconds since the epoch from a `utimes` time argument: a number (negative means now), a
 * numeric string, or a `Date`. Anything else, including a non-numeric string, throws
 * Node's `ERR_INVALID_ARG_TYPE` naming the argument `name`.
 */
export function timestampOf(value: unknown, name: string): number {
	let seconds: number;
	if (typeof value === "number") seconds = value < 0 && Number.isFinite(value) ? Date.now() / 1000 : value;
	else if (typeof value === "string") seconds = Number(value);
	else if (value instanceof Date) seconds = value.getTime() / 1000;
	else seconds = NaN;
	if (!Number.isFinite(seconds)) throw invalidArgType(name, ["Date", "Time in seconds"], value);
	return seconds;
}
