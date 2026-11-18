"""Generate `crates/objects/src/typeops/builtin_docs.rs` from the pinned CPython.

Usage: python3.15 crates/objects/tools/builtin_docs.py [--check]

The table holds CPython's raw internal docstrings (`tp_doc`/`ml_doc`): with the
`name(signature)\\n--\\n\\n` header when the oracle reports a `__text_signature__`, so
x2's `__doc__`/`__text_signature__` split them exactly as CPython's
`_PyType_GetDocFromInternalDoc`/`_PyType_GetTextSignatureFromInternalDoc` do. It covers
every type x2 defines natively (every `BuiltinType` in `registry.rs` and every name of
`CPYTHON_SIZES` in `typeops/metatype.rs`, stdlib module types included), every attribute
in their namespaces, and the module-level functions of every module x2 defines natively
(`builtins`, `sys` and every `register_native` module). `--check` exits 1 when the file is
stale.

CPython builds some of these differently on Linux (`posix.sendfile` without `headers`, the
Linux-only `os` functions). `--capture` prints the macOS oracle's tables as JSON; run with
`--linux FILE` (that JSON, `-` for stdin) by the Linux oracle, the script writes
`builtin_docs_linux.rs`: the Linux rows that differ from macOS's or that macOS lacks, which
x2 consults first on Linux. On the build box:
`python3.15 builtin_docs.py --capture | tools/remote.py --pull
crates/objects/src/typeops/builtin_docs_linux.rs python3.15 crates/objects/tools/builtin_docs.py --linux -`.
"""

import importlib
import json
import re
import sys
import types
from pathlib import Path

ORACLE_VERSION = (3, 15, 2)
CRATE = Path(__file__).resolve().parent.parent
OUTPUT = CRATE / "src" / "typeops" / "builtin_docs.rs"
LINUX_OUTPUT = CRATE / "src" / "typeops" / "builtin_docs_linux.rs"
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


def listed_names(path: Path, function: str, call: str) -> list[str]:
    """The string literals of the array that `call` takes in the Rust function `function`."""
    source = path.read_text()
    body = source[source.index(f"fn {function}(") :]
    found = re.search(re.escape(call) + r"\(\[([^\]]*)\]\)", body)
    if found is None:
        raise SystemExit(f"error: {path}: no `{call}([...])` in `{function}`")
    return re.findall(r'"([^"]+)"', found.group(1))


def native_modules() -> list[str]:
    """The modules x2 defines natively, as `sys.builtin_module_names` lists them: every
    `register_native` module, the eagerly installed ones and `builtins`/`sys`."""
    workspace = CRATE.parent
    names = set()
    for path in workspace.glob("*/src/**/*.rs"):
        names.update(re.findall(r'register_native\(\s*vm,\s*"([^"]+)"', path.read_text()))
    names.update(listed_names(workspace / "vm/src/import.rs", "native_module_names", ".chain"))
    names.update(
        listed_names(
            workspace / "builtins/src/sys.rs", "refresh_builtin_module_names", "names.extend"
        )
    )
    return sorted(names)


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


def module_functions() -> list[tuple[str, str, str]]:
    """The raw docstrings of the functions of the native modules and of their submodules
    (`sys.monitoring`), by module and function name.

    A function has a row under the `__name__` of the module it is bound to (`__self__`) and,
    when a module exports it under its own name, under that module too: x2 may bind a
    re-exported function to the exporting module (`builtins.open` is `_io.open`). An
    undocumented function gets an empty entry, so x2 does not report an inline docstring
    CPython lacks."""
    found: dict[tuple[str, str], str] = {}
    for module_name in native_modules():
        try:
            module = importlib.import_module(module_name)
        except ImportError:
            print(f"note: {module_name} is not a module of the oracle", file=sys.stderr)
            continue
        modules = [module]
        modules.extend(
            value
            for value in vars(module).values()
            if isinstance(value, types.ModuleType) and value.__name__.startswith(f"{module_name}.")
        )
        for exporter in modules:
            for attribute, value in vars(exporter).items():
                if type(value).__name__ != "builtin_function_or_method":
                    continue
                owner = value.__self__
                if not isinstance(owner, types.ModuleType):
                    continue
                name = value.__name__
                raw = raw_doc(name, value.__doc__, value.__text_signature__) or ""
                found[(owner.__name__, name)] = raw
                if attribute == name:
                    found[(exporter.__name__, name)] = raw
    return sorted((module, name, raw) for (module, name), raw in found.items())


def collect() -> tuple[
    list[tuple[str, str | None]], list[tuple[str, str, str]], list[tuple[str, str, str]]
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
    return sorted(type_rows), sorted(attribute_rows), module_functions()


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
    """Array elements laid out as rustfmt lays them out: a tuple stays on one line while its
    items fit `fn_call_width` (60 columns)."""
    lines = []
    for entry in entries:
        items = [literal(item) for item in entry]
        if len(", ".join(items)) <= 60:
            lines.append(f"    ({', '.join(items)}),")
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
        "//! The raw docstrings of x2's native types, their attributes and the functions of its",
        f"//! native modules, as CPython {version} has them (generated by `tools/builtin_docs.py`).",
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
        "/// Raw docstrings of the native modules' functions, by module `__name__` and function",
        "/// name (sorted); empty for a function CPython leaves undocumented.",
        "static FUNCTIONS: &[(&str, &str, &str)] = &[",
        *rows(function_rows),
        "];",
        "",
        "/// The rows where the Linux oracle differs from the tables above",
        "/// (`builtin_docs_linux.rs`, generated by `tools/builtin_docs.py --linux`); none elsewhere.",
        '#[cfg(target_os = "linux")]',
        "use super::builtin_docs_linux as platform;",
        '#[cfg(not(target_os = "linux"))]',
        "mod platform {",
        "    pub(super) static TYPES: &[(&str, &str)] = &[];",
        "    pub(super) static ATTRIBUTES: &[(&str, &str, &str)] = &[];",
        "    pub(super) static FUNCTIONS: &[(&str, &str, &str)] = &[];",
        "}",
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
        "    for table in [platform::TYPES, TYPES] {",
        "        if let Ok(index) = table.binary_search_by(|&(name, _)| name.cmp(tp_name)) {",
        "            return Some(TypeEntry::Documented(table[index].1));",
        "        }",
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
        "    [platform::ATTRIBUTES, ATTRIBUTES]",
        "        .into_iter()",
        "        .find_map(|table| pair_lookup(table, owner, name))",
        "}",
        "",
        "/// The raw docstring of the function `name` of the native module whose `__name__` is",
        "/// `module`.",
        "pub fn function_doc(module: &str, name: &str) -> Option<&'static str> {",
        "    [platform::FUNCTIONS, FUNCTIONS]",
        "        .into_iter()",
        "        .find_map(|table| pair_lookup(table, module, name))",
        "}",
        "",
        "/// The third item of the row of `table` (sorted) keyed by `first` and `second`.",
        "fn pair_lookup(",
        "    table: &'static [(&'static str, &'static str, &'static str)],",
        "    first: &str,",
        "    second: &str,",
        ") -> Option<&'static str> {",
        "    table",
        "        .binary_search_by(|&(entry_first, entry_second, _)| {",
        "            (entry_first, entry_second).cmp(&(first, second))",
        "        })",
        "        .ok()",
        "        .map(|index| table[index].2)",
        "}",
        "",
    ]
    return "\n".join(out)


def capture() -> str:
    """This oracle's tables as JSON, for `--linux`."""
    type_rows, attribute_rows, function_rows = collect()
    return json.dumps({"types": type_rows, "attributes": attribute_rows, "functions": function_rows})


def render_linux(primary: dict) -> str:
    """`builtin_docs_linux.rs`: this (Linux) oracle's rows that differ from `primary`'s (the
    macOS oracle's `--capture`) or that it lacks."""
    type_rows, attribute_rows, function_rows = collect()
    known_types = {name: raw for name, raw in primary["types"]}
    known_attributes = {(owner, name): raw for owner, name, raw in primary["attributes"]}
    known_functions = {(module, name): raw for module, name, raw in primary["functions"]}
    types_differing = [(name, raw) for name, raw in type_rows
                       if raw is not None and known_types.get(name) != raw]
    attributes_differing = [row for row in attribute_rows if known_attributes.get(row[:2]) != row[2]]
    functions_differing = [row for row in function_rows if known_functions.get(row[:2]) != row[2]]
    version = ".".join(map(str, ORACLE_VERSION))
    out = [
        f"//! The raw docstrings where CPython {version} on Linux differs from macOS",
        "//! (`builtin_docs.rs`) or has more (generated by `tools/builtin_docs.py --linux`).",
        "",
        "/// Raw docstrings of documented types, by `tp_name` (sorted).",
        "pub(super) static TYPES: &[(&str, &str)] = &[",
        *rows(types_differing),
        "];",
        "",
        "/// Raw docstrings of types' attributes, by `tp_name` and attribute name (sorted).",
        "pub(super) static ATTRIBUTES: &[(&str, &str, &str)] = &[",
        *rows(attributes_differing),
        "];",
        "",
        "/// Raw docstrings of native modules' functions, by module `__name__` and function name",
        "/// (sorted).",
        "pub(super) static FUNCTIONS: &[(&str, &str, &str)] = &[",
        *rows(functions_differing),
        "];",
        "",
    ]
    return "\n".join(out)


def main() -> None:
    if sys.version_info[:3] != ORACLE_VERSION:
        raise SystemExit(f"error: run with CPython {'.'.join(map(str, ORACLE_VERSION))}")
    arguments = sys.argv[1:]
    if "--capture" in arguments:
        print(capture())
        return
    if "--linux" in arguments:
        if sys.platform != "linux":
            raise SystemExit("error: --linux runs under the Linux oracle")
        source = arguments[arguments.index("--linux") + 1]
        primary = json.load(sys.stdin if source == "-" else open(source, encoding="utf-8"))
        LINUX_OUTPUT.write_text(render_linux(primary))
        return
    text = render()
    if "--check" in arguments:
        if not OUTPUT.exists() or OUTPUT.read_text() != text:
            raise SystemExit(f"error: {OUTPUT} is stale; run {Path(__file__).name}")
        return
    OUTPUT.write_text(text)


if __name__ == "__main__":
    main()
