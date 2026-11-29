// RUN: %s
// STDOUT: regexp_scripts_escape.out

function check(cond, label) {
    if (!cond) { throw new Error("check failed: " + label); }
}

const eastAsian = [
    [/^\p{Script=Han}$/u, "汉", "𠀀"],
    [/^\p{Script=Hiragana}$/u, "あ", "ゐ"],
    [/^\p{Script=Katakana}$/u, "ア", "ｱ"],
    [/^\p{Script=Hangul}$/u, "한", "ᄀ"],
];
for (const [re, first, second] of eastAsian) {
    check(re.test(first) && re.test(second) && !re.test("z"), re.source);
    for (const [other, char] of eastAsian) check(re.test(char) === (other === re), char);
}
check(!/\p{sc=Kana}/u.test("ー") && /\p{sc=Zyyy}/u.test("ー"), "primary script");
check(/[\p{Script_Extensions=Hira}&&\p{scx=Katakana}]/v.test("ー"), "shared script extensions");
check(/\P{scx=Hira}/u.test("A") && !/\P{scx=Hira}/u.test("ー"), "negation");
check(/\p{sc=Qaac}/u.test("Ϣ") && /\p{sc=Qaai}/u.test("\u0300"), "historical aliases");
for (const invalid of ["sc=han", "SC=Han", "Han", "sc=Jpan", "sc=OldItalic", "sc=Not_A_Script"]) {
    let error;
    try { new RegExp("\\p{" + invalid + "}", "u"); } catch (e) { error = e; }
    check(error instanceof SyntaxError, invalid);
}
const binary = [
    ["Alphabetic", "Alpha", "a"], ["Bidi_Control", "Bidi_C", "\u200e"], ["Bidi_Mirrored", "Bidi_M", "("],
    ["Changes_When_Casefolded", "CWCF", "A"], ["Changes_When_Casemapped", "CWCM", "a"],
    ["Changes_When_Lowercased", "CWL", "A"], ["Changes_When_NFKC_Casefolded", "CWKCF", "A"],
    ["Changes_When_Titlecased", "CWT", "a"], ["Changes_When_Uppercased", "CWU", "a"], ["Dash", "Dash", "-"],
    ["Default_Ignorable_Code_Point", "DI", "\u00ad"], ["Deprecated", "Dep", "\u0149"], ["Diacritic", "Dia", "^"],
    ["Emoji", "Emoji", "1"], ["Emoji_Component", "EComp", "#"], ["Emoji_Modifier", "EMod", "🏿"],
    ["Emoji_Modifier_Base", "EBase", "👋"], ["Emoji_Presentation", "EPres", "🚀"],
    ["Extended_Pictographic", "ExtPict", "☺"], ["Extender", "Ext", "\u00b7"], ["Grapheme_Base", "Gr_Base", "a"],
    ["Grapheme_Extend", "Gr_Ext", "\u0300"], ["IDS_Binary_Operator", "IDSB", "\u2ff0"],
    ["IDS_Trinary_Operator", "IDST", "\u2ff2"], ["ID_Continue", "IDC", "1"], ["ID_Start", "IDS", "a"],
    ["Ideographic", "Ideo", "汉"], ["Join_Control", "Join_C", "\u200d"], ["Logical_Order_Exception", "LOE", "\u0e40"],
    ["Math", "Math", "+"], ["Noncharacter_Code_Point", "NChar", "\uffff"], ["Pattern_Syntax", "Pat_Syn", "!"],
    ["Pattern_White_Space", "Pat_WS", "\u200e"], ["Quotation_Mark", "QMark", "\""], ["Radical", "Radical", "\u2e80"],
    ["Regional_Indicator", "RI", "🇺"], ["Sentence_Terminal", "STerm", "."], ["Soft_Dotted", "SD", "i"],
    ["Terminal_Punctuation", "Term", ","], ["Unified_Ideograph", "UIdeo", "汉"], ["Variation_Selector", "VS", "\ufe0f"],
    ["XID_Continue", "XIDC", "1"], ["XID_Start", "XIDS", "a"],
];
for (const [long, short, member] of binary) {
    const both = new RegExp(`^[\\p{${long}}&&\\p{${short}}]$`, "v");
    check(both.test(member) && !both.test("\0"), long);
}
const textStyle = /((?=\p{Extended_Pictographic})\P{Emoji_Presentation})[\uFE0E\uFE0F]?/u;
check(textStyle.exec("🚀☺\uFE0F")[0] === "☺\uFE0F" && !textStyle.test("🚀"), "text-presentation pictographs");
for (const flags of ["", "u"]) {
    const m = new RegExp("[[](?<letter>[a-z])\\1", flags).exec("[aa");
    check(m[1] === "a" && m.groups.letter === "a", "capture after literal opening bracket");
}
const family = "\u{1f469}\u200d\u{1f469}\u200d\u{1f466}";
check(/^\p{RGI_Emoji}/v.exec(family + "!")[0] === family, "longest RGI sequence before a single emoji");
check(/^[\p{RGI_Emoji_Flag_Sequence}]$/v.test("🇬🇷") && !/^\p{RGI_Emoji}$/v.test("x"), "string-valued property");

const escape = RegExp.escape;
check(escape.length === 1 && escape.name === "escape", "native function metadata");
for (const [text, expected] of [
    ["", ""], ["a9", "\\x619"], ["Az", "\\x41z"], ["0a", "\\x30a"], ["_a", "_a"],
    ["^$\\.*+?()[]{}|/", "\\^\\$\\\\\\.\\*\\+\\?\\(\\)\\[\\]\\{\\}\\|\\/"],
    [",- =<>#&!%:;@~'`\"", "\\x2c\\x2d\\x20\\x3d\\x3c\\x3e\\x23\\x26\\x21\\x25\\x3a\\x3b\\x40\\x7e\\x27\\x60\\x22"],
    ["\t\n\v\f\r\u00a0\u1680\u2002\u2028\u2029\u3000\ufeff", "\\t\\n\\v\\f\\r\\xa0\\u1680\\u2002\\u2028\\u2029\\u3000\\ufeff"],
    ["\0\b\u0085", "\0\b\u0085"], ["🍕é", "🍕é"],
    ["\ud800x\udfff", "\\ud800x\\udfff"], ["\ud83c" + "\udf55", "🍕"],
]) {
    const pattern = escape(text);
    check(pattern === expected, "escaped text: " + expected);
    check(new RegExp("^(?:" + pattern + ")$", "u").test(text), "roundtrip: " + expected);
}
for (const invalid of [undefined, null, 12, new String("x"), {toString() { throw new Error("coerced"); }}]) {
    let error;
    try { escape(invalid); } catch (e) { error = e; }
    check(error instanceof TypeError, "primitive strings only");
}
console.log("regexp ok");
