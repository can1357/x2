// internal:bun/which — `Bun.which` and the executable lookup of `Bun.spawn`
// (src/which/lib.rs at bun-v1.4.4): a regular file the process may execute, found as an
// absolute path, relative to `cwd` when the name has a slash, else in `PATH`'s entries
// (relative entries against `cwd`, as execvp resolves them after the child's chdir).

import * as posix from "py:posix";
import * as stat from "py:stat";
import { OSError } from "py:builtins";

/** The platform's `MAX_PATH_BYTES`. */
export const MAX_PATH_BYTES = process.platform === "darwin" ? 1024 : 4096;

function isExecutableFile(path: string): boolean {
	try {
		if (!stat.S_ISREG(posix.stat(path).st_mode)) return false;
		return posix.access(path, posix.X_OK);
	} catch (e) {
		if (e instanceof OSError) return false;
		throw e;
	}
}

/** `[cwd/]segment/bin`, each separator only where the part before it is non-empty and unslashed. */
function joined(cwd: string, segment: string, bin: string): string {
	let out = cwd;
	if (out.length > 0 && !out.endsWith("/")) out += "/";
	out += segment;
	if (segment.length > 0 && !segment.endsWith("/")) out += "/";
	return out + bin;
}

/** The executable `bin` names, or null. */
export function which(path: string, cwd: string, bin: string): string | null {
	if (bin.length === 0) return null;
	if (bin.startsWith("/")) return isExecutableFile(bin) ? bin : null;
	let trimmed = cwd;
	while (trimmed.length > 1 && trimmed.endsWith("/")) trimmed = trimmed.slice(0, -1);
	if (bin.includes("/")) {
		if (cwd.length === 0) return null;
		const candidate = joined("", trimmed, bin.startsWith("./") ? bin.slice(2) : bin);
		return isExecutableFile(candidate) ? candidate : null;
	}
	const relativeBase = cwd.startsWith("/") ? trimmed : "";
	for (const segment of path.split(":")) {
		if (segment.length === 0) continue;
		const candidate = joined(segment.startsWith("/") ? "" : relativeBase, segment, bin);
		if (isExecutableFile(candidate)) return candidate;
	}
	return null;
}

export default { which, MAX_PATH_BYTES };
