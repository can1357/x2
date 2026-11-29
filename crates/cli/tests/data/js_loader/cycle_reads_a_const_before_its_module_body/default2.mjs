import * as first from "./default1.mjs";
export let early;
try { early = (first.read ?? first.default)(); } catch (e) { early = e.name; }
