//! The `asyncio.events`, `asyncio.base_events`, `asyncio.runners`, `asyncio.selector_events`
//! and `asyncio.unix_events` ports against their sources.
//!
//! One program records the five modules' surfaces (every name in namespace order with its
//! kind, the classes with their bases, namespaces, docstrings and coroutine methods,
//! `__all__`), handles (`repr`, ordering, hashing, cancelling, `_ThreadSafeHandle`), a loop's
//! scheduling (`call_soon` order, `call_later`/`call_at` timers, cancelled timers and the
//! cleanup of the heap, `stop`, `run_forever`, `run_until_complete` with results, exceptions
//! and a stopped loop), exception handlers and their contexts, debug mode (source tracebacks
//! and the slow-callback warning), task factories, a subclass overriding `call_soon` and
//! `_run_once`, `AbstractEventLoop`'s abstract methods, the policies, `asyncio.run`,
//! `Runner`, selector registration and the self-pipe (readers, writers, socket coroutines,
//! signal handlers, read pipes, a loopback stream echo), loop subclasses, the
//! async-generator hooks with `shutdown_asyncgens`, and a fresh `asyncio`
//! imported next to the cached one. It runs once with the ports and once with
//! `-X native_stdlib=off`; the records must be equal.
//!
//! Budget: two Match interpreters, normal GC; timers of a few milliseconds.

mod support;
#[path = "support/port_report.rs"]
mod port_report;

const REPORT: &str = r#"
import builtins, sys, inspect, logging, warnings
import asyncio
import asyncio.events as events, asyncio.base_events as base_events, asyncio.runners as runners
import asyncio.selector_events as selector_events, asyncio.unix_events as unix_events
import os, signal, socket

out = []
def note(*parts):
    out.append(' | '.join(str(p) for p in parts))

def attempt(label, function):
    try:
        note(label, 'ok', repr(function()))
    except BaseException as error:
        note(label, 'raised', type(error).__name__, str(error))

def describe(value):
    if inspect.iscoroutinefunction(value):
        return 'coroutine function ' + value.__qualname__
    if callable(value) and not isinstance(value, type) and hasattr(value, '__qualname__'):
        return 'callable ' + value.__qualname__
    if isinstance(value, (int, str, float, type(None))):
        return type(value).__name__ + ' ' + repr(value)
    if isinstance(value, tuple):
        return 'tuple ' + repr(value)
    return type(value).__name__

def surface(module):
    note('doc', module.__name__, repr(module.__doc__))
    note('all', module.__name__, getattr(module, '__all__', None))
    for name, value in list(vars(module).items()):
        if name.startswith('__') and name.endswith('__') and name != '__all__':
            continue
        note('name', module.__name__, name, describe(value))
        if isinstance(value, type) and value.__module__ == module.__name__:
            members = []
            for key, member in vars(value).items():
                if isinstance(member, (staticmethod, classmethod)):
                    member = member.__func__
                members.append((key, describe(member)))
            note('class', name, value.__qualname__, type(value).__name__,
                 [base.__qualname__ for base in value.__mro__], members, repr(value.__doc__),
                 getattr(value, '__firstlineno__', None), getattr(value, '__static_attributes__', None),
                 getattr(value, '__slots__', None))

for module in (events, base_events, runners, selector_events, unix_events):
    surface(module)
note('package', asyncio.BaseEventLoop is base_events.BaseEventLoop, asyncio.Handle is events.Handle,
     asyncio.run is runners.run, asyncio.get_event_loop is events.get_event_loop,
     events._get_running_loop is sys.modules['_asyncio']._get_running_loop)
probe = asyncio.new_event_loop()
note('signatures', str(inspect.signature(probe.call_later)), str(inspect.signature(probe.create_task)),
     str(inspect.signature(events.Handle(print, (), probe).__init__)), str(inspect.signature(runners.run)))
probe.close()

# Handles.
loop = asyncio.new_event_loop()
def callback(*args):
    return args
handle = events.Handle(callback, (1, 2), loop)
note('handle', repr(handle).split(' at ')[0], handle.cancelled(), handle._args, handle.get_context() is not None)
handle.cancel()
note('handle cancelled', repr(handle), handle.cancelled(), handle._callback, handle._args)
early = events.TimerHandle(10.0, callback, (), loop)
late = events.TimerHandle(20.0, callback, (), loop)
same = events.TimerHandle(10.0, callback, (), loop)
note('timers', early < late, late > early, early <= same, early >= same, early == same, early != late,
     hash(early) == hash(10.0), early.when(), repr(early).split(' at ')[0],
     early.__eq__(1), early.__lt__(1), sorted([late, early]) == [early, late])
attempt('timer compare', lambda: early < 1)
safe = events._ThreadSafeHandle(callback, (3,), loop)
note('threadsafe', type(safe._lock).__name__, safe.cancelled(), safe.cancel(), safe.cancelled())
attempt('handle slots', lambda: setattr(handle, 'other', 1))

# Scheduling.
order = []
loop.call_soon(order.append, 'soon1')
timer = loop.call_later(0.002, order.append, 'later')
loop.call_soon(order.append, 'soon2')
cancelled = loop.call_later(0.001, order.append, 'never')
cancelled.cancel()
loop.call_at(loop.time() + 0.004, order.append, 'at')
loop.call_later(0.006, loop.stop)
loop.run_forever()
note('order', order, timer.cancelled(), loop._timer_cancelled_count, len(loop._scheduled), len(loop._ready))
many = [loop.call_later(10, callback) for _ in range(150)]
for handle in many[:120]:
    handle.cancel()
note('cancelled count', loop._timer_cancelled_count)
loop.call_soon(loop.stop)
loop.run_forever()
note('purged', loop._timer_cancelled_count, len(loop._scheduled))
for handle in many:
    handle.cancel()

async def double(x):
    await asyncio.sleep(0)
    return x * 2
async def fail():
    await asyncio.sleep(0)
    raise ValueError('boom')
note('until complete', loop.run_until_complete(double(21)))
attempt('until complete raises', lambda: loop.run_until_complete(fail()))
future = loop.create_future()
loop.call_soon(loop.stop)
attempt('stopped early', lambda: loop.run_until_complete(future))
attempt('call_later None', lambda: loop.call_later(None, callback))
attempt('call_at None', lambda: loop.call_at(None, callback))
attempt('task factory', lambda: loop.set_task_factory(1))
note('repr', repr(loop).split(' ')[0], loop.is_running(), loop.is_closed(), loop.get_debug())

# Exception handlers.
contexts = []
def handler(l, context):
    contexts.append((l is loop, sorted(context), context['message'], type(context.get('exception')).__name__))
loop.set_exception_handler(handler)
loop.call_soon(lambda: 1 / 0)
loop.call_soon(loop.stop)
loop.run_forever()
loop.call_exception_handler({'message': 'custom'})
note('handler', contexts, loop.get_exception_handler() is handler)
attempt('bad handler', lambda: loop.set_exception_handler(1))
loop.set_exception_handler(None)
records = []
class Collect(logging.Handler):
    def emit(self, record):
        records.append((record.levelname, record.getMessage().splitlines()[0], record.exc_info is not None))
logger = logging.getLogger('asyncio')
collector = Collect()
logger.addHandler(collector)
logger.propagate = False
loop.call_soon(lambda: [][1])
loop.call_soon(loop.stop)
loop.run_forever()

# Debug mode: source tracebacks and slow callbacks.
import time as _time
loop.set_debug(True)
loop.slow_callback_duration = 0.001
traced = loop.call_soon(callback)
note('debug traceback', traced._source_traceback[-1].name, traced._source_traceback[-1].line)
loop.call_soon(_time.sleep, 0.005)
loop.call_soon(loop.stop)
loop.run_forever()
loop.set_debug(False)
# Slow-callback warnings for the callbacks fast enough everywhere depend on the machine.
note('records', [(level, message.split(' took ')[0].split(' at ')[0]) for level, message, info in records
                 if level == 'ERROR' or 'sleep(' in message])

# Task factories.
def factory(l, coro, **kwargs):
    note('factory', l is loop, sorted(kwargs))
    return asyncio.Task(coro, loop=l, **kwargs)
loop.set_task_factory(factory)
note('factory result', loop.run_until_complete(double(4)), loop.get_task_factory() is factory)
task = loop.create_task(double(1), name='named')
note('named', task.get_name(), loop.run_until_complete(task))
loop.set_task_factory(None)
loop.close()
attempt('closed', lambda: loop.call_soon(callback))
note('closed', loop.is_closed(), loop.close())

# A subclass overriding the core.
class Loop(asyncio.SelectorEventLoop):
    calls = 0
    def call_soon(self, callback, *args, context=None):
        Loop.calls += 1
        return super().call_soon(callback, *args, context=context)
    def _run_once(self):
        Loop.calls += 100
        super()._run_once()
custom = Loop()
note('subclass', custom.run_until_complete(double(3)), Loop.calls > 100, isinstance(custom, asyncio.AbstractEventLoop))
custom.close()
class Abstract(asyncio.AbstractEventLoop):
    pass
abstract = Abstract()
attempt('abstract run', lambda: abstract.run_forever())
attempt('abstract call_soon', lambda: abstract.call_soon(callback))
note('abstract coroutine', inspect.iscoroutinefunction(abstract.getaddrinfo), inspect.iscoroutine(abstract.shutdown_asyncgens().close()))

# Selector registration, the self-pipe, sockets, signals and pipes.
sel = asyncio.new_event_loop()
note('selector loop', type(sel).__name__, type(sel).__mro__[1].__name__, sel._internal_fds, type(sel._selector).__name__,
     len(sel._selector.get_map()), type(sel._transports).__name__)
left, right = socket.socketpair()
left.setblocking(False)
right.setblocking(False)
got = []
def on_read():
    got.append(left.recv(100))
    sel.remove_reader(left)
    sel.stop()
sel.add_reader(left, on_read)
right.send(b'ping')
sel.run_forever()
writes = []
sel.add_writer(right.fileno(), lambda: (writes.append('w'), sel.remove_writer(right.fileno()), sel.stop()))
sel.run_forever()
note('io', got, writes, sel.remove_reader(left), sel.remove_writer(right), len(sel._selector.get_map()))
class NoFd:
    def __repr__(self):
        return '<no fd>'
attempt('bad fd', lambda: sel.add_reader(NoFd(), callback))
async def socks():
    await sel.sock_sendall(right, b'data')
    return await sel.sock_recv(left, 10)
note('sock', sel.run_until_complete(socks()))
fired = []
sel.add_signal_handler(signal.SIGUSR1, lambda: (fired.append('usr1'), sel.stop()))
attempt('bad signal', lambda: sel.add_signal_handler(1000, callback))
attempt('signal type', lambda: sel.add_signal_handler('x', callback))
os.kill(os.getpid(), signal.SIGUSR1)
sel.run_forever()
note('signal', fired, sel.remove_signal_handler(signal.SIGUSR1), sel.remove_signal_handler(signal.SIGUSR1), list(sel._signal_handlers))
rfd, wfd = os.pipe()
class Reader(asyncio.Protocol):
    def data_received(self, data):
        got.append(data)
        sel.stop()
transport, protocol = sel.run_until_complete(sel.connect_read_pipe(Reader, os.fdopen(rfd, 'rb', 0)))
os.write(wfd, b'piped')
sel.run_forever()
note('pipe', got[-1], type(transport).__name__, transport.is_reading())
transport.close()
os.close(wfd)
async def echo_round():
    async def handle(reader, writer):
        writer.write(await reader.read(100))
        await writer.drain()
        writer.close()
    server = await asyncio.start_server(handle, '127.0.0.1', 0)
    port = server.sockets[0].getsockname()[1]
    reader, writer = await asyncio.open_connection('127.0.0.1', port)
    writer.write(b'echo')
    await writer.drain()
    data = await reader.read(100)
    writer.close()
    await writer.wait_closed()
    server.close()
    await server.wait_closed()
    return data, type(writer.transport).__name__
note('streams', sel.run_until_complete(echo_round()))
left.close()
right.close()
sel.close()
note('closed selector', sel._selector, sel._ssock, sel._csock, sel._internal_fds, sel.is_closed())
class Sub(asyncio.SelectorEventLoop):
    def _process_events(self, event_list):
        Sub.seen = getattr(Sub, 'seen', 0) + 1
        super()._process_events(event_list)
sub = Sub()
note('sub', sub.run_until_complete(double(2)), Sub.seen > 0, isinstance(sub, unix_events._UnixSelectorEventLoop))
sub.close()
note('aliases', asyncio.SelectorEventLoop is unix_events._UnixSelectorEventLoop, asyncio.EventLoop is asyncio.SelectorEventLoop,
     unix_events._DefaultEventLoopPolicy._loop_factory is unix_events._UnixSelectorEventLoop)

# Policies.
policy = events._get_event_loop_policy()
note('policy', type(policy).__name__, type(policy._local).__qualname__, policy._loop_factory.__name__)
attempt('policy set bad', lambda: policy.set_event_loop(1))
attempt('no loop', lambda: policy.get_event_loop())
attempt('set policy bad', lambda: events._set_event_loop_policy(1))
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    note('deprecated policy', type(asyncio.get_event_loop_policy()).__name__, [str(w.category.__name__) for w in caught],
         [w.filename == __file__ for w in caught] if '__file__' in globals() else None)
fresh = asyncio.new_event_loop()
asyncio.set_event_loop(fresh)
note('get_event_loop', asyncio.get_event_loop() is fresh)
asyncio.set_event_loop(None)
fresh.close()
note('py running loop', events._py__get_running_loop(), events._py_get_event_loop.__name__)
attempt('py get_running_loop', lambda: events._py_get_running_loop())

# asyncio.run and Runner.
note('run', asyncio.run(double(5)), asyncio.run(double(6), debug=True))
with asyncio.Runner() as runner:
    note('runner', runner.run(double(7)), type(runner.get_loop()).__name__)
attempt('runner closed', lambda: runner.run(double(1)))
class Awaitable:
    def __await__(self):
        return double(8).__await__()
note('runner awaitable', asyncio.run(Awaitable()))
attempt('run bad', lambda: asyncio.run(1))
async def nested():
    return asyncio.run(double(1))
attempt('run nested', lambda: asyncio.run(nested()))

# Async-generator hooks.
async def agen():
    try:
        yield 1
        yield 2
    finally:
        note('agen closed')
async def first():
    gens = [agen() for _ in range(3)]
    for gen in gens:
        await gen.__anext__()
    note('tracked', len(asyncio.get_running_loop()._asyncgens))
    return gens
kept = asyncio.run(first())
note('after run', len(kept))

# A fresh asyncio next to the cached one.
saved = {name: module for name, module in sys.modules.items() if name == 'asyncio' or name.startswith('asyncio.')}
for name in saved:
    del sys.modules[name]
try:
    import asyncio as fresh_asyncio
    note('fresh', fresh_asyncio is not saved['asyncio'], fresh_asyncio.BaseEventLoop is not saved['asyncio'].BaseEventLoop,
         fresh_asyncio.run(double(9)))
    fresh_loop = fresh_asyncio.new_event_loop()
    fresh_loop.call_soon(fresh_loop.stop)
    fresh_loop.run_forever()
    note('fresh loop', type(fresh_loop).__module__, fresh_loop.is_closed())
    fresh_loop.close()
finally:
    for name in [name for name in sys.modules if name == 'asyncio' or name.startswith('asyncio.')]:
        del sys.modules[name]
    sys.modules.update(saved)
note('restored', asyncio.run(double(10)))
logger.removeHandler(collector)
builtins.PORT_REPORT = out
"#;

#[test]
fn the_ports_report_what_the_sources_report() {
    port_report::assert_ports_match_sources(REPORT);
}
