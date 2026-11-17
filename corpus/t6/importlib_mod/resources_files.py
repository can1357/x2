# tier: 6
# features: importlib, importlib_resources, zipimport
# expect: stdout
# importlib.resources reaches files through the loaders' get_resource_reader: a source
# package, a namespace package and a package inside a zip on sys.path (ensurepip reads its
# bundled wheel this way; pip runs from that wheel through zipimport).
import importlib.resources, os, sys, tempfile, zipfile
root = tempfile.mkdtemp()
os.makedirs(os.path.join(root, 'srcpkg', 'data'))
open(os.path.join(root, 'srcpkg', '__init__.py'), 'w').close()
with open(os.path.join(root, 'srcpkg', 'data', 'a.txt'), 'w') as f:
    f.write('source data\n')
os.makedirs(os.path.join(root, 'nspkg'))
with open(os.path.join(root, 'nspkg', 'b.txt'), 'w') as f:
    f.write('namespace data\n')
archive = os.path.join(root, 'bundle.whl')
with zipfile.ZipFile(archive, 'w') as z:
    z.writestr('zpkg/__init__.py', 'VALUE = 7\n')
    z.writestr('zpkg/c.txt', 'zip data\n')
sys.path[:0] = [root, archive]
import srcpkg, nspkg, zpkg
loader = srcpkg.__spec__.loader
reader = loader.get_resource_reader('srcpkg')
print(type(reader).__name__)
try:
    loader.get_resource_reader('other')
except ImportError as error:
    print('ImportError', error)
files = importlib.resources.files('srcpkg')
print(type(files).__name__, files.name)
print((files / 'data' / 'a.txt').read_text(), end='')
print(sorted(p.name for p in files.iterdir() if p.name != '__pycache__'))
print(type(nspkg.__spec__.loader.get_resource_reader('nspkg')).__name__)
ns = importlib.resources.files('nspkg')
print(type(ns).__name__, (ns / 'b.txt').read_text(), end='')
print(type(zpkg.__spec__.loader).__name__, zpkg.VALUE)
zf = importlib.resources.files('zpkg')
print((zf / 'c.txt').read_text(), end='')
print(sorted(p.name for p in zf.iterdir()))
with importlib.resources.as_file(zf / 'c.txt') as path:
    print(path.suffix, open(path).read(), end='')
print(type(sys.path_importer_cache[archive]).__name__)
print(sys.path_importer_cache.get(os.path.join(root, 'missing.zip'), 'absent'))
