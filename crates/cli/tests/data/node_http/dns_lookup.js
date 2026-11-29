// RUN: %tiers %s
// STDOUT-FILE: dns_lookup.out
// ONLY: macos linux
// ENV: UV_THREADPOOL_SIZE=1

const assert = require("node:assert/strict");
const dns = require("node:dns");
const { AsyncLocalStorage } = require("node:async_hooks");
const store = new AsyncLocalStorage();

function lookup(context) {
	return store.run(context, () => new Promise((resolve, reject) => {
		let returned = false;
		dns.lookup("localhost", { family: 4, all: true }, (err, records) => {
			assert.ok(returned);
			assert.equal(store.getStore(), context);
			if (err) reject(err);
			else resolve(records);
		});
		returned = true;
	}));
}

// Queue a FIFO open ahead of an uncached lookup on a one-thread libuv pool. The
// lookup cannot finish before the JS immediate opens the other end, regardless
// of machine speed or how quickly localhost resolves. No external DNS is needed.
async function checkPool() {
	const fs = require("node:fs");
	const path = require("node:path");
	const dir = fs.mkdtempSync(path.join(require("node:os").tmpdir(), "x2-dns-"));
	const fifo = path.join(dir, "fifo");
	try {
		require("node:child_process").execFileSync("mkfifo", [fifo]);
		const reader = fs.promises.open(fifo, "r");
		let writer;
		try {
			const lookupDone = new Promise((resolve, reject) => {
				dns.lookup("localhost", err => {
					if (err) reject(err);
					else resolve(writer !== undefined);
				});
			});
			setImmediate(() => { writer = fs.openSync(fifo, "r+"); });
			await (await reader).close();
			assert.equal(await lookupDone, true);
		} finally {
			if (writer !== undefined) fs.closeSync(writer);
		}
	} finally {
		fs.rmSync(dir, { recursive: true, force: true });
	}
}

(async () => {
	await checkPool();
	const [a, b] = await Promise.all([lookup("first"), lookup("second")]);
	assert.ok(a.length > 0);
	assert.deepEqual(a, b);
	const expected = b[0].address;
	a[0].address = "changed";
	a.length = 0;
	assert.equal(b[0].address, expected);
	assert.equal((await lookup("cached"))[0].address, expected);
	const result = await dns.promises.lookup("localhost", { family: 4, order: "ipv6first" });
	assert.equal(result.address, expected);
	assert.equal(result.family, 4);
	console.log("lookup ok");
})();
