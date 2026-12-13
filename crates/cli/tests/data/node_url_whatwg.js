// RUN: %tiers %s
// STDOUT-FILE: node_url_whatwg.out
// node:url's WHATWG URL parser, serializer, setters and URLSearchParams against Node's
// output: WPT urltestdata-style cases (special and opaque schemes, credentials, IPv4 and
// IPv6 hosts, IDNA, percent-encoding, dot segments, file URLs, failures), the setters,
// live searchParams binding, util.inspect output and the file-URL helpers.
const url = require("node:url");
const util = require("node:util");

const parts = (u) => [u.href, u.origin, u.protocol, u.username, u.password, u.host, u.hostname, u.port, u.pathname, u.search, u.hash].join(" | ");

const cases = [
  ["http://example.com/a/b?q=1&r=2#frag"],
  ["https://example.com:443/"],
  ["https://example.com:8443/x"],
  ["HTTP://EXAMPLE.COM/A"],
  ["http://user:pa ss@host.com:8080/p"],
  ["http://a@b@c/"],
  ["http://[::1]:3000/x"],
  ["http://[2001:db8:0:0:0:0:2:1]/"],
  ["http://[::ffff:192.168.0.1]/"],
  ["http://192.168.0.1/"],
  ["http://0x7f.1/"],
  ["http://0300.0250.0.1/"],
  ["http://4294967295/"],
  ["http://4294967296/"],
  ["http://1.2.3.4.5/"],
  ["http://münchen.de/"],
  ["http://xn--mnchen-3ya.de/"],
  ["http://ＥＸＡＭＰＬＥ.com/"],
  ["http://example.com./"],
  ["http://ex%41mple.com/"],
  ["http://exa mple.com/"],
  ["http://example.com/a/./b/../c/%2e/d/%2E%2E/e"],
  ["http://example.com/ä ö?ü=ß#ñ"],
  ["http://example.com/\"<>`{}^|"],
  ["http://example.com/?'\"<>`"],
  ["  http://example.com/trim  "],
  ["http://exam\tple.com/new\nline"],
  ["http:\\\\example.com\\back\\slash"],
  ["http:example.com/no-slashes"],
  ["http://example.com"],
  ["http://example.com:/"],
  ["http://example.com:080/"],
  ["http://example.com:65536/"],
  ["ws://example.com:80/"],
  ["wss://example.com/chat"],
  ["ftp://ftp.example.com/file.txt"],
  ["file:///etc/passwd"],
  ["file://localhost/etc/hosts"],
  ["file:///C:/Windows/../System"],
  ["file:C|/x"],
  ["file://host/share/x"],
  ["mailto:someone@example.com"],
  ["javascript:alert(1)  "],
  ["data:text/plain,hello world"],
  ["blob:https://example.com/uuid"],
  ["blob:file:///x"],
  ["foo://user@host:99/p?q#f"],
  ["foo:/path/.//x"],
  ["foo:////x"],
  ["non-special://[1:2::3]:80/"],
  ["non-special://exa mple/"],
  ["sc://ñ.test/"],
  ["urn:isbn:0451450523"],
  ["http://example.com/%zz%41"],
  ["http://example.com/\u{1F600}?\u{1F600}#\u{1F600}"],
  ["http://example.com/\uD800"],
  ["//example.com/rel", "https://base.org/a/b"],
  ["/p/1?x#y", "http://h.org/x/y"],
  ["../up", "http://h.org/a/b/c"],
  ["?only-query", "http://h.org/a/b?old#frag"],
  ["#only-frag", "http://h.org/a/b?old#frag"],
  ["", "http://h.org/a/b?old#frag"],
  ["x", "file:///C:/dir/file"],
  ["/abs", "file:///C:/dir/file"],
  ["#f", "mailto:x"],
  ["y", "mailto:x"],
  ["http:rel", "http://h.org/a/b"],
  ["", ""],
  ["http://"],
  ["http://[::1"],
  ["http://a:b@/"],
  ["https://exa%00mple.com/"],
  ["not a url"],
  ["http://a.b.c.d.256/"],
  ["http://xn--a.com/"],
  ["http://XN--A.example/"],
  ["http://a\u200Db.com/"],
  ["http://\u0627\u0031.com/"],
];

for (const [input, base] of cases) {
  try {
    const u = base === undefined ? new URL(input) : new URL(input, base);
    console.log(JSON.stringify(input), base === undefined ? "" : JSON.stringify(base), "=>", parts(u));
  } catch (e) {
    console.log(JSON.stringify(input), base === undefined ? "" : JSON.stringify(base), "=> throws", e.name, e.code, e.message, JSON.stringify(e.input), JSON.stringify(e.base));
  }
  console.log("  canParse", base === undefined ? URL.canParse(input) : URL.canParse(input, base), "parse", URL.parse(input, base)?.href ?? null);
}

// Setters (WPT setters_tests-style).
const setters = [
  ["http://example.com/p", "protocol", "https"],
  ["http://example.com/p", "protocol", "file"],
  ["http://example.com/p", "protocol", "foo"],
  ["foo://example.com/p", "protocol", "bar"],
  ["https://example.com:8080/p", "protocol", "http"],
  ["https://example.com:80/p", "protocol", "http"],
  ["http://example.com/p", "username", "us er@"],
  ["http://example.com/p", "password", "p:w/d"],
  ["file:///p", "username", "x"],
  ["http://example.com/p", "host", "other.org:81"],
  ["http://example.com/p", "host", "other.org:80"],
  ["http://example.com/p", "host", ""],
  ["http://example.com/p", "hostname", "x.y:99"],
  ["http://example.com/p", "hostname", "[::2]"],
  ["mailto:x", "host", "h"],
  ["http://example.com/p", "port", "8080"],
  ["http://example.com:81/p", "port", ""],
  ["http://example.com/p", "port", "99999"],
  ["http://example.com/p", "port", "12ab"],
  ["http://example.com/p", "port", "80"],
  ["http://example.com/p", "pathname", "/a b/../c?d#e"],
  ["http://example.com/p", "pathname", "no-slash"],
  ["foo://h/p", "pathname", "x/y"],
  ["mailto:x", "pathname", "y"],
  ["http://example.com/p?q", "search", "?a=1 2&b='"],
  ["http://example.com/p?q", "search", ""],
  ["foo:bar   ?q", "search", ""],
  ["http://example.com/p", "hash", "#x y`"],
  ["http://example.com/p#x", "hash", ""],
  ["http://example.com/p", "href", "https://new.example/x?y"],
  ["http://example.com/p", "href", "bad url"],
];
for (const [href, key, value] of setters) {
  const u = new URL(href);
  try {
    u[key] = value;
    console.log("set", JSON.stringify(href), key, JSON.stringify(value), "=>", parts(u));
  } catch (e) {
    console.log("set", JSON.stringify(href), key, JSON.stringify(value), "=> throws", e.code, u.href);
  }
}

// searchParams: parsing, serialization and the live binding both ways.
const u = new URL("https://example.com/s?a=1&b=2&a=3&c=%20x+y&d&=e&&f=%zz&g=%C3%A9");
const sp = u.searchParams;
console.log(sp.get("a"), sp.getAll("a").join(","), sp.get("c"), sp.get("d"), sp.get(""), sp.get("f"), sp.get("g"), sp.has("b"), sp.has("b", "3"), sp.size);
console.log([...sp].map(([k, v]) => `${k}=${v}`).join(";"), [...sp.keys()].join(","), [...sp.values()].join(","));
sp.append("sp ace", "v&=+é~!'()*");
console.log(u.href, u.search);
sp.set("a", "only");
sp.delete("b");
sp.delete("c", "nope");
console.log(u.search, sp.toString());
sp.sort();
console.log(u.search);
u.search = "?x=1&y=2";
console.log(sp.toString(), sp.get("x"), u.searchParams === sp);
u.href = "https://example.com/?z=9";
console.log(sp.toString(), sp.get("z"));
for (const key of ["x", "z"]) sp.delete(key);
console.log(JSON.stringify(u.href), JSON.stringify(u.search));
const opaque = new URL("foo:bar   ?q=1");
opaque.searchParams.delete("q");
console.log(JSON.stringify(opaque.href), JSON.stringify(opaque.pathname));
const sorted = new URLSearchParams("z=1&\u{1F600}=2&\uFFFD=3&a=4&a=0");
sorted.sort();
console.log(sorted.toString());
console.log(new URLSearchParams({ a: "1", b: "x y" }).toString(), new URLSearchParams([["k", "v"], ["k", "w"]]).toString(), new URLSearchParams("?q=%41").get("q"));
console.log(new URLSearchParams("a=\uD800").toString(), new URLSearchParams([["\uDC00", "x"]]).toString());
for (const bad of [[["a"]], [1], { [Symbol.iterator]: 1 }]) {
  try { new URLSearchParams(bad); } catch (e) { console.log("params throws", e.code); }
}
try { URLSearchParams.prototype.get.call({}, "a"); } catch (e) { console.log("this throws", e.code); }
try { new URL(); } catch (e) { console.log("no args", e.code, e.message); }
try { sp.append("x"); } catch (e) { console.log("append", e.code); }

// Shape and inspection.
console.log(URL.length, URLSearchParams.length, Object.keys(new URL("http://a")), String(new URL("http://a/b")), JSON.stringify({ u: new URL("http://a/b") }));
console.log(Object.prototype.toString.call(new URL("http://a")), Object.prototype.toString.call(sp));
console.log(util.inspect(new URL("https://user:pw@example.com:8080/p?q=1#h")));
console.log(util.inspect(new URLSearchParams("a=1&b=2")), util.inspect(new URLSearchParams()), util.inspect(new URLSearchParams("a=1").keys()));
class MyURL extends URL { get extra() { return 1; } }
const mine = new MyURL("http://sub.example/x");
console.log(mine instanceof URL, mine.extra, mine.hostname, util.inspect(mine).split("\n")[0]);

// Helpers.
console.log(url.domainToASCII("münchen.de"), JSON.stringify(url.domainToASCII("xn--iñvalid.com")), url.domainToUnicode("xn--mnchen-3ya.de"), url.domainToASCII("1.2.3"), url.domainToASCII("[::1]"));
console.log(url.fileURLToPath("file:///tmp/a%20b/c"), url.pathToFileURL("/tmp/a b#c?d%e/").href, url.pathToFileURL("/x\\y").href);
console.log(url.fileURLToPath("file:///C:/a/b", { windows: true }), url.fileURLToPath("file://server/share/f", { windows: true }), url.pathToFileURL("C:\\a b\\c", { windows: true }).href, url.pathToFileURL("\\\\server\\share\\f", { windows: true }).href);
console.log(url.fileURLToPathBuffer("file:///tmp/%E2%82%AC%FF").toString("hex"));
for (const bad of ["file://host/x", "http://x/", "file:///a%2Fb"]) {
  try { url.fileURLToPath(bad); } catch (e) { console.log("fileURLToPath throws", e.code); }
}
console.log(JSON.stringify(url.urlToHttpOptions(new URL("http://u:p@[::1]:81/a?b#c"))));
console.log(url.format(new URL("http://u:p@xn--mnchen-3ya.de/a?b#c"), { unicode: true, auth: false, search: false, fragment: false }), url.format(new URL("http://u:p@xn--mnchen-3ya.de/a?b#c")));
console.log(url.format(new URL("foo:/.//x"), { search: false }));
