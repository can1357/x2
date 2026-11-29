// RUN: %s
// STDOUT: ts_path.out

import path from "node:path";
import pathAgain from "node:path";
import { modules } from "py:sys";
if (path !== pathAgain) throw new Error("builtin loaded twice");
if ("node:path" in modules) throw new Error("builtin leaked into sys.modules");
console.log(path.posix.normalize("/usr//lib/../bin/"));
console.log(path.win32.join("C:\\", "one", "two"));
