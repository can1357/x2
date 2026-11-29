// RUN: %s

import path from "node:path";
import pathAgain from "node:path";
import { modules } from "py:sys";
if (path !== pathAgain) throw new Error("builtin loaded twice");
if ("node:path" in modules) throw new Error("builtin leaked into sys.modules");
// STDOUT: /usr/bin/
console.log(path.posix.normalize("/usr//lib/../bin/"));
// STDOUT: C:\one\two
console.log(path.win32.join("C:\\", "one", "two"));
