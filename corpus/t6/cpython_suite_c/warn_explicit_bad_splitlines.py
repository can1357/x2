# tier: 6
# features: warnings, cpython_suite
# expect: stdout
# warn_explicit reads the source line with str's own splitlines, ignoring an override on
# the loader's str subclass (test_warnings test_issue31285).
import importlib.machinery, io, linecache, sys, warnings

class BadSource(str):
    def splitlines(self):
        return 42

class BadLoader:
    def get_source(self, fullname):
        return BadSource("spam\neggs")

loader = BadLoader()
module_globals = {"__loader__": loader, "__name__": "foobar",
                  "__spec__": importlib.machinery.ModuleSpec("foobar", loader)}
with warnings.catch_warnings():
    warnings.simplefilter("default")
    for lineno in (1, 2):
        linecache.clearcache()
        stderr, sys.stderr = sys.stderr, io.StringIO()
        try:
            warnings.warn_explicit("foo", UserWarning, "bar", lineno,
                                   module_globals=module_globals)
            print(repr(sys.stderr.getvalue()))
        finally:
            sys.stderr = stderr
