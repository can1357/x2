# Derived from CPython 3.15.2's re (PSF-2.0); docs/adr/0216.
from _frozen_importlib_external import spec_from_file_location as _source_spec
from os import __file__ as _os_file
from os.path import dirname as _dirname, join as _join

# Keep the importer's own spec (and its initialization flag), but use the pinned package's
# loader, source metadata and directory: its submodules (_parser, _compiler, _constants,
# _casefix) are CPython's own.
_source = _source_spec(__spec__.name, _join(_dirname(_os_file), 're', '__init__.py'),
                       submodule_search_locations=[])
__spec__.loader = __loader__ = _source.loader
__spec__.origin = __file__ = _source.origin
__spec__.cached = __cached__ = _source.cached
__spec__.submodule_search_locations = __path__ = _source.submodule_search_locations
del _source, _source_spec, _os_file, _dirname, _join
exec(__loader__.get_code(__spec__.name), globals())

# The leaf compiles a pattern in Rust where re._parser and re._compiler would compile it
# without an error or a warning, and returns None for every other pattern, for re.DEBUG and
# for the few it leaves to them. Without it (-X x2_leaves=off) _compile is CPython's.
try:
    from _x2_re import compile_source as _compile_source
except ImportError:
    _compile_source = None
_standard_compile = _compiler.compile

if _compile_source is not None:
    def _compile(pattern, flags):
        # internal: compile pattern
        if isinstance(flags, RegexFlag):
            flags = flags.value
        try:
            return _cache2[type(pattern), pattern, flags]
        except KeyError:
            pass

        key = (type(pattern), pattern, flags)
        # Item in _cache should be moved to the end if found.
        p = _cache.pop(key, None)
        if p is None:
            if isinstance(pattern, Pattern):
                if flags:
                    raise ValueError(
                        "cannot process flags argument with a compiled pattern")
                return pattern
            if not _compiler.isstring(pattern):
                raise TypeError("first argument must be string or compiled pattern")
            # x2: a program that replaced _compiler.compile gets its replacement.
            if _compiler.compile is _standard_compile:
                p = _compile_source(pattern, flags) or _compiler.compile(pattern, flags)
            else:
                p = _compiler.compile(pattern, flags)
            if flags & DEBUG:
                return p
            if len(_cache) >= _MAXCACHE:
                # Drop the least recently used item.
                # next(iter(_cache)) is known to have linear amortized time,
                # but it is used here to avoid a dependency from using OrderedDict.
                # For the small _MAXCACHE value it doesn't make much of a difference.
                try:
                    del _cache[next(iter(_cache))]
                except (StopIteration, RuntimeError, KeyError):
                    pass
        # Append to the end.
        _cache[key] = p

        if len(_cache2) >= _MAXCACHE2:
            # Drop the oldest item.
            try:
                del _cache2[next(iter(_cache2))]
            except (StopIteration, RuntimeError, KeyError):
                pass
        _cache2[key] = p
        return p
