# tier: 6
# features: importlib, py_compile, marshal
# expect: stdout
# An import writes exactly the file importlib.util.cache_from_source names (what pip uninstall
# and compileall rely on), importlib's loaders read it, and removing it leaves __pycache__
# empty.
import importlib, importlib.machinery, importlib.util, os, sys, tempfile

sys.dont_write_bytecode = False
with tempfile.TemporaryDirectory() as root:
    package = os.path.join(root, "pkg_cache_probe")
    os.mkdir(package)
    for name, text in (("__init__.py", "from . import inner\n"), ("inner.py", "VALUE = 41 + 1\n")):
        with open(os.path.join(package, name), "w") as file:
            file.write(text)
    sys.path.insert(0, root)
    import pkg_cache_probe
    expected = sorted(
        os.path.basename(importlib.util.cache_from_source(os.path.join(package, name)))
        for name in ("__init__.py", "inner.py")
    )
    cache = os.path.join(package, "__pycache__")
    print(sorted(os.listdir(cache)) == expected)
    inner = pkg_cache_probe.inner
    print(inner.__spec__.cached == importlib.util.cache_from_source(inner.__file__))
    loader = importlib.machinery.SourcelessFileLoader("probe_inner", inner.__spec__.cached)
    module = importlib.util.module_from_spec(importlib.util.spec_from_loader("probe_inner", loader))
    loader.exec_module(module)
    print(module.VALUE)
    for name in ("__init__.py", "inner.py"):
        os.remove(importlib.util.cache_from_source(os.path.join(package, name)))
    print(os.listdir(cache))
    del sys.modules["pkg_cache_probe"], sys.modules["pkg_cache_probe.inner"]
    importlib.invalidate_caches()
    import pkg_cache_probe
    print(sorted(os.listdir(cache)) == expected, pkg_cache_probe.inner.VALUE)
    sys.path.remove(root)
