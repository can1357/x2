import { late } from "./n1.mjs";
export const readLate = () => late;
try { console.log(late); } catch (e) { console.log("n2 body", e.name, e.message); }
