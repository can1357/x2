// Oracle: bun and x2 print identical stdout for this file.
import { JSONL } from "bun";

const show = (label: string, input: unknown, start?: number, end?: number) => {
	const { values, read, done, error } = JSONL.parseChunk(input as string, start, end);
	console.log(label, JSON.stringify(values), read, done, error === null ? null : `${error.name}: ${error.message}`);
};

// Line separation: a value may span lines, two may not share one.
show("lines", '{"a":1}\n{"b":2}\n');
show("unterminated last line", '{"a":1}\n{"b":2}');
show("scalars", '1\n"x"\ntrue\nnull\n[1,2]\n');
show("blank lines and crlf", '\n\n{"a":1}\r\n\n  \n{"b":2}\n\n');
show("value across lines", '{"a":\n1}\n{"b":2}\n');
show("two on one line", '{"a":1} {"b":2}\n');
show("trailing garbage", '{"a":1} x\n{"b":2}\n');
show("carriage return only", '{"a":1}\r{"b":2}\r');
show("empty", "");
show("whitespace", "  \n ");

// A value cut off by the end is incomplete, not malformed.
show("cut object", '{"a":1}\n{"b":');
show("cut string", '{"a":1}\n"abc');
show("cut literal", "1\ntr");
show("cut escape", '1\n"ab\\');
show("malformed first", '{bad}\n{"c":3}\n');
show("malformed middle", '{"a":1}\n{bad}\n{"c":3}\n');
show("stray close", '{"a":1}\n}\n');

// Windows over strings count UTF-16 units.
show("astral", '{"é":"😀"}\n{"b":2}\n');
show("astral window", '{"😀":1}\n{"b":2}\n{"c":3}\n', 10, 18);
show("start", '{"a":1}\n{"b":2}\n', 8);
show("window cut", '{"a":1}\n{"b":2}\n', 0, 12);
show("negative start", "[1]\n[2]\n", -4);
show("start past end", "[1]\n", 10);
show("end before start", "[1]\n[2]\n", 4, 2);
show("fractional start", "[1]\n[2]\n", 4.7);

// Typed arrays are UTF-8 with byte offsets; other objects are read as their strings.
const bytes = new TextEncoder().encode('{"é":"😀"}\n{"b":2}\n');
show("bytes", bytes);
show("bytes from second line", bytes, 14);
show("bytes cut", bytes.subarray(0, 18));
show("array buffer", new TextEncoder().encode("[1]\n").buffer);
show("object", { toString: () => "[1]\n[2]\n" });

const parsed = JSONL.parse('{"__proto__":{"x":1}}\n{"n":2}\n') as Record<string, unknown>[];
console.log("own __proto__", Object.keys(parsed[0]), parsed[0].x, parsed[1].n);
console.log("parse partial", JSON.stringify(JSONL.parse('{"a":1}\n{bad}\n')), JSON.stringify(JSONL.parse('{"a":1}\n{"b":')));
try {
	JSONL.parse("{bad}\n");
} catch (error) {
	console.log("parse throws", (error as Error).name, (error as Error).message);
}
console.log(Object.keys(JSONL), Object.prototype.toString.call(JSONL), typeof Bun.JSONL.parseChunk);
