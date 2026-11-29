require("./no-esm.mjs");
console.log("main.cjs", typeof module);
import("./esm.mjs").then(() => import("./tla.js"));
