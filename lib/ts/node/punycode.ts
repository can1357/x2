// node:punycode — RFC 3492 Bootstring (Punycode) for IDNA labels.
//
// Ported from punycode.js (https://github.com/mathiasbynens/punycode.js), the
// copy Node.js bundles as lib/punycode.js.
//
// Copyright Mathias Bynens <https://mathiasbynens.be/>
//
// Permission is hereby granted, free of charge, to any person obtaining
// a copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to
// permit persons to whom the Software is furnished to do so, subject to
// the following conditions:
//
// The above copyright notice and this permission notice shall be
// included in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE
// LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
// OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION
// WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//
// Node marks the module deprecated (DEP0040) and warns once when it is loaded;
// the warning goes through `process.emitWarning` like every other deprecation.
// `node:url` imports the codec from `internal:punycode`, so only this public
// module warns.

import { decode, encode, toASCII, toUnicode, ucs2, version } from "internal:punycode";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

(globalThis as Dynamic).process.emitWarning(
	"The `punycode` module is deprecated. Please use a userland alternative instead.",
	"DeprecationWarning",
	"DEP0040",
);

export { decode, encode, toASCII, toUnicode, ucs2, version };

export default { version, ucs2, decode, encode, toASCII, toUnicode };
