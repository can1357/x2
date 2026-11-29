// RUN: %tiers %s
// STDOUT-FILE: ipc.out
// ONLY: macos
// CWD: %t

// Bun.spawn's IPC channel in both serializations, against a child of the same runtime.
import { dirname, join } from "node:path";

const childScript = join(dirname(process.argv[1]), "ipc_child.ts");
for (const serialization of ["json", "advanced"] as const) {
	const received: unknown[] = [];
	let disconnected: unknown = "no";
	const child = Bun.spawn([process.execPath, childScript], {
		ipc(message, subprocess) {
			received.push(message);
			if (subprocess !== child) received.push("wrong subprocess");
			if (message === "bye") child.disconnect();
		},
		onDisconnect(value) {
			disconnected = value;
		},
		serialization,
		stdout: "inherit",
		stderr: "inherit",
	});
	console.log(serialization, child.connected);
	const message: any = { text: "hello", list: [1, 2.5, true, null], nested: { deep: "x" } };
	if (serialization === "advanced") {
		message.date = new Date(0);
		message.map = new Map([["k", 1]]);
		message.big = 10n;
		message.buffer = Buffer.from("buf");
	}
	console.log("send", child.send(message));
	let callbackArg: unknown = "not called";
	child.send("second", (error: unknown) => {
		callbackArg = error;
	});
	const code = await child.exited;
	await new Promise(r => setTimeout(r, 20));
	console.log(serialization, "exit", code, "connected", child.connected, "disconnected", disconnected, "callback", callbackArg);
	console.log(serialization, "received", JSON.stringify(received));
	try {
		child.send("late");
	} catch (e: any) {
		console.log(e.code, e.message);
	}
	child.send("late", (error: any) => console.log("late callback", error.code));
	await new Promise(r => setTimeout(r, 10));
}
const plain = Bun.spawn(["true"]);
try {
	plain.send("x");
} catch (e: any) {
	console.log(e.code, e.message);
}
await plain.exited;
