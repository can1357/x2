// RUN: %s

import { fetch } from "./py_tasks.py";
// STDOUT: 42
console.log(await fetch().then((value: number) => value + 1));
