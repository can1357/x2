Promise.reject(new Error("boom"));
setTimeout(() => console.log("never"), 50);
console.log("sync end");
