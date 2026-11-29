// RUN: %s
// STDOUT: main.out

import { callKw } from "internal:py";
import { assemble } from "./helper.py";
import * as builtins from "py:builtins";
import path from "path";
import nodePath from "node:path";

if (path !== nodePath) throw new Error("bare Node module resolves differently");
if (callKw(assemble, ["a"], { tail: "b", flag: undefined }) !== "ab") {
    throw new Error("keyword calls must leave omitted keywords to Python");
}
if (encodeURI("https://x/é#🙂") !== "https://x/%C3%A9#%F0%9F%99%82" ||
    decodeURI("%2f%EF%AC%81") !== "%2fﬁ" || decodeURIComponent("%2f") !== "/") {
    throw new Error("URI codecs mishandle reserved characters or Unicode");
}
let rejected = false;
try { decodeURIComponent("%ED%A0%80"); } catch (e) { rejected = e instanceof URIError; }
if (!rejected) throw new Error("URI decoder accepted an encoded surrogate");

function privateFrame() {
    const target = {};
    Error.captureStackTrace(target, privateFrame);
    return target;
}
const stack = privateFrame();
if (!stack.stack.includes("main.ts:") || stack.stack.includes("at privateFrame") ||
    Object.keys(stack).length !== 0) {
    throw new Error("stack capture did not omit its helper or is enumerable");
}
if ("URIError" in builtins || "Buffer" in builtins) throw new Error("JS globals leaked into Python");
console.log("host ok");
