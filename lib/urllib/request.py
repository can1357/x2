# Derived from CPython 3.15.2's urllib.request (PSF-2.0).
from functools import wraps as _wraps
from importlib.util import spec_from_file_location as _source_spec
from os.path import join as _join
from urllib import __path__ as _package_path

# Use the pinned source and metadata without replacing the initializing spec.
_source = _source_spec(__spec__.name, _join(_package_path[0], 'request.py'))
__spec__.loader = __loader__ = _source.loader
__spec__.origin = __file__ = _source.origin
__spec__.cached = __cached__ = _source.cached
del _source, _package_path, _source_spec, _join
exec(__loader__.get_code(__spec__.name), globals())

from _thread import RLock as _RLock

if '_opener_lock' not in globals():
    _opener_lock = _RLock()
    if hasattr(os, 'register_at_fork'):
        os.register_at_fork(after_in_child=_opener_lock._at_fork_reinit)
del _RLock


@_wraps(urlopen)
def urlopen(url, data=None, timeout=socket._GLOBAL_DEFAULT_TIMEOUT, *, context=None):
    global _opener
    if context:
        opener = build_opener(HTTPSHandler(context=context))
    else:
        opener = _opener
        if opener is None:
            # Default handler construction can release the GIL. Let only one
            # thread construct the shared opener, not one per waiting caller.
            with _opener_lock:
                opener = _opener
                if opener is None:
                    new_opener = build_opener()
                    opener = _opener
                    if opener is None:
                        _opener = opener = new_opener
    return opener.open(url, data, timeout)
