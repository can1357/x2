// Oracle: `node --no-warnings util.test.ts` and `x2 util.test.ts` print the same stdout.
import * as util from "node:util";
import * as types from "node:util/types";
const show = (label: string, f: () => unknown) => { try { console.log(label, JSON.stringify(f())); } catch (e: any) { console.log(label, "ERR", e.name, e.code, e.message); } };
show("keys", () => Object.keys(util.default ?? util).sort());
show("fmt", () => util.format("%s=%d %i %f %j %o %%", "a", 4.5, 4.5, "1.5", { x: 1 }, [1]));
show("inspect", () => util.inspect({ a: [1, 2, { b: new Map([[1, 2]]) }], s: "x" }));
show("deq", () => [util.isDeepStrictEqual({ a: [1] }, { a: [1] }), util.isDeepStrictEqual([1], ["1"])]);
const bytes = (...values: number[]) => new Uint8Array(values).buffer;
show("deq-runtime", () => [
	util.isDeepStrictEqual(bytes(1, 2), bytes(1, 2)), util.isDeepStrictEqual(bytes(1, 2), bytes(1, 3)),
	util.isDeepStrictEqual(new SharedArrayBuffer(1), new ArrayBuffer(1)), util.isDeepStrictEqual(new Number(1), new Number(1)),
	util.isDeepStrictEqual(new Number(1), new Number(2)), util.isDeepStrictEqual(new String("a"), {}),
	util.isDeepStrictEqual(new WeakMap(), new WeakMap()), util.isDeepStrictEqual(Promise.resolve(1), Promise.resolve(1)),
	util.isDeepStrictEqual(new WeakRef({}), new WeakRef({})), util.isDeepStrictEqual([1][Symbol.iterator](), [2][Symbol.iterator]()),
]);
show("sen", () => [util.getSystemErrorName(-2), util.getSystemErrorMessage(-13), util.getSystemErrorName(-99999), util.getSystemErrorMap().size, util.getSystemErrorMap().get(-3008)]);
show("sen-err", () => util.getSystemErrorName(2));
show("sen-err2", () => util.getSystemErrorName("x" as any));
show("styleText", () => [util.styleText("red", "x", { validateStream: false }), util.styleText(["bold", "#ff0000"], "y", { validateStream: false }), util.styleText(["underline", "#abc"], "z\u001b[24mw", { validateStream: false })]);
show("styleText-err", () => util.styleText("nocolor", "x"));
show("styleText-hex", () => util.styleText("#zz", "x"));
show("usv", () => util.toUSVString("a\ud800b"));
show("parseArgs", () => util.parseArgs({ args: ["-abc", "-fFILE", "--no-x", "--", "-z"], options: { a: { type: "boolean", short: "a" }, b: { type: "boolean", short: "b" }, c: { type: "boolean", short: "c" }, f: { type: "string", short: "f" }, x: { type: "boolean" } }, allowNegative: true, allowPositionals: true, tokens: true }));
show("parseArgs2", () => util.parseArgs({ args: ["--s", "v", "--m", "1", "--m", "2", "pos"], options: { s: { type: "string" }, m: { type: "string", multiple: true }, d: { type: "string", default: "dv" } }, allowPositionals: true }));
for (const args of [["--foo"], ["x"], ["--s"], ["--b=1"], ["--s", "-x"], ["-s", "-x"]]) show("pa " + args.join(" "), () => util.parseArgs({ args, options: { s: { type: "string", short: "S" }, b: { type: "boolean" } } }));
show("pa-cfg1", () => util.parseArgs({ args: [], options: { s: { type: "string", short: "ab" } } }));
show("pa-cfg2", () => util.parseArgs({ args: [], options: { s: { type: "number" as any } } }));
show("pa-cfg3", () => util.parseArgs({ args: [], options: { s: { type: "boolean", multiple: true, default: [1 as any] } } }));
for (const s of ["text/ plain", "te xt/plain", "text", "text/plain;a=1;b=\"x;y\\\\\";A=dup;c;d=;  e = f ;g=\"unterminated\\\\"]) show("mime " + s, () => { const m = new util.MIMEType(s); return [String(m), m.essence, [...m.params], m.toJSON()]; });
show("mime2", () => { const m = new util.MIMEType("Text/HTML; Charset=\"utf-8\""); m.params.set("x", "a b"); m.type = "APP"; return String(m); });
show("mime3", () => new util.MIMEType("a/b").params.set("bad name", "v"));
const envCases = ["Z=1\nA=2", "G\nH=1", "a b=1", "K=\"unterminated\nL=2", "K='x'trailing\nM=3", "  export   X = 5  ", "E=\nF=2", "=v\nQ=1", "K=\"a\\nb\" junk", "K=v#c", "K=#c", "X=1\r\nY=2", "A=\"x\"\"y\"", "K=`a\nb`", "#only", "N=1 # c # d", "export=1", "K=\\n", "K='a\\nb'", "A=1\n\n\n  B=2  # x\n#C=3\nD = \"q\"   # z"];
for (const c of envCases) show("env " + JSON.stringify(c), () => util.parseEnv(c));
show("diff", () => [util.diff("abc", "abd"), util.diff(["a", "b"], ["a", "c", "b"]), util.diff("x", "x")]);
show("signal", () => [util.convertProcessSignalToExitCode("SIGINT"), util.convertProcessSignalToExitCode("SIGKILL")]);
show("errno", () => { const e: any = util._errnoException(-2, "open", "x"); return [e.message, e.code, e.errno, e.syscall]; });
show("hostport", () => { const e: any = util._exceptionWithHostPort(-61, "connect", "127.0.0.1", 80, "1.2.3.4:5"); return [e.message, e.address, e.port]; });
function F(this: any) {} function G(this: any) {} (G as any).prototype.hi = function () { return "hi"; };
util.inherits(F, G); show("inherits", () => [(new (F as any)()).hi(), (F as any).super_ === G]);
show("inherits-err", () => util.inherits(F, null as any));
show("types", () => [types.isDate(new Date()), types.isRegExp(/x/), types.isMap(new Map()), types.isSet(new Set()), types.isPromise(Promise.resolve()), types.isNativeError(new TypeError()), types.isUint8Array(new Uint8Array(1)), types.isTypedArray(new Float64Array(1)), types.isDataView(new DataView(new ArrayBuffer(1))), types.isArrayBuffer(new ArrayBuffer(1)), types.isAnyArrayBuffer(new ArrayBuffer(1)), types.isMapIterator(new Map().keys()), types.isSetIterator(new Set().values()), types.isGeneratorFunction(function* () {}), types.isAsyncFunction(async () => {}), types.isGeneratorObject((function* () {})()), types.isBoxedPrimitive(1), types.isDate({}), types.isUint8Array(new Uint16Array(1)), types.isArgumentsObject((function () { return arguments; })()), types.isArrayBufferView(new Uint8Array(1))]);
// An internal brand survives subclassing and exhaustion, but cannot be inherited,
// delegated through a proxy, or supplied by a public tag.
show("type-brands", () => {
	class M extends Map {}
	class Bytes extends Uint8Array {}
	const m = new M();
	const it = m.keys();
	it.next();
	const tagged = { get [Symbol.toStringTag]() { throw new Error("read public tag"); } };
	const fake = (ctor: Function) => Object.create(ctor.prototype);
	return [
		types.isMap(m), types.isMap(fake(Map)), types.isMap(new Proxy(m, {})),
		types.isMapIterator(it), types.isSetIterator(it), types.isSetIterator(new Set().values()),
		types.isMapIterator(tagged), types.isSetIterator(tagged), types.isArgumentsObject(tagged),
		(function () { return types.isArgumentsObject(arguments); })(),
		types.isUint8Array(new Bytes()), types.isUint8Array(fake(Uint8Array)),
		types.isTypedArray(new DataView(new ArrayBuffer(0))), types.isNativeError(fake(Error)),
		types.isNumberObject(new Number(1)), types.isNumberObject(fake(Number)),
	];
});
show("cs", () => { const s = util.getCallSites(1)[0]; return [Object.keys(s), typeof s.lineNumber, s.functionName]; });
const p = util.promisify((a: number, cb: (e: unknown, v?: number) => void) => cb(null, a * 2));
p(21).then((v: unknown) => console.log("promisify", v));
const cbf = util.callbackify(async (x: number) => x + 1);
cbf(1, (err: unknown, v: number) => console.log("callbackify", err, v));
show("dep", () => { const d = util.deprecate((x: number) => x * 3, "msg", "DEP_TEST"); return d(2); });
show("dep-code", () => util.deprecate(() => 1, "m", 5 as any));
