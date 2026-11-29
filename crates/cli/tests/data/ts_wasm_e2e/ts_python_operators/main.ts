// RUN: %s
// STDOUT: main.out

import { Vec } from "./helper.py";
import * as builtins from "py:builtins";
import datetime from "py:datetime";

const v: any = Vec(1, 2);
console.log(`${v + 1} ${1 + v} ${v / 2} ${-v}`);
console.log(`${datetime.date(2024, 3, 1) - (datetime.date(2024, 1, 1) as any)}`);
console.log("v=" + v, v + "!", `${v > 1}`, `${(v as any) >>> 1}`);
let total: any = Vec(0);
for (let i = 0; i < 2000; i++) total += 1;
console.log(`${total}`);
try {
    builtins.tuple([1]) + 1;
} catch (error) {
    console.log(String(error));
}
