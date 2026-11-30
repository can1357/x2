// internal:streams/lazy-transform — Node's LazyTransform (lib/internal/streams/lazy_transform.js):
// a stream.Transform whose stream state is only built when the object is first used as a
// stream, so objects mostly driven through methods (node:crypto's Cipheriv) stay cheap.
// Construct subclasses with `Reflect.apply(LazyTransform, this, [options])`.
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

import { Transform } from "node:stream";
import { ObjectDefineProperty, ObjectSetPrototypeOf } from "internal:primordials";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** Records the Transform options; the stream state is built on first access. */
export function LazyTransform(this: Dynamic, options: unknown): void {
	this._options = options;
}

ObjectSetPrototypeOf(LazyTransform.prototype, Transform.prototype);
ObjectSetPrototypeOf(LazyTransform, Transform);

function makeGetter(name: string) {
	return function (this: Dynamic) {
		Reflect.apply(Transform, this, [this._options]);
		this._writableState.decodeStrings = false;
		return this[name];
	};
}

function makeSetter(name: string) {
	return function (this: Dynamic, value: unknown) {
		Object.defineProperty(this, name, { value, enumerable: true, configurable: true, writable: true });
	};
}

for (let index = 0, items = ["_readableState", "_writableState", "_transformState"]; index < items.length; index++) {
	const name = items[index];
	ObjectDefineProperty(LazyTransform.prototype, name, {
		get: makeGetter(name),
		set: makeSetter(name),
		configurable: true,
		enumerable: true,
	});
}

export default LazyTransform;
