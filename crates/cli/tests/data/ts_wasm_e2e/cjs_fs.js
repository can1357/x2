// RUN: %tiers %s
// CWD: %t
// STDOUT: "héllo\n!\n" 9 true false
// STDOUT: [ "out.txt" ]
// STDOUT: ENOENT open ENOENT: no such file or directory, open 'nope.txt'
// STDOUT: 900150983cd24fb0d6963f7d28e17f72
// STDOUT: ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=
// STDOUT: 104152c5bfdca07bc633eebd46199f0255c9f49d
// STDOUT: 8 x=5 {"a":1}

const fs = require("fs"), crypto = require("crypto");
fs.writeFileSync("out.txt", "héllo\n");
fs.appendFileSync("out.txt", Buffer.from([0x21, 0x0a]));
console.log(JSON.stringify(fs.readFileSync("out.txt", "utf8")), fs.readFileSync("out.txt").length, fs.existsSync("out.txt"), fs.existsSync("nope"));
console.log(fs.readdirSync(".").filter((n) => n.endsWith(".txt")));
try { fs.readFileSync("nope.txt"); } catch (e) { console.log(e.code, e.syscall, e.message); }
console.log(crypto.createHash("md5").update("abc").digest("hex"));
console.log(crypto.createHash("sha256").update(Buffer.from("abc")).digest("base64"));
console.log(crypto.createHmac("sha1", "key").update("data").digest("hex"));
console.log(crypto.randomBytes(8).length, require("util").format("%s=%d %j", "x", 5, { a: 1 }));
