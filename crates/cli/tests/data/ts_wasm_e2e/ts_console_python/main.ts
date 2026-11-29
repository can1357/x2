// RUN: %s
// STDOUT: [Python tuple: (1, 2)] [Python bytes: b'A'] [Python module: <module 'builtins' (built-in)>]
// STDOUT: {
// STDOUT:   day: [Python date: datetime.date(2024, 1, 2)],
// STDOUT:   grid: [Python Grid: Grid(
// STDOUT:     1)],
// STDOUT: }
// STDOUT: ArrayBuffer(2) [ 0, 0 ] [Object: null prototype] {}

import { Grid } from "./helper.py";
import * as builtins from "py:builtins";
import datetime from "py:datetime";

console.log(builtins.tuple([1, 2]), builtins.bytes([65]), builtins);
console.log({ day: datetime.date(2024, 1, 2), grid: Grid() });
console.log(new ArrayBuffer(2), Object.create(null));
