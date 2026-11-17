# tier: 6
# features: compileall, py_compile, importlib, zipimport, marshal
# expect: stdout
import compileall, importlib.util, io, os, sys, tempfile, zipfile, zipimport
from contextlib import redirect_stdout
TAG = sys.implementation.cache_tag
def tree(root):
    found = []
    for directory, _, files in os.walk(root):
        for name in files:
            found.append(os.path.join(directory, name)[len(root):].replace(TAG, 'TAG'))
    return sorted(found)
with tempfile.TemporaryDirectory() as root:
    os.makedirs(os.path.join(root, 'pkg', 'sub'))
    for name, text in (('pkg/__init__.py', 'X = 1\n'), ('pkg/sub/__init__.py', ''),
                       ('pkg/sub/mod.py', 'def g():\n    return 42\n'),
                       ('pkg/broken.py', 'def (:\n')):
        with open(os.path.join(root, name), 'w') as file:
            file.write(text)
    out = io.StringIO()
    with redirect_stdout(out):
        ok = compileall.compile_dir(root, quiet=1)
    print(ok, 'broken.py' in out.getvalue())
    print(tree(root))
    with redirect_stdout(io.StringIO()):
        again = compileall.compile_dir(root, quiet=1)
        legacy = compileall.compile_dir(root, quiet=1, legacy=True, force=True, optimize=1)
    print(again, legacy)
    print(tree(root))
    print(compileall.compile_file(os.path.join(root, 'pkg', 'sub', 'mod.py'), quiet=2))
    archive = os.path.join(root, 'bundle.zip')
    with zipfile.ZipFile(archive, 'w') as bundle:
        bundle.write(os.path.join(root, 'pkg', 'sub', 'mod.pyc'), 'zmod.pyc')
        bundle.writestr('zsrc.py', 'Y = 7\n')
    importer = zipimport.zipimporter(archive)
    for name in ('zmod', 'zsrc'):
        spec = importer.find_spec(name)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        print(name, spec.origin.replace(root, 'ROOT'), sorted(k for k in vars(module) if not k.startswith('__')))
    print(importer.get_code('zmod').co_names, importer.get_source('zsrc'))
