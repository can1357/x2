import def, { live, changeLive } from "binding_source";
let hidden = 3;
const bound = -0, loneSurrogate = "\uD800";
export const readPrimitive = () => 1 / bound;
export const readSurrogate = () => loneSurrogate;
function readLate() { return late; }
export function earlyConst() { return delayed; }
export let constTdz = false;
try { earlyConst(); } catch { constTdz = true; }
const delayed = 17;
export const laterConst = () => delayed;
let rhsEvaluated = false;
export let tdzRead = false;
export let tdzWrite = false;
try { readLate(); } catch { tdzRead = true; }
try { late = (rhsEvaluated = true, 3); } catch { tdzWrite = rhsEvaluated; }
let late = 5;
export let aliasOriginal = readLate();
let mirrored = 1;
export { mirrored as alias };
export function bumpAlias() { return ++mirrored; }
export function read() { return [hidden, live, def, late]; }
export function update() { hidden = hidden + 1; changeLive(live + 1); }
function recurse(n) { return n === 0 ? 1 : n * recurse(n - 1); }
function patched(n) { return n === 0 ? 7 : 9 + patched(n - 1); }
export const factorial = recurse;
export const alternate = patched;
