import { b, callA } from "./c2.mjs";
export function a() { return "a"; }
export let late = "late";
console.log("c1 body", b, callA());
