# tier: 6
# features: dis, modulefinder, cpython_suite
# expect: stdout
# The imports and stores modulefinder scans out of any implementation's code objects through
# dis._find_imports/_find_store_names, and lazy imports in dis.dis text (test_modulefinder,
# test_lazy_import).
import dis
import io
import modulefinder

SOURCE = '''
import os, sys as system
from . import sibling
from .pkg.mod import (a, b as c)
lazy import foo
lazy from bar import baz
from star import *
global g
g = 1
def f():
    import inner
'''
module = compile(SOURCE, "<scan>", "exec")
print(list(dis._find_imports(module)))
print(list(dis._find_store_names(module)))
print(list(modulefinder.ModuleFinder().scan_opcodes(module)))
text = io.StringIO()
dis.dis(module, file=text)
print("foo + lazy" in text.getvalue(), "Disassembly of <code object f" in text.getvalue())
print([line.rsplit(" ", 1)[1] for line in text.getvalue().splitlines() if "IMPORT_NAME" in line][:2])
