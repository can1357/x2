// node:path — Node's POSIX and win32 path algorithms.
//
// Ported from Node.js lib/path.js. Every function is a native (internal:node/path)
// running Node's algorithm; this module arranges them into Node's `posix` and `win32`
// objects, in Node's key order.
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

import { isWindows, posix as posixNatives, win32 as win32Natives } from "internal:node/path";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** Node's `path.posix` or `path.win32` object over a table of natives. */
function pathObject(natives: Dynamic, sep: string, delimiter: string): Dynamic {
  return {
    resolve: natives.resolve,
    normalize: natives.normalize,
    isAbsolute: natives.isAbsolute,
    join: natives.join,
    relative: natives.relative,
    toNamespacedPath: natives.toNamespacedPath,
    dirname: natives.dirname,
    basename: natives.basename,
    extname: natives.extname,
    format: natives["bound _format"],
    parse: natives.parse,
    matchesGlob: natives.matchesGlob,
    sep,
    delimiter,
    win32: null,
    posix: null,
  };
}

const win32 = pathObject(win32Natives, "\\", ";");
const posix = pathObject(posixNatives, "/", ":");

posix.win32 = win32.win32 = win32;
posix.posix = win32.posix = posix;

// Legacy internal API, docs-only deprecated: DEP0080
win32._makeLong = win32.toNamespacedPath;
posix._makeLong = posix.toNamespacedPath;

const path = isWindows ? win32 : posix;

export { posix, win32 };
export const {
  sep,
  delimiter,
  resolve,
  normalize,
  isAbsolute,
  join,
  relative,
  toNamespacedPath,
  dirname,
  basename,
  extname,
  format,
  parse,
  matchesGlob,
  _makeLong,
} = path;

export default path;
