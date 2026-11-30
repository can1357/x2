// node:https — HTTP/1.1 over TLS: node:http's parser, server and agent on node:tls sockets.
//
// Ported from Node.js lib/https.js. x2 differences: no proxies from the environment, no
// TLS session cache in the agent.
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

import { _connectionListener, httpServerPreClose, setupConnectionsTracking, storeHTTPOptions } from "internal:node/http";
import { Agent as HttpAgent, ClientRequest, Server as HttpServer } from "node:http";
import * as tls from "node:tls";
import { URL, urlToHttpOptions } from "node:url";
import { ObjectDefineProperty } from "internal:primordials";

// biome-ignore lint/suspicious/noExplicitAny: the public request and TLS option bags are dynamic.
type Dynamic = any;

export class Server extends tls.Server {
	constructor(options?: Dynamic, requestListener?: Dynamic) {
		if (typeof options === "function") {
			requestListener = options;
			options = {};
		} else if (options == null) {
			options = {};
		}
		const alpn = !options.ALPNProtocols && !options.ALPNCallback ? { ALPNProtocols: ["http/1.1"] } : undefined;
		super({ noDelay: true, ...alpn, ...options }, _connectionListener);
		storeHTTPOptions.call(this, options);
		const self = this as Dynamic;
		self.httpAllowHalfOpen = false;
		if (requestListener) this.addListener("request", requestListener);
		this.addListener("tlsClientError", function (this: Dynamic, err: Error, conn: Dynamic) {
			if (!this.emit("clientError", err, conn)) conn.destroy(err);
		});
		self.timeout = 0;
		self.maxHeadersCount = null;
		this.on("listening", setupConnectionsTracking);
	}

	close(...args: Dynamic[]): this {
		httpServerPreClose(this);
		Reflect.apply(tls.Server.prototype.close, this, args);
		return this;
	}
}

for (let index = 0, items = ["closeAllConnections", "closeIdleConnections", "setTimeout"]; index < items.length; index++) {
	const name = items[index];
	(Server.prototype as Dynamic)[name] = (HttpServer.prototype as Dynamic)[name];
}

export function createServer(options?: Dynamic, listener?: Dynamic): Server {
	return new Server(options, listener);
}

// Match the order of the TLS fields in Node's https.Agent.getName(). In particular, a socket
// accepted without verification must never satisfy a request which requires verification.
const poolFields = ["ca", "cert", "clientCertEngine", "ciphers", "key", "pfx", "rejectUnauthorized", "servername", "minVersion", "maxVersion", "secureProtocol", "crl", "honorCipherOrder", "ecdhCurve", "dhparam", "secureOptions", "sessionIdContext", "sigalgs", "privateKeyIdentifier", "privateKeyEngine"];
// A side table, not a property: callers pass frozen functions and contexts
// (`checkServerIdentity: Object.freeze(fn)`), which reject new properties.
const policyIds = new WeakMap<object, number>();
let nextPolicyId = 0;
function policyId(value: object): number {
	let id = policyIds.get(value);
	if (id === undefined) {
		id = ++nextPolicyId;
		policyIds.set(value, id);
	}
	return id;
}

export class Agent extends HttpAgent {
	constructor(options?: Dynamic) {
		super(options);
		const self = this as Dynamic;
		self.defaultPort = self.options.defaultPort || 443;
		self.protocol = "https:";
	}

	createConnection(...args: Dynamic[]): tls.TLSSocket {
		return Reflect.apply(tls.connect, undefined, args);
	}

	getName(options: Dynamic = {}): string {
		let name = super.getName(options);
		for (const field of poolFields) {
			name += ":";
			const value = options[field];
			if (value == null || (field === "servername" && value === options.host)) continue;
			name += field === "sigalgs" ? JSON.stringify(value) : String(value);
		}
		if (options.ALPNProtocols) name += `:alpn=${JSON.stringify(options.ALPNProtocols)}`;
		if (options.checkServerIdentity) name += `:verify=${policyId(options.checkServerIdentity)}`;
		if (options.secureContext) name += `:context=${policyId(options.secureContext)}`;
		return name;
	}
}

export let globalAgent: Dynamic = new Agent({ keepAlive: true, scheduling: "lifo", timeout: 5000 });

/** Node's `https.request(url[, options][, cb])`: an http request on `globalAgent`. */
export function request(...args: Dynamic[]): ClientRequest {
	let options: Dynamic = {};
	if (typeof args[0] === "string") {
		options = urlToHttpOptions(new URL(args.shift()));
	} else if (args[0] instanceof URL) {
		options = urlToHttpOptions(args.shift());
	}
	if (args[0] && typeof args[0] !== "function") Object.assign(options, args.shift());
	options._defaultAgent = globalAgent;
	args.unshift(options);
	return Reflect.construct(ClientRequest, args);
}

export function get(input: Dynamic, options?: Dynamic, callback?: Dynamic): ClientRequest {
	const req = request(input, options, callback);
	req.end();
	return req;
}

const exported: Dynamic = { Agent, Server, createServer, request, get };
ObjectDefineProperty(exported, "globalAgent", {
	configurable: true,
	enumerable: true,
	get: () => globalAgent,
	set: (value: Dynamic) => {
		globalAgent = value;
	},
});
export default exported;
