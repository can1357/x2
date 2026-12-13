// RUN: %tiers %s
// STDOUT-FILE: node_url_legacy.out
// Node's legacy url.parse, url.format, url.resolve and url.resolveObject against Node's
// output: whitespace and backslash handling, protocols with and without slashes, auth,
// ports, IPv6 and IDNA hosts, auto-escaping, query parsing, the Url shape, and errors.
process.noDeprecation = true;
const url = require("node:url");

const keys = ["protocol", "slashes", "auth", "host", "port", "hostname", "hash", "search", "query", "pathname", "path", "href"];
const show = (u) => keys.map((k) => `${k}=${JSON.stringify(u[k])}`).join(" ");

const inputs = [
  "http://user:pass@host.com:8080/p/a/t/h?query=string#hash",
  "  HTTP://EXAMPLE.com/A\\B?c\\d#e\\f  ",
  "//host/path",
  "/just/a/path?x=1",
  "/just a path",
  "///triple",
  "?only=query",
  "#only-hash",
  "mailto:someone@example.com",
  "javascript:alert(1)",
  "file:///etc/passwd",
  "file:etc/passwd",
  "http://[::1]:3000/x",
  "http://[fe80::1%25en0]/",
  "http://münchen.de/ä?ö=ü#ß",
  "http://a b.com/",
  "http://exa\tmple.com/",
  "http://x.com/<>\"'`{}|\\^",
  "http://user@/path",
  "http://@host/",
  "http://a.com:/x",
  "http://a.com:abc/x",
  "foo://bar.com/baz",
  "HTTPS://Foo.COM",
  "http://a.com?x",
  "http://a.com#y",
  "http://xn--mnchen-3ya.de",
  "http://x.com/" + "a".repeat(10),
  "http://" + "a".repeat(300) + ".com/",
  "git+ssh://git@github.com:user/repo.git",
  "http://a.com/%zz%41",
  "",
];
for (const input of inputs) {
  for (const args of [[], [true], [false, true]]) {
    try {
      console.log(JSON.stringify(input), JSON.stringify(args), show(url.parse(input, ...args)));
    } catch (e) {
      console.log(JSON.stringify(input), JSON.stringify(args), "throws", e.name, e.code, e.message);
    }
  }
}
for (const bad of [1, null, undefined, {}]) {
  try { url.parse(bad); } catch (e) { console.log("parse", String(bad), "throws", e.code); }
}
for (const bad of ["http://a:b:c/", "http://[::1"]) {
  try { console.log(show(url.parse(bad))); } catch (e) { console.log(JSON.stringify(bad), "throws", e.code, e.message); }
}

const objects = [
  { protocol: "http", host: "a.com", pathname: "/x", query: { a: 1, b: ["x", "y z"] } },
  { protocol: "https:", hostname: "::1", port: 8080, pathname: "p", search: "s#t", hash: "h" },
  { protocol: "file", pathname: "/etc/hosts" },
  { protocol: "mailto", auth: "a:b c", host: "x.com" },
  { slashes: true, hostname: "h", pathname: "a?b#c" },
  { protocol: "foo", host: "bar", pathname: "baz" },
  {},
];
for (const object of objects) console.log(JSON.stringify(object), url.format(object));
console.log(url.format("http://a.com/x y"), url.format(url.parse("http://a@b.com:1/c?d#e")));
try { url.format(5); } catch (e) { console.log("format 5 throws", e.code); }

const bases = ["http://a.com/b/c/d;p?q", "http://a/b/c/", "mailto:a@b.com", "file:///a/b", "http://user@host/a"];
const relatives = ["g", "./g", "g/", "/g", "//g", "?y", "g?y", "#s", "../g", "../../../g", ".", "..", "", "http:g", "https://other/x", "mailto:x@y", "g;x?y#s"];
for (const base of bases) {
  for (const rel of relatives) {
    console.log(JSON.stringify(base), JSON.stringify(rel), url.resolve(base, rel));
  }
}
// Every branch of resolveObject: hosts climbed into by non-slashed URLs, `auth@` in such
// a host, protocol changes to slashed and non-slashed schemes, dot segments past the root.
const branchCases = [
  ["mailto:local1@domain1", "local2@domain2"],
  ["mailto:local1@domain1", "../x@y"],
  ["mailto:user@host/a/b", "?q"],
  ["mailto:a@b", "c@d?e"],
  ["javascript:alert(1)", "x"],
  ["foo:bar", "../../baz"],
  ["foo:bar/baz", "."],
  ["foo:a/b/../c", "../.."],
  ["news:x/y", "z/"],
  ["http://a/b/c/d", "https:/x/y"],
  ["http://a/b/c/d", "https:"],
  ["http://a/b/c/d", "ftp:host/p"],
  ["http://a/b/c/d", "file:x"],
  ["http://a/b/c/d", "javascript:void(0)"],
  ["http://a/b/c/d", "foo:bar"],
  ["http://u:p@a/b", "//c/d"],
  ["http://u:p@a/b", "/x"],
  ["http://u:p@a/b", "http://a/x"],
  ["http://a/b/c/d", "../../../../g/.."],
  ["http://a/b/c/d", "g/./h/../i/."],
  ["/a/b/c", "../d"],
  ["a/b/c", "../../../../d"],
  ["a/b", "."],
  ["", "x"],
  ["http://a", "?q"],
  ["http://a/", "#f"],
  ["//a/b", "c"],
  ["file:///C:/a/b", "../c"],
  ["file://host/a", "//other/b"],
  ["http://ex.com", "//"],
];
for (const [base, rel] of branchCases) {
  console.log(JSON.stringify(base), JSON.stringify(rel), url.resolve(base, rel), show(url.resolveObject(base, rel)));
}
const relObject = url.parse("../x?y#z");
console.log(show(url.parse("http://h/a/b/c").resolveObject(relObject)), show(relObject));
const custom = new url.Url();
custom.extra = "kept";
custom.protocol = "http:";
custom.host = custom.hostname = "h";
custom.pathname = "/a/b";
console.log(show(custom.resolveObject("c")), custom.resolveObject("c").extra);
console.log("resolveObject on null", url.Url.prototype.resolveObject.call(null, "x").href);
const symbol = Symbol("s");
const withSymbol = url.parse("http://h/a");
withSymbol[symbol] = 1;
console.log("symbol copied", withSymbol.resolveObject("b")[symbol]);
const resolved = url.resolveObject("http://a.com/b/c", "../d?e");
console.log(show(resolved), resolved instanceof url.Url);

const parsed = url.parse("http://a.com/b?c=d#e", true);
const enumerated = [];
for (const key in parsed) enumerated.push(key);
console.log(enumerated.join(","), Object.keys(parsed).join(","), Object.getPrototypeOf(parsed.query) === null);
console.log(url.Url.length, Object.getOwnPropertyNames(url.Url.prototype).join(","), url.Url.prototype.parse.length, url.parse.length, url.format.length, url.resolve.length, url.resolveObject.length);
const manual = new url.Url();
manual.parse("http://x.com:81/y");
console.log(show(manual), manual.format());
