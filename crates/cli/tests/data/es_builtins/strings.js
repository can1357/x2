// RUN: %tiers %s
// STDOUT-FILE: strings.bun.out
const t = (n, f) => { try { console.log(n, JSON.stringify(f())); } catch (e) { console.log(n, "THROW", e.name, e.message); } };
t("anchor", () => "a".anchor('"x"') + "b".big() + "c".blink() + "d".bold() + "e".fixed() + "f".fontcolor("red") + "g".fontsize(7) + "h".italics() + "i".link("u") + "j".small() + "k".strike() + "l".sub() + "m".sup());
t("anchor null", () => String.prototype.anchor.call(null));
t("trimLeft", () => [String.prototype.trimLeft === String.prototype.trimStart, String.prototype.trimRight === String.prototype.trimEnd, " a ".trimLeft() + "|"]);
t("normalize", () => ["\u0041\u030a".normalize("NFC").length, "\u00c5".normalize("NFD").length, "\ufb01".normalize("NFKD")]);
t("normalize bad", () => "a".normalize("X"));
t("isWellFormed", () => ["a\ud800".isWellFormed(), "ab".isWellFormed()]);
t("toWellFormed", () => "a\ud800".toWellFormed().charCodeAt(1));
t("match", () => "x".match({ [Symbol.match](s) { return "m" + s; } }));
t("matchAll", () => "x".matchAll({ [Symbol.matchAll](s) { return "ma" + s; } }));
t("replace", () => "abc".replace({ [Symbol.replace](s, r) { return s + r; } }, "Z"));
t("replaceAll", () => "abc".replaceAll({ [Symbol.replace](s, r) { return r + s; } }, "Z"));
t("split", () => "abc".split({ [Symbol.split](s, l) { return [s, l]; } }, 3));
t("split limit order", () => {
  const log = [];
  const parts = "a".split({ toString() { log.push("separator"); return "a"; } }, { valueOf() { log.push("limit"); return 0; } });
  return [parts, log];
});
t("split captures and units", () => [
  "a-1-b".split(/(-)(\d)?/, 3), "x😀y".split("\ude00"), "x😀y".split("\ud83d"),
  "😀".split(/(?:)/u), "Ω".split(/-/), "".split(/(?:)/),
]);
t("wide literal split", () => [
  "|😀|hé|🚀|".split("|"),
  "|😀|hé|🚀|".split("|", 2),
  "😀abaaba🚀".split("aba"),
  "😀|🚀".split("x"),
  "😀|\ud800|🚀".split("|"),
  "😀|🚀".split("", 2),
]);
t("search", () => "abc".search({ [Symbol.search]() { return 42; } }));
t("startsWith regexp-like", () => "a".startsWith({ [Symbol.match]: true, toString() { return "a"; } }));
t("startsWith not regexp", () => "a".startsWith(Object.assign(/a/, { [Symbol.match]: false })));
t("replaceAll non-global", () => "x".replaceAll({ [Symbol.match]: true, flags: "i" }, "y"));
t("toString non-string", () => String.prototype.toString.call({}));
t("wrapper", () => { const s = new String("ab"); return [typeof s, s.length, s[1], s + "c", s == "ab", s === "ab", Object.prototype.toString.call(s)]; });
t("String(sym)", () => String(Symbol("z")));
t("new String(sym)", () => new String(Symbol("z")));
t("Boolean", () => [true.toString(), false.valueOf(), new Boolean(false).toString(), typeof new Boolean(false), Object.prototype.toString.call(new Boolean(true))]);
t("Number", () => [typeof new Number(3), new Number(3) + 1, new Number(255).toString(16)]);
let acc = 0;
for (let i = 0; i < 300; i++) acc += ("x" + i).isWellFormed() + ("y" + i).anchor("n").length + "\u00c5".normalize("NFD").length;
console.log("hot", acc);
