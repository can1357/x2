// Oracle: `node --no-warnings path-normalize.test.ts` and `x2 path-normalize.test.ts` print the same stdout.
import path from "node:path";
const inputs = ["", ".", "..", "/", "//", "///a//b/", "a/./b/../c", "../../a", "/../a", "a/..", "a/../..", "./", "../", "/a/b/c/../../..", "..a/.b/c..", "é/😀/../x", "C:\\a\\..\\b", "\\\\srv\\share\\x\\..", "C:", "a\\b/../c"];
for (const api of [path.posix, path.win32]) {
	for (const p of inputs) {
		const row: unknown[] = [];
		for (const f of [() => api.normalize(p), () => api.join("x", p, ".."), () => api.resolve("/base", p), () => api.relative("/base/y", p)]) {
			try { row.push(f()); } catch (e: any) { row.push(`ERR ${e.code}`); }
		}
		console.log(JSON.stringify([p, row]));
	}
}
