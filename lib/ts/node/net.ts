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
// `Server.prototype[Symbol.asyncDispose]`. x2 differences: no `BlockList`,
// `SocketAddress`, IPC or cluster handle passing, `onread` buffers, `reusePort`
// or type of service.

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

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** Closes the server; settles once it closed (Node's `promisify(this.close)`). */
(Server.prototype as Dynamic)[Symbol.asyncDispose] = async function (this: Dynamic): Promise<void> {
	if (!this._handle) return;
	const { promise, resolve, reject } = Promise.withResolvers<void>();
	this.close((err: Dynamic) => (err ? reject(err) : resolve()));
	await promise;
};

export {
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
};

export default {
	Server,
	Socket,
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
