import { metadata, readAsset } from "internal:standalone";
import type { BlobStore } from "internal:blob";

interface Metadata { main: [string, number]; execArgv: string[]; assets: [string, number][] }
const json: string | undefined = metadata();
export const standalone: Metadata | undefined = json === undefined ? undefined : JSON.parse(json);

export class EmbeddedStore implements BlobStore {
	// A fresh owned buffer per read, unlike BytesStore's shared memory.
	readonly kind = "embedded";
	constructor(readonly path: string, readonly size: number, readonly index: number) {}
	readSync(offset: number, length: number): Uint8Array {
		return readAsset(this.index, Math.min(offset, this.size), Math.min(length, Math.max(0, this.size - offset)));
	}
	read(offset: number, length: number): Promise<Uint8Array> { return Promise.resolve(this.readSync(offset, length)); }
}
export const embedded = standalone && new Map<string, EmbeddedStore>();
const directories = standalone && new Map<string, [string, number][]>();
export function directoryEntries(path: string): [string, number][] | undefined {
	return directories?.get(path.endsWith("/") ? path.replace(/\/+$/, "") : path);
}
if (standalone && embedded && directories) {
	function add(path: string, size: number, index: number) {
		embedded!.set(path, new EmbeddedStore(path, size, index));
		let mode = 0o100644;
		for (;;) {
			const slash = path.lastIndexOf("/");
			const name = path.slice(slash + 1);
			const parent = path.slice(0, slash);
			let children = directories!.get(parent);
			if (children) { children.push([name, mode]); break; }
			directories!.set(parent, [[name, mode]]);
			if (parent === "/$bunfs/root") break;
			path = parent; mode = 0o40755;
		}
	}
	add(standalone.main[0], standalone.main[1], 0);
	for (let i = 0; i < standalone.assets.length; i++) add(standalone.assets[i][0], standalone.assets[i][1], i + 1);
	for (const children of directories.values()) children.sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0);
}
