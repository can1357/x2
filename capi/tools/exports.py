"""Generate the C API export list and the keep table from the `#[no_mangle]` items of crates/capi.

Every C API symbol is a `#[unsafe(no_mangle)]` function or static in crates/capi/src.  This tool
finds them and writes

  capi/exports.txt            one `function NAME` / `data NAME` line per symbol, sorted
  capi/exports.darwin         the macOS linker list (-exported_symbols_list): `_NAME` lines
  capi/exports.dynlist        the GNU ld/lld dynamic list (--dynamic-list): `{ NAME; ... };`
  crates/capi/src/exports.rs  `KEEP`, a #[used] table of every symbol's address, so the x2
                              executable links crates/capi and fat LTO keeps every symbol

Only modules lib.rs declares (and, below them, modules declared at least `pub(crate)`) are
scanned, so a commented-out `mod` line keeps a file out.  An item must be `pub`; the table names
it by its path (`crate::errors::PyErr_SetString`).  Items a `macro_rules!` generates
(`pub unsafe extern "C" fn $name`) are found at each invocation by matching the macro's matcher.
A symbol defined twice is an error.

Usage:
  exports.py           regenerate the four files
  exports.py --check   exit 1 if any of them is out of date
  exports.py --verify BINARY
                       exit 1 unless BINARY exports every symbol of capi/exports.txt (nm)
"""

import argparse
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SRC = ROOT / "crates" / "capi" / "src"
TXT = ROOT / "capi" / "exports.txt"
DARWIN = ROOT / "capi" / "exports.darwin"
DYNLIST = ROOT / "capi" / "exports.dynlist"
RUST = SRC / "exports.rs"

ATTR = re.compile(r"#\[unsafe\(no_mangle\)\]")
ITEM = re.compile(
    r"^\s*pub\s+(?:(?P<fn>(?:const\s+)?(?:unsafe\s+)?extern\s+\"C\"\s+fn)\s+(?P<fname>\$?\w+)"
    r"|static\s+(?P<mut>mut\s+)?(?P<sname>\$?\w+)\s*:)")
MOD = re.compile(r"^\s*(?P<vis>pub(?:\([^)]*\))?\s+)?mod\s+(?P<name>\w+)\s*;", re.M)
MACRO_START = re.compile(r"macro_rules!\s*(?P<name>\w+)\s*\{")


def modules():
    """[(file, rust path)] of every module the crate declares, from lib.rs down.

    A nested module (below a top-level one) must be at least `pub(crate)`: exports.rs, a child of
    the crate root, names items by path."""
    found = []

    def visit(path, rust, depth):
        found.append((path, rust))
        text = strip_comments(path.read_text(encoding="utf-8"))
        here = path.parent if path.name in ("lib.rs", "mod.rs") else path.with_suffix("")
        for match in MOD.finditer(text):
            name = match.group("name")
            child = here / f"{name}.rs"
            if not child.exists():
                child = here / name / "mod.rs"
            if not child.exists() or child == RUST:
                continue
            if depth > 0 and not match.group("vis"):
                if exported_items(child):
                    sys.exit(f"exports: {child.relative_to(ROOT)} exports C symbols but its "
                             f"`mod {name};` is private; declare it `pub(crate) mod {name};`")
                continue
            visit(child, f"{rust}::{name}", depth + 1)

    visit(SRC / "lib.rs", "crate", 0)
    return found


def strip_comments(text):
    """`text` without `//` line comments (so commented-out `mod` lines do not count)."""
    return "\n".join(re.sub(r"(^|\s)//.*$", "", line) for line in text.splitlines())


def item_after(lines, index, where):
    """(name, kind, mutable) of the item an `#[unsafe(no_mangle)]` at `lines[index]` marks.

    Other attributes and comments may sit in between; rustfmt splits a long attribute over
    several lines (`#[expect(` … `)]`), which are skipped up to its closing `)]`."""
    in_attribute = False
    for follow in lines[index + 1:index + 16]:
        stripped = follow.strip()
        if in_attribute:
            in_attribute = not stripped.endswith(")]")
            continue
        if stripped.startswith("//"):
            continue
        if stripped.startswith("#["):
            in_attribute = not stripped.endswith("]")
            continue
        match = ITEM.match(follow)
        if not match:
            break
        name = match.group("fname") or match.group("sname")
        return name, "function" if match.group("fname") else "data", bool(match.group("mut"))
    sys.exit(f"exports: {where}:{index + 1}: #[unsafe(no_mangle)] on something that is not a "
             f"`pub extern \"C\" fn` or `pub static`")


FRAGMENT = {
    "ident": r"\w+",
    "lifetime": r"'\w+",
    "literal": r'(?:"(?:[^"\\]|\\.)*"|-?[\w.]+)',
}


def macro_regex(pattern, target):
    """(regex, repeated) for the part of a macro_rules! matcher that contains `$target`.

    `$x:ident` becomes `\\w+` (the named group `export` for `$target`), literals strings or
    numbers, other fragments a lazy wildcard; a `$( … )*` group holding `$target` is returned
    alone with `repeated` set, so every repetition yields one export.  Attribute groups
    (`$(#[$doc:meta])*`) match nothing: invocation bodies are matched without attributes."""

    def convert(text, position):
        out, found_group = [], None
        while position < len(text):
            char = text[position]
            if text.startswith("$(", position):
                depth, end = 0, position + 1
                for end in range(position + 1, len(text)):
                    depth += {"(": 1, ")": -1}.get(text[end], 0)
                    if depth == 0:
                        break
                inner = text[position + 2:end]
                rest = re.match(r"\s*([^*+?\s]?)\s*([*+?])", text[end + 1:])
                separator, operator = (rest.group(1), rest.group(2)) if rest else ("", "*")
                position = end + 1 + (rest.end() if rest else 0)
                if inner.lstrip().startswith("#["):
                    continue
                inner_regex, _ = convert(inner, 0)
                if f"${target}:" in inner:
                    found_group = inner_regex
                sep = re.escape(separator) + r"\s*" if separator else ""
                out.append(f"(?:{inner_regex}\\s*{sep})*")
                continue
            fragment = re.match(r"\$(\w+):(\w+)", text[position:])
            if fragment:
                name, kind = fragment.groups()
                if name == target:
                    out.append(r"(?P<export>\w+)")
                else:
                    out.append(FRAGMENT.get(kind, r".+?"))
                position += fragment.end()
                continue
            if char.isspace():
                out.append(r"\s*")
            else:
                out.append(re.escape(char) + r"\s*")
            position += 1
        return "".join(out), found_group

    whole, group = convert(pattern, 0)
    if group is not None:
        return group, True
    return whole, False


def strip_attributes(text):
    """`text` without comments, doc comments and `#[…]` attributes."""
    text = re.sub(r"//[^\n]*", "", text)
    return re.sub(r"#\[[^\]]*\]", "", text)


def exported_items(path):
    """[(name, kind, mutable)] of the exported items `path` defines, macro expansions included."""
    text = path.read_text(encoding="utf-8")
    lines = text.splitlines()
    where = path.relative_to(ROOT)
    plain, templates = [], {}
    for index, line in enumerate(lines):
        if not ATTR.search(line):
            continue
        name, kind, mutable = item_after(lines, index, where)
        if not name.startswith("$"):
            plain.append((name, kind, mutable))
            continue
        macro = None
        for back in range(index, -1, -1):
            macro = MACRO_START.search(lines[back])
            if macro:
                break
        if macro is None:
            sys.exit(f"exports: {where}:{index + 1}: `{name}` outside a macro_rules! body")
        offset = sum(len(row) + 1 for row in lines[:back]) + macro.end()
        matcher = balanced(text, text.index("(", offset))
        regex, repeated = macro_regex(matcher, name[1:])
        templates.setdefault(macro.group("name"), []).append((regex, repeated, kind, mutable))
    for macro, outputs in templates.items():
        for call in re.finditer(rf"(?<![\w!]){macro}!\s*[({{\[]", text):
            body = balanced(text, call.end() - 1)
            body = strip_attributes(body)
            for regex, repeated, kind, mutable in outputs:
                if repeated:
                    matches = list(re.finditer(regex, body))
                else:
                    matches = [re.match(r"\s*" + regex, body)]
                for match in matches:
                    if match and match.group("export"):
                        plain.append((match.group("export"), kind, mutable))
    return plain


def balanced(text, open_index):
    """The text inside the bracket at `text[open_index]` up to its matching close."""
    pairs = {"(": ")", "[": "]", "{": "}"}
    opener = text[open_index]
    closer, depth = pairs[opener], 0
    quote = escape = False
    for index in range(open_index, len(text)):
        char = text[index]
        if quote:
            if escape:
                escape = False
            elif char == "\\":
                escape = True
            elif char == '"':
                quote = False
            continue
        if char == '"':
            quote = True
        elif char == opener:
            depth += 1
        elif char == closer:
            depth -= 1
            if depth == 0:
                return text[open_index + 1:index]
    sys.exit("exports: unbalanced macro text")


def scan():
    """[(name, kind, rust path, mutable)] of every exported item of the declared modules."""
    items, duplicates = {}, []
    for path, rust in modules():
        for name, kind, mutable in exported_items(path):
            if name in items:
                duplicates.append(f"exports: {name} is defined in {items[name][2]} and "
                                  f"{rust}::{name}")
                continue
            items[name] = (name, kind, f"{rust}::{name}", mutable)
    if duplicates:
        sys.exit("\n".join(duplicates))
    return [items[name] for name in sorted(items)]


def render(items):
    txt = "".join(f"{kind} {name}\n" for name, kind, _, _ in items)
    darwin = "".join(f"_{name}\n" for name, _, _, _ in items)
    dynlist = "{\n" + "".join(f"  {name};\n" for name, _, _, _ in items) + "};\n"
    entries = []
    for _name, kind, path, mutable in items:
        if kind == "function":
            entries.append(f"    {path} as *const (),")
        else:
            entries.append(f"    (&raw const {path}).cast::<()>(),")
    body = "\n".join(entries)
    underscore = any(name.startswith("_") for name, _, _, _ in items)
    lint = ('\n#![expect(\n    clippy::used_underscore_items,\n    reason = "the table names the '
            'C API\'s `_Py*` symbols, which C calls"\n)]\n' if underscore else "")
    rust = f"""//! The C API keep table, generated by `capi/tools/exports.py` from the `#[no_mangle]` items.
//!
//! The `x2` executable references [`KEEP`], which links this crate and keeps every exported
//! symbol through fat LTO and dead stripping; `-Zexport-executable-symbols` and the linker's
//! export list (`capi/exports.darwin`, `capi/exports.dynlist`) then make them dynamic symbols
//! that `dlopen`ed extensions resolve.  Do not edit: run `cargo x capi-sync --record`.
{lint}
/// Addresses of every exported C API symbol.
pub struct Keep(pub [*const (); {len(items)}]);

// SAFETY: the table only stores addresses; nothing is read or written through them.
unsafe impl Sync for Keep {{}}

/// Every exported function and data symbol of the C API, in name order.
#[used]
pub static KEEP: Keep = Keep([{chr(10) + body + chr(10) if items else ''}]);
"""
    return {TXT: txt, DARWIN: darwin, DYNLIST: dynlist, RUST: rust}


def verify(binary, items):
    done = subprocess.run(["nm", "-g", binary], capture_output=True, text=True)
    if done.returncode != 0:
        sys.exit(f"exports: nm {binary} failed: {done.stderr.strip()}")
    defined = set()
    for line in done.stdout.splitlines():
        parts = line.split()
        if len(parts) == 3 and parts[1] in "TDSRBVWtdsrb":
            defined.add(parts[2][1:] if sys.platform == "darwin" else parts[2])
    missing = [name for name, _, _, _ in items if name not in defined]
    for name in missing:
        print(f"exports: not exported by {binary}: {name}")
    print(f"exports: {len(items) - len(missing)}/{len(items)} C API symbols exported")
    return 1 if missing else 0


def main():
    parser = argparse.ArgumentParser(description="C API export list and keep table.")
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--verify", metavar="BINARY")
    args = parser.parse_args()
    items = scan()
    if args.verify:
        return verify(args.verify, items)
    files = render(items)
    stale = [path for path, text in files.items()
             if not path.exists() or path.read_text(encoding="utf-8") != text]
    if args.check:
        for path in stale:
            print(f"exports: {path.relative_to(ROOT)} is out of date (cargo x capi-sync --record)")
        print(f"exports: {len(items)} symbols, {len(stale)} stale files")
        return 1 if stale else 0
    for path in stale:
        path.write_text(files[path], encoding="utf-8")
    print(f"exports: {len(items)} symbols, {len(stale)} files written")
    return 0


if __name__ == "__main__":
    sys.exit(main())
