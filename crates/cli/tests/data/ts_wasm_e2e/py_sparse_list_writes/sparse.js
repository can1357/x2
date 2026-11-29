// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --jit-hotloop=3 %s
// STDOUT: ../../ok.out

import * as writers from "./writers";
const rows = [];
for (let i = 0; i < 128; ++i) rows.push([0, 1, 2, 3, 4, 5, 6]);
const row = [0, 1, 2, 3, 4, 5, 6];
for (const i of [0, 1, 2, 5, 6]) delete row[i];
rows.push(row);
writers.write(rows, 1, undefined);
for (const i of [0, 1, 4, 6]) {
    if (!(i in row) || row[i] !== undefined) throw new Error("missing own item " + i);
}
if (row[2] !== 4 || row[3] !== 3 || 5 in row) throw new Error("wrong range");
console.log("ok");
