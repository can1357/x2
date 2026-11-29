// RUN: %s
// ENV: X2_CODE_CACHE=0
// UNSET: NODE_ENV
import { strict } from "./strict.js";
export const view = (name) => <b title={name}>{name.toUpperCase()}</b>;
// STDOUT: {"f":"jsxDEV","type":"b","props":{"title":"js","children":"JS"},"isStatic":false,"self":"undefined","n":6} ok
console.log(JSON.stringify(view("js")), strict);
