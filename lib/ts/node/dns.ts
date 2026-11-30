// node:dns — name resolution through the operating system's resolver (`dns.lookup`,
// lib/dns.js): `internal:net` submits `uv_getaddrinfo` to libuv's pool; the owner's I/O
// phase runs the completion without ever blocking the JS thread. Results keep the
// resolver's order (`verbatim`, Node's default) unless `order` or `setDefaultResultOrder`
// ask for IPv4 or IPv6 first. Errors are Node's: `getaddrinfo ENOTFOUND host` with `errno`,
// `code`, `syscall` and `hostname`.
//
// Not here: the c-ares resolver (`resolve*`, `reverse`, `Resolver`, `setServers`) and
// `lookupService`.

import * as native from "internal:net";
import { nextTick } from "internal:loop";
import { invalidArgType, invalidArgValue, lookupErrorCode } from "internal:errors";
import { isIP } from "internal:ip";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

interface Address {
	address: string;
	family: number;
}

const aiFlags = native.aiFlags() as number[];
const addrconfig = aiFlags[0], v4mapped = aiFlags[1], all = aiFlags[2];
export const ADDRCONFIG: number = addrconfig;
export const V4MAPPED: number = v4mapped;
export const ALL: number = all;

export const NODATA = "ENODATA";
export const FORMERR = "EFORMERR";
export const SERVFAIL = "ESERVFAIL";
export const NOTFOUND = "ENOTFOUND";
export const NOTIMP = "ENOTIMP";
export const REFUSED = "EREFUSED";
export const BADQUERY = "EBADQUERY";
export const BADNAME = "EBADNAME";
export const BADFAMILY = "EBADFAMILY";
export const BADRESP = "EBADRESP";
export const CONNREFUSED = "ECONNREFUSED";
export const TIMEOUT = "ETIMEOUT";
export const EOF = "EOF";
export const FILE = "EFILE";
export const NOMEM = "ENOMEM";
export const DESTRUCTION = "EDESTRUCTION";
export const BADSTR = "EBADSTR";
export const BADFLAGS = "EBADFLAGS";
export const NONAME = "ENONAME";
export const BADHINTS = "EBADHINTS";
export const NOTINITIALIZED = "ENOTINITIALIZED";
export const LOADIPHLPAPI = "ELOADIPHLPAPI";
export const ADDRGETNETWORKPARAMS = "EADDRGETNETWORKPARAMS";
export const CANCELLED = "ECANCELLED";

let defaultResultOrder = "verbatim";

export function getDefaultResultOrder(): string {
	return defaultResultOrder;
}

export function setDefaultResultOrder(order: string): void {
	if (order !== "verbatim" && order !== "ipv4first" && order !== "ipv6first") throw invalidArgValue("dnsOrder", order);
	defaultResultOrder = order;
}

function dnsException(status: number, syscall: string, hostname: string): Dynamic {
	const code = lookupErrorCode(status);
	const err: Dynamic = new Error(`${syscall} ${code}${hostname ? ` ${hostname}` : ""}`);
	err.errno = status;
	err.code = code;
	err.syscall = syscall;
	if (hostname) err.hostname = hostname;
	return err;
}

function sortAddresses(addresses: Address[], order: string): Address[] {
	if (order === "ipv4first") return addresses.filter(a => a.family === 4).concat(addresses.filter(a => a.family === 6));
	if (order === "ipv6first") return addresses.filter(a => a.family === 6).concat(addresses.filter(a => a.family === 4));
	return addresses;
}

interface LookupOptions {
	family: number;
	hints: number;
	all: boolean;
	order: string;
}

function lookupOptions(options: Dynamic): LookupOptions {
	let family = 0;
	let hints = 0;
	let allAddresses = false;
	let order = defaultResultOrder;
	if (typeof options === "number" || typeof options === "string") {
		family = Number(options);
	} else if (options !== null && typeof options === "object") {
		if (options.hints != null) {
			if (typeof options.hints !== "number" || (options.hints >>> 0) !== options.hints) throw invalidArgType("options.hints", "number", options.hints);
			hints = options.hints >>> 0;
			if ((hints & ~(ADDRCONFIG | ALL | V4MAPPED)) !== 0) throw invalidArgValue("hints", hints);
		}
		if (options.family != null) {
			switch (options.family) {
				case "IPv4":
					family = 4;
					break;
				case "IPv6":
					family = 6;
					break;
				default:
					family = Number(options.family);
			}
		}
		if (options.all != null) {
			if (typeof options.all !== "boolean") throw invalidArgType("options.all", "boolean", options.all);
			allAddresses = options.all;
		}
		if (options.verbatim != null) {
			if (typeof options.verbatim !== "boolean") throw invalidArgType("options.verbatim", "boolean", options.verbatim);
			order = options.verbatim ? "verbatim" : "ipv4first";
		}
		if (options.order != null) {
			if (options.order !== "verbatim" && options.order !== "ipv4first" && options.order !== "ipv6first") throw invalidArgValue("options.order", options.order);
			order = options.order;
		}
	} else if (options != null) {
		throw invalidArgType("options", ["integer", "object"], options);
	}
	if (family !== 0 && family !== 4 && family !== 6) throw invalidArgValue("options.family", family, "must be one of: 0, 4, 6");
	return { family, hints, all: allAddresses, order };
}

/** `lookup(hostname[, options], callback)`: `callback(err, address, family)` or, with `all`, `callback(err, addresses)`. */
export function lookup(hostname: string, options: Dynamic, callback?: Dynamic): Dynamic {
	if (hostname && typeof hostname !== "string") throw invalidArgType("hostname", "string", hostname);
	if (typeof options === "function") {
		callback = options;
		options = undefined;
	}
	if (typeof callback !== "function") throw invalidArgType("callback", "Function", callback);
	const parsed = lookupOptions(options);
	if (!hostname) {
		if (parsed.all) nextTick(callback, null, []);
		else nextTick(callback, null, null, parsed.family === 6 ? 6 : 4);
		return {};
	}
	const literal = isIP(hostname);
	if (literal !== 0) {
		if (parsed.all) nextTick(callback, null, [{ address: hostname, family: literal }]);
		else nextTick(callback, null, hostname, literal);
		return {};
	}
	native.lookup(hostname, parsed.family, parsed.hints, (found: [string, number][] | number) => {
		if (typeof found === "number") {
			callback(dnsException(found, "getaddrinfo", hostname));
			return;
		}
		if (parsed.all) {
			const records: Address[] = [];
			for (let i = 0; i < found.length; i++) records.push({ address: found[i][0], family: found[i][1] });
			callback(null, sortAddresses(records, parsed.order));
		} else if (found.length === 0) {
			callback(dnsException(-3008, "getaddrinfo", hostname));
		} else {
			const preferred = parsed.order === "ipv4first" ? 4 : parsed.order === "ipv6first" ? 6 : 0;
			const pair = preferred ? found.find(a => a[1] === preferred) ?? found[0] : found[0];
			callback(null, pair[0], pair[1]);
		}
	});
	return {};
}

function lookupPromise(hostname: string, options?: Dynamic): Promise<Dynamic> {
	const { promise, resolve, reject } = Promise.withResolvers<Dynamic>();
	const parsed = lookupOptions(options);
	lookup(hostname, options, (err: Dynamic, address: Dynamic, family: number) => {
		if (err) reject(err);
		else if (parsed.all) resolve(address);
		else resolve({ address, family });
	});
	return promise;
}

export const promises = {
	lookup: lookupPromise,
	getDefaultResultOrder,
	setDefaultResultOrder,
	NODATA,
	FORMERR,
	SERVFAIL,
	NOTFOUND,
	NOTIMP,
	REFUSED,
	BADQUERY,
	BADNAME,
	BADFAMILY,
	BADRESP,
	CONNREFUSED,
	TIMEOUT,
	EOF,
	FILE,
	NOMEM,
	DESTRUCTION,
	BADSTR,
	BADFLAGS,
	NONAME,
	BADHINTS,
	NOTINITIALIZED,
	LOADIPHLPAPI,
	ADDRGETNETWORKPARAMS,
	CANCELLED,
};

export default {
	lookup,
	promises,
	getDefaultResultOrder,
	setDefaultResultOrder,
	ADDRCONFIG,
	V4MAPPED,
	ALL,
	NODATA,
	FORMERR,
	SERVFAIL,
	NOTFOUND,
	NOTIMP,
	REFUSED,
	BADQUERY,
	BADNAME,
	BADFAMILY,
	BADRESP,
	CONNREFUSED,
	TIMEOUT,
	EOF,
	FILE,
	NOMEM,
	DESTRUCTION,
	BADSTR,
	BADFLAGS,
	NONAME,
	BADHINTS,
	NOTINITIALIZED,
	LOADIPHLPAPI,
	ADDRGETNETWORKPARAMS,
	CANCELLED,
};
