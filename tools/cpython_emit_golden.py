#!/usr/bin/env python3
"""Goldens for x2's CPython bytecode emitter (ADR 0181), from CPython 3.15.2 itself.

    python3.15 tools/cpython_emit_golden.py write [NAME...]
        Compiles each crates/compiler/tests/cpython/NAME.py with this interpreter (which must
        be CPython 3.15.2) and writes NAME.jsonl: one line per code object nested in the
        module's top-level functions, parents first, in the format
        crates/compiler/tests/cpython_emit.rs serializes the emitter's output to.

    python3.15 tools/cpython_emit_golden.py diff NAME
        Compares crates/compiler/tests/cpython/NAME.jsonl with the emitter's output the test
        left in target/cpython-emit/NAME.jsonl and prints, for each code object that differs,
        the differing fields and both disassemblies.

    target/release/x2 tools/cpython_emit_golden.py twins [NAME...]
        Runs under x2: imports each corpus file, takes the twin of every top-level function
        (`_x2.cpython_code`, ADR 0181) and compares its attributes, nested twins included,
        with the goldens. This checks the runtime's part (constant folding, values, nested
        twins, `co_lines`/`co_positions`) on top of the emitter. Exits 1 on a difference;
        the twins' lines are left in target/cpython-emit/NAME.twins.jsonl for
        `diff NAME.twins`.
"""

import dis
import json
import pathlib
import sys
import types

ROOT = pathlib.Path(__file__).resolve().parent.parent
CORPUS = ROOT / "crates/compiler/tests/cpython"
ACTUAL = ROOT / "target/cpython-emit"


def encode(value):
    if value is None:
        return "None"
    if value is Ellipsis:
        return "..."
    if value is True or value is False:
        return str(value)
    kind = type(value)
    if kind is int:
        return {"int": str(value)}
    if kind is float:
        return {"float": value.hex()}
    if kind is complex:
        return {"complex": [value.real.hex(), value.imag.hex()]}
    if kind is str:
        return {"str": value}
    if kind is bytes:
        return {"bytes": value.hex()}
    if kind is tuple:
        return {"tuple": [encode(item) for item in value]}
    if kind is frozenset:
        items = [encode(item) for item in value]
        return {"frozenset": sorted(items, key=lambda item: json.dumps(item))}
    if kind is slice:
        return {"slice": [encode(value.start), encode(value.stop), encode(value.step)]}
    if kind is types.CodeType:
        return {"code": f"{value.co_qualname}@{value.co_firstlineno}"}
    raise TypeError(f"unexpected constant {value!r}")


def record(code: types.CodeType) -> str:
    fields = {
        "qualname": code.co_qualname,
        "firstlineno": code.co_firstlineno,
        "name": code.co_name,
        "argcount": code.co_argcount,
        "posonlyargcount": code.co_posonlyargcount,
        "kwonlyargcount": code.co_kwonlyargcount,
        "stacksize": code.co_stacksize,
        "flags": code.co_flags,
        "varnames": list(code.co_varnames),
        "cellvars": list(code.co_cellvars),
        "freevars": list(code.co_freevars),
        "names": list(code.co_names),
        "consts": [encode(c) for c in code.co_consts],
        "code": code.co_code.hex(),
        "linetable": code.co_linetable.hex(),
        "exceptiontable": code.co_exceptiontable.hex(),
    }
    return json.dumps(fields, ensure_ascii=True, separators=(",", ":"))


def walk(code: types.CodeType, out: list[str]) -> None:
    out.append(record(code))
    for const in code.co_consts:
        if isinstance(const, types.CodeType):
            walk(const, out)


def write(names: list[str]) -> None:
    assert sys.version_info[:3] == (3, 15, 2) and sys.implementation.name == "cpython", sys.version
    sources = [CORPUS / f"{n}.py" for n in names] if names else sorted(CORPUS.glob("*.py"))
    for source in sources:
        module = compile(source.read_text(), source.name, "exec")
        lines: list[str] = []
        for const in module.co_consts:
            if isinstance(const, types.CodeType) and const.co_name != "__annotate__":
                walk(const, lines)
        source.with_suffix(".jsonl").write_text("".join(line + "\n" for line in lines))
        print(f"{source.with_suffix('.jsonl').name}: {len(lines)} code objects")


def twins(names: list[str]) -> None:
    import _x2
    import importlib.util

    sources = [CORPUS / f"{n}.py" for n in names] if names else sorted(CORPUS.glob("*.py"))
    ACTUAL.mkdir(parents=True, exist_ok=True)
    failed = False
    for source in sources:
        spec = importlib.util.spec_from_file_location(f"corpus_{source.stem}", source)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        lines: list[str] = []
        for value in vars(module).values():
            if isinstance(value, types.FunctionType) and value.__module__ == module.__name__:
                try:
                    twin = _x2.cpython_code(value.__code__)
                except NotImplementedError as error:
                    lines.append(json.dumps({"qualname": value.__qualname__,
                                             "firstlineno": value.__code__.co_firstlineno,
                                             "error": str(error)}))
                    continue
                walk(twin, lines)
                positions = list(twin.co_positions())
                if len(positions) != len(twin.co_code) // 2:
                    lines.append(json.dumps({"qualname": value.__qualname__,
                                             "firstlineno": value.__code__.co_firstlineno,
                                             "error": f"{len(positions)} positions"}))
        out = ACTUAL / f"{source.stem}.twins.jsonl"
        out.write_text("".join(line + "\n" for line in lines))
        expected = (CORPUS / f"{source.stem}.jsonl").read_text().splitlines()
        matched = sum(1 for line in expected if line in lines)
        print(f"{source.stem}: {matched}/{len(expected)} code objects match")
        failed |= matched != len(expected) or len(lines) != len(expected)
    sys.exit(1 if failed else 0)


def disassemble(fields: dict) -> str:
    code = bytes.fromhex(fields["code"])
    lines = []
    for offset, _start, op, arg in dis._unpack_opargs(code):
        name = dis.opname[op]
        lines.append(f"{offset:4} {name:<24} {'' if arg is None else arg}")
    return "\n".join(lines)


def diff(name: str) -> None:
    golden = CORPUS / f"{name.split('.')[0]}.jsonl"
    expected = [json.loads(line) for line in golden.read_text().splitlines()]
    actual = [json.loads(line) for line in (ACTUAL / f"{name}.jsonl").read_text().splitlines()]
    key = lambda f: f"{f['qualname']}@{f['firstlineno']}"
    got = {key(f): f for f in actual}
    for want in expected:
        have = got.pop(key(want), None)
        if have is None:
            print(f"== {key(want)}: missing from the emitter's output")
            continue
        differing = [field for field in want if want[field] != have.get(field)]
        if not differing:
            continue
        print(f"== {key(want)}: {', '.join(differing)}")
        for field in differing:
            if field not in ("code",):
                print(f"   {field}:\n     want {want[field]}\n     have {have.get(field)}")
        if "code" in differing or "linetable" in differing or "exceptiontable" in differing:
            left = disassemble(want).splitlines()
            right = disassemble(have).splitlines()
            width = max((len(line) for line in left), default=0) + 2
            print(f"   {'CPython':<{width}}| emitter")
            for index in range(max(len(left), len(right))):
                a = left[index] if index < len(left) else ""
                b = right[index] if index < len(right) else ""
                mark = " " if a == b else "*"
                print(f" {mark} {a:<{width}}| {b}")
    for extra in got:
        print(f"== {extra}: not in CPython's output")


def main() -> None:
    if len(sys.argv) >= 2 and sys.argv[1] == "write":
        write(sys.argv[2:])
    elif len(sys.argv) == 3 and sys.argv[1] == "diff":
        diff(sys.argv[2])
    elif len(sys.argv) >= 2 and sys.argv[1] == "twins":
        twins(sys.argv[2:])
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
