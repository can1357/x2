// RUN: %s

import asyncio from "asyncio";
import { py_coro, needs_task, make_future, get_calls } from "./pyhelp.py";
await asyncio.sleep(0.005);
const jsP = new Promise(r => setTimeout(() => r("js"), 2));
// STDOUT: [1,"js"]
console.log(JSON.stringify(await asyncio.gather(py_coro(1), jsP)));
const c = py_coro(5);
const out: string[] = [];
c.then((v: any) => out.push("a" + v));
c.then((v: any) => out.push("b" + v));
out.push("await" + await c);
// STDOUT: a5,b5,await5 2
console.log(out.join(","), get_calls());
// STDOUT: ["js",2,"fut"]
console.log(JSON.stringify(await Promise.all([jsP, py_coro(2), make_future()])));
// STDOUT: true
console.log(await needs_task());
