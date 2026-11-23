// Oracle: `node --no-warnings punycode.test.ts` and `x2 punycode.test.ts` print the same stdout.
import punycode from "node:punycode";
for (const s of ["!", "a!", "99999999999", "é-a", "abc-", "-", "mnchen-3ya", "zz", "a-zzzzzzzzzzz"]) { try { console.log(JSON.stringify(punycode.decode(s))); } catch (e: any) { console.log(s, e.name, e.message); } }
console.log(punycode.encode("München"), punycode.toASCII("mañana.com"), punycode.toASCII("a@ü.de"), punycode.toUnicode("xn--mnchen-3ya.de"), punycode.toASCII("ü\u3002de"));
console.log(punycode.ucs2.decode("\ud83d\ude00a\ud800"), punycode.ucs2.encode([0x1f600, 65]));
console.log(JSON.stringify([punycode.toASCII("A.Ü"), punycode.toUnicode("XN--TDA"), punycode.toUnicode("a@b@xn--tda"), punycode.toASCII("a@b@ü")]), punycode.version);
console.log(Object.keys(punycode).sort().join(","));
