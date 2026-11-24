import { expect, test } from "bun:test";

test("seeded wyhash preserves Bun's short and overlapping final blocks", () => {
	const lengths = [0, 1, 3, 4, 16, 17, 47, 48, 49, 96, 97, 1024];
	const storage = Uint8Array.from({length: 1025}, (_, i) => 17 * (i - 1) + 5);
	const hashes = lengths.map(n => Bun.hash.wyhash(storage.subarray(1, n + 1), 0x123456789abcdef0n));
	expect(hashes).toEqual([
		0x20cc191e804ca6a8n, 0xca225cad07edcab1n, 0xd1bbe45d3b31d93cn, 0xf3115510201bd2f9n,
		0x3a8a822c3e1d3939n, 0x8a69e850b414e6adn, 0x6cc7bac3a2fb675fn, 0xf49efd7691703020n,
		0x5b0ce6d77f781545n, 0xc685e311cc3e3279n, 0xddaaa09e0dc3b317n, 0xd8377140f7ec3d19n,
	]);
});

test("string hashing uses UTF-8, joining surrogate pairs and replacing lone units", () => {
	expect(Bun.hash(String.fromCharCode(0xd83d, 0xde80))).toBe(0x1742cc284cc9a075n);
	expect(Bun.hash("X\0\ud800z")).toBe(0x3286f028ff70ad43n);
});
