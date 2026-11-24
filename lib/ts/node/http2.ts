// node:http2 — the HTTP/2 client.
//
// `connect` opens a `ClientHttp2Session`: over TLS with ALPN `h2` for `https:`, and as
// cleartext HTTP/2 with prior knowledge for `http:`. `session.request()` returns a
// `ClientHttp2Stream`, a `Duplex` whose writable side is the request body and whose
// readable side is the response, with `response`, `headers`, `trailers`, `data`, `end`,
// `aborted`, `error` and `close` events as Node's client emits them.
//
// The server side is not implemented: `createServer`, `createSecureServer` and
// `performServerHandshake` throw `ERR_NOT_IMPLEMENTED` rather than handing back a server
// that never answers. x2 differences: no server APIs, no `Http2ServerRequest`/
// `Http2ServerResponse`, no server push, and `request()` takes a headers object only.

import { Buffer } from "node:buffer";
import { codedError, invalidArgType } from "internal:errors";
import { constants } from "internal:http2/constants";
import { encodeSettings, FRAME_HEADER_SIZE } from "internal:http2/frames";
import {
	ClientHttp2Session,
	ClientHttp2Stream,
	connect,
	type IncomingHeaders,
	sensitiveHeaders,
} from "internal:http2/session";

/** A settings bag: the keys `getDefaultSettings` names, plus Node's `maxHeaderSize` alias. */
export type Settings = Record<string, number | boolean | Dynamic>;

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** The settings this module packs, in ascending identifier order, with their legal bounds. */
const PACKABLE_SETTINGS: readonly { id: number; name: string; min: number; max: number; boolean: boolean }[] = [
	{ id: 1, name: "headerTableSize", min: 0, max: 4294967295, boolean: false },
	{ id: 2, name: "enablePush", min: 0, max: 1, boolean: true },
	{ id: 3, name: "maxConcurrentStreams", min: 0, max: 4294967295, boolean: false },
	{ id: 4, name: "initialWindowSize", min: 0, max: 2147483647, boolean: false },
	{ id: 5, name: "maxFrameSize", min: 16384, max: 16777215, boolean: false },
	{ id: 6, name: "maxHeaderListSize", min: 0, max: 4294967295, boolean: false },
	{ id: 8, name: "enableConnectProtocol", min: 0, max: 1, boolean: true },
];

/** The error Node raises for a setting outside its legal range or of the wrong type. */
function invalidSettingValue(name: string, value: Dynamic): Error {
	const kind = PACKABLE_SETTINGS.find((setting) => setting.name === name);
	const Base = kind && kind.boolean ? TypeError : RangeError;
	return codedError("ERR_HTTP2_INVALID_SETTING_VALUE", `Invalid value for setting "${name}": ${String(value)}`, Base);
}

/** Checks every setting `settings` names against its bounds, as Node does before packing. */
function validateSettings(settings: Settings): void {
	if (settings === null || typeof settings !== "object" || Array.isArray(settings)) {
		throw invalidArgType("settings", "Object", settings);
	}
	for (const { name, min, max, boolean } of PACKABLE_SETTINGS) {
		const value = settings[name];
		if (value === undefined) continue;
		if (boolean) {
			if (typeof value !== "boolean") throw invalidSettingValue(name, value);
			continue;
		}
		if (typeof value !== "number" || !(value >= min && value <= max)) throw invalidSettingValue(name, value);
	}
	if (settings.maxHeaderSize !== undefined) {
		const value = settings.maxHeaderSize;
		if (typeof value !== "number" || !(value >= 0 && value <= 4294967295)) {
			throw invalidSettingValue("maxHeaderSize", value);
		}
	}
	if (settings.customSettings !== undefined) {
		if (settings.customSettings === null || typeof settings.customSettings !== "object") {
			throw invalidArgType("customSettings", "Object", settings.customSettings);
		}
		const custom = settings.customSettings as Record<string, number>;
		let count = 0;
		for (const id in custom) {
			count++;
			const numeric = Number(id);
			if (!(numeric >= 0 && numeric <= 0xffff)) throw invalidSettingValue("customSettings:id", numeric);
			const value = custom[id];
			if (typeof value !== "number" || !(value >= 0 && value <= 2147483647)) {
				throw invalidSettingValue("customSettings:value", value);
			}
		}
		if (count > 10) {
			throw codedError("ERR_HTTP2_TOO_MANY_CUSTOM_SETTINGS", "Number of custom settings exceeds MAX_ADDITIONAL_SETTINGS");
		}
	}
}

/** `http2.getDefaultSettings()`: every setting at the value RFC 9113 gives it. */
export function getDefaultSettings(): Settings {
	return {
		headerTableSize: 4096,
		enablePush: true,
		initialWindowSize: 65535,
		maxFrameSize: 16384,
		maxConcurrentStreams: 4294967295,
		maxHeaderSize: 65535,
		maxHeaderListSize: 65535,
		enableConnectProtocol: false,
	};
}

/** `http2.getPackedSettings(settings)`: the six-bytes-per-setting SETTINGS payload. */
export function getPackedSettings(settings: Settings): Buffer {
	validateSettings(settings);
	const entries: [number, number][] = [];
	for (const { id, name, boolean } of PACKABLE_SETTINGS) {
		const value = name === "maxHeaderListSize" && settings.maxHeaderSize !== undefined ? settings.maxHeaderSize : settings[name];
		if (value === undefined) continue;
		entries.push([id, boolean ? (value ? 1 : 0) : Math.floor(value as number)]);
	}
	if (settings.customSettings !== undefined) {
		const custom = settings.customSettings as Record<string, number>;
		for (const id in custom) entries.push([Number(id), custom[id]]);
	}
	return encodeSettings(entries, false).subarray(FRAME_HEADER_SIZE);
}

/** `http2.getUnpackedSettings(buf)`: the settings a packed payload carries. */
export function getUnpackedSettings(buffer: Dynamic, options: Dynamic = {}): Settings {
	if (buffer === null || typeof buffer !== "object" || typeof buffer.length !== "number") {
		throw invalidArgType("buf", ["Buffer", "TypedArray"], buffer);
	}
	if (buffer.length % 6 !== 0) {
		throw codedError("ERR_HTTP2_INVALID_PACKED_SETTINGS_LENGTH", "Packed settings length must be a multiple of six", RangeError);
	}
	const settings: Settings = {};
	for (let at = 0; at < buffer.length; at += 6) {
		const id = buffer.readUInt16BE(at);
		const value = buffer.readUInt32BE(at + 2);
		switch (id) {
			case 1:
				settings.headerTableSize = value;
				break;
			case 2:
				settings.enablePush = value !== 0;
				break;
			case 3:
				settings.maxConcurrentStreams = value;
				break;
			case 4:
				settings.initialWindowSize = value;
				break;
			case 5:
				settings.maxFrameSize = value;
				break;
			case 6:
				settings.maxHeaderSize = value;
				settings.maxHeaderListSize = value;
				break;
			case 8:
				settings.enableConnectProtocol = value !== 0;
				break;
			default: {
				let custom = settings.customSettings as Record<string, number> | undefined;
				if (custom === undefined) {
					custom = {};
					settings.customSettings = custom;
				}
				custom[id] = value;
			}
		}
	}
	if (options !== null && options !== undefined && options.validate) validateSettings(settings);
	return settings;
}

/** The HTTP/2 server is out of scope for x2's client-side module. */
export function createServer(): never {
	throw codedError("ERR_NOT_IMPLEMENTED", "HTTP/2 servers are not implemented");
}

/** The HTTP/2 secure server is out of scope for x2's client-side module. */
export function createSecureServer(): never {
	throw codedError("ERR_NOT_IMPLEMENTED", "HTTP/2 servers are not implemented");
}

/** Taking over an established socket is out of scope for x2's client-side module. */
export function performServerHandshake(): never {
	throw codedError("ERR_NOT_IMPLEMENTED", "HTTP/2 servers are not implemented");
}

const exported: Dynamic = {
	connect,
	constants,
	createServer,
	createSecureServer,
	getDefaultSettings,
	getPackedSettings,
	getUnpackedSettings,
	performServerHandshake,
	sensitiveHeaders,
	ClientHttp2Session,
	ClientHttp2Stream,
};

export { connect, constants, sensitiveHeaders, ClientHttp2Session, ClientHttp2Stream, type IncomingHeaders };
export default exported;
