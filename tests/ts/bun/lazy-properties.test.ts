// Oracle: bun and x2 print identical stdout for this file.
// x2 makes most `Bun` members (and the `bun` module's matching named exports) on first use, so
// the object does not load every module behind it. Reflection that needs only attributes leaves
// them pending; everything else sees the same non-configurable data properties as Bun's.
import * as bun from "bun";

// Members both runtimes define alike (Bun has more; their order relative to each other holds).
const KEYS = [
	"$", "Archive", "Cookie", "CookieMap", "CryptoHasher", "Glob", "Image", "SHA1", "SHA256", "JSONC", "markdown",
	"YAML", "Transpiler", "embeddedFiles", "argv", "build", "connect", "color", "deepEquals", "deflateSync", "env",
	"escapeHTML", "file", "fileURLToPath", "gc", "gunzipSync", "gzipSync", "hash", "indexOfLine", "inflateSync",
	"inspect", "isMainThread", "isStandaloneExecutable", "listen", "nanoseconds", "pathToFileURL", "randomUUIDv7",
	"randomUUIDv5", "resolveSync", "revision", "semver", "sql", "SQL", "serve", "sha", "sleep", "sleepSync", "spawn",
	"spawnSync", "stderr", "stdin", "stdout", "stringWidth", "stripANSI", "wrapAnsi", "Terminal", "unsafe", "version",
	"which", "secrets", "write", "zstdCompressSync", "zstdDecompressSync", "zstdCompress", "zstdDecompress",
];
const named = bun as Record<string, unknown>;
const object = Bun as unknown as Record<string, unknown>;

const keys = Object.keys(Bun);
const shared = new Set(KEYS);
console.log(JSON.stringify(keys.filter(key => shared.has(key))) === JSON.stringify(KEYS));
console.log("Glob" in Bun, Object.hasOwn(Bun, "SQL"), Object.hasOwn(Bun, "nope"));
let enumerated = 0;
for (const key in Bun) if (key) enumerated++;
console.log(enumerated === keys.length);
console.log(Reflect.deleteProperty(Bun, "Glob"), "Glob" in Bun);
try {
	delete object.Glob;
} catch (error) {
	console.log("delete", (error as Error).name);
}

// A writable member stored to before it is ever read keeps the stored value.
object.TOML = "replaced";
console.log(object.TOML, JSON.stringify(Object.getOwnPropertyDescriptor(Bun, "TOML")));
// A read-only member refuses a store and keeps its value.
try {
	object.Cookie = 1;
} catch (error) {
	console.log("store", (error as Error).name);
}
console.log(object.Cookie === named.Cookie, typeof object.Cookie);

for (const key of KEYS) {
	const { value, writable, enumerable, configurable } = Object.getOwnPropertyDescriptor(Bun, key)!;
	const same = key in named ? value === named[key] : "-";
	console.log(JSON.stringify([key, typeof value, writable, enumerable, configurable, same, object[key] === value]));
}
console.log(Object.entries(Bun).length === keys.length);

// Freezing makes a member that was never read read-only too.
Object.freeze(Bun);
const postgres = Object.getOwnPropertyDescriptor(Bun, "postgres")!;
console.log(Object.isFrozen(Bun), postgres.writable, postgres.configurable, postgres.value === named.postgres, postgres.value === Bun.sql);
