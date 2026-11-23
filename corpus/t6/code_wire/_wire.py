"""Minimal by-value function pickler for exercising the Python 3.15 CodeType wire."""

import asyncio
import dis
import io
import pickle
import subprocess
import sys
from pathlib import Path
from types import CellType, CodeType, FunctionType

DYNAMIC_FILENAME = '<dynamic-code>'


def code_fields(code, filename=None):
    """Use cloudpickle's CodeType constructor fields and order."""
    return (
        code.co_argcount, code.co_posonlyargcount, code.co_kwonlyargcount,
        code.co_nlocals, code.co_stacksize, code.co_flags, code.co_code,
        code.co_consts, tuple(name for name in code.co_names),
        tuple(name for name in code.co_varnames),
        code.co_filename if filename is None else filename,
        ''.join(code.co_name), code.co_qualname, code.co_firstlineno,
        code.co_linetable, code.co_exceptiontable,
        tuple(name for name in code.co_freevars),
        tuple(name for name in code.co_cellvars),
    )


def _builtin_code_type():
    return CodeType


def _global_names(code):
    """Find globals just as cloudpickle does, including in nested code."""
    for op in dis.get_instructions(code):
        if op.opname in ('STORE_GLOBAL', 'DELETE_GLOBAL', 'LOAD_GLOBAL'):
            yield op.argval
    for constant in code.co_consts:
        if isinstance(constant, CodeType):
            yield from _global_names(constant)


def _make_function(code, namespace, name, defaults, closure):
    namespace['__builtins__'] = __builtins__
    return FunctionType(code, namespace, name, defaults, closure)


def _restore_function(function, state):
    """Fill globals and closure after memoization, allowing recursive references."""
    namespace, closure, defaults, kwdefaults = state
    function.__globals__.update(namespace)
    for target, source in zip(function.__closure__ or (), closure or ()):
        try:
            target.cell_contents = source.cell_contents
        except ValueError:  # An empty cell stays empty.
            pass
    function.__defaults__ = defaults
    function.__kwdefaults__ = kwdefaults


class _ByValuePickler(pickle.Pickler):
    def __init__(self, stream):
        super().__init__(stream, protocol=pickle.HIGHEST_PROTOCOL)
        self.namespaces = {}

    def reducer_override(self, value):
        if value is CodeType:
            return _builtin_code_type, ()
        if isinstance(value, CodeType):
            return CodeType, code_fields(value, DYNAMIC_FILENAME)
        if isinstance(value, CellType):
            try:
                return _make_cell, (value.cell_contents,)
            except ValueError:
                return _make_cell, ()
        if isinstance(value, FunctionType) and value.__module__ != __name__:
            namespace = self.namespaces.setdefault(id(value.__globals__), {})
            closure = value.__closure__
            empty_cells = None if closure is None else tuple(CellType() for _ in closure)
            globals_by_name = {
                name: value.__globals__[name]
                for name in _global_names(value.__code__) if name in value.__globals__
            }
            args = value.__code__, namespace, value.__name__, None, empty_cells
            state = globals_by_name, closure, value.__defaults__, value.__kwdefaults__
            return _make_function, args, state, None, None, _restore_function
        return NotImplemented


def _make_cell(*contents):
    return CellType(*contents)


async def _collect_async(generator):
    return [value async for value in generator]


def _receive():
    """Unpickle in an interpreter that has never seen the source functions."""
    for function, args, kwargs, mode, positions in pickle.load(sys.stdin.buffer):
        assert function.__code__.co_filename == DYNAMIC_FILENAME
        assert tuple(function.__code__.co_positions()) == positions
        result = function(*args, **kwargs)
        if mode == 'generator':
            result = list(result)
        elif mode == 'async':
            result = asyncio.run(result)
        elif mode == 'async generator':
            result = asyncio.run(_collect_async(result))
        print(result)


def run_calls(*calls):
    """Send many calls in one pickle; only the receiver invokes the functions."""
    payload = io.BytesIO()
    _ByValuePickler(payload).dump([
        (function, args, kwargs, mode, tuple(function.__code__.co_positions()))
        for function, args, kwargs, mode in calls
    ])
    subprocess.run(
        [sys.executable, '-c', 'import sys; sys.path.insert(0, sys.argv[1]); '
         'from _wire import _receive; _receive()', str(Path(__file__).resolve().parent)],
        input=payload.getvalue(), check=True,
    )
