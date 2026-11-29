globalThis.log = (globalThis.log || []); globalThis.log.push("t1 start");
import "./t2.mjs";
globalThis.log.push("t1 end");
