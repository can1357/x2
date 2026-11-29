// RUN: %s
// STDOUT: ../ok.out
// ONLY: macos linux
// ENV: TZ=America/New_York

const { Worker, isMainThread } = require("node:worker_threads");

if (isMainThread) {
	async function main() {
		for (let round = 0; round < 3; round++) {
			const exits = Array.from({ length: 16 }, () => new Promise((resolve, reject) => {
				const worker = new Worker(__filename);
				worker.once("error", reject);
				worker.once("exit", (code) => {
					if (code === 0) resolve();
					else reject(new Error(`timezone worker exited with ${code}`));
				});
			}));
			await Promise.all(exits);
		}
		console.log("ok");
	}
	main().catch((error) => {
		console.error(error);
		process.exit(1);
	});
} else {
	// Both CommonJS startup (node:process) and this module import py:time.
	require("node:os");
}
