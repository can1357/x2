// RUN: %tiers %s
// STDOUT-FILE: streams_backpressure.out
// ONLY: macos linux

// node:stream: event order, backpressure, Transform, pipeline, finished, async iteration and
// string decoding across chunk boundaries.
const { Readable, Writable, Transform, PassThrough, pipeline, finished } = require("stream");
const { StringDecoder } = require("string_decoder");

const w = new Writable({ write(c, e, cb) { cb(); } });
w.write("x", err => console.log("write cb", err));
w.end(err => console.log("end cb", err));
w.on("finish", () => console.log("finish"));
w.on("close", () => console.log("close"));
const r = Readable.from(["a", "b", "c"]);
r.on("data", d => console.log("data", d));
r.on("end", () => console.log("end"));

const slow = new Writable({
	highWaterMark: 4,
	write(chunk, enc, cb) {
		setImmediate(cb);
	},
});
const results = [];
for (let i = 0; i < 4; i++) results.push(slow.write("ab"));
slow.on("drain", () => console.log("drain", results.join(","), slow.writableLength));

const upper = new Transform({ transform(c, e, cb) { cb(null, String(c).toUpperCase()); } });
const chunks = [];
pipeline(Readable.from(["x", "y"]), upper, new PassThrough(), new Writable({ write(c, e, cb) { chunks.push(String(c)); cb(); } }), err => {
	console.log("pipeline", err, chunks.join(","));
	pipeline(Readable.from(["boom"]), new Transform({ transform(c, e, cb) { cb(new Error("bad chunk")); } }), new PassThrough(), err => console.log("pipeline error", err.message));
});

const premature = new Readable({ read() {} });
finished(premature, err => console.log("finished", err.code));
premature.destroy();

(async () => {
	const out = [];
	for await (const c of Readable.from([1, 2, 3])) out.push(c);
	console.log("iter", out.join(","));
	const text = new Readable({ read() {} });
	text.setEncoding("utf8");
	const euro = Buffer.from("€uro");
	text.push(euro.subarray(0, 1));
	text.push(euro.subarray(1, 2));
	text.push(euro.subarray(2));
	text.push(null);
	let joined = "";
	for await (const s of text) joined += `[${s}]`;
	console.log("decoded", joined);
	const decoder = new StringDecoder("utf8");
	console.log("decoder", JSON.stringify(decoder.write(euro.subarray(0, 2))), JSON.stringify(decoder.end(euro.subarray(2, 3))), JSON.stringify(decoder.end(Buffer.from([0xe2]))));
})();
