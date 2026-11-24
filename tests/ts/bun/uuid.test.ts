// Oracle: bun and x2 print identical stdout for this file.
import { randomUUIDv5 } from "bun";

/** `randomUUIDv5` taking arguments its declared type rejects, to show its argument errors. */
const loose: (...args: unknown[]) => unknown = randomUUIDv5;

const show = (label: string, ...args: unknown[]) => {
	try {
		const uuid = loose(...args);
		console.log(label, Buffer.isBuffer(uuid) ? `Buffer ${uuid.toString("hex")}` : uuid);
	} catch (error) {
		if (!(error instanceof Error)) throw error;
		console.log(label, "throws", error.name, "code" in error ? error.code : undefined, error.message);
	}
};

// Name-based UUIDs are deterministic: these match Python's uuid.uuid5.
show("oid", "thread", "oid");
show("dns", "www.example.com", "dns");
show("url", "http://x", "URL");
show("x500", "cn=x", "x500");
show("uuid namespace", "abc", "6BA7B810-9dad-11d1-80b4-00c04fd430c8");
show("byte namespace", "abc", new Uint8Array(16).fill(1));
show("array buffer namespace", "abc", new ArrayBuffer(16));
show("byte name", new Uint8Array([97, 98, 99]), "dns");
show("empty name", "", "dns");
show("utf-8 name", "é😀", "dns");
show("base64", "abc", "dns", "base64");
show("base64url", "abc", "dns", "base64url");
show("buffer", "abc", "dns", "buffer");

show("undashed namespace", "abc", "6ba7b8109dad11d180b400c04fd430c8");
show("unknown namespace", "abc", "bogus");
show("short namespace", "abc", new Uint8Array(15));
show("no namespace", "abc");
show("number name", 123, "dns");
console.log(Bun.randomUUIDv5.name, typeof Bun.randomUUIDv5);
