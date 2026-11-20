
_INT64_MAX = (1 << 63) - 1
_NOT_FOUND = -2
_CLOSED = -3
_INTERP_CLOSED = -4
_EMPTY = -5
_NOT_EMPTY = -6
_CLOSED_WAITING = -10
_SEND = 1
_RECV = -1
_MISSING = object()

_encode = _xi['_encode']
_decode = _xi['_decode']


class ChannelError(RuntimeError):
    pass


class ChannelNotFoundError(ChannelError):
    pass


class ChannelClosedError(ChannelError):
    pass


class ChannelEmptyError(ChannelError):
    pass


class ChannelNotEmptyError(ChannelError):
    pass


_MESSAGES = {
    _NOT_FOUND: (ChannelNotFoundError, 'channel {} not found'),
    _CLOSED: (ChannelClosedError, 'channel {} is closed'),
    _CLOSED_WAITING: (ChannelClosedError, 'channel {} has closed'),
    _INTERP_CLOSED: (ChannelClosedError, 'channel {} is already closed'),
    _EMPTY: (ChannelEmptyError, 'channel {} is empty'),
    _NOT_EMPTY: (ChannelNotEmptyError,
                 'channel {} may not be closed if not empty (try force=True)'),
}


def _raise(code, cid):
    cls, message = _MESSAGES[code]
    raise cls(message.format(cid))


def _index(value):
    try:
        index = type(value).__index__
    except AttributeError:
        raise TypeError(
            f"'{type(value).__name__}' object cannot be interpreted as an integer") from None
    return index(value)


class ChannelID:
    """A channel ID identifies a channel and may be used as an int."""

    __slots__ = ('_cid', '_end', '_resolve', '__weakref__')

    def __new__(cls, *args, **kwargs):
        raise TypeError("cannot create '_interpchannels.ChannelID' instances")

    def __del__(self):
        _c_release_id(self._cid)

    def __repr__(self):
        name = type(self).__name__
        if self._end == _SEND:
            return f'{name}({self._cid}, send=True)'
        if self._end == _RECV:
            return f'{name}({self._cid}, recv=True)'
        return f'{name}({self._cid})'

    def __str__(self):
        return str(self._cid)

    def __int__(self):
        return self._cid

    __index__ = __int__

    def __hash__(self):
        return hash(self._cid)

    def __eq__(self, other):
        if isinstance(other, ChannelID):
            return self._end == other._end and self._cid == other._cid
        if isinstance(other, int):
            return 0 <= other <= _INT64_MAX and self._cid == other
        if hasattr(type(other), '__index__') or hasattr(type(other), '__float__'):
            return self._cid == other
        return NotImplemented

    def __ne__(self, other):
        result = self.__eq__(other)
        return result if result is NotImplemented else not result

    @property
    def end(self):
        """'send', 'recv', or 'both'"""
        if self._end == _SEND:
            return 'send'
        if self._end == _RECV:
            return 'recv'
        return 'both'

    @property
    def send(self):
        """the 'send' end of the channel"""
        return _new_id(type(self), self._cid, _SEND, True, self._resolve)

    @property
    def recv(self):
        """the 'recv' end of the channel"""
        return _new_id(type(self), self._cid, _RECV, True, self._resolve)


ChannelID.__module__ = '_interpchannels'


def _new_id(cls, cid, end, force, resolve):
    obj = object.__new__(cls)
    object.__setattr__(obj, '_cid', cid)
    object.__setattr__(obj, '_end', end)
    object.__setattr__(obj, '_resolve', resolve)
    code = _c_add_id(cid)
    if code and not (force and code == _NOT_FOUND):
        _raise(code, cid)
    return obj


def _convert(arg):
    if isinstance(arg, ChannelID):
        return arg._cid, arg._end
    try:
        index = type(arg).__index__
    except AttributeError:
        raise TypeError(f'channel ID must be an int, got {type(arg).__name__}') from None
    value = index(arg)
    if value > _INT64_MAX or value < -_INT64_MAX - 1:
        raise OverflowError('int too big to convert')
    if value < 0:
        raise ValueError(f'channel ID must be a non-negative int, got {arg!r}')
    return value, 0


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


def _parse_timeout(timeout, blocking):
    if timeout is None:
        return -1 if blocking else None
    if not blocking:
        raise ValueError("can't specify a timeout for a non-blocking call")
    import math
    seconds = float(timeout) if not isinstance(timeout, int) else timeout
    if seconds < 0:
        raise ValueError('timeout value must be a non-negative number')
    nanos = math.ceil(seconds * 1_000_000_000)
    if nanos > _INT64_MAX:
        raise OverflowError('timeout value is too large')
    return nanos


def create(unboundop=-1, fallback=-1):
    unbound = _resolve_unbound(_index(unboundop), 3)
    fb = _resolve_fallback(_index(fallback), 1)
    cid = _c_create(unbound, fb)
    return _new_id(ChannelID, cid, 0, False, False)


def destroy(cid):
    cid, _ = _convert(cid)
    code = _c_destroy(cid)
    if code:
        _raise(code, cid)


def list_all():
    return [(_new_id(ChannelID, cid, 0, False, False), unboundop, fallback)
            for cid, unboundop, fallback in _c_list()]


def list_interpreters(cid, *, send):
    cid, _ = _convert(cid)
    import _interpreters
    ids = []
    for interp, _ in _interpreters.list_all():
        found = _c_associated(cid, interp, bool(send))
        if type(found) is int:
            _raise(found, cid)
        if found:
            ids.append(interp)
    return ids


def _send(cid, obj, unboundop, fallback, blocking, timeout):
    cid, _ = _convert(cid)
    unboundop = _index(unboundop)
    fallback = _index(fallback)
    timeout = _parse_timeout(timeout, blocking)
    defaults = (-1, -1)
    if unboundop < 0 or fallback < 0:
        found = _c_lookup(cid, False)
        if type(found) is int:
            _raise(found, cid)
        defaults = found
    op = _resolve_unbound(unboundop, defaults[0])
    fb = _resolve_fallback(fallback, defaults[1])
    found = _c_lookup(cid, True)
    if type(found) is int:
        _raise(found, cid)
    item = _encode(obj, fb == 1)
    code = _c_send(cid, item, op, timeout)
    if code:
        _raise(code, cid)


def send(cid, obj, unboundop=-1, fallback=-1, *, blocking=True, timeout=None):
    _send(cid, obj, unboundop, fallback, blocking, timeout)


def send_buffer(cid, obj, unboundop=-1, fallback=-1, *, blocking=True, timeout=None):
    _send(cid, memoryview(obj), unboundop, fallback, blocking, timeout)


def recv(cid, default=_MISSING):
    cid, _ = _convert(cid)
    reply = _c_recv(cid)
    if type(reply) is int:
        if reply == _EMPTY and default is not _MISSING:
            return (default, None)
        _raise(reply, cid)
    item, unboundop, token = reply
    if item is None:
        if token is not None:
            _c_received(token, False)
        return (None, unboundop)
    try:
        obj = _decode(item)
    except BaseException:
        if token is not None:
            _c_received(token, False)
        raise
    if token is not None:
        _c_received(token, True)
    return (obj, None)


def close(cid, *, send=False, recv=False, force=False):
    cid, _ = _convert(cid)
    code = _c_close(cid, int(bool(send)) - int(bool(recv)), bool(force))
    if code:
        _raise(code, cid)


def release(cid, *, send=False, recv=False, force=False):
    cid, _ = _convert(cid)
    send = bool(send)
    recv = bool(recv)
    if not send and not recv:
        send = recv = True
    code = _c_release(cid, send, recv)
    if code:
        _raise(code, cid)


def get_count(cid):
    cid, _ = _convert(cid)
    count = _c_count(cid)
    if count < 0:
        _raise(count, cid)
    return count


def get_info(cid):
    cid, _ = _convert(cid)
    info = _c_info(cid)
    if type(info) is int:
        _raise(info, cid)
    return info


def get_channel_defaults(cid):
    cid, _ = _convert(cid)
    found = _c_lookup(cid, False)
    if type(found) is int:
        _raise(found, cid)
    return found


def _channel_id(id, *, send=None, recv=None, force=False, _resolve=False):
    cid, end = _convert(id)
    send = -1 if send is None else int(bool(send))
    recv = -1 if recv is None else int(bool(recv))
    if send == 0 and recv == 0:
        raise ValueError("'send' and 'recv' cannot both be False")
    if send == 1:
        end = _SEND if recv in (0, -1) else 0
    elif recv == 1:
        end = _RECV
    return _new_id(ChannelID, cid, end, bool(force), bool(_resolve))


_end_types = {}


def _ensure_highlevel():
    try:
        import concurrent.interpreters._channels
    except ImportError:
        import test.support.channels


def _end_type(end):
    cls = _end_types.get(end)
    if cls is None:
        _ensure_highlevel()
        cls = _end_types[end]
    return cls


def _encode_id(cidobj):
    if not isinstance(cidobj, ChannelID):
        cls = type(cidobj)
        name = cls.__qualname__ if cls.__module__ == 'builtins' else (
            f'{cls.__module__}.{cls.__qualname__}')
        raise TypeError(
            f"'_id' attribute must be an _interpchannels.ChannelID object, not {name}")
    return (cidobj._cid, cidobj._end, cidobj._resolve)


def _decode_id(payload):
    cid, end, resolve = payload
    cidobj = _new_id(ChannelID, cid, end, False, False)
    if not end or not resolve:
        return cidobj
    try:
        return _end_type(end)(cidobj)
    except Exception:
        return cidobj


def _encode_end(obj):
    return _encode_id(obj._id)


def _decode_end(payload):
    cid, end, resolve = payload
    cidobj = _new_id(ChannelID, cid, end, False, False)
    return _end_type(end)(cidobj)


def _register_end_types(send, recv):
    if not isinstance(send, type):
        raise TypeError("expected a type for 'send'")
    if not isinstance(recv, type):
        raise TypeError("expected a type for 'recv'")
    for old in (_end_types.get(_SEND), _end_types.get(_RECV)):
        if old is not None:
            _xi['_registered'].pop(old, None)
    _end_types[_SEND] = send
    _end_types[_RECV] = recv
    _xi['_registered'][send] = ('channelend', _encode_end)
    _xi['_registered'][recv] = ('channelend', _encode_end)


_xi['_registered'][ChannelID] = ('channelid', _encode_id)
_xi['_decoders']['channelid'] = _decode_id
_xi['_decoders']['channelend'] = _decode_end
