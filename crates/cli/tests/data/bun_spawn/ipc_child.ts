// The child side of ipc.ts.
console.log("child", typeof process.send, process.connected, process.env.NODE_CHANNEL_FD, process.env.NODE_CHANNEL_SERIALIZATION_MODE);
let count = 0;
process.on("message", (message: any) => {
	count++;
	if (count === 1) {
		const summary: any = { kind: typeof message, keys: Object.keys(message) };
		if (message.date) summary.date = message.date instanceof Date && message.date.getTime();
		if (message.map) summary.map = message.map instanceof Map && message.map.get("k");
		if (message.big) summary.big = typeof message.big;
		if (message.buffer) summary.buffer = Buffer.isBuffer(message.buffer) && message.buffer.toString();
		process.send!(summary);
	} else {
		process.send!(message);
		process.send!("bye");
	}
});
process.on("disconnect", () => console.log("child disconnect", process.connected));
