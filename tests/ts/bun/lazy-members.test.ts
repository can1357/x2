// Oracle: bun and x2 print identical stdout for this file.
// `Bun` members whose modules x2 loads on first use: the console formatter (`Bun.inspect`) and
// the socket API (`Bun.connect`, `Bun.listen`). Their properties are the same before and after.
import * as bun from "bun";

const describe = (key: string) => {
	const { value, writable, enumerable, configurable } = Object.getOwnPropertyDescriptor(Bun, key)!;
	return JSON.stringify([key, typeof value, value.name, value.length, writable, enumerable, configurable, value === (bun as Record<string, unknown>)[key]]);
};
for (const key of ["inspect", "connect", "listen"]) console.log(describe(key));
const table = Object.getOwnPropertyDescriptor(Bun.inspect, "table")!;
console.log(typeof table.value, table.value.name, table.value.length, table.writable, table.enumerable, table.configurable);
console.log(Bun.inspect.custom === Symbol.for("nodejs.util.inspect.custom"));

console.log(Bun.inspect({ list: [1, "two", { three: new Map([[3, [3]]]) }] }));
console.log(Bun.inspect.table([{ a: 1, b: "x" }, { a: 2, b: "y" }]));

const server = Bun.listen({
	hostname: "127.0.0.1",
	port: 0,
	socket: {
		data(socket, data) {
			socket.write(`echo:${data}`);
			socket.end();
		},
	},
});
const reply = await new Promise<string>(resolve => {
	void Bun.connect({
		hostname: "127.0.0.1",
		port: server.port,
		socket: {
			open(socket) { socket.write("hi"); },
			data(socket, data) {
				resolve(String(data));
				socket.end();
			},
		},
	});
});
server.stop(true);
console.log(reply);
for (const key of ["inspect", "connect", "listen"]) console.log(describe(key));
