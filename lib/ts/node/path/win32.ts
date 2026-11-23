// node:path/win32 — the win32 flavour of node:path (Node's `require("path").win32`).

import { win32 as path } from "node:path";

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
