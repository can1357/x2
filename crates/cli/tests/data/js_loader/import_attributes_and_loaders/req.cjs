const j = (v) => JSON.stringify(v);
console.log(j(require("./data.json")), j(require("./data.toml")), j(require("./data.jsonc")), j(require("./list.json")));
const req = require("./note.txt");
console.log(j(Object.keys(req)), j(req.default), j(require("./doc.md").default));
