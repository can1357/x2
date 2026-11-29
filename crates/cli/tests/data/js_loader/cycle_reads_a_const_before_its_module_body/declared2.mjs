import * as first from "./declared1.mjs";
export let early;
try { early = (first.read ?? first.default)(); } catch (e) { early = e.name; }
