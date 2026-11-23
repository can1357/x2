# tier: 6
# features: importlib
# expect: stdout
# Imports call the find_spec and __init__ assigned to the finder classes the import system
# uses: the path finder on sys.meta_path and the class of the default path hook's finders.
import _frozen_importlib
import sys
import tempfile
from _replace_helper import module_directory, replace, report

PathFinder = next(finder for finder in sys.meta_path if getattr(finder, "__name__", "") == "PathFinder")
FileFinder = type(sys.path_hooks[-1](tempfile.gettempdir()))
print(PathFinder.__name__, FileFinder.__name__)
directory = module_directory("mod_a", "mod_b")

# FileFinder(path, *loader_details) builds the finder of a new path entry.
restore = replace(FileFinder, "__init__", lambda path, *details: path == directory)
import mod_a
restore()
report("FileFinder.__init__")
print(mod_a.VALUE, type(sys.path_importer_cache[directory]).__name__)

restore = replace(FileFinder, "find_spec", lambda name, *rest: name)
import mod_b
restore()
report("FileFinder.find_spec")

restore_first = replace(_frozen_importlib.BuiltinImporter, "find_spec", lambda name, *rest: name, True)
restore_second = replace(PathFinder, "find_spec", lambda name, *rest: name, True)
try:
    import no_such_module_for_this_test
except ModuleNotFoundError as error:
    print(type(error).__name__, error.name)
restore_first()
restore_second()
report("find_spec")
import json
print(json.__name__)
