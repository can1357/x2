// node:querystring — Node's query-string parser and serializer.
//
// Ported from Node.js lib/querystring.js and lib/internal/querystring.js. `escape`,
// `unescape`, `parse` and `stringify` are natives (internal:node/querystring) that look
// up `escape` and `unescape` on this module's object at each call, as Node's do, so a
// replaced `querystring.escape` or `querystring.unescape` takes effect.
// `unescapeBuffer` returns a node:buffer `Buffer`.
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

import { escape, parse, stringify, unescape, unescapeBytes } from "internal:node/querystring";

/**
 * A safe fast alternative to decodeURIComponent: `%XX` decoded, `+` a space when
 * `decodeSpaces`, other code units truncated to a byte.
 * @param {string} s
 * @param {boolean} decodeSpaces
 * @returns {Buffer}
 */
function unescapeBuffer(s, decodeSpaces) {
  return Buffer.from(unescapeBytes(s, decodeSpaces), "latin1");
}

const QueryString = {
  unescapeBuffer,
  // `unescape()` is a JS global, so we need to use a different local name
  unescape,

  // `escape()` is a JS global, so we need to use a different local name
  escape,

  stringify,
  encode: stringify,

  parse,
  decode: parse,
};

export {
  unescapeBuffer,
  unescape,
  escape,
  stringify,
  stringify as encode,
  parse,
  parse as decode,
};

export default QueryString;
