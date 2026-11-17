# tier: 6
# features: py_compile, importlib, marshal, runpy, pkgutil
# expect: stdout
import importlib.machinery, importlib.util, marshal, os, pkgutil, py_compile, runpy, sys
import tempfile
TAG = sys.implementation.cache_tag
def show(path, root=''):
    return path.replace(root or TAG, 'ROOT' if root else 'TAG').replace(TAG, 'TAG')
print(TAG is not None, importlib.util.MAGIC_NUMBER[2:], len(importlib.util.MAGIC_NUMBER))
for path, level in (('/a/b.py', None), ('/a/b.py', 2), ('/a/.hidden', ''), ('rel/c.py', 'x1')):
    print(show(importlib.util.cache_from_source(path, optimization=level)))
print(importlib.util.source_from_cache(importlib.util.cache_from_source('/a/b.py')))
for bad in ('x.abi3.so', '/a/__pycache__/b.py', '/a/__pycache__/b.opt-1.pyc', '__pycache__/c.x.opt-.pyc'):
    try:
        print(importlib.util.source_from_cache(bad))
    except ValueError as error:
        print('ValueError', str(error).replace(TAG, 'TAG'))
with tempfile.TemporaryDirectory() as root:
    source = os.path.join(root, 'probe.py')
    with open(source, 'w') as file:
        file.write('import sys\nVALUE = [n * 2 for n in range(3)]\ndef f():\n    return __name__\n')
    cached = py_compile.compile(source, doraise=True)
    print(show(cached, root), cached == importlib.util.cache_from_source(source))
    with open(cached, 'rb') as file:
        header = file.read(16)
        code = marshal.load(file)
    print(header[:4] == importlib.util.MAGIC_NUMBER, int.from_bytes(header[4:8], 'little'))
    print(type(code).__name__, code.co_filename == source, sorted(code.co_names))
    print(pkgutil.read_code(open(cached, 'rb')).co_name)
    legacy = py_compile.compile(source, cfile=os.path.join(root, 'legacy.pyc'), doraise=True)
    loader = importlib.machinery.SourcelessFileLoader('legacy', legacy)
    module = importlib.util.module_from_spec(importlib.util.spec_from_loader('legacy', loader))
    loader.exec_module(module)
    print(module.VALUE, module.f(), loader.get_source('legacy'))
    print(runpy.run_path(legacy)['VALUE'], runpy.run_path(legacy, run_name='other')['f']())
    loader = importlib.machinery.SourceFileLoader('probe', source)
    print(loader.get_code('probe').co_filename == source, os.path.exists(cached))
    stale = py_compile.compile(source, cfile=os.path.join(root, 'stale.pyc'),
                               invalidation_mode=py_compile.PycInvalidationMode.CHECKED_HASH)
    with open(stale, 'rb') as file:
        print(int.from_bytes(file.read(8)[4:], 'little'))
    with open(os.path.join(root, 'foreign.pyc'), 'wb') as file:
        file.write(b'\x00\x00\r\n' + bytes(12) + marshal.dumps(1))
    foreign = importlib.machinery.SourcelessFileLoader('foreign', file.name)
    try:
        foreign.get_code('foreign')
    except ImportError as error:
        print('ImportError', str(error).startswith('bad magic number'))
