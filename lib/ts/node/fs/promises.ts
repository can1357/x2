// node:fs/promises — the promise API of node:fs.

import { promises } from "node:fs";

export const {
	readFile,
	writeFile,
	appendFile,
	readdir,
	stat,
	lstat,
	mkdir,
	mkdtemp,
	unlink,
	rmdir,
	rm,
	rename,
	copyFile,
	realpath,
	access,
	constants,
} = promises;

export default promises;
