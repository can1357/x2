# tier: 6
# features: importlib, zipimport
# expect: stdout
# A finder appended to sys.meta_path leaves the frozen modules ahead of the path finder, so
# the first import through a zip archive at the front of sys.path loads zipimport from the
# standard library instead of asking that archive's path hook again, and again.
import os, sys, tempfile, zipfile

class Watcher:
    def __init__(self):
        self.names = []
    def find_spec(self, name, path, target=None):
        self.names.append(name)
        return None

watcher = Watcher()
sys.meta_path.append(watcher)
archive = os.path.join(tempfile.mkdtemp(), 'bundle.zip')
with zipfile.ZipFile(archive, 'w') as z:
    z.writestr('zipped/__init__.py', 'VALUE = 7\n')
sys.path.insert(0, archive)
import zipped
print(zipped.VALUE, type(zipped.__spec__.loader).__name__)
print(type(sys.path_importer_cache[archive]).__name__)
import json
print(json.__name__, json.__spec__.origin.startswith(archive))
print(watcher.names)
