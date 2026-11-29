import { basename, dirname, extname, relative, resolve } from "node:path";
import { buildContentHash } from "internal:bun/hash";
import type { Options } from "internal:bun/build";

const alphabet = "0123456789abcdefghjkmnpqrstvwxyz";
/** Encode a content hash using the bundler filename alphabet. */
export function digest(bytes: Uint8Array): string {
	let hash = buildContentHash(bytes), result = "", rest = 0;
	for (let i = 0; i < 8; i++) {
		const byte = Number(hash & 255n);
		result += alphabet[byte & 31];
		rest |= (byte >>> 5) << (i * 3);
		hash >>= 8n;
	}
	for (let i = 0; i < 5; i++) { result += alphabet[rest & 31]; rest >>>= 5; }
	return result;
}

/** Number of hash digits exposed by an artifact using this template. */
export function hashLength(template: string): number {
	for (const match of template.matchAll(/\[hash(\d*)\]/g)) {
		if (!match[1]) return 8;
		const n = Number(match[1]);
		if (n) return Math.min(13, n);
	}
	return 8;
}

/** Expand an output naming template relative to the build root. */
export function pathOf(template: string, input: string, root: string, ext: string, hash: string, options: Options): string {
	const directory = relative(root, dirname(input)).split("/").map((part) => part === ".." ? "_.._" : part).join("/");
	const name = basename(input, extname(input));
	const output = template.replace(/\[(dir|name|ext|target|hash\d*)\]/g, (_all, key: string) => {
		if (key === "dir") return directory;
		if (key === "name") return name;
		if (key === "ext") return ext;
		if (key === "target") return options.target;
		const length = key === "hash" ? 8 : Number(key.slice(4));
		return length ? hash.slice(0, Math.min(13, length)) : _all;
	}).replace(/^\/+/, "");
	return options.outdir ? resolve(options.outdir, output) : `./${relative("/", resolve("/", output))}`;
}

/** URL used by one output to reference another. */
export function assetReference(options: Options, output: string, asset: string): string {
	if (options.publicPath !== undefined) {
		const name = options.outdir ? relative(resolve(options.outdir), asset) : asset.replace(/^\.\//, "");
		return `${options.publicPath.replace(/\/$/, "")}/${name}`;
	}
	const name = relative(dirname(output), asset);
	return name.startsWith(".") ? name : `./${name}`;
}
