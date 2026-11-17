"""Generate `crates/objects/src/typeops/builtin_docs.rs` from the pinned CPython.

Usage: python3.15 crates/objects/tools/builtin_docs.py [--check]

The table holds CPython's raw internal docstrings (`tp_doc`/`ml_doc`): with the
`name(signature)\\n--\\n\\n` header when the oracle reports a `__text_signature__`, so
x2's `__doc__`/`__text_signature__` split them exactly as CPython's
`_PyType_GetDocFromInternalDoc`/`_PyType_GetTextSignatureFromInternalDoc` do. It covers
every type x2 defines natively (every `BuiltinType` in `registry.rs` and every name of
`CPYTHON_SIZES` in `typeops/metatype.rs`, stdlib module types included), every attribute
in their namespaces, and the functions of the `builtins` module. `--check` exits 1 when the
file is stale.
"""

import builtins
import importlib
import re
import sys
from pathlib import Path

ORACLE_VERSION = (3, 15, 2)
CRATE = Path(__file__).resolve().parent.parent
OUTPUT = CRATE / "src" / "typeops" / "builtin_docs.rs"
HEAP_TYPE = 1 << 9
DESCRIPTORS = {
    "method_descriptor",
    "classmethod_descriptor",
    "wrapper_descriptor",
    "builtin_function_or_method",
    "getset_descriptor",
    "member_descriptor",
}


def wanted_names() -> list[str]:
    """The `tp_name`s x2 defines natively, read from the objects crate's sources."""
    registry = (CRATE / "src" / "registry.rs").read_text()
    block = registry[registry.index("builtin_types! {") :]
    names = re.findall(r'^\s+[A-Za-z0-9]+ = "([^"]+)"', block, re.M)
    metatype = (CRATE / "src" / "typeops" / "metatype.rs").read_text()
    sizes = metatype[metatype.index("static CPYTHON_SIZES") :]
    sizes = sizes[: sizes.index("];")]
    names.extend(re.findall(r'\("([^"]+)", \[', sizes))
    return sorted(set(names))


def import_modules(names: list[str]) -> None:
    """Imports the modules of the dotted names, so that their types exist."""
    for name in names:
        if "." in name:
            try:
                importlib.import_module(name.rsplit(".", 1)[0])
            except ImportError:
                pass


def tp_name(cls: type) -> str:
    """The `tp_name` of a type, as `__module__` and `__name__` spell it."""
    if cls.__module__ == "builtins":
        return cls.__name__
    return f"{cls.__module__}.{cls.__name__}"


def oracle_types() -> dict[str, type]:
    """Every type reachable from `object`, by `tp_name`; static types win over heap types."""
    found: dict[str, type] = {}
    stack = [object]
    seen = set()
    while stack:
        cls = stack.pop()
        if id(cls) in seen:
            continue
        seen.add(id(cls))
        try:
            stack.extend(type.__subclasses__(cls))
        except TypeError:
            pass
        name = tp_name(cls)
        if name not in found or not cls.__flags__ & HEAP_TYPE:
            found[name] = cls
    return found


def split(name: str, raw: str) -> tuple[str | None, str | None]:
    """x2's `text_signature` and `doc_without_signature` (CPython's split of a raw doc)."""
    short = name.rsplit(".", 1)[-1]
    rest = raw[len(short) :] if raw.startswith(short) else None
    if rest is None or not rest.startswith("("):
        return None, raw or None
    offset = 0
    while offset < len(rest):
        tail = rest[offset:]
        if tail.startswith(")\n--\n\n"):
            signature = rest[: offset + 1]
            body = rest[offset + 1 + len("\n--\n\n") :]
            return signature, body or None
        if tail.startswith("\n\n"):
            break
        offset += 1
    return None, raw or None


def raw_doc(name: str, doc: object, signature: object) -> str | None:
    """The internal docstring that splits into `doc` and `signature` under `name`."""
    doc = doc if isinstance(doc, str) else None
    signature = signature if isinstance(signature, str) else None
    if signature is None:
        raw = doc
    else:
        raw = f"{name.rsplit('.', 1)[-1]}{signature}\n--\n\n{doc or ''}"
    if raw is None:
        return None
    if split(name, raw) != (signature, doc or None):
        raise SystemExit(f"error: {name}: the raw docstring does not split back: {raw!r}")
    return raw


def collect() -> tuple[
    list[tuple[str, str | None]], list[tuple[str, str, str]], list[tuple[str, str]]
]:
    """The type, attribute and function tables, sorted."""
    import_modules(wanted_names())
    types_found = oracle_types()
    type_rows: list[tuple[str, str | None]] = []
    attribute_rows: list[tuple[str, str, str]] = []
    for name in wanted_names():
        cls = types_found.get(name)
        if cls is None:
            print(f"note: {name} is not a type of the oracle", file=sys.stderr)
            continue
        # Every covered type has a row (`None`: CPython's `tp_doc` is NULL), so x2 can tell
        # the types the table covers from the rest.
        signature = getattr(cls, "__text_signature__", None)
        type_rows.append((name, raw_doc(name, cls.__doc__, signature)))
        for attribute, value in vars(cls).items():
            if type(value).__name__ == "staticmethod":
                value = value.__func__
            if type(value).__name__ not in DESCRIPTORS:
                continue
            raw = raw_doc(attribute, value.__doc__, getattr(value, "__text_signature__", None))
            # An undocumented attribute gets an empty entry, so x2 does not take a base's
            # docstring for it.
            attribute_rows.append((name, attribute, raw or ""))
    function_rows: list[tuple[str, str]] = []
    for name, value in vars(builtins).items():
        if type(value).__name__ == "builtin_function_or_method" and value.__name__ == name:
            raw = raw_doc(name, value.__doc__, value.__text_signature__)
            if raw is not None:
                function_rows.append((name, raw))
    return sorted(type_rows), sorted(attribute_rows), sorted(function_rows)


def literal(text: str) -> str:
    """A Rust string literal for `text`."""
    out = ['"']
    for char in text:
        if char == "\\":
            out.append("\\\\")
        elif char == '"':
            out.append('\\"')
        elif char == "\n":
            out.append("\\n")
        elif char == "\t":
            out.append("\\t")
        elif char == "\r":
            out.append("\\r")
        elif ord(char) < 0x20 or ord(char) == 0x7F:
            out.append(f"\\u{{{ord(char):x}}}")
        else:
            out.append(char)
    out.append('"')
    return "".join(out)


def rows(entries: list[tuple[str, ...]]) -> list[str]:
    """Array elements laid out as rustfmt lays them out (100 columns)."""
    lines = []
    for entry in entries:
        items = [literal(item) for item in entry]
        line = f"    ({', '.join(items)}),"
        if len(line) <= 100:
            lines.append(line)
        else:
            lines.append("    (")
            lines.extend(f"        {item}," for item in items)
            lines.append("    ),")
    return lines


def render() -> str:
    """The generated Rust module."""
    all_type_rows, attribute_rows, function_rows = collect()
    type_rows = [(name, raw) for name, raw in all_type_rows if raw is not None]
    undocumented = [name for name, raw in all_type_rows if raw is None]
    version = ".".join(map(str, ORACLE_VERSION))
    out = [
        "//! The raw docstrings of x2's native types, their attributes and the `builtins`",
        f"//! functions, as CPython {version} has them (generated by `tools/builtin_docs.py`).",
        "//!",
        "//! A raw docstring is CPython's internal `tp_doc`/`ml_doc` form: it starts with a",
        "//! `name(signature)\\n--\\n\\n` header when the object has a `__text_signature__`, which",
        "//! [`super::text_signature`] and [`super::doc_without_signature`] split off.",
        "",
        "/// Raw docstrings of the documented types, by `tp_name` (sorted).",
        "static TYPES: &[(&str, &str)] = &[",
        *rows(type_rows),
        "];",
        "",
        "/// The covered types CPython leaves undocumented (NULL `tp_doc`), by `tp_name` (sorted).",
        "static UNDOCUMENTED_TYPES: &[&str] = &[",
        *(f"    {literal(name)}," for name in undocumented),
        "];",
        "",
        "/// Raw docstrings of the types' attributes, by `tp_name` and attribute name (sorted).",
        "static ATTRIBUTES: &[(&str, &str, &str)] = &[",
        *rows(attribute_rows),
        "];",
        "",
        "/// Raw docstrings of the `builtins` module's functions, by name (sorted).",
        "static FUNCTIONS: &[(&str, &str)] = &[",
        *rows(function_rows),
        "];",
        "",
        "/// What the table holds for a type it covers.",
        "#[derive(Clone, Copy, Debug)]",
        "pub enum TypeEntry {",
        "    /// The type's raw docstring.",
        "    Documented(&'static str),",
        "    /// CPython leaves the type undocumented (NULL `tp_doc`).",
        "    Undocumented,",
        "}",
        "",
        "/// The table's entry for the native type `tp_name`; `None` when it does not cover the type.",
        "pub fn type_doc(tp_name: &str) -> Option<TypeEntry> {",
        "    if let Ok(index) = TYPES.binary_search_by(|&(name, _)| name.cmp(tp_name)) {",
        "        return Some(TypeEntry::Documented(TYPES[index].1));",
        "    }",
        "    UNDOCUMENTED_TYPES",
        "        .binary_search(&tp_name)",
        "        .is_ok()",
        "        .then_some(TypeEntry::Undocumented)",
        "}",
        "",
        "/// The raw docstring of the attribute `name` that the native type `owner` (a",
        "/// `tp_name`) defines in its namespace.",
        "pub fn attribute_doc(owner: &str, name: &str) -> Option<&'static str> {",
        "    ATTRIBUTES",
        "        .binary_search_by(|&(entry_owner, entry_name, _)| {",
        "            (entry_owner, entry_name).cmp(&(owner, name))",
        "        })",
        "        .ok()",
        "        .map(|index| ATTRIBUTES[index].2)",
        "}",
        "",
        "/// The raw docstring of the `builtins` module's function `name`.",
        "pub fn function_doc(name: &str) -> Option<&'static str> {",
        "    FUNCTIONS",
        "        .binary_search_by(|&(entry, _)| entry.cmp(name))",
        "        .ok()",
        "        .map(|index| FUNCTIONS[index].1)",
        "}",
        "",
    ]
    return "\n".join(out)


def main() -> None:
    if sys.version_info[:3] != ORACLE_VERSION:
        raise SystemExit(f"error: run with CPython {'.'.join(map(str, ORACLE_VERSION))}")
    text = render()
    if "--check" in sys.argv[1:]:
        if not OUTPUT.exists() or OUTPUT.read_text() != text:
            raise SystemExit(f"error: {OUTPUT} is stale; run {Path(__file__).name}")
        return
    OUTPUT.write_text(text)


if __name__ == "__main__":
    main()
