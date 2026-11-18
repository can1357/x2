# tier: 6
# features: import, importlib, cpython_suite
# expect: stdout
# Path-based imports get `importlib.machinery`'s loader classes with CPython's MRO (source,
# package, namespace package, built-in), and a subclass of SourceFileLoader goes through its
# own get_data (test_modulefinder classifies modules by these isinstance checks).
import importlib.abc
import importlib.machinery as machinery
import importlib.util
import os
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


write("srcmod.py", "value = 'source'\n")
write("pkg/__init__.py", "value = 'package'\n")
os.makedirs(os.path.join(root, "ns"))
sys.path.insert(0, root)

for name in ["srcmod", "pkg", "ns", "math"]:
    module = importlib.import_module(name)
    spec = module.__spec__
    loader = spec.loader
    print(name, getattr(module, "value", None))
    print("  mro", [cls.__name__ for cls in type(loader).__mro__])
    print("  origin", show(spec.origin), "cached", show(spec.cached))
    for cls in (machinery.SourceFileLoader, machinery.SourcelessFileLoader,
                machinery.ExtensionFileLoader, importlib.abc.FileLoader,
                importlib.abc.SourceLoader, importlib.abc.InspectLoader):
        print("  isinstance", cls.__name__, isinstance(loader, cls))
    print("  is machinery class", type(loader) in (machinery.SourceFileLoader,
          machinery.NamespaceLoader, type))

class Rewriting(machinery.SourceFileLoader):
    def get_data(self, path):
        return b"value = 'rewritten'\n"


path = write("custom.py", "value = 'on disk'\n")
loader = Rewriting("custom", path)
spec = importlib.util.spec_from_file_location("custom", path, loader=loader)
module = importlib.util.module_from_spec(spec)
loader.exec_module(module)
print("subclass", module.value, loader.get_source("custom"), loader.is_package("custom"))
print("equal", machinery.SourceFileLoader("a", "b") == machinery.SourceFileLoader("a", "b"))
