# tier: 6
# features: import, importlib, cpython_suite
# expect: stdout
# A .pyc without source (py_compile's output) imports through SourcelessFileLoader, and a
# .pyc of a foreign bytecode version fails the magic-number check (test_modulefinder).
import importlib
import importlib.abc
import importlib.machinery as machinery
import os
import py_compile
import sys
import tempfile

root = tempfile.mkdtemp()
tag = sys.implementation.cache_tag


def write(relative, text):
    path = os.path.join(root, relative)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
    return path


def show(path):
    return None if path is None else path.replace(root, "<root>").replace(tag, "<tag>")


compiled = write("compiled.py", "value = 'compiled'\n")
py_compile.compile(compiled, cfile=os.path.join(root, "compiled.pyc"))
os.remove(compiled)
os.makedirs(os.path.join(root, "pkg"))
py_compile.compile(write("pkg/__init__.py", "value = 'package'\n"),
                   cfile=os.path.join(root, "pkg", "__init__.pyc"))
os.remove(os.path.join(root, "pkg", "__init__.py"))
with open(os.path.join(root, "foreign.pyc"), "wb") as handle:
    handle.write(b"\x00\x00\r\n" + bytes(12) + b"junk")
sys.path.insert(0, root)

for name in ["compiled", "pkg"]:
    module = importlib.import_module(name)
    spec = module.__spec__
    loader = spec.loader
    print(name, module.value, show(module.__file__), [cls.__name__ for cls in type(loader).__mro__])
    print("  origin", show(spec.origin), "cached", show(spec.cached), "package", loader.is_package(name))
    print("  sourceless", type(loader) is machinery.SourcelessFileLoader,
          "abc.FileLoader", isinstance(loader, importlib.abc.FileLoader),
          "get_source", loader.get_source(name), "locations", [show(p) for p in spec.submodule_search_locations or ()])
try:
    import foreign
except ImportError as error:
    print("foreign", type(error).__name__, error, error.name)
