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

    python3.15 tools/cpython_emit_golden.py sweep [--x2 BIN] [--jobs N] DIR...
        Differential test over real sources: compiles every .py file under each DIR with
        CPython (files that do not compile are skipped), takes every root function (each
        function-like code object reachable from the module through module and class bodies,
        `__annotate__` and type-parameter scopes being looked through) with its nested code
        objects, then compiles the same files under x2 (BIN, default
        target/release/x2), twins the same roots and compares them by qualname@firstlineno.
        Prints per-file counts, a summary and the failures grouped by their first differing
        field (for `code`, the first differing instruction) or error, biggest group first.
        Every result is kept in target/cpython-emit/sweep.jsonl for `sweep-show`.

    python3.15 tools/cpython_emit_golden.py sweep-show PATTERN [LIMIT]
        Prints the differing fields and disassemblies of the swept roots whose
        `file:qualname@firstlineno` or bucket contains PATTERN (at most LIMIT, default 5).
"""

import dis
import json
import pathlib
import re
import subprocess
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


def print_diff(want: dict, have: dict) -> None:
    """The differing fields of one code object and, for the tables, both disassemblies."""
    differing = [field for field in want if want[field] != have.get(field)]
    print(f"== {want['qualname']}@{want['firstlineno']}: {', '.join(differing)}")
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
        if want != have:
            print_diff(want, have)
    for extra in got:
        print(f"== {extra}: not in CPython's output")


# ── sweep ────────────────────────────────────────────────────────────────────

CO_OPTIMIZED = 0x1


def roots(code: types.CodeType):
    """The root functions under `code`: function-like code objects reached through module and
    class bodies; `__annotate__`, type-parameter and type-alias scopes are looked through."""
    for const in code.co_consts:
        if not isinstance(const, types.CodeType):
            continue
        transparent = (
            const.co_name == "__annotate__"
            or const.co_name.startswith("<generic parameters of ")
            or const.co_varnames[:1] == (".format",)
        )
        if const.co_flags & CO_OPTIMIZED and not transparent:
            yield const
        else:
            yield from roots(const)


def keyed_roots(code: types.CodeType):
    """`(key, root)` pairs; a repeated `qualname@firstlineno` gets a `#n` suffix."""
    seen: dict[str, int] = {}
    for root in roots(code):
        key = f"{root.co_qualname}@{root.co_firstlineno}"
        count = seen.get(key, 0)
        seen[key] = count + 1
        yield (key if count == 0 else f"{key}#{count}"), root


def sweep_worker(path: str) -> None:
    """Runs under x2: one JSON line per root function of `path`, its twin's lines or error."""
    import _x2

    try:
        with open(path, "rb") as file:
            code = compile(file.read(), path, "exec")
    except BaseException as error:  # noqa: BLE001 - report anything the compiler raises
        print(json.dumps({"compile_error": f"{type(error).__name__}: {error}"}))
        return
    for key, root in keyed_roots(code):
        try:
            twin = _x2.cpython_code(root)
            lines: list[str] = []
            walk(twin, lines)
            entry = {"key": key, "lines": lines}
        except BaseException as error:  # noqa: BLE001
            entry = {"key": key, "error": f"{type(error).__name__}: {error}"}
        print(json.dumps(entry), flush=True)


def first_difference(want: list[str], have: list[str]) -> str:
    """The bucket of a mismatch: the first differing field (or instruction)."""
    for index in range(max(len(want), len(have))):
        if index >= len(want):
            return "extra nested code object"
        if index >= len(have):
            return "missing nested code object"
        if want[index] == have[index]:
            continue
        a, b = json.loads(want[index]), json.loads(have[index])
        for field in a:
            if a[field] == b.get(field):
                continue
            if field == "code":
                left = disassemble(a).splitlines()
                right = disassemble(b).splitlines()
                for x, y in zip(left + [""] * len(right), right + [""] * len(left)):
                    if x != y:
                        ox = x.split()[1:2] or ["<end>"]
                        oy = y.split()[1:2] or ["<end>"]
                        return f"code: {ox[0]} vs {oy[0]}"
            return field
    return "equal"


def normalize_error(message: str) -> str:
    message = re.sub(r"\(line \d+\)", "", message)
    message = re.sub(r'"[^"]*"', '"…"', message)
    message = re.sub(r"code object for \S+", "code object for …", message)
    message = re.sub(r"^(NotImplementedError: )?no CPython bytecode for [^:]*: ", r"\1", message)
    return message.strip()


def run_x2(x2: str, path: str) -> tuple[dict, list[dict]]:
    try:
        result = subprocess.run(
            [x2, __file__, "sweep-worker", path],
            capture_output=True, text=True, timeout=300,
        )
    except subprocess.TimeoutExpired:
        return {"crash": "timeout"}, []
    entries = []
    for line in result.stdout.splitlines():
        try:
            entries.append(json.loads(line))
        except json.JSONDecodeError:
            pass
    status = {}
    if result.returncode != 0:
        tail = (result.stderr.strip().splitlines() or ["?"])[-1]
        status = {"crash": f"exit {result.returncode}: {tail[:200]}"}
    return status, entries


def sweep(argv: list[str]) -> None:
    assert sys.version_info[:3] == (3, 15, 2) and sys.implementation.name == "cpython", sys.version
    from concurrent.futures import ThreadPoolExecutor

    x2 = str(ROOT / "target/release/x2")
    jobs = 8
    dirs = []
    args = iter(argv)
    for arg in args:
        if arg == "--x2":
            x2 = next(args)
        elif arg == "--jobs":
            jobs = int(next(args))
        else:
            dirs.append(pathlib.Path(arg))
    files = sorted(path for d in dirs for path in (d.rglob("*.py") if d.is_dir() else [d]))
    expected: dict[str, dict[str, list[str]]] = {}
    for path in files:
        try:
            code = compile(path.read_bytes(), str(path), "exec")
        except (SyntaxError, ValueError):
            continue
        per_root = {}
        for key, root in keyed_roots(code):
            lines: list[str] = []
            walk(root, lines)
            per_root[key] = lines
        if per_root:
            expected[str(path)] = per_root
    with ThreadPoolExecutor(jobs) as pool:
        results = dict(zip(expected, pool.map(lambda p: run_x2(x2, p), expected)))
    ACTUAL.mkdir(parents=True, exist_ok=True)
    buckets: dict[str, list[str]] = {}
    totals = {"match": 0, "mismatch": 0, "error": 0, "missing": 0}
    with open(ACTUAL / "sweep.jsonl", "w") as log:
        for path, per_root in expected.items():
            status, entries = results[path]
            got = {entry["key"]: entry for entry in entries if "key" in entry}
            compile_error = next((e["compile_error"] for e in entries if "compile_error" in e), None)
            counts = {"match": 0, "mismatch": 0, "error": 0, "missing": 0}
            for key, want in per_root.items():
                entry = got.get(key)
                record = {"file": path, "key": key, "want": want}
                if entry is None:
                    kind = "missing"
                    bucket = ("x2 compile: " + normalize_error(compile_error)) if compile_error \
                        else ("x2 crash: " + status["crash"]) if status.get("crash") \
                        else "root not found under x2"
                elif "error" in entry:
                    kind = "error"
                    bucket = "error: " + normalize_error(entry["error"])
                elif entry["lines"] == want:
                    kind, bucket = "match", None
                else:
                    kind = "mismatch"
                    bucket = first_difference(want, entry["lines"])
                    record["have"] = entry["lines"]
                counts[kind] += 1
                if bucket:
                    record["bucket"] = bucket
                    buckets.setdefault(bucket, []).append(f"{path}:{key}")
                log.write(json.dumps(record) + "\n")
            for kind in totals:
                totals[kind] += counts[kind]
            total = sum(counts.values())
            print(f"{path}: {counts['match']}/{total}"
                  + "".join(f" {k}={v}" for k, v in counts.items() if k != "match" and v))
    total = sum(totals.values())
    print(f"\n{totals['match']}/{total} root functions match CPython 3.15.2 "
          f"({len(expected)} files; mismatch={totals['mismatch']} error={totals['error']} "
          f"missing={totals['missing']})\n")
    for bucket, members in sorted(buckets.items(), key=lambda item: -len(item[1])):
        print(f"{len(members):6}  {bucket}")
        for member in members[:3]:
            print(f"          {member}")


def sweep_show(pattern: str, limit: int) -> None:
    shown = 0
    for line in (ACTUAL / "sweep.jsonl").read_text().splitlines():
        record = json.loads(line)
        where = f"{record['file']}:{record['key']}"
        if "bucket" not in record or (pattern not in where and pattern not in record["bucket"]):
            continue
        print(f"#### {where}  [{record['bucket']}]")
        want = [json.loads(item) for item in record["want"]]
        have = [json.loads(item) for item in record.get("have", [])]
        for index, a in enumerate(want):
            b = have[index] if index < len(have) else None
            if b is not None and a != b:
                print_diff(a, b)
        shown += 1
        if shown >= limit:
            break


def main() -> None:
    if len(sys.argv) >= 2 and sys.argv[1] == "write":
        write(sys.argv[2:])
    elif len(sys.argv) == 3 and sys.argv[1] == "diff":
        diff(sys.argv[2])
    elif len(sys.argv) >= 2 and sys.argv[1] == "twins":
        twins(sys.argv[2:])
    elif len(sys.argv) >= 3 and sys.argv[1] == "sweep":
        sweep(sys.argv[2:])
    elif len(sys.argv) == 3 and sys.argv[1] == "sweep-worker":
        sweep_worker(sys.argv[2])
    elif len(sys.argv) in (3, 4) and sys.argv[1] == "sweep-show":
        sweep_show(sys.argv[2], int(sys.argv[3]) if len(sys.argv) == 4 else 5)
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
