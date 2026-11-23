// node:assert/strict — the strict assertion namespace (`require("assert").strict`).

import {
	Assert,
	AssertionError,
	deepStrictEqual,
	doesNotMatch,
	doesNotReject,
	doesNotThrow,
	fail,
	ifError,
	match,
	notDeepStrictEqual,
	notStrictEqual,
	ok,
	partialDeepStrictEqual,
	rejects,
	strict,
	strictEqual,
	throws,
} from "node:assert";

export {
	Assert,
	AssertionError,
	deepStrictEqual,
	deepStrictEqual as deepEqual,
	doesNotMatch,
	doesNotReject,
	doesNotThrow,
	fail,
	ifError,
	match,
	notDeepStrictEqual,
	notDeepStrictEqual as notDeepEqual,
	notStrictEqual,
	notStrictEqual as notEqual,
	ok,
	partialDeepStrictEqual,
	rejects,
	strict,
	strictEqual,
	strictEqual as equal,
	throws,
};

export default strict;
