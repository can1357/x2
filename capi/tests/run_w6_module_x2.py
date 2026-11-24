# modules: w6_module
# x2-only: TS/JS frames calling C extensions are x2's interop
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, sys.argv[1])

# `PyImport_Import` calls the running frame's `__import__`. A TS frame's builtins are the JS
# globals, which have none: C code called from TS (numpy's `ndarray.__repr__`) imports with
# Python's import system, as the frame's `py:` imports do.
with tempfile.TemporaryDirectory() as scratch:
    Path(scratch, "w6_from_ts.ts").write_text(
        'import m from "py:w6_module";\n'
        'export const viaImport = m.import_import("json").__name__;\n'
        'export const viaImportModule = m.import_module("json.decoder").__name__;\n',
        encoding="utf-8",
    )
    sys.path.insert(0, scratch)
    import w6_from_ts

assert w6_from_ts.viaImport == "json", w6_from_ts.viaImport
assert w6_from_ts.viaImportModule == "json.decoder", w6_from_ts.viaImportModule
print("ok")
