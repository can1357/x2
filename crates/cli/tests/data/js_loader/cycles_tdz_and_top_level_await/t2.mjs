(globalThis.log ||= []).push("t2 start");
await new Promise((r) => setTimeout(r, 5));
globalThis.log.push("t2 end");
