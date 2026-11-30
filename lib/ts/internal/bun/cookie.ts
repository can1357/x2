import { Buffer } from "node:buffer";
import { codedError, invalidArgValue } from "internal:errors";
import { isProxy } from "internal:types";
import { defineStreamProperty, notEnoughArguments, webidl } from "internal:webstreams/util";
import { ObjectSetPrototypeOf, ReflectDeleteProperty } from "internal:primordials";

export type CookieSameSite = "strict" | "lax" | "none";

interface CookieState {
	name: string;
	value: string;
	domain: string | null;
	path: string;
	expires: number | undefined;
	expiresObject?: Date;
	maxAge: number | undefined;
	secure: boolean;
	httpOnly: boolean;
	partitioned: boolean;
	sameSite: CookieSameSite;
}

interface CookieJSON {
	name: string;
	value: string;
	domain?: string;
	path: string;
	expires?: Date;
	maxAge?: number;
	secure: boolean;
	sameSite: CookieSameSite;
	httpOnly: boolean;
	partitioned: boolean;
}

const upperSite = { strict: "Strict", lax: "Lax", none: "None" };
const dateGetTime = Date.prototype.getTime;
const dateToUTCString = Date.prototype.toUTCString;
const maxInt64 = 2 ** 63;
const monthNames = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const dateZones: Record<string, number> = {
	ut: 0, gmt: 0, est: -300, edt: -240, cst: -360, cdt: -300,
	mst: -420, mdt: -360, pst: -480, pdt: -420,
};

function isObject(value: unknown): value is object {
	return (typeof value === "object" && value !== null) || typeof value === "function";
}

function usvString(value: unknown): string {
	return `${value}`.toWellFormed();
}

function trimASCII(value: string): string {
	return value.replace(/^[ \t\n\f\r]+|[ \t\n\f\r]+$/g, "");
}

function asciiLower(value: string): string {
	return value.replace(/[A-Z]/g, letter => letter.toLowerCase());
}

function asSameSite(value: string): CookieSameSite | undefined {
	if (value === "strict" || value === "lax" || value === "none") return value;
	return undefined;
}

function invalidSameSite(): TypeError {
	return new TypeError("Invalid sameSite value. Must be 'strict', 'lax', or 'none'");
}

function validateField(field: "name" | "path" | "domain", valid: boolean): void {
	if (!valid) throw new TypeError(`Invalid cookie ${field}: contains invalid characters`);
}

function validateCookie(cookie: CookieState): CookieState {
	validateField("name", cookie.name.length > 0 && !/[^!-:<\x3e-\x7e]/.test(cookie.name));
	validateField("path", !/[^ -:\x3d-\x7e]/.test(cookie.path));
	validateField("domain", cookie.domain === null || !/[^a-z0-9.\-]/.test(cookie.domain));
	return cookie;
}

function defaultCookie(name: string, value: string): CookieState {
	return {
		name, value, domain: null, path: "/", expires: undefined, maxAge: undefined,
		secure: false, httpOnly: false, partitioned: false, sameSite: "lax",
	};
}

// Cookie expiration accepts the legacy HTTP date grammar (not ISO 8601), including
// slash-separated dates and a year on either side of the time and time zone.
function parseCookieDate(value: string): number | undefined {
	let text = asciiLower(value);
	if (text.includes("(")) {
		let depth = 0;
		let start = 0;
		let withoutComments = "";
		for (let i = 0; i < text.length; i++) {
			if (text[i] === "(") {
				if (depth++ === 0) withoutComments += `${text.slice(start, i)} `;
			} else if (text[i] === ")" && depth > 0 && --depth === 0) {
				start = i + 1;
			}
		}
		text = depth === 0 ? withoutComments + text.slice(start) : withoutComments;
	}
	const first = /^(\D*)(\d+)/.exec(text);
	if (first === null) return undefined;
	let day = Number(first[2]);
	let month = -1;
	for (const word of first[1].split(/[ \t\n\v\f\r]+/)) {
		if (word.length >= 3) month = monthNames.indexOf(word.slice(0, 3));
	}
	let tail = text.slice(first[0].length);
	let year: number | undefined;
	if (day > 31) {
		const numeric = /^\/[ \t\n\v\f\r]*([+-]?\d+)\/[ \t\n\v\f\r]*([+-]?\d+)/.exec(tail);
		if (numeric === null) return undefined;
		year = day;
		month = Number(numeric[1]) - 1;
		day = Number(numeric[2]);
		tail = tail.slice(numeric[0].length);
	} else if (month === -1 && tail.startsWith("/")) {
		const numeric = /^\/[ \t\n\v\f\r]*([+-]?\d+)\/?/.exec(tail);
		if (numeric === null) return undefined;
		month = day - 1;
		day = Number(numeric[1]);
		tail = tail.slice(numeric[0].length);
		if (tail.length === 0) return undefined;
	} else {
		tail = tail.replace(/^-?[ \t\n\v\f\r]*,?/, "");
		if (month === -1) {
			const word = /^([^\- ,\t\n\v\f\r]+)[\- ,\t\n\v\f\r]/.exec(tail);
			if (word === null) return undefined;
			month = monthNames.indexOf(word[1].slice(0, 3));
			tail = tail.slice(word[0].length);
		}
	}
	if (day < 1 || day > 31 || month < 0 || month > 11) return undefined;
	if (year === undefined && tail.length !== 0) {
		const candidate = /^[ \t\n\v\f\r]*([+-]?\d+)/.exec(tail);
		if (candidate === null) return undefined;
		const after = tail.slice(candidate[0].length);
		if (!after.startsWith(":")) {
			if (after.length !== 0 && !/^[ ,\t\n\v\f\r]/.test(after)) return undefined;
			year = Number(candidate[1]);
			tail = after.replace(/^(?:[ \t\n\v\f\r]at|[ ,\t\n\v\f\r])[ \t\n\v\f\r]*/, "");
		}
	} else if (tail.length !== 0) {
		if (!/^[ ,\t\n\v\f\r]/.test(tail)) return undefined;
		tail = tail.replace(/^(?:[ \t\n\v\f\r]at|[ ,\t\n\v\f\r])[ \t\n\v\f\r]*/, "");
	}
	let hour = 0;
	let minute = 0;
	let second = 0;
	const clock = /^[ \t\n\v\f\r]*([+-]?\d+):[ \t\n\v\f\r]*([+-]?\d+)(?::[ \t\n\v\f\r]*([+-]?\d+)|(?=[ \t\n\v\f\r]|$))/.exec(tail);
	if (clock !== null) {
		hour = Number(clock[1]);
		minute = Number(clock[2]);
		second = clock[3] === undefined ? 0 : Number(clock[3]);
		if (hour < 0 || hour > 23 || minute < 0 || minute > 59 || second < 0 || second > 59) return undefined;
		tail = tail.slice(clock[0].length).replace(/^[ \t\n\v\f\r]+/, "");
		if (tail.startsWith("am") || tail.startsWith("pm")) {
			if (hour > 12) return undefined;
			if (tail.startsWith("am")) hour = hour === 12 ? 0 : hour;
			else if (hour !== 12) hour += 12;
			tail = tail.slice(2).replace(/^[ \t\n\v\f\r]+/, "");
		}
		if (year === undefined) {
			const trailing = /^\d+/.exec(tail);
			if (trailing !== null) {
				year = Number(trailing[0]);
				tail = tail.slice(trailing[0].length).replace(/^[ \t\n\v\f\r]+/, "");
			}
		}
	} else if (/^[ \t\n\v\f\r]*[+-]?\d/.test(tail)) {
		return undefined;
	}
	let offset: number | undefined;
	if (tail.startsWith("gmt") || tail.startsWith("utc")) {
		offset = 0;
		tail = tail.slice(3);
	}
	if (tail.startsWith("+") || tail.startsWith("-")) {
		const zone = /^([+-])(\d+)(?::[ \t\n\v\f\r]*([+-]?\d+))?/.exec(tail);
		if (zone === null) return undefined;
		const zoneHours = Number(zone[2]);
		if (zoneHours > 9959) return undefined;
		offset = zone[3] !== undefined ? zoneHours * 60 + Number(zone[3])
			: zoneHours >= 24 ? Math.floor(zoneHours / 100) * 60 + zoneHours % 100 : zoneHours * 60;
		if (zone[1] === "-") offset = -offset;
		tail = tail.slice(zone[0].length);
	} else {
		const zone = /^(?:ut|gmt|[ecmp][sd]t)/.exec(tail)?.[0];
		if (zone !== undefined) {
			offset = dateZones[zone];
			tail = tail.slice(zone.length);
		}
	}
	tail = tail.replace(/^[ \t\n\v\f\r]+|[ \t\n\v\f\r]+$/g, "");
	if (year === undefined && /^[+-]?\d+$/.test(tail)) {
		year = Number(tail);
		tail = "";
	}
	if (tail.length !== 0) return undefined;
	year ??= 2000;
	if (year <= -2147483648 || year >= 2147483647) return undefined;
	if (year >= 0 && year < 100) year += year < 50 ? 2000 : 1900;
	const timestamp = offset === undefined ? new Date(year, month, day, hour, minute, second).getTime()
		: Date.UTC(year, month, day, hour, minute, second) - offset * 60000;
	return Number.isFinite(timestamp) ? timestamp : undefined;
}

function expiration(value: unknown): number | undefined {
	if (value === undefined || value === null) return undefined;
	if (value instanceof Date) {
		const time = dateGetTime.call(value);
		if (!Number.isFinite(time)) throw new RangeError("expires must be a valid Date (or Number)");
		return time;
	}
	if (typeof value === "number") {
		if (!Number.isFinite(value)) throw new RangeError("expires must be a valid Number (or Date)");
		const time = Math.trunc(value * 1000);
		return time <= -maxInt64 ? undefined : Math.min(time, maxInt64);
	}
	if (typeof value === "string") {
		const time = parseCookieDate(value);
		// The options overload rejects the legacy parser's zero result; a header
		// Expires attribute and numeric/Date inputs still accept the epoch.
		if (time === undefined || time === 0) throw new TypeError("Invalid cookie expiration date");
		return time;
	}
	throw invalidArgValue("expires", value, "Invalid expires value. Must be a Date or a number");
}

function option(options: object, key: string): unknown {
	return Reflect.has(options, key) ? Reflect.get(options, key) : undefined;
}

function withOptions(options: unknown, name: string, value: string, readName = false): CookieState {
	if (options == null) return validateCookie(defaultCookie(name, value));
	if (!isObject(options)) throw new TypeError("Options must be an object");
	if (readName) {
		if (Reflect.has(options, "name")) name = usvString(Reflect.get(options, "name"));
		if (name.length === 0) throw new TypeError("name is required");
		if (Reflect.has(options, "value")) value = usvString(Reflect.get(options, "value"));
	}
	const cookie = defaultCookie(name, value);
	const domain = option(options, "domain");
	if (domain != null) cookie.domain = usvString(domain);
	const path = option(options, "path");
	if (path != null) cookie.path = usvString(path);
	cookie.expires = expiration(option(options, "expires"));
	const maxAge = option(options, "maxAge");
	if (typeof maxAge === "number" && !Number.isNaN(maxAge)) cookie.maxAge = maxAge;
	cookie.secure = Boolean(option(options, "secure"));
	cookie.httpOnly = Boolean(option(options, "httpOnly"));
	cookie.partitioned = Boolean(option(options, "partitioned"));
	const sameSite = option(options, "sameSite");
	if (sameSite != null) {
		const parsed = asSameSite(usvString(sameSite));
		if (parsed === undefined) throw invalidSameSite();
		cookie.sameSite = parsed;
	}
	return validateCookie(cookie);
}

function parseSetCookie(text: string): CookieState {
	if (/^[ \t]|[ \t]$|[\x00\n\r\u0100-\uffff]/.test(text)) {
		throw new TypeError("cookie string is not a valid HTTP header value");
	}
	if (text.length < 2) throw new TypeError("Invalid cookie string: empty");
	const firstSemicolon = text.indexOf(";");
	const pair = firstSemicolon === -1 ? text : text.slice(0, firstSemicolon);
	const equals = pair.indexOf("=");
	if (equals === -1) throw new TypeError("Invalid cookie string: no '=' found");
	const name = trimASCII(pair.slice(0, equals));
	if (name.length === 0) throw new TypeError("Invalid cookie string: name cannot be empty");
	const cookie = defaultCookie(name, trimASCII(pair.slice(equals + 1)));
	for (let separator = firstSemicolon; separator !== -1;) {
		const start = separator + 1;
		separator = text.indexOf(";", start);
		const attr = text.slice(start, separator === -1 ? text.length : separator);
		const assignment = attr.indexOf("=");
		const key = asciiLower(trimASCII(assignment < 0 ? attr : attr.slice(0, assignment)));
		const value = assignment < 0 ? "" : trimASCII(attr.slice(assignment + 1));
		switch (key) {
			case "domain": if (value.length !== 0) cookie.domain = asciiLower(value); break;
			case "path": if (value.startsWith("/")) cookie.path = value; break;
			case "expires": cookie.expires = parseCookieDate(value) ?? cookie.expires; break;
			case "max-age": {
				const digits = /^([+-]?)0*(\d+)/.exec(value);
				if (digits !== null && digits[2].length <= 19) {
					const age = BigInt(digits[1] + digits[2]);
					if (age >= -9223372036854775808n && age <= 9223372036854775807n) cookie.maxAge = Number(age);
				}
				break;
			}
			case "secure": cookie.secure = true; break;
			case "httponly": cookie.httpOnly = true; break;
			case "partitioned": cookie.partitioned = true; break;
			case "samesite": cookie.sameSite = asSameSite(asciiLower(value)) ?? cookie.sameSite; break;
		}
	}
	return validateCookie(cookie);
}

function serializeCookie(cookie: CookieState): string {
	let result = `${cookie.name}=${encodeURIComponent(cookie.value)}`;
	if (cookie.domain) result += `; Domain=${cookie.domain}`;
	if (cookie.path) result += `; Path=${cookie.path}`;
	if (cookie.expires !== undefined) {
		let date = dateToUTCString.call(new Date(cookie.expires));
		if (date === "Invalid Date") {
			// Gregorian dates repeat every 400 years. The native formatter can print
			// dates a little past the range of a JS Date object.
			const cycle = 146097 * 86400000;
			if (Math.abs(cookie.expires) <= 8640000000000000 + 86400000) {
				const years = Math.trunc(cookie.expires / cycle);
				const shifted = new Date(cookie.expires - years * cycle);
				date = dateToUTCString.call(shifted).replace(/-?\d+(?= \d{2}:)/, `${shifted.getUTCFullYear() + years * 400}`);
			} else date = "Sun, 00 Jan 0000 00:00:00 GMT";
		}
		result += `; Expires=${date}`;
	}
	if (cookie.maxAge !== undefined) result += `; Max-Age=${cookie.maxAge}`;
	if (cookie.secure) result += "; Secure";
	if (cookie.httpOnly) result += "; HttpOnly";
	if (cookie.partitioned) result += "; Partitioned";
	result += `; SameSite=${upperSite[cookie.sameSite]}`;
	return result;
}

let cookieStateOf: (value: unknown) => CookieState | undefined;

function receiverError(owner: string, member: string): Error {
	return codedError("ERR_INVALID_THIS", `Can only call ${owner}.${member} on instances of ${owner}`, TypeError);
}

function checkedCookie(receiver: unknown, member: string): CookieState {
	const cookie = cookieStateOf(receiver);
	if (cookie === undefined) throw receiverError("Cookie", member);
	return cookie;
}

export class Cookie {
	#cookie: CookieState;

	static {
		cookieStateOf = value => isObject(value) && #cookie in value ? value.#cookie : undefined;
	}

	constructor(name: unknown, value?: unknown, options: unknown = undefined) {
		if (arguments.length === 1 && typeof name === "string") {
			this.#cookie = parseSetCookie(name.toWellFormed());
		} else if (arguments.length === 1 && isObject(name)) {
			this.#cookie = withOptions(name, "", "", true);
		} else if (arguments.length >= 2) {
			const converted = usvString(name);
			if (converted.length === 0) throw new TypeError("name is required");
			this.#cookie = withOptions(options, converted, usvString(value));
		} else throw notEnoughArguments();
	}

	static parse(input: unknown): Cookie {
		if (arguments.length === 0) throw notEnoughArguments();
		const text = `${input}`;
		if (text.length === 0) throw new TypeError("Invalid cookie name: contains invalid characters");
		return new Cookie(text);
	}

	static from(name: unknown, value: unknown, options?: unknown): Cookie {
		if (arguments.length < 2) throw notEnoughArguments();
		return new Cookie(name, value, isObject(options) ? options : undefined);
	}

	get name(): string { return checkedCookie(this, "name").name; }
	get value(): string { return checkedCookie(this, "value").value; }
	set value(value: unknown) { checkedCookie(this, "value").value = usvString(value); }
	get domain(): string | null { return checkedCookie(this, "domain").domain; }
	set domain(value: unknown) {
		const cookie = checkedCookie(this, "domain");
		const domain = usvString(value);
		validateField("domain", !/[^a-z0-9.\-]/.test(domain));
		cookie.domain = domain;
	}
	get path(): string { return checkedCookie(this, "path").path; }
	set path(value: unknown) {
		const cookie = checkedCookie(this, "path");
		const path = usvString(value);
		validateField("path", !/[^ -:\x3d-\x7e]/.test(path));
		cookie.path = path;
	}
	get expires(): Date | undefined {
		const cookie = checkedCookie(this, "expires");
		if (cookie.expires === undefined) return undefined;
		if (cookie.expiresObject === undefined || dateGetTime.call(cookie.expiresObject) !== cookie.expires) {
			cookie.expiresObject = new Date(cookie.expires);
		}
		return cookie.expiresObject;
	}
	set expires(value: unknown) {
		const cookie = checkedCookie(this, "expires");
		cookie.expires = expiration(value);
		cookie.expiresObject = undefined;
	}
	get maxAge(): number | undefined { return checkedCookie(this, "maxAge").maxAge; }
	set maxAge(value: number | null | undefined) {
		const cookie = checkedCookie(this, "maxAge");
		if (value == null) cookie.maxAge = undefined;
		else {
			const age = +value;
			if (!Number.isFinite(age)) throw new TypeError("The provided value is non-finite");
			cookie.maxAge = age;
		}
	}
	get secure(): boolean { return checkedCookie(this, "secure").secure; }
	set secure(value: unknown) { checkedCookie(this, "secure").secure = Boolean(value); }
	get httpOnly(): boolean { return checkedCookie(this, "httpOnly").httpOnly; }
	set httpOnly(value: unknown) { checkedCookie(this, "httpOnly").httpOnly = Boolean(value); }
	get sameSite(): CookieSameSite { return checkedCookie(this, "sameSite").sameSite; }
	set sameSite(value: unknown) {
		const cookie = checkedCookie(this, "sameSite");
		const parsed = asSameSite(asciiLower(usvString(value)));
		if (parsed === undefined) throw invalidSameSite();
		cookie.sameSite = parsed;
	}
	get partitioned(): boolean { return checkedCookie(this, "partitioned").partitioned; }
	set partitioned(value: unknown) { checkedCookie(this, "partitioned").partitioned = Boolean(value); }

	isExpired(): boolean {
		const cookie = checkedCookie(this, "isExpired");
		if (cookie.maxAge !== undefined) return cookie.maxAge <= 0;
		return cookie.expires !== undefined && Date.now() > cookie.expires;
	}
	toString(): string { return serializeCookie(checkedCookie(this, "toString")); }
	toJSON(): CookieJSON {
		const cookie = checkedCookie(this, "toJSON");
		const result: CookieJSON = Object.create(null);
		result.name = cookie.name;
		result.value = cookie.value;
		if (cookie.domain) result.domain = cookie.domain;
		result.path = cookie.path;
		if (cookie.expires !== undefined) result.expires = new Date(cookie.expires);
		if (cookie.maxAge !== undefined) result.maxAge = cookie.maxAge;
		result.secure = cookie.secure;
		result.sameSite = cookie.sameSite;
		result.httpOnly = cookie.httpOnly;
		result.partitioned = cookie.partitioned;
		return result;
	}
	serialize(): string { return serializeCookie(checkedCookie(this, "serialize")); }
}

// Decode the Cookie header's values, not its names. Invalid byte sequences get
// one replacement for the consumed prefix, while literal UTF-8 is left intact.
function decodeCookieValue(text: string): string {
	if (!text.includes("%")) return text.toWellFormed();
	const bytes = Buffer.from(text);
	let result = "";
	let i = 0;
	while (i < bytes.length) {
		if (bytes[i] !== 37) {
			const start = i++;
			while (i < bytes.length && bytes[i] !== 37) i++;
			result += bytes.toString("utf8", start, i);
			continue;
		}
		const first = escapeByte(bytes, i);
		if (first < 0) {
			result += "\ufffd";
			i += i + 2 < bytes.length ? 3 : 1;
			continue;
		}
		i += 3;
		if (first < 128) {
			result += String.fromCharCode(first);
			continue;
		}
		const width = first < 192 || first >= 248 ? 0 : first < 224 ? 2 : first < 240 ? 3 : 4;
		let scalar = first & (127 >> width);
		let n = 1;
		for (; n < width && bytes[i] === 37; n++) {
			const byte = escapeByte(bytes, i);
			if (byte < 128 || byte > 191) break;
			scalar = (scalar << 6) | (byte & 63);
			i += 3;
		}
		result += width === n && scalar >= (width === 2 ? 128 : width === 3 ? 2048 : 65536)
			&& scalar <= 0x10ffff && !(scalar >= 0xd800 && scalar <= 0xdfff) ? String.fromCodePoint(scalar) : "\ufffd";
	}
	return result;
}

function escapeByte(bytes: Uint8Array, index: number): number {
	if (index + 2 >= bytes.length) return -1;
	let value = 0;
	for (let i = index + 1; i <= index + 2; i++) {
		const ch = bytes[i];
		const lower = ch | 32;
		if (ch >= 48 && ch <= 57) value = (value << 4) | (ch - 48);
		else if (lower >= 97 && lower <= 102) value = (value << 4) | (lower - 87);
		else return -1;
	}
	return value;
}

type CookiePair = [string, string];
interface MapState {
	original: CookiePair[];
	modified: CookieState[];
}

function originalCookies(input: unknown): CookiePair[] {
	const result: CookiePair[] = [];
	if (input == null) return result;
	if (typeof input === "string") {
		const hasEscapes = input.includes("%");
		for (const pair of input.split(";")) {
			const equals = pair.indexOf("=");
			if (equals === -1) continue;
			const name = trimASCII(pair.slice(0, equals));
			if (name.length === 0) continue;
			let value = trimASCII(pair.slice(equals + 1));
			if (hasEscapes) value = decodeCookieValue(value);
			result.push([name, value]);
		}
	} else if (!isProxy(input) && Array.isArray(input)) {
		const length = input.length;
		for (let i = 0; i < length; i++) {
			const pair: unknown = input[i];
			if (isProxy(pair) || !Array.isArray(pair)) throw new TypeError("Expected each element to be an array of two strings");
			if (pair.length !== 2) throw new TypeError("Expected arrays of exactly two strings");
			const first: unknown = pair[0];
			const second: unknown = pair[1];
			result.push([`${first}`, `${second}`]);
		}
	} else if (isObject(input)) {
		for (const key of Object.getOwnPropertyNames(input)) result.push([key, `${Reflect.get(input, key)}`]);
	} else throw new TypeError("Invalid initializer type");
	return result;
}

function findCookie(map: MapState, name: string): string | null {
	for (const row of map.modified) if (row.name === name) return row.value || null;
	for (const row of map.original) if (row[0] === name) return row[1];
	return null;
}

function removeCookie(map: MapState, name: string): void {
	const original = map.original;
	let next = 0;
	for (let i = 0; i < original.length; i++) {
		const row = original[i];
		if (row[0] === name) continue;
		if (i !== next) original[next] = row;
		next++;
	}
	if (next !== original.length) original.length = next;
	for (let i = 0; i < map.modified.length; i++) {
		if (map.modified[i].name !== name) continue;
		map.modified.splice(i, 1);
		break;
	}
}

interface CookieMapIterator<T> extends IterableIterator<T> {}

class CookieMapIterator<T> {
	#map: MapState | undefined;
	#project: (name: string, value: string) => T;
	#index = 0;

	constructor(map: MapState, project: (name: string, value: string) => T) {
		this.#map = map;
		this.#project = project;
	}

	next(): IteratorResult<T> {
		if (!isObject(this) || !(#map in this)) throw new TypeError("Type error");
		const map = this.#map;
		if (map !== undefined) {
			while (this.#index < map.modified.length) {
				const { name, value } = map.modified[this.#index++];
				if (value !== "") return { value: this.#project(name, value), done: false };
			}
			const row = map.original[this.#index++ - map.modified.length];
			if (row !== undefined) return { value: this.#project(row[0], row[1]), done: false };
			this.#map = undefined;
		}
		return { value: undefined, done: true };
	}
}

ObjectSetPrototypeOf(CookieMapIterator.prototype, Iterator.prototype);
ReflectDeleteProperty(CookieMapIterator.prototype, "constructor");
webidl(CookieMapIterator, "CookieMap Iterator", ["next"]);

const entryOf = (name: string, value: string): CookiePair => [name, value];
const keyOf = (name: string): string => name;
const valueOf = (_: string, value: string): string => value;

let mapStateOf: (value: unknown) => MapState | undefined;

function checkedMap(receiver: unknown, member: string): MapState {
	const map = mapStateOf(receiver);
	if (map === undefined) {
		if (member === "size") throw new TypeError("Type error");
		throw receiverError("CookieMap", member);
	}
	return map;
}

export interface CookieMap extends Iterable<CookiePair> {}
export class CookieMap {
	#map: MapState;

	static {
		mapStateOf = value => isObject(value) && #map in value ? value.#map : undefined;
	}

	constructor(init?: unknown) {
		this.#map = { original: originalCookies(init), modified: [] };
	}

	get(name: unknown): string | null {
		const map = checkedMap(this, "get");
		return arguments.length === 0 ? null : findCookie(map, usvString(name));
	}

	toSetCookieHeaders(): string[] {
		return checkedMap(this, "toSetCookieHeaders").modified.map(serializeCookie);
	}

	has(name: unknown): boolean {
		const map = checkedMap(this, "has");
		return arguments.length !== 0 && findCookie(map, usvString(name)) !== null;
	}

	set(name?: unknown, value?: unknown, options: unknown = undefined): void {
		const map = checkedMap(this, "set");
		if (arguments.length === 0) return;
		let state = cookieStateOf(name);
		if (state === undefined) {
			if (isObject(name)) state = withOptions(name, "", "", true);
			else {
				if (arguments.length < 2) throw notEnoughArguments();
				state = withOptions(options, usvString(name), usvString(value));
			}
		}
		removeCookie(map, state.name);
		map.modified.push(state);
	}

	delete(name?: unknown, options: unknown = undefined): void {
		const map = checkedMap(this, "delete");
		if (arguments.length === 0) return;
		if (isObject(name)) {
			options = name;
			name = undefined;
		} else if (arguments.length >= 2 && !isObject(options)) throw new TypeError("Options must be an object");
		let path = "/";
		let domain: string | null = null;
		if (isObject(options)) {
			if (name === undefined) name = option(options, "name");
			const domainValue = option(options, "domain");
			if (domainValue != null) domain = usvString(domainValue);
			const pathValue = option(options, "path");
			if (pathValue != null) path = usvString(pathValue);
		}
		if (typeof name !== "string") throw new TypeError("Cookie name is required");
		const key = name.toWellFormed();
		removeCookie(map, key);
		const deleted = defaultCookie(key, "");
		deleted.path = path;
		deleted.domain = domain;
		deleted.expires = 1;
		deleted.secure = /^__(?:host|secure)-/i.test(key);
		map.modified.push(validateCookie(deleted));
	}

	entries(): IterableIterator<CookiePair> { return new CookieMapIterator(checkedMap(this, "entries"), entryOf); }
	keys(): IterableIterator<string> { return new CookieMapIterator(checkedMap(this, "keys"), keyOf); }
	values(): IterableIterator<string> { return new CookieMapIterator(checkedMap(this, "values"), valueOf); }

	forEach(callback: unknown, thisArg: unknown = undefined): void {
		const map = checkedMap(this, "forEach");
		if (typeof callback !== "function") throw codedError("ERR_INVALID_ARG_TYPE", "Cannot call callback on a non-function", TypeError);
		let i = 0;
		while (i < map.modified.length + map.original.length) {
			if (i < map.modified.length) {
				const { name, value } = map.modified[i++];
				if (value !== "") Reflect.apply(callback, thisArg, [value, name, this]);
			} else {
				const [name, value] = map.original[i++ - map.modified.length];
				Reflect.apply(callback, thisArg, [value, name, this]);
			}
		}
	}

	toJSON(): Record<string, string> {
		const map = checkedMap(this, "toJSON");
		const result: Record<string, string> = {};
		for (const { name, value } of map.modified) {
			if (value !== "") defineStreamProperty(result, name, { value, enumerable: true, writable: true, configurable: true });
		}
		for (const [name, value] of map.original) {
			if (!Object.hasOwn(result, name)) defineStreamProperty(result, name, { value, enumerable: true, writable: true, configurable: true });
		}
		return result;
	}

	get size(): number {
		const map = checkedMap(this, "size");
		let size = map.original.length;
		for (const { value } of map.modified) if (value !== "") size++;
		return size;
	}
}

webidl(Cookie, "Cookie", ["name", "value", "domain", "path", "expires", "maxAge", "secure", "httpOnly", "sameSite", "partitioned", "isExpired", "toString", "toJSON", "serialize"]);
defineStreamProperty(Cookie, "parse", { enumerable: true, configurable: false });
defineStreamProperty(Cookie, "from", { enumerable: true, configurable: false });
defineStreamProperty(CookieMap.prototype, Symbol.iterator, { value: CookieMap.prototype.entries, writable: true, configurable: true });
webidl(CookieMap, "CookieMap", ["get", "toSetCookieHeaders", "has", "set", "delete", "entries", "keys", "values", "forEach", "toJSON"]);
webidl(CookieMap, null, ["size"], false);
