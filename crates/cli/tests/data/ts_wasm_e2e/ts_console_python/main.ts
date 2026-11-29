// RUN: %s
// STDOUT: main.out

import { Grid } from "./helper.py";
import * as builtins from "py:builtins";
import datetime from "py:datetime";

console.log(builtins.tuple([1, 2]), builtins.bytes([65]), builtins);
console.log({ day: datetime.date(2024, 1, 2), grid: Grid() });
console.log(new ArrayBuffer(2), Object.create(null));
