# Derived from CPython 3.15.2's re (PSF-2.0); docs/adr/0216.
# Locate the pinned stdlib directory via `enum` (which re/__init__.py imports on
# its first line anyway), avoiding eager `os` / `os.path` imports under `-S`.
from enum import __file__ as _enum_file

# Keep the importer's own spec (and its initialization flag), but use the pinned package's
# source, cached file and directory: its submodules (_parser, _compiler, _constants,
# _casefix) are CPython's own. The importer's loader and spec classes make the pinned
# package's (spec_from_file_location would import _frozen_importlib_external).
_dir = _enum_file[:-7]
_sep = _dir[-1] if _dir else '/'
_pkg_dir = _dir + 're'
_origin = _pkg_dir + _sep + '__init__.py'
_source = type(__spec__)(__spec__.name, type(__loader__)(__spec__.name, _origin),
                         origin=_origin, is_package=True)
_source.has_location = True
__spec__.loader = __loader__ = _source.loader
__spec__.origin = __file__ = _origin
__spec__.cached = _source.cached
__spec__.submodule_search_locations = __path__ = [_pkg_dir]
del _source, _origin, _pkg_dir, _sep, _dir, _enum_file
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
        # x2: the lookup comes first. A RegexFlag hashes and compares as its value, so it
        # finds the entry its value would, and a hit needs no isinstance().
        try:
            return _cache2[type(pattern), pattern, flags]
        except KeyError:
            pass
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
