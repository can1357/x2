import type { T } from "./types.ts";
export { type T as Renamed } from "./types.ts";
export {} from "./effect.ts";
export { type T as Mixed, n as value } from "./mixed.ts";
const n: T = 1;
console.log("typeonly.ts", typeof module, n);
export type { T };
