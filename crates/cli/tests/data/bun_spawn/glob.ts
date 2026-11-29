// RUN: %tiers %s
// STDOUT-FILE: glob.out
// ONLY: macos
// CWD: %t

import DefaultBun, { Glob } from "bun";
import { mkdirSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";

console.log("identity", Glob === DefaultBun.Glob, Glob === Bun.Glob);
for (const [pattern, paths] of [
	["**/*.md", ["a.md", "books/api.md", "books/js/index.md", "books/a.md/b", ".hidden.md", "a.MD"]],
	["{src,test}/[a-z]?*.{ts,js}", ["src/a.ts", "src/a7.ts", "test/z44.js", "test/A7.js", "lib/q1.ts"]],
	["!**/*.tmp", ["a.tmp", "nested/no", "x"]],
	["file{09..13..2}", ["file9", "file09", "file11", "file12", "file13"]],
	["@(a|b)\\*", ["a*", "b*", "ab", "c*"]],
	["?", ["😀", "/", "aa", "."]],
] as const) {
	const glob = new Glob(pattern);
	console.log("match", pattern, paths.map((p) => Number(glob.match(p))).join(""));
}

const cwd = resolve(`glob-fixture-${process.pid}`);
mkdirSync(cwd);
try {
	mkdirSync(`${cwd}/guide/deep`, { recursive: true });
	mkdirSync(`${cwd}/.drafts`);
	for (const path of ["readme.md", "guide/api.md", "guide/deep/example.md", "guide/index.ts", ".notes.md", ".drafts/draft.md"]) writeFileSync(`${cwd}/${path}`, "doc");
	symlinkSync("guide", `${cwd}/manual`);
	symlinkSync("readme.md", `${cwd}/linked.md`);
	symlinkSync("missing", `${cwd}/broken`);
	for (const [pattern, options] of [
		["**/*.md", {}], ["**/*.md", { dot: true }], ["**/*.md", { followSymlinks: true }],
		["{guide,manual}/*.{ts,md}", {}], ["{guide,manual}/*.{ts,md}", { followSymlinks: true }],
		["./*", { onlyFiles: false }], ["guide/**", { onlyFiles: false }], [".*", {}],
		["manual/*.md", {}], ["linked.md", {}], ["**/*.md", { absolute: true }],
	] as const) {
		const glob = new Glob(pattern);
		const sync = [...glob.scanSync({ cwd, ...options })].sort();
		const asyncPaths: string[] = [];
		for await (const name of glob.scan({ cwd, ...options })) asyncPaths.push(name);
		console.log("scan", pattern, sync.map((s) => s.replace(cwd, "<cwd>")).join(","), JSON.stringify(sync) === JSON.stringify(asyncPaths.sort()));
	}
	console.log("string cwd", [...new Glob("*.md").scanSync(cwd)].join(","));
	try { [...new Glob("**").scanSync({ cwd, followSymlinks: true, throwErrorOnBrokenSymlink: true })]; }
	catch (e) { console.log("broken", e.code, e.path); }
} finally {
	rmSync(cwd, { recursive: true, force: true });
}
