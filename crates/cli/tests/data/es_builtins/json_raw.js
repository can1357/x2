// RUN: %tiers %s
// STDOUT-FILE: json_raw.bun.out
// JSON.rawJSON and JSON.isRawJSON (JSON.parse source text access): raw values keep their
// spelling through JSON.stringify, wherever a value can come from.
const big = JSON.rawJSON("12345678901234567890");
const descriptor = Object.getOwnPropertyDescriptor(big, "rawJSON");
console.log(typeof big, Object.getPrototypeOf(big), Object.isFrozen(big), Object.keys(big), JSON.stringify(descriptor));
console.log(JSON.isRawJSON(big), JSON.isRawJSON({ rawJSON: "1" }), JSON.isRawJSON(Object.freeze(Object.assign(Object.create(null), { rawJSON: "1" }))), JSON.isRawJSON(1), JSON.isRawJSON(null), JSON.isRawJSON());
console.log(JSON.stringify({ big, list: [JSON.rawJSON("1.0"), JSON.rawJSON('"é\\n"'), JSON.rawJSON("null"), JSON.rawJSON("true")] }));
console.log(JSON.stringify(big), JSON.stringify([big], null, 2));
console.log(JSON.stringify({ x: 1, y: 2 }, (key, value) => (key === "x" ? JSON.rawJSON("1e400") : value)));
console.log(JSON.stringify({ o: { toJSON: () => JSON.rawJSON("7.50") } }));
console.log(JSON.rawJSON(12).rawJSON, typeof JSON.rawJSON(12).rawJSON, JSON.rawJSON(false).rawJSON);
for (const bad of ["", " 1", "1 ", "\t1", "1\n", "{}", "[1]", "abc", '"open', "1 2", "-"]) {
	try {
		JSON.rawJSON(bad);
		console.log("accepted", JSON.stringify(bad));
	} catch (error) {
		console.log("rejected", JSON.stringify(bad), error.constructor.name);
	}
}
console.log(JSON.rawJSON.length, JSON.isRawJSON.length, JSON.rawJSON.name, JSON.isRawJSON.name);

let total = 0;
for (let i = 0; i < 2000; i++) total += JSON.stringify([JSON.rawJSON(String(i)), i]).length;
console.log("hot", total);
