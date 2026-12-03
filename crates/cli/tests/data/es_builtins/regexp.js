// RUN: %tiers %s
// STDOUT-FILE: regexp.bun.out
const t = (n, f) => { try { console.log(n, JSON.stringify(f())); } catch (e) { console.log(n, "THROW", e.name); } };
const desc = (re) => Object.getOwnPropertyDescriptor(re, "lastIndex");
t("lastIndex own", () => { const r = /a/g; return [desc(r), Reflect.ownKeys(r), Object.getOwnPropertyNames(r), Object.keys(r), r.hasOwnProperty("lastIndex"), "lastIndex" in r]; });
t("lastIndex store", () => { const r = /a/g; r.lastIndex = 3; return [r.lastIndex, desc(r), r.test("aaaa"), r.lastIndex]; });
t("expando", () => { const r = /a/g; r.lastIndex = 2; r.foo = 1; return [Object.keys(r), Reflect.ownKeys(r), r.lastIndex, desc(r), r.test("aaa"), r.lastIndex]; });
t("non-writable exec", () => { const r = /a/g; Object.defineProperty(r, "lastIndex", { writable: false }); return [desc(r), r.exec("a")]; });
t("non-writable test miss", () => { const r = /a/g; Object.defineProperty(r, "lastIndex", { writable: false }); return r.test("b"); });
t("non-writable sticky", () => { const r = /a/y; Object.defineProperty(r, "lastIndex", { writable: false, value: 0 }); return r.exec("b"); });
t("non-writable plain", () => { const r = /a/; Object.defineProperty(r, "lastIndex", { writable: false, value: 0 }); return r.exec("a")[0]; });
t("redefine enumerable", () => Object.defineProperty(/a/g, "lastIndex", { enumerable: true }));
t("frozen", () => { const r = Object.freeze(/x/g); return [Object.isFrozen(r), desc(r), r.exec("x")]; });
t("sealed", () => { const r = Object.seal(/m/g); return [Object.isSealed(r), r.test("m"), r.lastIndex]; });
t("not extensible", () => { const r = Object.preventExtensions(/w/g); return [Object.isExtensible(r), r.test("w"), r.lastIndex]; });
t("valueOf lastIndex", () => { const log = []; const r = /a/; r.lastIndex = { valueOf() { log.push("valueOf"); return 0; } }; return [r.test("a"), log]; });
t("literal identity", () => { const lit = () => /z/g; const a = lit(); a.lastIndex = 9; return [lit().lastIndex, lit() === lit(), a.lastIndex]; });
t("clone", () => { const r = /q/gi; r.lastIndex = 5; const c = structuredClone(r); return [String(c), c.lastIndex, Reflect.ownKeys(c)]; });
t("subclass", () => { class R extends RegExp { constructor(s) { super(s, "g"); this.extra = 1; } } const r = new R("b"); return [r.lastIndex, r.test("abc"), r.lastIndex]; });

// A warmed literal site must still allocate a new object with a fresh lastIndex.
{
  const fresh = () => /x/g;
  let previous = fresh();
  for (let i = 0; i < 96; i++) {
    previous.lastIndex = 42;
    const next = fresh();
    if (previous === next || !next.test("x") || next.lastIndex !== 1 || previous.lastIndex !== 42) {
      throw new Error("repeated RegExp literal reused a receiver or its lastIndex");
    }
    previous = next;
  }
}

// Exercise one warmed boolean call site across storage widths, then change its exec.
{
  function check(ok, step) { if (!ok) throw new Error("RegExp.test: " + step); }
  function probe(re, s) { return re.test(s); }
  const subjects = ["", "7", "00", "1234", "12345", "9\n", "é", "β", "\ud800", "🐬", "🐬β", "🐬7"];
  for (const re of [/^[0-9]{2,4}$/, /^7*?$/, /[α-ω]/u, /7/, /^[A-Z]+$/i, /^7+$/m,
                    /[\ud800-\udbff]/, /[\ud800-\udbff]/u, /[\u{1f400}-\u{1f4ff}]/u]) {
    for (let n = 0; n < 96; n++) {
      const s = subjects[n % subjects.length];
      check(probe(re, s) === (re.exec(s) !== null), "boolean and exec disagree: " + re + ", " + n);
    }
  }
  const re = /^[0-9]*$/;
  const original = Object.getOwnPropertyDescriptor(RegExp.prototype, "exec");
  let reads = 0;
  try {
    Object.defineProperty(RegExp.prototype, "exec", {
      configurable: true,
      get() {
        reads++;
        return reads === 1 ? original.value : function (s) {
          check(this === re && s === "7", "overridden exec receiver or subject");
          return null;
        };
      }
    });
    check(probe(re, "7") && !probe(re, "7") && reads === 2, "getter returning intrinsic did not warm a proof");
  } finally { Object.defineProperty(RegExp.prototype, "exec", original); }
  let log = "";
  re.lastIndex = { valueOf() { log += "i"; return 42; } };
  Object.defineProperty(re, "exec", { configurable: true, get() { log += "e"; return null; } });
  check(probe(re, { toString() { log += "s"; return "7"; } }) && log === "sei", "ToString, Get(exec), ToLength");
  Object.defineProperty(re, "exec", { value(s) { return s === "9" ? {} : false; } });
  check(probe(re, 9) && log === "sei", "custom exec skips lastIndex");
  let threw = false;
  try { probe(re, "0"); } catch (e) { threw = e instanceof TypeError; }
  check(threw, "invalid exec result");
}

// The String methods skip the Symbol.* lookups for a plain RegExp while nothing defines them;
// these definitions come after the warm-up, so a stale answer would show.
let acc = 0;
const words = ["anthropic-claude", "open.ai", "x_y z", "gpt-5.6-terra"];
for (let i = 0; i < 300; i++) {
  const w = words[i % words.length];
  acc += w.split(/[-_\s.]+/).length + (w.match(/(\d+)\.(\d+)/)?.[1] ?? "").length + w.replace(/-/, "+").length + w.search(/\./) + Number(/a/.test(w));
}
console.log("warm", acc);
const own = /-/;
own[Symbol.split] = function (s) { return ["own split", s]; };
t("own Symbol.split", () => "a-b".split(own));
t("plain after own", () => "a-b".split(/-/));
const saved = {};
for (const name of ["match", "replace", "search", "split"]) {
  const key = Symbol[name];
  saved[name] = RegExp.prototype[key];
  RegExp.prototype[key] = function (s) { return "custom " + name + " " + s; };
}
t("proto match", () => "a-b".match(/-/));
t("proto replace", () => "a-b".replace(/-/, "+"));
t("proto search", () => "a-b".search(/-/));
t("proto split", () => "a-b".split(/-/));
for (const name of ["match", "replace", "search", "split"]) RegExp.prototype[Symbol[name]] = saved[name];
t("restored", () => ["a-b".match(/-/)[0], "a-b".replace(/-/, "+"), "a-b".search(/-/), "a-b".split(/-/)]);
RegExp.prototype[Symbol.split] = function () { return "again"; };
t("again", () => "a-b".split(/-/));
RegExp.prototype[Symbol.split] = saved.split;
t("split edges", () => ["".split(/x/), "".split(/(?:)/), "abc".split(/(?:)/), "a,b,".split(/,/), "a1b22c".split(/(\d)+/), "aXbxc".split(/x/i), "ab".split(/$/), "abc".split(/(?=b)/), "\u{1F600}x".split(/(?:)/u).length, "a-b-c".split(/-/, 2)]);
for (let i = 0; i < 300; i++) {
  const w = words[i % words.length];
  acc += w.split(/[-_\s.]+/).length + w.replace(/-/, "+").length + w.search(/\./) + Number(/a/g.test(w));
}
console.log("hot", acc);

// RegExp String Iterators: keep the transcript above unchanged; failures name the violated step.
{
  function check(ok, step) { if (!ok) throw new Error("matchAll: " + step); }
  function throwsTypeError(f) {
    try { f(); } catch (e) { return e instanceof TypeError; }
    return false;
  }

  const proto = Object.getPrototypeOf("a".matchAll(/./g));
  const arrayProto = Object.getPrototypeOf([].values());
  const next = proto.next;
  const it = "ab".matchAll(/./g);
  check(proto === Object.getPrototypeOf(it) && proto !== arrayProto, "shared, distinct prototype");
  check(Object.getPrototypeOf(proto) === Object.getPrototypeOf(arrayProto), "common Iterator prototype");
  check(proto[Symbol.toStringTag] === "RegExp String Iterator" && it[Symbol.iterator]() === it, "tag and identity");
  check(throwsTypeError(() => next.call([].values())) && throwsTypeError(() => arrayProto.next.call(it)), "cross-brand next");
  check(throwsTypeError(() => next.call(Object.create(proto))) && throwsTypeError(() => next.call(new Proxy(it, {}))), "not inherited slots");

  const stop = function () { return { value: undefined, done: true }; };
  try {
    let seen = "";
    for (const m of it) {
      seen += m[0];
      proto.next = stop;
    }
    check(seen === "ab", "for-of kept the next method acquired before patching");
    const patched = "x".matchAll(/./g);
    check(patched.next().done && [...patched].length === 0, "new acquisition saw patched next");
    patched.next = next;
    check(patched.next().value[0] === "x", "own next shadows patched prototype");
    delete patched.next;
    check(patched.next === stop, "deleting own next reveals the patch");
  } finally { proto.next = next; }

  const re = /(?<letter>a)(b)?/dg;
  const subject = "Zab a";
  let coerced = 0, calls = 0, clone;
  re.lastIndex = { valueOf() { coerced++; return 1.8; } };
  const original = RegExp.prototype.exec;
  try {
    RegExp.prototype.exec = new Proxy(original, {
      apply(target, receiver, args) {
        calls++;
        clone = receiver;
        return Reflect.apply(target, receiver, args);
      }
    });
    const matches = subject.matchAll(re);
    check(coerced === 1 && calls === 0, "lastIndex is captured now, exec runs later");
    re.lastIndex = 0;
    const a = matches.next().value;
    check(calls === 1 && clone !== re && clone.lastIndex === 3 && re.lastIndex === 0, "one exec on the clone");
    check(a[0] === "ab" && a[1] === "a" && a[2] === "b" && a.groups.letter === "a" &&
          a.index === 1 && a.indices.groups.letter[0] === 1 && a.input === subject, "match metadata");

    // Replacing exec between next calls affects the existing iterator; a non-callable
    // value uses RegExpBuiltinExec, while a callable may supply its own result object.
    RegExp.prototype.exec = null;
    const b = matches.next().value;
    check(b.index === 4 && b[2] === undefined && b.indices[2] === undefined && calls === 1, "native fallback");
    let reads = 0;
    const custom = { get 0() { clone.lastIndex = 1; return ""; } };
    Object.defineProperty(clone, "exec", {
      configurable: true,
      get() { reads++; return function () { return custom; }; }
    });
    check(matches.next().value === custom && reads === 1 && clone.lastIndex === 2,
          "get exec once, return its object and advance from lastIndex after reading match[0]");
    delete clone.exec;
    RegExp.prototype.exec = function () { return 1; };
    check(throwsTypeError(() => matches.next()), "primitive exec result throws");
    RegExp.prototype.exec = function () { return null; };
    check(matches.next().done, "null exhausts");
    RegExp.prototype.exec = function () { throw new Error("exec after done"); };
    check(matches.next().done, "exhaustion is sticky");
  } finally { RegExp.prototype.exec = original; }

  for (const [text, separator, limit, expected] of [
    ["/a.:", /[/.:]/y, undefined, ["", "a", "", ""]],
    ["AbÄa", /[äa]/iu, 3, ["", "b", ""]],
    ["a--", /(-)/, 4, ["a", "-", "", "-"]],
    ["a.b", /[.:](x){0}/, undefined, ["a", undefined, "b"]],
    ["a.b", /[.:]/, 0, []],
    ["", /[.:]/, 1, [""]],
  ]) {
    check(JSON.stringify(text.split(separator, limit)) === JSON.stringify(expected), "class split: " + text);
  }
  for (const [pattern, indices] of [[/(?:)/gu, [0, 2, 3]], [/(?:)/g, [0, 1, 2, 3]]]) {
    const empty = "\u{1f600}x".matchAll(pattern);
    for (const index of indices) check(empty.next().value.index === index, "AdvanceStringIndex at " + index);
    check(empty.next().done, "empty match at end");
  }
}

// In `u` mode the subject is code points: a backreference to a lone high surrogate cannot
// match the first half of a surrogate pair, forwards or inside a lookbehind.
for (const re of [/(\uD83D)\1/u, /(\uD83D)\1/, /(?<=(\uDE00)\1)x/u, /(?<=(\uDE00)\1)x/]) {
  t("pair backref " + re, () => [re.exec("\uD83D\uD83D\uDE00 \uD83D\uD83D")?.index, re.exec("\uDE00\uD83D\uDE00x")?.index]);
}
