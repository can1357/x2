export * from "./a.mjs";
export { x as y, default as aDefault } from "./a.mjs";
import { x as z } from "./a.mjs";
export { z };
export * as nsA from "./a.mjs";
