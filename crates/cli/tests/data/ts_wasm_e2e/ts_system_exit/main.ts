// RUN: %s
// EXIT: 23
// STDOUT: ../../empty.out

import { stop } from "./py_helper.py";
try { stop(); } catch { console.log("caught"); }
