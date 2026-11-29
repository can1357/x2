import * as c1 from "./c1.mjs";
import { a } from "./c1.mjs";
export const b = "b";
export function callA() { return a(); }
console.log("c2 body", a(), JSON.stringify(Reflect.ownKeys(c1).map(String)));
try { c1.late; } catch (e) { console.log(e.name, e.message); }
