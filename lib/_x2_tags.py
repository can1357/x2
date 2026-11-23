"""x2's adjustment of `packaging.tags` (x2 ADR 0175).

x2 loads binaries built for CPython's stable ABI (`.abi3.so`, `.abi3t.so`; ADR 0078,
ADR 0123), but `packaging.tags` offers `abi3` tags only to interpreters named `cp`. x2's
importer passes every module named `packaging.tags` or `<package>.packaging.tags` (pip's,
setuptools' and other vendored copies) to `adjust` once its code has run, before the import
returns, so `from ...packaging.tags import generic_tags` binds the adjusted function.
"""

import sys

# The names `adjust` uses from a `packaging.tags` module.
_REQUIRED = ("Tag", "generic_tags", "interpreter_name", "interpreter_version", "platform_tags")

# `generic_tags(interpreter=None, abis=None, platforms=None, *, warn=False)`.
_PARAMETERS = ("interpreter", "abis", "platforms", "warn")


def adjust(tags):
    """Makes `tags.generic_tags` offer `cp3X-abi3-<platform>` to the running x2.

    For the running interpreter only (`sys.implementation.name == "x2"` and an `interpreter`
    of `"x2" + interpreter_version()`), the tags `cp315-abi3` down to `cp32-abi3`, each for
    every platform, come between x2's own ABI tags and the `none` ABI, in the order
    `cpython_tags` gives them on CPython's GIL build. Other interpreter strings (pip's
    `--implementation`/`--python-version`) get the original tags. A module without the
    expected names or `generic_tags` signature (another `packaging` version) is left alone.
    """
    if sys.implementation.name != "x2":
        return
    if not all(callable(getattr(tags, name, None)) for name in _REQUIRED):
        return
    original = tags.generic_tags
    code = getattr(original, "__code__", None)
    if (
        code is None
        or code.co_argcount != 3
        or code.co_kwonlyargcount != 1
        or code.co_varnames[:4] != _PARAMETERS
    ):
        return
    Tag = tags.Tag
    interpreter_name = tags.interpreter_name
    interpreter_version = tags.interpreter_version
    platform_tags = tags.platform_tags

    def generic_tags(interpreter=None, abis=None, platforms=None, *, warn=False):
        if not interpreter:
            interpreter = interpreter_name() + interpreter_version(warn=warn)
        platforms = list(platforms or platform_tags())
        generic = original(interpreter, abis, platforms, warn=warn)
        if interpreter != "x2" + interpreter_version():
            yield from generic
            return
        stable = True
        for tag in generic:
            if stable and tag.abi == "none":
                stable = False
                for minor in range(sys.version_info[1], 1, -1):
                    for platform_ in platforms:
                        yield Tag(f"cp3{minor}", "abi3", platform_)
            yield tag

    generic_tags.__doc__ = original.__doc__
    generic_tags.__module__ = original.__module__
    generic_tags.__qualname__ = original.__qualname__
    generic_tags.__wrapped__ = original
    tags.generic_tags = generic_tags
