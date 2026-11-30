// Bun's runtime utilities (BunObject.cpp and escapeHTML.cpp).
import * as sys from "py:sys";
import { codedError, invalidArgType } from "internal:errors";
import { nanoseconds as realNanoseconds } from "internal:loop";
import { mockClock, mockedHrtimeBigint } from "internal:mock-clock";
import { posix, win32 } from "node:path";
import { URL } from "node:url";
import { ObjectGetOwnPropertyDescriptor } from "internal:primordials";

export { wrapAnsi } from "internal:bun/display";

/** Nanoseconds elapsed on the VM's monotonic clock, or on the fake clock when enabled. */
export function nanoseconds(): number {
	if (!mockClock.active) return realNanoseconds();
	const ns = mockClock.ms * 1e6 + mockClock.ns;
	return Number.isSafeInteger(ns) ? ns : Number(mockedHrtimeBigint());
}

const platform: string = sys.platform;
const windows = platform === "win32";
const urlProtocol = ObjectGetOwnPropertyDescriptor(URL.prototype, "protocol")!.get!;
const urlHostname = ObjectGetOwnPropertyDescriptor(URL.prototype, "hostname")!.get!;
const urlPathname = ObjectGetOwnPropertyDescriptor(URL.prototype, "pathname")!.get!;

/** Convert a file URL to a path. URL-like objects are not accepted. */
export function fileURLToPath(input?: unknown): string {
	const url = typeof input === "string" ? URL.parse(input) : input;
	let protocol: string;
	if (url === null && typeof input === "string") {
		protocol = "";
	} else {
		try {
			protocol = urlProtocol.call(url);
		} catch {
			throw invalidArgType("url", "string", input);
		}
	}
	if (protocol !== "file:") throw codedError("ERR_INVALID_URL_SCHEME", "The URL must be of scheme file", TypeError);
	const host: string = urlHostname.call(url);
	if (!windows && host !== "" && host !== "localhost") {
		throw codedError("ERR_INVALID_FILE_URL_HOST", `File URL host must be "localhost" or empty on ${platform}`, TypeError);
	}

	let path: string = urlPathname.call(url);
	if (path.includes("%")) {
		if (/%2f/i.test(path) || (windows && /%5c/i.test(path))) {
			const separators = windows ? "\\ or /" : "/";
			throw codedError("ERR_INVALID_FILE_URL_PATH", `File URL path must not include encoded ${separators} characters`, TypeError);
		}
		// WebKit leaves malformed percent escapes literal, but an invalid UTF-8
		// byte sequence makes the entire decoded pathname empty.
		try {
			path = decodeURIComponent(path.replace(/%(?![0-9a-f]{2})/gi, "%25"));
		} catch {
			path = "";
		}
	}
	if (!windows) return path;
	path = path.replace(/\//g, "\\");
	if (host !== "" && host !== "localhost") return `\\\\${host}${path}`;
	if (/^\\[a-z]:\\/i.test(path)) return path.slice(1);
	throw codedError("ERR_INVALID_FILE_URL_PATH", "File URL path must be an absolute path", TypeError);
}

/** Resolve a filesystem path and convert it to a file URL. */
export function pathToFileURL(input?: unknown): URL {
	let path = `${input}`;
	if (windows) {
		if (!/^(?:[a-z]:[/\\]|[/\\]{2})/i.test(path)) {
			const trailing = /[/\\]$/.test(path);
			path = win32.resolve(path);
			if (trailing && !path.endsWith("\\")) path += "\\";
		}
		path = path.replace(/\\/g, "/");
	} else if (!path.startsWith("/")) {
		const trailing = path.endsWith("/");
		path = posix.resolve(path);
		if (trailing && !path.endsWith("/")) path += "/";
	}

	// Keep absolute paths intact until the URL parser canonicalizes dot segments;
	// path.resolve would discard repeated separators, which are observable here.
	path = path.replace(/[\x01-\x08\x0b\x0c\x0e-\x1f]+$/, "").replace(/[\x00-\x20"#%<>?\[\\\]^`{|}~\x7f]/g, (c) =>
		`%${c.charCodeAt(0).toString(16).toUpperCase().padStart(2, "0")}`);
	if (windows && path.startsWith("//")) return new URL(`file:${path}`);
	return new URL(`file://${path.startsWith("/") ? "" : "/"}${path}`);
}

const htmlEntities: Record<string, string> = { '"': "&quot;", "&": "&amp;", "'": "&#x27;", "<": "&lt;", ">": "&gt;" };

/** Convert input to a string, then escape the five HTML metacharacters. */
export function escapeHTML(input?: unknown, _unused?: unknown): string {
	return `${input}`.replace(/["&'<>]/g, (c) => htmlEntities[c]);
}
