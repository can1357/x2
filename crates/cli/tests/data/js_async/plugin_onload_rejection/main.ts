// RUN: %s
// STDOUT: CAUGHT ResolveMessage
// STDOUT: ALIVE
// STDERR: ../../empty.out

import { readFileSync } from "node:fs";
const dir = import.meta.dir;
const slow = (p: string) =>
	(async () => {
		await new Promise(resolve => setTimeout(resolve, 1));
		return { contents: readFileSync(p, "utf8"), loader: "ts" };
	})();
Bun.plugin({
	name: "slow-onload",
	setup(build) {
		build.onLoad({ filter: /entry\.ts(?:\?mtime=\d+)?$/ }, () => slow(dir + "/entry.ts"));
		build.onLoad({ filter: /mid\.ts(?:\?mtime=\d+)?$/ }, () => slow(dir + "/mid.ts"));
	},
});
try {
	await import(dir + "/entry.ts?mtime=1");
	console.log("RESOLVED");
} catch (e) {
	console.log("CAUGHT", (e as Error).name);
}
setTimeout(() => console.log("ALIVE"), 20);
