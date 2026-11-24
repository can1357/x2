// Oracle: bun and x2 print identical stdout for this file.
// A module reached through a symbolic link to its file is the module its target is.
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const dir = mkdtempSync(join(tmpdir(), "symlinked-"));
try {
	mkdirSync(join(dir, "real"));
	mkdirSync(join(dir, "linked"));
	writeFileSync(join(dir, "real", "mod.ts"), "export const state = { count: 0 };\n");
	symlinkSync(join("..", "real", "mod.ts"), join(dir, "linked", "mod.ts"));
	const real = await import(join(dir, "real", "mod.ts"));
	const linked = await import(join(dir, "linked", "mod.ts"));
	real.state.count++;
	console.log("same module", real === linked, linked.state.count);
} finally {
	rmSync(dir, { recursive: true, force: true });
}
