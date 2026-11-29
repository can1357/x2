# RUN: --jit=off --baseline=off --driver=threaded %s
import _x2, io, sys, js_method_fusion as js

r = js.makeReader()
for i in range(32):
    assert js.read(r, 3) == 25
    assert js.tail('abcd', 1) == 'bc'
    assert js.repeat('x', 2) == 'xx'

def listing(fn, adaptive):
    stream = io.StringIO()
    _x2.dis(fn, file=stream, adaptive=adaptive)
    return stream.getvalue()

assert 'JS_LOAD_METHOD_CACHED' in listing(js.read, True)
assert 'CALL_METHOD_PY_EXACT' in listing(js.read, True)
assert 'CALL_METHOD_NATIVE' in listing(js.tail, True)
def instructions(fn):
    rows = [line.split() for line in listing(fn, False).splitlines()]
    return [(int(row[0]) * 2, row[2]) for row in rows if len(row) >= 3 and row[0].isdigit()]

# A native raise after successful lookup/staging belongs to the *call* in the caller,
# also when no observer was installed to force single-stepping.
assert 'CALL_METHOD_NATIVE' in listing(js.repeat, True)
try:
    js.repeat('x', -1)
except BaseException as exc:
    tb = exc.__traceback__
    while tb is not None and tb.tb_frame.f_code is not js.repeat.__code__:
        tb = tb.tb_next
    assert tb is not None and (tb.tb_lasti, 'CALL_METHOD') in instructions(js.repeat)
else:
    raise AssertionError('negative repeat count')

ops = instructions(js.read)
load = next(i for i, (_, op) in enumerate(ops) if op == 'JS_LOAD_METHOD')
call = next(i for i, (_, op) in enumerate(ops) if op == 'CALL_METHOD')
boundaries = ops[load:call + 1]
assert [op for _, op in boundaries[1:-1]] == ['MOVE', 'LOAD_SMALLINT'], boundaries
seen = []
m = sys.monitoring
m.use_tool_id(3, 'method-args')
def watch(code, offset):
    seen.append(offset)
    if offset == boundaries[1][0]:
        js.replace(r)
m.register_callback(3, m.events.INSTRUCTION, watch)
m.set_local_events(3, js.read.__code__, m.events.INSTRUCTION)
try:
    assert js.read(r, 3) == 25  # The hook replaced the method, but after lookup.
finally:
    m.set_local_events(3, js.read.__code__, 0)
    m.free_tool_id(3)
assert all(pc in seen for pc, _ in boundaries), (seen, boundaries)
assert js.read(r, 3) == 99
