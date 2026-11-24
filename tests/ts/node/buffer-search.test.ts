// Oracle: `node --no-warnings buffer-search.test.ts` and `x2 buffer-search.test.ts` print the same stdout.
import { Buffer } from "node:buffer";

const buf = Buffer.from("abc\r\n\r\nabcd\u00e9 a\u20acb abc");
const cases: [string, unknown, unknown?, unknown?][] = [
	["string", "abc"],
	["string from 1", "abc", 1],
	["string from -5", "abc", -5],
	["string from -100", "abc", -100],
	["string past end", "abc", 100],
	["crlf", "\r\n\r\n"],
	["non-ascii", "\u00e9"],
	["euro", "\u20ac"],
	["missing", "xyz"],
	["empty", ""],
	["empty from 3", "", 3],
	["empty past end", "", 100],
	["byte", 0x61],
	["byte 0x161", 0x161],
	["byte from 2", 0x61, 2],
	["byte -1", -1],
	["buffer", Buffer.from("cd")],
	["uint8array", new Uint8Array([0x0d, 0x0a])],
	["hex", "6162", "hex"],
	["hex from 1", "6162", 1, "hex"],
	["latin1", "\u00e9", "latin1"],
	["utf16le", "b", "utf16le"],
	["offset string as encoding", "YWJj", "base64"],
	["offset NaN", "abc", Number.NaN],
	["offset object", "abc", {}],
	["offset null", "abc", null],
	["offset 1.7", "abc", 1.7],
];
for (const [label, value, offset, encoding] of cases) {
	const args = [value, offset, encoding].slice(0, encoding !== undefined ? 3 : offset !== undefined ? 2 : 1);
	const forward = Reflect.apply(buf.indexOf, buf, args);
	const backward = Reflect.apply(buf.lastIndexOf, buf, args);
	const includes = Reflect.apply(buf.includes, buf, args);
	console.log(label, forward, backward, includes);
}

const wide = Buffer.from("xaxa", "utf16le");
console.log("utf16 aligned", wide.indexOf("a", 0, "utf16le"), wide.lastIndexOf("a", undefined, "utf16le"), Buffer.from([0, 0x61, 0]).indexOf("a", 0, "utf16le"));
console.log("empty haystack", Buffer.alloc(0).indexOf("a"), Buffer.alloc(0).indexOf(""), Buffer.alloc(0).lastIndexOf(97));
for (const bad of [[{}], [true], ["a", 0, "bogus"], [Buffer.from("a"), 0, "bogus"]]) {
	try {
		console.log("accepted", Reflect.apply(buf.indexOf, buf, bad));
	} catch (error) {
		if (!(error instanceof Error)) throw error;
		console.log("throws", error.name, "code" in error ? error.code : undefined);
	}
}
