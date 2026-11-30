// node:http — HTTP/1.1 servers and clients.
//
// Ported from Node.js lib/http.js. The classes and the parser are natives
// (internal:node/http, ADR 0200: lib/_http_*.js in Rust); this module adds `METHODS`, the
// `globalAgent` accessor and the module object. x2 differences:
// - No `http.WebSocket`/`CloseEvent`/`MessageEvent`, no proxies from the environment
//   (`setGlobalProxyFromEnv`, `NODE_USE_ENV_PROXY`), no `insecureHTTPParser` leniency.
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

import { HTTP_METHODS } from "internal:http-methods";
import * as native from "internal:node/http";
import { ArrayPrototypeConcat, ArrayPrototypeSort, ObjectDefineProperty } from "internal:primordials";

// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

export const {
	Agent,
	ClientRequest,
	IncomingMessage,
	OutgoingMessage,
	Server,
	ServerResponse,
	STATUS_CODES,
	maxHeaderSize,
	validateHeaderName,
	validateHeaderValue,
	createServer,
	request,
	get,
	setMaxIdleHTTPParsers,
	_connectionListener,
}: Dynamic = native;

export const METHODS: string[] = ArrayPrototypeSort(ArrayPrototypeConcat([], HTTP_METHODS));

Agent.globalAgent = new Agent({ keepAlive: true, scheduling: "lifo", timeout: 5000 });

/** `http.globalAgent`: `Agent.globalAgent`, which requests without an agent use. */
export let globalAgent: Dynamic = Agent.globalAgent;

const exported: Dynamic = {
	_connectionListener,
	METHODS,
	STATUS_CODES,
	Agent,
	ClientRequest,
	IncomingMessage,
	OutgoingMessage,
	Server,
	ServerResponse,
	createServer,
	validateHeaderName,
	validateHeaderValue,
	get,
	request,
	setMaxIdleHTTPParsers,
};
ObjectDefineProperty(exported, "maxHeaderSize", {
	configurable: true,
	enumerable: true,
	get: () => maxHeaderSize,
});
ObjectDefineProperty(exported, "globalAgent", {
	configurable: true,
	enumerable: true,
	get: () => Agent.globalAgent,
	set: (value: Dynamic) => {
		Agent.globalAgent = value;
		globalAgent = value;
	},
});

export default exported;
