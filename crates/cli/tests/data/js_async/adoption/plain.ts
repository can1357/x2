// RUN: %s
// STDOUT: plain.ts.out

import { plain, get_calls } from "./pyplain.py";
const c = plain(5);
const out: string[] = [];
c.then((v: any) => out.push("a" + v));
c.then((v: any) => out.push("b" + v));
out.push("await" + await c);
console.log(out.join(","), get_calls());
