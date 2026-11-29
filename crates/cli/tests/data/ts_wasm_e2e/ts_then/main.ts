// RUN: %s
// STDOUT: ../42.out

import { fetch } from "./py_tasks.py";
console.log(await fetch().then((value: number) => value + 1));
