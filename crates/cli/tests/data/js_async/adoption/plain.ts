// RUN: %s

import { plain, get_calls } from "./pyplain.py";
const c = plain(5);
const out: string[] = [];
c.then((v: any) => out.push("a" + v));
c.then((v: any) => out.push("b" + v));
out.push("await" + await c);
// STDOUT: a5,b5,await5 1
console.log(out.join(","), get_calls());
