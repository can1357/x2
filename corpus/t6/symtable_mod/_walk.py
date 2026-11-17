"""Shared dump of `_symtable` entries for the symtable_mod tests."""

import _symtable

SCOPES = {1: "LOCAL", 2: "GLOBAL_EXPLICIT", 3: "GLOBAL_IMPLICIT", 4: "FREE", 5: "CELL"}
FLAGS = ["DEF_GLOBAL", "DEF_LOCAL", "DEF_PARAM", "DEF_NONLOCAL", "USE", "DEF_FREE_CLASS",
         "DEF_IMPORT", "DEF_ANNOT", "DEF_COMP_ITER", "DEF_TYPE_PARAM", "DEF_COMP_CELL"]


def flags(value):
    names = [name for name in FLAGS if value & getattr(_symtable, name)]
    scope = (value >> _symtable.SCOPE_OFF) & _symtable.SCOPE_MASK
    return f"{SCOPES.get(scope, scope)} {'|'.join(names) or '-'}"


def walk(entry, depth=0):
    pad = "  " * depth
    print(f"{pad}{entry.type} {entry.name} line={entry.lineno} nested={entry.nested}"
          f" varnames={entry.varnames}")
    for name, value in entry.symbols.items():
        print(f"{pad}  {name}: {value} {flags(value)}")
    for child in entry.children:
        walk(child, depth + 1)


def dump(source, mode="exec"):
    walk(_symtable.symtable(source, "<dump>", mode))
