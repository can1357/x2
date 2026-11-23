// node:path/posix — the posix flavour of node:path (Node's `require("path").posix`).

import { posix as path } from "node:path";

export const {
	sep,
	delimiter,
	resolve,
	normalize,
	isAbsolute,
	join,
	relative,
	toNamespacedPath,
	dirname,
	basename,
	extname,
	format,
	parse,
	matchesGlob,
	_makeLong,
	posix,
	win32,
} = path;

export default path;
