// Oracle: bun and x2 print identical stdout for this file.
// Modules written while the program runs resolve, though their directories were read before.
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";

const dir = mkdtempSync(join(tmpdir(), "created-"));
try {
	writeFileSync(join(dir, "a.ts"), "export const name = 'a';\n");
	console.log("a", (await import(join(dir, "a.ts"))).name);

	// The directory was listed for `a.ts`; `b.ts` comes after.
	writeFileSync(join(dir, "b.ts"), "export const name = 'b';\n");
	console.log("b", (await import(join(dir, "b.ts"))).name);

	// Extension probing and a relative specifier from a module in the directory.
	writeFileSync(join(dir, "c.ts"), "export const name = 'c';\n");
	writeFileSync(join(dir, "load.ts"), "export const load = (spec: string) => import(spec);\n");
	const { load } = await import(join(dir, "load.ts"));
	console.log("c", (await load("./c")).name);

	// A missing module, then the same specifier once the file exists.
	try {
		await load("./d");
		console.log("d resolved before it existed");
	} catch (error) {
		console.log("d missing", (error as Error).constructor.name);
	}
	writeFileSync(join(dir, "d.ts"), "export const name = 'd';\n");
	console.log("d", (await load("./d")).name);

	// A package installed after a lookup in its node_modules failed.
	const require = createRequire(join(dir, "load.ts"));
	try {
		require("late-pkg");
		console.log("late-pkg resolved before it existed");
	} catch (error) {
		console.log("late-pkg missing", (error as NodeJS.ErrnoException).code);
	}
	mkdirSync(join(dir, "node_modules", "late-pkg"), { recursive: true });
	writeFileSync(join(dir, "node_modules", "late-pkg", "package.json"), JSON.stringify({ name: "late-pkg", main: "main.js" }));
	writeFileSync(join(dir, "node_modules", "late-pkg", "main.js"), "module.exports = 'late';\n");
	console.log("late-pkg", require("late-pkg"));

	// A new directory under one already listed.
	mkdirSync(join(dir, "sub"));
	writeFileSync(join(dir, "sub", "index.ts"), "export const name = 'sub';\n");
	console.log("sub", (await load("./sub")).name);
} finally {
	rmSync(dir, { recursive: true, force: true });
}
