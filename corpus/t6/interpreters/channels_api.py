# tier: 6
# features: py315, interpreters
# expect: stdout
import _interpchannels as C


def attempt(label, func, *args, **kwargs):
    try:
        result = func(*args, **kwargs)
    except Exception as exc:
        print(label, '->', type(exc).__module__, type(exc).__name__, exc)
    else:
        print(label, '=>', result)


for cls in (C.ChannelError, C.ChannelNotFoundError, C.ChannelClosedError,
            C.ChannelEmptyError, C.ChannelNotEmptyError):
    print(cls.__module__, cls.__name__, [b.__name__ for b in cls.__mro__[1:3]])
cid = C.create(3)
print(type(cid).__name__, repr(cid), str(cid), int(cid), cid == int(cid), cid.end)
print(repr(cid.send), repr(cid.recv), cid.send.end, cid.recv == cid, hash(cid) == hash(int(cid)))
print(C.get_channel_defaults(cid), C.get_count(cid))
print(C.get_info(cid))
C.send(cid, (1, 'a', b'b'), blocking=False)
C.send(cid, [1, {2: 3}], blocking=False)
print(C.get_count(cid), C.list_interpreters(cid, send=True), C.list_interpreters(cid, send=False))
print(C.recv(cid), C.recv(cid))
attempt('recv empty', C.recv, cid)
print(C.recv(cid, 'dflt'))
info = C.get_info(cid)
print(info.open, info.count, info.send_associated, info.recv_associated, info.num_interp_both)
attempt('timeout nonblocking', C.send, cid, 1, blocking=False, timeout=1)
attempt('timeout negative', C.send, cid, 1, timeout=-1)
attempt('send times out', C.send, cid, 1, timeout=0.01)
print(C.get_count(cid))
attempt('bad id', C.get_count, -1)
attempt('str id', C.get_count, 'x')
attempt('unknown', C.get_count, 10 ** 6)
attempt('bad unboundop', C.create, 9)
C.release(cid, send=True)
attempt('send after release', C.send, cid, 1, blocking=False)
print(C.get_info(cid).send_released)
C.close(cid)
attempt('closed count', C.get_count, cid)
print(C.get_info(cid).closed)
attempt('close twice', C.close, cid)
other = C.create(3)
C.send(other, 1, blocking=False)
attempt('close not empty', C.close, other)
C.close(other, send=True)
attempt('send closing', C.send, other, 2, blocking=False)
print(C.get_info(other).closing, C.recv(other))
attempt('after drain', C.recv, other)
attempt('channel_id both false', C._channel_id, 5, send=False, recv=False)
print(repr(C._channel_id(int(other), send=True, force=True)))
