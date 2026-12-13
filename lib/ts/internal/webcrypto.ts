// internal:webcrypto — the Web Crypto `Crypto` object (`globalThis.crypto`,
// `require('node:crypto').webcrypto`) with `getRandomValues`, `randomUUID` and `subtle`
// (internal:crypto/subtle: SHA digests, HMAC keys, AES and RSA).
//
// Ported from Node.js lib/internal/crypto/webcrypto.js.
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

import { codedError, invalidThis } from "internal:errors";
import * as random from "internal:crypto/random";
import { subtle, type SubtleCrypto } from "internal:crypto/subtle";

const kConstruct = Symbol("kConstruct");

export class Crypto {
	constructor(token?: unknown) {
		if (token !== kConstruct) throw codedError("ERR_ILLEGAL_CONSTRUCTOR", "Illegal constructor", TypeError);
	}

	getRandomValues<T>(array: T): T {
		if (!(this instanceof Crypto)) throw invalidThis("Crypto");
		// Only a call without an argument can lack one: no `arguments` object otherwise.
		if (array === undefined && arguments.length < 1) {
			throw codedError(
				"ERR_MISSING_ARGS",
				"Failed to execute 'getRandomValues' on 'Crypto': 1 argument required, but only 0 present.",
				TypeError,
			);
		}
		return random.getRandomValues(array);
	}

	randomUUID(): string {
		if (!(this instanceof Crypto)) throw invalidThis("Crypto");
		return random.randomUUID();
	}

	get subtle(): SubtleCrypto {
		if (!(this instanceof Crypto)) throw invalidThis("Crypto");
		return subtle;
	}

	get [Symbol.toStringTag](): string {
		return "Crypto";
	}
}

export const crypto = new Crypto(kConstruct);

export default { Crypto, crypto };
