// Oracle: `node --no-warnings url.test.ts` and `x2 url.test.ts` print the same stdout.
import * as url from "node:url";
const { URL, URLSearchParams } = url;
const show = (label: string, f: () => unknown) => { try { console.log(label, JSON.stringify(f())); } catch (e: any) { console.log(label, "ERR", e.name, e.code, e.message, e.input, e.base); } };
const inputs = [
  "https://user:pa ss@EXAMPLE.com:443/a/./b/../c d?x=1&y=2#frag",
  "http://[::1]:8080/x", "http://[2001:db8::1:0:0:1]/", "http://192.168.0.1/", "http://0x7f.1/", "http://4294967295/", "http://4294967296/",
  "file:///C:/x/y", "file://host/share", "FILE:///a/../../b", "mailto:Joe@Example.com", "data:text/plain,hi there ", "javascript:alert(1)",
  "http://münchen.de/ä?ö=ü#ß", "http://xn--mnchen-3ya.de", "http://a b/", "http://exa%41mple.com", "https://ex%2Fample.com", "non-spec://h/p?q#f",
  "blob:https://example.com/uuid", "ws://x:80/", "wss://x:443/", "ftp://x:21/", "http://x:65536/", "http://x:0080/", "  http://trim.me/\t\n ",
  "http:\\\\back\\slash", "http://a/%zz%41", "sc://ñ", "sc:\\../", "http://@host/", "http://u@/", "//no-scheme", "", "http://1.2.3.4.5/", "http://ß.de/",
  "http://faß.example", "http://Ⅷ.example", "http://xn--abc", "http://a.b.c.0x1/", "https://[::ffff:1.2.3.4]/",
];
for (const s of inputs) show(s, () => { const u = new URL(s); return [u.href, u.origin, u.protocol, u.username, u.password, u.host, u.hostname, u.port, u.pathname, u.search, u.hash]; });
const bases: [string, string][] = [["../x?y", "http://a/b/c/d"], ["//h2/p", "https://h/q"], ["?q", "http://a/b"], ["#f", "http://a/b?c"], ["", "http://a/b#c"], ["x", "mailto:a"], ["/p", "file:///C:/a/b"], ["x", "invalid"]];
for (const [i, b] of bases) show(`${i} @ ${b}`, () => new URL(i, b).href);
show("repeated parse isolation", () => {
  const text = "https://[::1]/a/b?x=1";
  const first = new URL(text), second = URL.parse(text)!;
  first.pathname = "/edited";
  second.searchParams.set("x", "2");
  second.hostname = "example.org";
  return [first.href, second.href, new URL("../c", text).href, new URL(text).href];
});
show("opaque parse isolation", () => {
  const text = "data:hello  #frag";
  const first = new URL(text);
  first.hash = "";
  return [first.pathname, new URL(text).pathname];
});
show("invalid absolute, valid relative", () => [URL.parse("/x"), URL.canParse("/x"), new URL("/x", "https://example.org").href]);
show("canParse", () => [URL.canParse("x"), URL.canParse("x", "http://a/"), URL.canParse("http://a")]);
show("parse", () => [URL.parse("x"), URL.parse("/y", "http://a/b")?.href]);
const u = new URL("http://a.com/p?a=1&b=2&a=3#h");
u.searchParams.append("c", "x y");
show("sp1", () => [u.href, u.search, u.searchParams.toString(), u.searchParams.size]);
u.search = "?z=9"; show("sp2", () => [u.searchParams.get("z"), [...u.searchParams], u.href]);
u.searchParams.delete("z"); show("sp3", () => [u.href, u.search]);
u.hash = ""; u.pathname = "/new path"; u.port = "8080"; u.hostname = "B.COM"; u.username = "us er"; u.password = "p@ss"; u.protocol = "https";
show("set1", () => u.href);
u.protocol = "ftp"; u.port = "21"; show("set2", () => u.href);
u.host = "c.org:99"; show("set3", () => [u.href, u.host]);
u.href = "http://reset/"; show("set4", () => [u.href, [...u.searchParams]]);
show("badhref", () => { u.href = "nope"; return u.href; });
show("json", () => JSON.stringify({ u: new URL("http://x/y") }));
show("toString", () => String(new URL("http://x/y?q")));
const p = new URLSearchParams("a=1&b=%20x+y&c=%E2%82%AC&d&=e&&f=%zz&g=%C3");
show("p1", () => [...p.entries(), p.toString(), p.size, p.get("b"), p.get("missing"), p.getAll("a"), p.has("d"), p.has("a", "2")]);
p.set("a", "new"); p.append("a", "two"); p.sort(); show("p2", () => [p.toString(), [...p.keys()], [...p.values()]]);
p.delete("a", "two"); show("p3", () => p.toString());
show("p4", () => new URLSearchParams([["x", 1], ["y", null]]).toString());
show("p5", () => new URLSearchParams({ q: "a&b", n: 2, u: undefined }).toString());
show("p6", () => new URLSearchParams(new Map([["m", "1"]])).toString());
show("p7", () => new URLSearchParams("?~!'()*-._ &é=😀").toString());
show("p8", () => new URLSearchParams([["a"]]));
show("p9", () => new URLSearchParams().get());
show("p10", () => new URLSearchParams().append("a"));
const seen: string[] = []; new URLSearchParams("a=1&b=2").forEach((v, k) => seen.push(k + v)); show("p11", () => seen);
show("p12", () => new URLSearchParams("a=\ud800").toString());
show("err1", () => new URL("x"));
show("err2", () => new URL("x", "y"));
show("err3", () => new (URL as any)());
show("explicit undefined", () => Reflect.construct(URL, [undefined]));
show("URL arity", () => Object.getOwnPropertyDescriptor(URL, "length"));
console.log(new URL("http://u:p@h:1/p?q=1#f"));
console.log(new URLSearchParams("a=1&b=2"));
console.log(new URLSearchParams("a=1&b=2").keys());
console.log(Object.prototype.toString.call(new URL("http://x")), Object.prototype.toString.call(new URLSearchParams()));
