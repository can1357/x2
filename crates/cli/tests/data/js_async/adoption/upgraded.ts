// RUN: %s
// STDOUT: upgraded.ts.out

import asyncio from "asyncio";
import { py_coro, needs_task, make_future, get_calls } from "./pyhelp.py";
await asyncio.sleep(0.005);
const jsP = new Promise(r => setTimeout(() => r("js"), 2));
console.log(JSON.stringify(await asyncio.gather(py_coro(1), jsP)));
const c = py_coro(5);
const out: string[] = [];
c.then((v: any) => out.push("a" + v));
c.then((v: any) => out.push("b" + v));
out.push("await" + await c);
console.log(out.join(","), get_calls());
console.log(JSON.stringify(await Promise.all([jsP, py_coro(2), make_future()])));
console.log(await needs_task());
