
import sys as _sys

_builtin_exec = exec
_is_callable = callable
_FunctionType = type(lambda: None)
_CodeType = type((lambda: None).__code__)
_INT64_MAX = (1 << 63) - 1

WHENCE_UNKNOWN = 0
WHENCE_RUNTIME = 1
WHENCE_LEGACY_CAPI = 2
WHENCE_CAPI = 3
WHENCE_XI = 4
WHENCE_STDLIB = 5


class InterpreterError(Exception):
    """A cross-interpreter operation failed"""


class InterpreterNotFoundError(InterpreterError):
    """An interpreter was not found"""


class NotShareableError(TypeError):
    pass


InterpreterError.__module__ = 'concurrent.interpreters'
InterpreterNotFoundError.__module__ = 'concurrent.interpreters'
NotShareableError.__module__ = 'concurrent.interpreters'




def _type_name(obj):
    return 'None' if obj is None else type(obj).__name__


def _id_value(idobj):
    try:
        index = type(idobj).__index__
    except AttributeError:
        raise TypeError(
            f'interpreter ID must be an int, got {type(idobj).__name__}') from None
    value = index(idobj)
    if value > _INT64_MAX or value < -_INT64_MAX - 1:
        raise OverflowError('int too big to convert')
    if value < 0:
        raise ValueError(f'interpreter ID must be a non-negative int, got {idobj!r}')
    return value


def _resolve(idobj, restricted, op):
    value = _id_value(idobj)
    info = _x_lookup(value)
    if info is None:
        raise InterpreterNotFoundError(f'unrecognized interpreter ID {value}')
    if restricted and info[0] != WHENCE_STDLIB:
        raise InterpreterError(f'cannot {op} unrecognized interpreter {idobj!r}')
    return value, info


# configs

_FIELDS = ('use_main_obmalloc', 'allow_fork', 'allow_exec', 'allow_threads',
           'allow_daemon_threads', 'check_multi_interp_extensions')
_NAMED = {
    'isolated': (False, False, False, True, False, True, 'own'),
    'legacy': (True, True, True, True, True, False, 'shared'),
    'empty': (False, False, False, False, False, False, 'default'),
}


def _named(name):
    if name is not None:
        name.encode('utf-8')
    if name is None or name == '' or name == 'default':
        name = 'isolated'
    try:
        return list(_NAMED[name])
    except KeyError:
        raise ValueError(f"unsupported config name '{name}'") from None


def _update(config, mapping, missing_allowed):
    rest = dict(mapping)
    for index, field in enumerate(_FIELDS):
        if field in rest:
            item = rest.pop(field)
            if item is not True and item is not False:
                raise TypeError(f'invalid config type: {field}')
            config[index] = item
        elif not missing_allowed:
            raise ValueError(f'missing config key: {field}')
    if 'gil' in rest:
        item = rest.pop('gil')
        if not isinstance(item, str):
            raise TypeError('invalid config type: gil')
        if item not in ('default', 'shared', 'own'):
            raise ValueError(f"unsupported interpreter config .gil value '{item}'")
        config[6] = item
    elif not missing_allowed:
        raise ValueError('missing config key: gil')
    if len(rest) == 1:
        raise ValueError(f'config dict has 1 extra item ({rest!r})')
    if rest:
        raise ValueError(f'config dict has {len(rest)} extra items ({rest!r})')
    return config


def _namespace(config):
    import types
    ns = types.SimpleNamespace()
    for field, value in zip(_FIELDS, config):
        setattr(ns, field, value)
    ns.gil = config[6]
    return ns


def _config_from(configobj):
    if configobj is None:
        return _named(None)
    if isinstance(configobj, str):
        return _named(configobj)
    try:
        mapping = configobj.__dict__
    except AttributeError:
        raise TypeError(f'bad config {configobj!r}') from None
    if not isinstance(mapping, dict):
        raise TypeError('dict expected')
    return _update([False] * 6 + ['default'], mapping, False)


def new_config(name='isolated', /, **overrides):
    if not isinstance(name, str):
        raise TypeError(
            f'_interpreters.new_config() argument 1 must be str, not {_type_name(name)}')
    config = _named(name)
    if overrides:
        _update(config, overrides, True)
    return _namespace(config)


# exception snapshots

def _strip_glue(tbexc, seen):
    # C functions leave no frames: drop the frames of this layer and of _interpqueues'.
    if tbexc is None or id(tbexc) in seen:
        return
    seen.add(id(tbexc))
    tbexc.stack[:] = [frame for frame in tbexc.stack
                      if not frame.filename.startswith('<frozen _interp')]
    _strip_glue(tbexc.__cause__, seen)
    _strip_glue(tbexc.__context__, seen)
    for inner in tbexc.exceptions or ():
        _strip_glue(inner, seen)


def _excinfo(exc):
    cls = type(exc)
    try:
        msg = str(exc)
    except BaseException:
        msg = None
    try:
        import traceback
        tbexc = traceback.TracebackException.from_exception(
            exc, save_exc_type=False, lookup_lines=False)
        _strip_glue(tbexc, set())
        display = ''.join(tbexc.format())
        if display.endswith('\n'):
            display = display[:-1]
    except BaseException:
        display = None
    return (cls.__name__, cls.__qualname__, cls.__module__, msg, display)


def _format(info):
    name, qualname, module, msg, _ = info
    qualname = qualname or name
    if module in ('builtins', '__main__'):
        module = None
    if module is not None:
        return f'{module}.{qualname}: {msg}' if msg is not None else f'{module}.{qualname}'
    return f'{qualname}: {msg}' if msg is not None else qualname


def _excinfo_ns(info):
    import types
    name, qualname, module, msg, display = info
    tns = types.SimpleNamespace()
    tns.__name__ = name
    tns.__qualname__ = qualname
    tns.__module__ = module
    ns = types.SimpleNamespace()
    ns.type = tns
    ns.msg = msg
    ns.formatted = _format(info)
    if display is not None:
        ns.errdisplay = display
    return ns


def _apply(info, exctype):
    display = info[4]
    return exctype(display if display is not None else _format(info))


def capture_exception(exc=None):
    if exc is None:
        return None
    if not isinstance(exc, BaseException):
        raise TypeError(f'expected exception, got {exc!r}')
    return _excinfo_ns(_excinfo(exc))


# cross-interpreter data: wire items are (kind, payload) pairs of plain values

_ATOMS = (type(None), bool, int, float, str, bytes)
_registered = {}
_decoders = {}
_decoder_modules = {
    'queue': '_interpqueues',
    'channelid': '_interpchannels',
    'channelend': '_interpchannels',
}
_fake_main_module = None


def _register_xid(cls, tag, encode, decode):
    _registered[cls] = (tag, encode)
    _decoders[tag] = decode


def _is_registered(obj):
    cls = type(obj)
    return (cls in _ATOMS or cls is tuple or cls is memoryview
            or cls in _registered)


def is_shareable(obj):
    return _is_registered(obj)


def _mainfile():
    main = _sys.modules.get('__main__')
    filename = getattr(main, '__file__', None)
    return filename if isinstance(filename, str) else None


def _pickle_item(obj):
    import pickle
    try:
        data = pickle.dumps(obj)
    except BaseException as cause:
        raise NotShareableError('object could not be pickled') from cause
    return (2, (data, _mainfile()))


def _function_item(func):
    if not isinstance(func.__globals__, dict):
        raise TypeError(f'unsupported globals {func.__globals__!r}')
    builtins = func.__builtins__
    if not isinstance(builtins, dict):
        raise TypeError(f'unsupported builtins {builtins!r}')
    if func.__defaults__:
        raise ValueError('defaults not supported')
    if func.__kwdefaults__:
        raise ValueError('keyword defaults not supported')
    if func.__closure__:
        raise ValueError('closures not supported')
    code = func.__code__
    if code.co_freevars:
        raise ValueError('closures not supported')
    globalsns = func.__globals__
    numglobal = numunknown = 0
    numbuiltin = 1
    for name in _x_global_names(code):
        if name in globalsns:
            numglobal += 1
        elif name in builtins:
            numbuiltin += 1
        else:
            numunknown += 1
    if numglobal or (numbuiltin and numunknown):
        raise ValueError('globals not supported')
    import marshal
    return (3, marshal.dumps(code))


def _not_shareable(obj):
    return NotShareableError(f'{obj!r} does not support cross-interpreter data')


def _encode_registered(obj):
    cls = type(obj)
    if cls is int and not -_INT64_MAX - 1 <= obj <= _INT64_MAX:
        raise _not_shareable(obj) from OverflowError('try sending as bytes')
    if cls in _ATOMS:
        return (0, obj)
    if cls is memoryview:
        return (4, _x_pin(obj))
    entry = _registered.get(cls)
    if entry is not None:
        return (5, (entry[0], entry[1](obj)))
    raise _not_shareable(obj)


def _encode(obj, fallback):
    if type(obj) is tuple:
        items = []
        for item in obj:
            try:
                items.append(_encode(item, fallback))
            except NotShareableError as exc:
                raise _not_shareable(obj) from exc
        return (1, tuple(items))
    try:
        return _encode_registered(obj)
    except NotShareableError as exc:
        if not fallback:
            raise
        original = exc
    if isinstance(obj, _FunctionType):
        try:
            return _function_item(obj)
        except Exception:
            pass
    try:
        return _pickle_item(obj)
    except NotShareableError:
        pass
    raise original


def _fake_main(filename):
    global _fake_main_module
    if _fake_main_module is None:
        import runpy
        import types
        module = types.ModuleType('__main__')
        module.__dict__.update(runpy.run_path(filename, run_name='<fake __main__>'))
        _fake_main_module = module
    return _fake_main_module


def _unpickle(data, mainfile):
    import pickle
    try:
        try:
            return pickle.loads(data)
        except AttributeError as exc:
            message = exc.args[0] if exc.args else None
            if (not isinstance(message, str)
                    or not message.startswith("module '__main__' has no attribute '")
                    or mainfile is None):
                raise
            try:
                fake = _fake_main(mainfile)
            except BaseException:
                raise exc from None
            original = _sys.modules.get('__main__')
            _sys.modules['__main__'] = fake
            try:
                return pickle.loads(data)
            except BaseException:
                raise exc from None
            finally:
                _sys.modules['__main__'] = original
    except BaseException as cause:
        raise NotShareableError('object could not be unpickled') from cause


def _make_function(data):
    import marshal
    code = marshal.loads(data)
    main = _sys.modules.get('__main__')
    globalsns = main.__dict__ if main is not None else {}
    if '__builtins__' not in globalsns:
        globalsns['__builtins__'] = __builtins__
    return _FunctionType(code, globalsns)


def _decode(item):
    kind, payload = item
    if kind == 0:
        return payload
    if kind == 1:
        return tuple(_decode(entry) for entry in payload)
    if kind == 2:
        return _unpickle(payload[0], payload[1])
    if kind == 3:
        return _make_function(payload)
    if kind == 4:
        return _x_view(payload)
    tag, data = payload
    decoder = _decoders.get(tag)
    if decoder is None:
        __import__(_decoder_modules[tag])
        decoder = _decoders[tag]
    return decoder(data)


def _share_namespace(ns):
    items = []
    for key, value in ns.items():
        if not isinstance(key, str):
            raise TypeError('bad argument type for built-in operation')
        items.append((str.__str__(key), _encode(value, False)))
    return tuple(items)


# scripts

def _script(obj):
    import marshal
    if isinstance(obj, _CodeType):
        code = obj
    elif isinstance(obj, _FunctionType):
        code = obj.__code__
    else:
        if isinstance(obj, str):
            source = obj
        elif isinstance(obj, (bytes, bytearray)):
            source = bytes(obj)
        else:
            try:
                source = bytes(memoryview(obj))
            except TypeError:
                raise TypeError(f'unsupported script {obj!r}') from None
        return marshal.dumps(compile(source, '<script>', 'exec'))
    if code.co_freevars:
        raise ValueError('closures not supported')
    if (code.co_argcount or code.co_posonlyargcount or code.co_kwonlyargcount
            or code.co_flags & 0x0c):
        raise ValueError('code with args not supported')
    if code.co_flags & 0x3a0 or _x_returns_value(code):
        raise ValueError('code that returns a value is not a script')
    return marshal.dumps(code)


def _check_dict(value, fname, argname):
    if not isinstance(value, dict):
        raise TypeError(
            f"{fname}() argument '{argname}' must be dict, not {_type_name(value)}")


# running in another interpreter

def _run(value, request):
    reply = _x_run(value, request)
    if reply == 1:
        raise InterpreterNotFoundError(f'unrecognized interpreter ID {value}')
    if reply == 2:
        raise InterpreterError('interpreter already running')
    tag = reply[0]
    if tag == 'notshareable':
        msg, info = reply[1], reply[2]
        cause = _apply(info, Exception) if info is not None else None
        if msg is None:
            msg = info[3] if info is not None else 'object does not support cross-interpreter data'
        raise NotShareableError(msg) from cause
    if tag == 'error':
        exc = InterpreterError(reply[1])
        if reply[2] is not None:
            exc.__context__ = _apply(reply[2], InterpreterError)
        raise exc
    return reply


def _run_script(value, script, shared):
    items = _share_namespace(shared)
    reply = _run(value, ('exec', items, script))
    if reply[0] == 'exc':
        return _excinfo_ns(reply[1])
    return None


def _target(request):
    op = request[0]
    try:
        ns = _sys.modules['__main__'].__dict__
    except BaseException as exc:
        return ('error', 'failed to get __main__ namespace', _excinfo(exc))
    try:
        for key, item in request[1]:
            ns[key] = _decode(item)
    except BaseException as exc:
        return ('error', 'failed to apply namespace to __main__', _excinfo(exc))
    if op == 'attrs':
        return ('ok', None)
    import marshal
    try:
        code = marshal.loads(request[2])
    except BaseException as exc:
        return ('notshareable', None, _excinfo(exc))
    try:
        _builtin_exec(code, ns, ns)
    except BaseException as exc:
        return ('exc', _excinfo(exc))
    return ('ok', None)


def _call_prepare(request):
    # The call itself is made by Rust with no Python frame, as CPython makes it: frame-less
    # builtins (globals(), dir(), eval()) then see __main__.
    decoded = []
    for label, item, default in (('func', request[1], None),
                                 ('args', request[2], ()),
                                 ('kwargs', request[3], {})):
        if item is None:
            decoded.append(default)
            continue
        try:
            decoded.append(_decode(item))
        except NotShareableError as exc:
            return (('notshareable', f'{label} not shareable', _excinfo(exc)),)
        except BaseException as exc:
            return (('notshareable', None, _excinfo(exc)),)
    func, args, kwargs = decoded
    return (None, func, tuple(args), tuple(kwargs), tuple(kwargs.values()))


def _call_finish(result):
    try:
        return ('ok', _encode(result, True))
    except BaseException as exc:
        return ('notshareable', 'object does not support cross-interpreter data',
                _excinfo(exc))


def _call_failed(exc):
    return ('exc', _excinfo(exc))


# the API

def create(config='isolated', *, reqrefs=False):
    cfg = _config_from(config)
    try:
        return _x_create(tuple(cfg), bool(reqrefs))
    except RuntimeError as failure:
        context = InterpreterError(str(failure))
    try:
        raise context
    except InterpreterError:
        raise InterpreterError('interpreter creation failed')


def destroy(id, *, restrict=False):
    value, info = _resolve(id, restrict, 'destroy')
    status = _x_destroy(value)
    if status == 3:
        raise InterpreterError('cannot destroy the current interpreter')
    if status == 2:
        raise InterpreterError('interpreter running')
    if status == 1:
        raise InterpreterNotFoundError(f'unrecognized interpreter ID {value}')


def list_all(*, require_ready=False):
    return _x_list()


def get_current():
    return _x_current()


def get_main():
    return (0, WHENCE_RUNTIME)


def whence(id):
    value = _id_value(id)
    info = _x_lookup(value)
    if info is None:
        raise InterpreterNotFoundError(f'unrecognized interpreter ID {value}')
    return info[0]


def is_running(id, *, restrict=False):
    value, info = _resolve(id, restrict, 'check if running for')
    return info[2]


def get_config(id, *, restrict=False):
    if id is None:
        value = _x_current()[0]
        info = _x_lookup(value)
        if restrict and info[0] != WHENCE_STDLIB:
            raise InterpreterError('cannot get the config of unrecognized current interpreter')
    else:
        value, info = _resolve(id, restrict, 'get the config of')
    config = list(info[1])
    config[6] = 'own' if config[6] == 'own' else 'shared'
    return _namespace(config)


def incref(id, *, implieslink=False, restrict=False):
    value, info = _resolve(id, restrict, 'incref')
    _x_incref(value, bool(implieslink))


def decref(id, *, restrict=False):
    value, info = _resolve(id, restrict, 'decref')
    _x_decref(value)


def set___main___attrs(id, updates, *, restrict=False):
    _check_dict(updates, 'set___main___attrs', 'updates')
    value, info = _resolve(id, restrict, 'update __main__ for')
    if not updates:
        raise ValueError('arg 2 must be a non-empty dict')
    _run(value, ('attrs', _share_namespace(updates)))


def exec(id, code, shared={}, *, restrict=False):
    _check_dict(shared, 'exec', 'shared')
    value, info = _resolve(id, restrict, 'exec code for')
    return _run_script(value, _script(code), shared)


def run_string(id, script, shared={}, *, restrict=False):
    if not isinstance(script, str):
        raise TypeError(
            f"run_string() argument 'script' must be str, not {_type_name(script)}")
    _check_dict(shared, 'run_string', 'shared')
    value, info = _resolve(id, restrict, 'run a string in')
    return _run_script(value, _script(script), shared)


def run_func(id, func, shared={}, *, restrict=False):
    _check_dict(shared, 'run_func', 'shared')
    value, info = _resolve(id, restrict, 'run a function in')
    if isinstance(func, _FunctionType):
        code = func.__code__
    elif isinstance(func, _CodeType):
        code = func
    else:
        raise TypeError(
            f'_interpreters.run_func() argument 2 must be a function, not {_type_name(func)}')
    return _run_script(value, _script(code), shared)


def call(id, callable, args=(), kwargs={}, *, preserve_exc=False, restrict=False):
    if not isinstance(args, tuple):
        raise TypeError(f"call() argument 'args' must be tuple, not {_type_name(args)}")
    _check_dict(kwargs, 'call', 'kwargs')
    value, info = _resolve(id, restrict, 'make a call in')
    if not _is_callable(callable):
        raise TypeError(f'expected a callable, got {callable!r}')
    if isinstance(callable, _FunctionType):
        try:
            func_item = _function_item(callable)
        except Exception as cause:
            original = NotShareableError('only stateless functions are shareable')
            original.__cause__ = cause
            try:
                func_item = _pickle_item(callable)
            except Exception:
                raise original from cause
    else:
        try:
            func_item = _pickle_item(callable)
        except Exception:
            raise NotShareableError(f'expected a function, got {callable!r}') from None
    args_item = _encode(args, True) if args else None
    kwargs_item = _encode(kwargs, True) if kwargs else None
    reply = _run(value, ('call', func_item, args_item, kwargs_item))
    if reply[0] == 'exc':
        return (None, _excinfo_ns(reply[1]))
    return (_decode(reply[1]), None)


_x_set_handler((_target, _call_prepare, _call_finish, _call_failed))
_x_set_glue(globals())
