// cc(): compiling C with TinyCC and binding its functions.
import { cc, CString, ptr } from "bun:ffi";
import { writeFileSync, mkdirSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
const dir = join(tmpdir(), "x2-ffi-cc-" + process.pid);
mkdirSync(dir, { recursive: true });
const source = join(dir, "lib.c");
writeFileSync(source, `
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
int add(int a, int b) { return a + b; }
double scale(double x) { return x * FACTOR; }
const char *greet(void) { return GREETING; }
const char *nothing(void) { return 0; }
uint64_t length(const char *s) { return strlen(s); }
bool flag(bool b) { return !b; }
int64_t wide(int64_t x) { return x * 3; }
int counter;
int next(void) { return ++counter; }
`);
const lib = cc({
  source,
  define: { FACTOR: "2.5", GREETING: '"hi from C"', UNUSED: 5 },
  symbols: {
    add: { args: ["int", "int"], returns: "int" },
    scale: { args: ["f64"], returns: "f64" },
    greet: { returns: "cstring" },
    nothing: { returns: "cstring" },
    length: { args: ["cstring"], returns: "u64" },
    flag: { args: ["bool"], returns: "bool" },
    wide: { args: ["i64"], returns: "i64" },
    next: { returns: "int" },
  },
});
const s = lib.symbols;
console.log(s.add(1, 2), s.add(1, 2, 3), s.add(2147483647, 1), s.scale(4), s.greet(), s.nothing(), s.flag(true), s.wide(5n), s.next(), s.next());
// cc() wrappers convert as Bun's generated C does: a narrow integer is the low 32 bits of the
// value's JavaScriptCore encoding, only `true` is true,
// and JavaScript strings are no pointers.
console.log(s.add(2 ** 40, -1), s.add(-1.9, 0.9), s.add(null, undefined), s.add(), s.add(true, false), s.add(1.5, 2 ** 31), s.scale(1.5), s.flag(1), s.flag(false), s.wide(7.9), s.wide(-(2 ** 40)));
console.log(s.length(new TextEncoder().encode("hello\0")), s.length({ ptr: ptr(new TextEncoder().encode("abc\0")) }));
for (const bad of [() => s.length("hello"), () => s.wide(true), () => s.wide(null), () => s.length({ get ptr() { return 1; } }), () => s.length({})]) {
  try { console.log(bad()); } catch (e) { console.log(e.name, e.message); }
}
console.log(Object.keys(s).join(), s.add.name, s.add.length, typeof s.add.ptr, s.add.native === s.add, s.greet.name, s.greet.native.name, typeof s.greet.ptr, s.greet() instanceof CString, typeof s.greet());
console.log(Object.getOwnPropertyNames(s.add).join(), JSON.stringify(Object.getOwnPropertyDescriptor(s.add, "ptr"), (k, v) => (k === "value" ? typeof v : v)));
console.log(typeof lib.close, lib.close.name, Object.prototype.toString.call(lib));
lib.close();
try { cc({ source, define: { FACTOR: "1", GREETING: '"x"' }, symbols: { subtract: { args: ["int", "int"], returns: "int" } } }); } catch (e) { console.log(e.name, e.message.replace(source, "<source>")); }
const broken = join(dir, "broken.c");
writeFileSync(broken, "int f(void) { return undeclared_thing; }\n");
try { cc({ source: broken, symbols: { f: { returns: "int" } } }); } catch (e) { console.log(e.name, e.message.split("\n")[0].replace(broken, "<broken>"), /undeclared_thing/.test(e.message)); }
try { cc({ source: join(dir, "missing.c"), symbols: { f: { returns: "int" } } }); } catch (e) { console.log(e.name, e.message.split("\n")[0].replace(join(dir, "missing.c"), "<missing>")); }
const flagged = join(dir, "flags.c");
writeFileSync(flagged, "#ifndef VIA_FLAG\n#error flag missing\n#endif\nint g(void) { return VIA_FLAG; }\n");
const viaFlags = cc({ source: flagged, flags: ["-DVIA_FLAG=7"], symbols: { g: { returns: "int" } } });
console.log(viaFlags.symbols.g());
viaFlags.close();
const viaString = cc({ source: [flagged], flags: "-DVIA_FLAG=8", symbols: { g: { returns: "int" } } });
console.log(viaString.symbols.g());
