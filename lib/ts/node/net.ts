// node:net — TCP and Unix-domain stream sockets and servers.
//
// Ported from Node.js lib/net.js.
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
//
// `Socket`, `Server` and the module functions are natives on the host reactor
// (internal:node/net, ADR 0200). This module adds the promise-based
// `Server.prototype[Symbol.asyncDispose]`, and `SocketAddress` and `BlockList`
// (Node's lib/internal/{socketaddress,blocklist}.js over its C++
// `SocketAddressBlockList`). x2 differences: no IPC or cluster handle passing,
// no `onread` buffers, and `SocketAddress`/`BlockList` do not transfer to workers.

import {
	Server,
	Socket,
	Stream,
	_normalizeArgs,
	connect,
	createConnection,
	createServer,
	errnoException,
	exceptionWithHostPort,
	getDefaultAutoSelectFamily,
	getDefaultAutoSelectFamilyAttemptTimeout,
	isIP,
	isIPv4,
	isIPv6,
	setDefaultAutoSelectFamily,
	setDefaultAutoSelectFamilyAttemptTimeout,
} from "internal:node/net";
import { codedError, determineSpecificType, invalidArgType, invalidArgValue } from "internal:errors";
import { validateInt32, validateObject, validateString, validateUint32 } from "internal:validators";
import { SymbolFor } from "internal:primordials";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const kInspect = SymbolFor("nodejs.util.inspect.custom");
const kHandle = Symbol("kHandle");

/** An IP address as Node's C++ `SocketAddress` keeps it. */
interface Endpoint {
	/** 4 or 6. */
	family: number;
	/** The address as `inet_ntop` prints it. */
	address: string;
	/** The address in 128 bits; IPv4 as its IPv4-mapped IPv6 form. */
	bits: bigint;
	port: number;
	flowlabel: number;
}

const MAPPED = 0xffff_0000_0000n;

/** The 32 bits of a dotted-quad IPv4 address. */
function ipv4Bits(text: string): bigint {
	return text.split(".").reduce((bits, part) => (bits << 8n) | BigInt(Number(part)), 0n);
}

/** The eight 16-bit groups of a valid IPv6 address. */
function ipv6Groups(text: string): number[] {
	let tail: number[] = [];
	const lastColon = text.lastIndexOf(":");
	if (text.includes(".", lastColon)) {
		const bits = Number(ipv4Bits(text.slice(lastColon + 1)));
		tail = [bits >>> 16, bits & 0xffff];
		text = text.endsWith("::", lastColon + 1) ? text.slice(0, lastColon + 1) : text.slice(0, lastColon);
	}
	const read = (part: string): number[] => (part === "" ? [] : part.split(":").map((group) => Number.parseInt(group, 16)));
	const gap = text.indexOf("::");
	let groups: number[];
	if (gap === -1) {
		groups = read(text);
	} else {
		const head = read(text.slice(0, gap));
		const rest = read(text.slice(gap + 2));
		groups = [...head, ...new Array(8 - tail.length - head.length - rest.length).fill(0), ...rest];
	}
	return [...groups, ...tail];
}

/** libuv's `inet_ntop6`: the longest run of two or more zero groups becomes `::`, and an
 * IPv4-compatible or IPv4-mapped address ends in dotted quad. */
function formatIPv6(groups: number[]): string {
	let best = -1;
	let bestLength = 0;
	for (let i = 0; i < 8; ) {
		if (groups[i] !== 0) {
			i++;
			continue;
		}
		let end = i;
		while (end < 8 && groups[end] === 0) end++;
		if (end - i > bestLength) {
			best = i;
			bestLength = end - i;
		}
		i = end;
	}
	if (bestLength < 2) best = -1;
	let out = "";
	for (let i = 0; i < 8; i++) {
		if (best !== -1 && i >= best && i < best + bestLength) {
			if (i === best) out += ":";
			continue;
		}
		if (i !== 0) out += ":";
		if (i === 6 && best === 0 && (bestLength === 6 || (bestLength === 5 && groups[5] === 0xffff))) {
			out += `${groups[6] >>> 8}.${groups[6] & 0xff}.${groups[7] >>> 8}.${groups[7] & 0xff}`;
			break;
		}
		out += groups[i].toString(16);
	}
	if (best !== -1 && best + bestLength === 8) out += ":";
	return out;
}

/** Node's C++ `SocketAddress::New` (`uv_inet_pton`, which drops an IPv6 zone id), or
 * `undefined` for text that is not an address of `family`. */
function parseEndpoint(address: string, family: number, port: number, flowlabel: number): Endpoint | undefined {
	if (family === 4) {
		if (!isIPv4(address)) return undefined;
		const bits = ipv4Bits(address);
		const n = Number(bits);
		return { family, address: `${n >>> 24}.${(n >>> 16) & 0xff}.${(n >>> 8) & 0xff}.${n & 0xff}`, bits: MAPPED | bits, port, flowlabel: 0 };
	}
	const zone = address.indexOf("%");
	const text = zone === -1 ? address : address.slice(0, zone);
	if (!isIPv6(text)) return undefined;
	const groups = ipv6Groups(text);
	const bits = groups.reduce((sum, group) => (sum << 16n) | BigInt(group), 0n);
	return { family, address: formatIPv6(groups), bits, port, flowlabel };
}

/** Node's `validatePort(port, name)`: the port as an int. */
function validatePort(port: unknown, name: string): number {
	if (
		(typeof port !== "number" && typeof port !== "string") ||
		(typeof port === "string" && port.trim().length === 0) ||
		+port !== +port >>> 0 ||
		+port > 0xffff
	) {
		throw codedError("ERR_SOCKET_BAD_PORT", `${name} should be >= 0 and < 65536. Received ${determineSpecificType(port)}.`, RangeError);
	}
	return +port | 0;
}

/** The endpoint a `SocketAddress` holds. */
interface SocketAddress {
	[kHandle]: Endpoint;
}

/** Node's `net.SocketAddress`: an IP address, port and IPv6 flow label. */
class SocketAddress {
	/** Whether `value` is a `SocketAddress`. */
	static isSocketAddress(value: Dynamic): boolean {
		return value?.[kHandle] !== undefined;
	}

	/** Parses `"ip:port"` (`"[ip]:port"` for IPv6); `undefined` when it is not one. */
	static parse(input: string): SocketAddress | undefined {
		validateString(input, "input");
		try {
			const { hostname: address, port } = new URL(`http://${input}`);
			if (address.startsWith("[") && address.endsWith("]")) {
				return new SocketAddress({ address: address.slice(1, -1), port: Number(port) | 0, family: "ipv6" });
			}
			return new SocketAddress({ address, port: Number(port) | 0 });
		} catch {
			return undefined;
		}
	}

	constructor(options: Dynamic = {}) {
		validateObject(options, "options");
		let { family = "ipv4" } = options;
		const { address = family === "ipv4" ? "127.0.0.1" : "::", port = 0, flowlabel = 0 } = options;
		if (typeof family?.toLowerCase === "function") family = family.toLowerCase();
		let type: number;
		switch (family) {
			case "ipv4":
				type = 4;
				break;
			case "ipv6":
				type = 6;
				break;
			default:
				throw invalidArgValue("options.family", options.family);
		}
		validateString(address, "options.address");
		validatePort(port, "options.port");
		validateUint32(flowlabel, "options.flowlabel", false);
		const endpoint = parseEndpoint(address, type, Number(port) | 0, flowlabel | 0);
		if (endpoint === undefined) throw codedError("ERR_INVALID_ADDRESS", "Invalid socket address");
		this[kHandle] = endpoint;
	}

	get address(): string {
		return this[kHandle].address;
	}

	get port(): number {
		return this[kHandle].port;
	}

	get family(): string {
		return this[kHandle].family === 4 ? "ipv4" : "ipv6";
	}

	get flowlabel(): number {
		return this[kHandle].flowlabel;
	}

	[kInspect](depth: number, options: Dynamic, inspect: Dynamic): Dynamic {
		if (depth < 0) return this;
		const opts = { ...options, depth: options.depth == null ? null : options.depth - 1 };
		return `SocketAddress ${inspect(this.toJSON(), opts)}`;
	}

	toJSON(): { address: string; port: number; family: string; flowlabel: number } {
		return { address: this.address, port: this.port, family: this.family, flowlabel: this.flowlabel };
	}
}

/** One rule of a `BlockList`, as the C++ `SocketAddressBlockList` keeps it. */
type Rule =
	| { kind: "address"; address: Endpoint }
	| { kind: "range"; start: Endpoint; end: Endpoint }
	| { kind: "subnet"; network: Endpoint; prefix: number };

/** Whether `rule` covers `address`; IPv4 compares as IPv4-mapped IPv6. */
function ruleMatches(rule: Rule, address: Endpoint): boolean {
	switch (rule.kind) {
		case "address":
			return rule.address.bits === address.bits;
		case "range":
			return address.bits >= rule.start.bits && address.bits <= rule.end.bits;
		case "subnet": {
			const prefix = rule.network.family === 4 ? rule.prefix + 96 : rule.prefix;
			const shift = BigInt(128 - prefix);
			return rule.network.bits >> shift === address.bits >> shift;
		}
	}
}

/** The C++ rule's `ToString()`. */
function describeRule(rule: Rule): string {
	const family = (endpoint: Endpoint) => (endpoint.family === 4 ? "IPv4" : "IPv6");
	switch (rule.kind) {
		case "address":
			return `Address: ${family(rule.address)} ${rule.address.address}`;
		case "range":
			return `Range: ${family(rule.start)} ${rule.start.address}-${rule.end.address}`;
		case "subnet":
			return `Subnet: ${family(rule.network)} ${rule.network.address}/${rule.prefix}`;
	}
}

/** `address` as a `SocketAddress` of `family` when it is a string (Node's argument handling). */
function toSocketAddress(address: Dynamic, family: Dynamic, name: string): SocketAddress {
	if (SocketAddress.isSocketAddress(address)) return address;
	validateString(address, name);
	validateString(family, "family");
	return new SocketAddress({ address, family });
}

/** The rules a `BlockList` holds. */
interface BlockList {
	[kHandle]: Rule[];
}

/** Node's `net.BlockList`: rules that deny IP addresses, newest first. */
class BlockList {
	constructor() {
		this[kHandle] = [];
	}

	/** Whether `value` is a `BlockList`. */
	static isBlockList(value: Dynamic): boolean {
		return value?.[kHandle] !== undefined;
	}

	[kInspect](depth: number, options: Dynamic, inspect: Dynamic): Dynamic {
		if (depth < 0) return this;
		const opts = { ...options, depth: options.depth == null ? null : options.depth - 1 };
		return `BlockList ${inspect({ rules: this.rules }, opts)}`;
	}

	addAddress(address: Dynamic, family: Dynamic = "ipv4"): void {
		this[kHandle].unshift({ kind: "address", address: toSocketAddress(address, family, "address")[kHandle] });
	}

	addRange(start: Dynamic, end: Dynamic, family: Dynamic = "ipv4"): void {
		start = toSocketAddress(start, family, "start");
		end = toSocketAddress(end, family, "end");
		if (start[kHandle].bits > end[kHandle].bits) throw invalidArgValue("start", start, "must come before end");
		this[kHandle].unshift({ kind: "range", start: start[kHandle], end: end[kHandle] });
	}

	addSubnet(network: Dynamic, prefix: Dynamic, family: Dynamic = "ipv4"): void {
		network = toSocketAddress(network, family, "network");
		validateInt32(prefix, "prefix", 0, network.family === "ipv4" ? 32 : 128);
		this[kHandle].unshift({ kind: "subnet", network: network[kHandle], prefix });
	}

	check(address: Dynamic, family: Dynamic = "ipv4"): boolean {
		if (!SocketAddress.isSocketAddress(address)) {
			validateString(address, "address");
			validateString(family, "family");
			try {
				address = new SocketAddress({ address, family });
			} catch {
				return false;
			}
		}
		const endpoint: Endpoint = address[kHandle];
		return this[kHandle].some((rule) => ruleMatches(rule, endpoint));
	}

	/** Adds the rules `toJSON` printed (Node's `#parseIPInfo`). */
	#parseIPInfo(data: string[]): void {
		for (const item of data) {
			if (item.includes("IPv4")) {
				const subnet = item.match(/Subnet: IPv4 (\d{1,3}(?:\.\d{1,3}){3})\/(\d{1,2})/);
				if (subnet) {
					this.addSubnet(subnet[1], Number.parseInt(subnet[2]));
					continue;
				}
				const single = item.match(/Address: IPv4 (\d{1,3}(?:\.\d{1,3}){3})/);
				if (single) {
					this.addAddress(single[1]);
					continue;
				}
				const range = item.match(/Range: IPv4 (\d{1,3}(?:\.\d{1,3}){3})-(\d{1,3}(?:\.\d{1,3}){3})/);
				if (range) {
					this.addRange(range[1], range[2]);
					continue;
				}
			}
			if (item.includes("IPv6")) {
				const subnet = item.match(/Subnet: IPv6 ([0-9a-fA-F:]{1,39})\/([0-9]{1,3})/i);
				if (subnet) {
					this.addSubnet(subnet[1], Number.parseInt(subnet[2]), "ipv6");
					continue;
				}
				const single = item.match(/Address: IPv6 ([0-9a-fA-F:]{1,39})/i);
				if (single) {
					this.addAddress(single[1], "ipv6");
					continue;
				}
				const range = item.match(/Range: IPv6 ([0-9a-fA-F:]{1,39})-([0-9a-fA-F:]{1,39})/i);
				if (range) {
					this.addRange(range[1], range[2], "ipv6");
				}
			}
		}
	}

	toJSON(): string[] {
		return this.rules;
	}

	/** Adds the rules of `data`: `toJSON()`'s array, or its JSON text. */
	fromJSON(data: Dynamic): void {
		if (Array.isArray(data)) {
			for (const n of data) {
				if (typeof n !== "string") throw invalidArgType("data", ["string", "string[]"], data);
			}
		} else if (typeof data !== "string") {
			throw invalidArgType("data", ["string", "string[]"], data);
		} else {
			data = JSON.parse(data);
			if (!Array.isArray(data)) throw invalidArgType("data", ["string", "string[]"], data);
			for (const n of data) {
				if (typeof n !== "string") throw invalidArgType("data", ["string", "string[]"], data);
			}
		}
		this.#parseIPInfo(data);
	}

	/** The rules, newest first. */
	get rules(): string[] {
		return this[kHandle].map(describeRule);
	}
}

/** Closes the server; settles once it closed (Node's `promisify(this.close)`). */
(Server.prototype as Dynamic)[Symbol.asyncDispose] = async function (this: Dynamic): Promise<void> {
	if (!this._handle) return;
	const { promise, resolve, reject } = Promise.withResolvers<void>();
	this.close((err: Dynamic) => (err ? reject(err) : resolve()));
	await promise;
};

export {
	BlockList,
	Server,
	Socket,
	SocketAddress,
	Stream,
	_normalizeArgs,
	connect,
	createConnection,
	createServer,
	errnoException,
	exceptionWithHostPort,
	getDefaultAutoSelectFamily,
	getDefaultAutoSelectFamilyAttemptTimeout,
	isIP,
	isIPv4,
	isIPv6,
	setDefaultAutoSelectFamily,
	setDefaultAutoSelectFamilyAttemptTimeout,
};

export default {
	BlockList,
	Server,
	Socket,
	SocketAddress,
	Stream,
	connect,
	createConnection,
	createServer,
	isIP,
	isIPv4,
	isIPv6,
	_normalizeArgs,
	getDefaultAutoSelectFamily,
	setDefaultAutoSelectFamily,
	getDefaultAutoSelectFamilyAttemptTimeout,
	setDefaultAutoSelectFamilyAttemptTimeout,
};
