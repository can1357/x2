// RUN: %s
// STDOUT: Vec(2, 3) Vec(2, 3) Vec(0.5, 1.0) Vec(-1, -2)
// STDOUT: 60 days, 0:00:00
// STDOUT: v=Vec(1, 2) Vec(1, 2)! false 0
// STDOUT: Vec(2000,)
// STDOUT: TypeError: can only concatenate tuple (not "int") to tuple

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
