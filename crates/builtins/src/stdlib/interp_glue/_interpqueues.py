
_INT64_MAX = (1 << 63) - 1
_NOT_FOUND = -14
_EMPTY = -21
_FULL = -22
_NEVER_BOUND = -23

_encode = _xi['_encode']
_decode = _xi['_decode']


class QueueError(RuntimeError):
    """Indicates that a queue-related error happened."""


class QueueNotFoundError(QueueError):
    pass


QueueError.__module__ = 'concurrent.interpreters'
QueueNotFoundError.__module__ = 'concurrent.interpreters'

_state = {'queuetype': None, 'empty': None, 'full': None}


def _index(value):
    try:
        index = type(value).__index__
    except AttributeError:
        raise TypeError(
            f"'{type(value).__name__}' object cannot be interpreted as an integer") from None
    return index(value)


def _qid(arg):
    try:
        index = type(arg).__index__
    except AttributeError:
        raise TypeError(f'queue ID must be an int, got {type(arg).__name__}') from None
    value = index(arg)
    if value > _INT64_MAX:
        raise OverflowError(f'max queue ID is {_INT64_MAX}, got {arg!r}')
    if value < 0:
        raise ValueError(f'queue ID must be a non-negative int, got {arg!r}')
    return value


def _ensure_highlevel():
    import concurrent.interpreters._queues


def _raise(code, qid):
    if code == _NOT_FOUND:
        raise QueueNotFoundError(f'queue {qid} not found')
    if code == _EMPTY:
        if _state['empty'] is None:
            _ensure_highlevel()
        cls = _state['empty']
        raise cls(f'queue {qid} is empty')
    if code == _FULL:
        if _state['full'] is None:
            _ensure_highlevel()
        cls = _state['full']
        raise cls(f'queue {qid} is full')
    if code == _NEVER_BOUND:
        raise QueueError(f'queue {qid} never bound')
    raise ValueError(f'unsupported error code {code}')


def _resolve_unbound(arg, default):
    if arg < 0:
        return default
    if arg in (1, 2, 3):
        return arg
    raise ValueError(f'unsupported unboundop {arg}')


def _resolve_fallback(arg, default):
    if arg < 0:
        return default
    if arg in (0, 1):
        return arg
    raise ValueError(f'unsupported fallback {arg}')


def _info(qid):
    info = _q_info(qid)
    if info is None:
        _raise(_NOT_FOUND, qid)
    return info


def create(maxsize, unboundop=-1, fallback=-1):
    maxsize = _index(maxsize)
    unbound = _resolve_unbound(_index(unboundop), 3)
    fb = _resolve_fallback(_index(fallback), 1)
    return _q_create(maxsize, unbound, fb)


def destroy(qid):
    qid = _qid(qid)
    code = _q_destroy(qid)
    if code:
        _raise(code, qid)


def list_all():
    return _q_list()


def put(qid, obj, unboundop=-1, fallback=-1):
    qid = _qid(qid)
    unboundop = _index(unboundop)
    fallback = _index(fallback)
    defaults = (-1, -1)
    if unboundop < 0 or fallback < 0:
        info = _info(qid)
        defaults = (info[2], info[3])
    op = _resolve_unbound(unboundop, defaults[0])
    fb = _resolve_fallback(fallback, defaults[1])
    _info(qid)
    item = _encode(obj, fb == 1)
    code = _q_put(qid, item, op)
    if code:
        _raise(code, qid)


def get(qid):
    qid = _qid(qid)
    reply = _q_get(qid)
    if type(reply) is int:
        _raise(reply, qid)
    item, op = reply
    if item is None:
        return (None, op)
    return (_decode(item), None)


def bind(qid):
    qid = _qid(qid)
    code = _q_bind(qid)
    if code:
        _raise(code, qid)


def release(qid):
    qid = _qid(qid)
    code = _q_release(qid)
    if code:
        _raise(code, qid)


def get_maxsize(qid):
    return _info(_qid(qid))[0]


def get_queue_defaults(qid):
    info = _info(_qid(qid))
    return (info[2], info[3])


def is_full(qid):
    maxsize, count, _, _ = _info(_qid(qid))
    return maxsize > 0 and count == maxsize


def get_count(qid):
    return _info(_qid(qid))[1]


def _encode_queue(queue):
    qid = _qid(queue._id)
    code = _q_bind(qid)
    if code:
        _raise(code, qid)
    return qid


def _decode_queue(qid):
    cls = _state['queuetype']
    if cls is None:
        _ensure_highlevel()
        cls = _state['queuetype']
    try:
        return cls(qid)
    finally:
        _q_release(qid)


def _register_heap_types(queuetype, emptyerror, fullerror):
    if not isinstance(queuetype, type):
        raise TypeError(
            "_register_heap_types() argument 'queuetype' must be type, "
            f"not {type(queuetype).__name__}")
    if not (isinstance(emptyerror, type) and issubclass(emptyerror, BaseException)):
        raise TypeError("expected an exception type for 'emptyerror'")
    if not (isinstance(fullerror, type) and issubclass(fullerror, BaseException)):
        raise TypeError("expected an exception type for 'fullerror'")
    old = _state['queuetype']
    if old is not None:
        _xi['_registered'].pop(old, None)
    _xi['_registered'][queuetype] = ('queue', _encode_queue)
    _state['queuetype'] = queuetype
    _state['empty'] = emptyerror
    _state['full'] = fullerror


_xi['_decoders']['queue'] = _decode_queue
