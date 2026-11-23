// Oracle: bun and x2 print identical stdout for this file.
import { TOML } from "bun";

const config = TOML.parse(`# lspmux/config.toml
instance_timeout = 240
gc_interval = 20
listen = ["127.0.0.1", 3000]
pass_environment = ["PATH", "RUSTUP_HOME"]
`) as { listen: [string, number]; pass_environment: string[]; instance_timeout: number };
const [host, port] = config.listen;
console.log(host, port, config.pass_environment.join(":"), config.instance_timeout);

const document = {
	"tools.v1": { services: [
		{ name: "rust-analyzer", env: { "PATH+": "å\n/工具" }, plugins: [{ name: "clippy" }] },
		{ name: "gopls", env: {} },
	] },
	active: true, mixed: [{ enabled: false, values: [1, 2] }, "fallback"], empty: [], skip: undefined,
};
const text = TOML.stringify(document)!;
console.log(JSON.stringify(text), TOML.stringify(TOML.parse(text)) === text);
console.log(TOML.stringify(TOML.parse("date=2001-02-03\ntime=04:05:06.120000\nlocal=2001-02-03T04:05:06\ninstant=2001-02-03T04:05:06.123450-07:30")));
console.log(TOML.stringify({ when: new Date(123450), nan: NaN, inf: Infinity, negativeZero: -0 }));
const bytes = new Uint8Array([0, 97, 61, 49, 0]);
console.log(JSON.stringify(TOML.parse(new DataView(bytes.buffer, 1, 3))), JSON.stringify(TOML.parse(new Blob(["b=true"]))));
const boundary = TOML.parse("__proto__ = [9007199254740991, -9007199254740991]") as { __proto__: number[] };
console.log(JSON.stringify(boundary), boundary.__proto__.every(n => Number.isSafeInteger(n)));
for (const v of ["a=9223372036854775808", "a=[{n=-9007199254740992}]", "a=" + "9".repeat(5400), "a==1", "a=1\na=2", new Uint8Array([255]), null]) {
	try { TOML.parse(v as string); console.log("unexpected success"); } catch (e) { console.log((e as Error).name); }
}
const cycle: { self?: object } = {}; cycle.self = cycle;
for (const v of [[], { n: null }, { v: [,] }, { x: 1n }, cycle, { d: new Date(NaN) }]) {
	try { TOML.stringify(v); console.log("unexpected success"); } catch (e) { console.log((e as Error).message); }
}
