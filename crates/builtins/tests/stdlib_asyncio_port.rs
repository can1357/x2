//! The `asyncio` package and submodule ports against their sources (`events`, `base_events`,
//! `runners`, `selector_events`, `unix_events`, `mixins`, `locks`, `queues`, `timeouts`,
//! `taskgroups`, `log`, `constants`, `exceptions`, `base_futures`, `coroutines`, `futures`,
//! `tasks`, and `asyncio` itself).
//!
//! One program records the ported modules' surfaces (every name in namespace order with its
//! kind, the classes with their bases, namespaces, docstrings and coroutine methods,
//! `__all__`), handles (`repr`, ordering, hashing, cancelling, `_ThreadSafeHandle`), a loop's
//! scheduling (`call_soon` order, `call_later`/`call_at` timers, cancelled timers and the
//! cleanup of the heap, `stop`, `run_forever`, `run_until_complete` with results, exceptions
//! and a stopped loop), exception handlers and their contexts, debug mode (source tracebacks
//! and the slow-callback warning), task factories, a subclass overriding `call_soon` and
//! `_run_once`, `AbstractEventLoop`'s abstract methods, the policies, `asyncio.run`,
//! `Runner`, selector registration and the self-pipe (readers, writers, socket coroutines,
//! signal handlers, read pipes, a loopback stream echo), loop subclasses, locks, events,
//! conditions, semaphores, barriers, queues (and a storage subclass), task groups, timeouts,
//! futures, coroutines, tasks (`gather`, `ensure_future`, `create_task`, `isfuture`,
//! `iscoroutine`, `asyncio.__getattr__`), the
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
import asyncio.locks as locks, asyncio.mixins as mixins, asyncio.queues as queues
import asyncio.taskgroups as taskgroups, asyncio.timeouts as timeouts
import asyncio.log as log, asyncio.constants as constants, asyncio.exceptions as exceptions
import asyncio.base_futures as base_futures, asyncio.coroutines as coroutines
import asyncio.futures as futures, asyncio.tasks as tasks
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

for module in (events, base_events, runners, selector_events, unix_events, mixins, locks, queues, timeouts, taskgroups,
               log, constants, exceptions, base_futures, coroutines, futures, tasks, asyncio):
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

# Locks, queues, task groups and timeouts.
async def sync_primitives():
    lock = asyncio.Lock()
    note('lock', repr(lock).split(' at ')[0], lock.locked(), await lock.acquire(), lock.locked(), repr(lock).split(']')[0][-6:])
    order = []
    async def holder(name):
        async with lock:
            order.append(name)
            await asyncio.sleep(0)
    lock.release()
    await asyncio.gather(holder('a'), holder('b'), holder('c'))
    attempt('lock release', lambda: lock.release())
    event = asyncio.Event()
    waiter = asyncio.ensure_future(event.wait())
    await asyncio.sleep(0)
    note('event', event.is_set(), repr(event).split('[')[1], event.set(), await waiter, event.is_set(), event.clear(), event.is_set())
    cond = asyncio.Condition()
    seen = []
    async def consumer():
        async with cond:
            await cond.wait_for(lambda: seen)
            return list(seen)
    task = asyncio.ensure_future(consumer())
    await asyncio.sleep(0)
    attempt('notify unlocked', lambda: cond.notify())
    async with cond:
        seen.append(1)
        cond.notify_all()
    note('condition', await task, cond.locked(), repr(cond).split('[')[1])
    sem = asyncio.Semaphore(2)
    attempt('semaphore negative', lambda: asyncio.Semaphore(-1))
    note('semaphore', sem.locked(), await sem.acquire(), await sem.acquire(), sem.locked(), repr(sem).split('[')[1], sem.release(), sem.locked())
    bounded = asyncio.BoundedSemaphore(1)
    attempt('bounded', lambda: bounded.release())
    barrier = asyncio.Barrier(2)
    note('barrier', sorted(await asyncio.gather(barrier.wait(), barrier.wait())), barrier.n_waiting, barrier.broken)
    note('lock order', order)
    queue = asyncio.Queue(maxsize=2)
    note('queue', str(queue), queue.maxsize, queue.empty(), queue.full(), queue.qsize())
    queue.put_nowait(1)
    await queue.put(2)
    attempt('queue full', lambda: queue.put_nowait(3))
    note('queue items', str(queue), queue.full(), await queue.get(), queue.get_nowait(), queue.empty())
    attempt('queue empty', lambda: queue.get_nowait())
    queue.task_done(); queue.task_done()
    attempt('task_done', lambda: queue.task_done())
    await queue.join()
    getter = asyncio.ensure_future(queue.get())
    await asyncio.sleep(0)
    note('queue waiting', str(queue))
    queue.shutdown()
    try:
        await getter
    except asyncio.QueueShutDown:
        note('shutdown', 'getter raised', str(queue))
    prio = asyncio.PriorityQueue()
    for item in (3, 1, 2):
        prio.put_nowait(item)
    lifo = asyncio.LifoQueue()
    for item in (3, 1, 2):
        lifo.put_nowait(item)
    note('prio lifo', [prio.get_nowait() for _ in range(3)], [lifo.get_nowait() for _ in range(3)],
         asyncio.Queue[int], str(inspect.signature(queues.PriorityQueue._put)).split('=')[0])
    class Storage(asyncio.Queue):
        def _init(self, maxsize):
            self._queue = []
        def _put(self, item):
            self._queue.insert(0, item)
        def _get(self):
            return self._queue.pop(0)
    custom = Storage()
    custom.put_nowait('x'); custom.put_nowait('y')
    note('queue subclass', custom.get_nowait(), custom.qsize())
    async def ok(value):
        await asyncio.sleep(0)
        return value
    async def boom():
        await asyncio.sleep(0)
        raise ValueError('tg')
    async with asyncio.TaskGroup() as group:
        first = group.create_task(ok(1))
        second = group.create_task(ok(2), name='second')
        note('group', repr(group), second.get_name())
    note('group done', first.result(), second.result(), repr(group))
    try:
        async with asyncio.TaskGroup() as group:
            group.create_task(boom())
            group.create_task(asyncio.sleep(1))
    except* ValueError as group_error:
        note('group error', [str(e) for e in group_error.exceptions])
    attempt('group closed', lambda: group.create_task(ok(3)).close())
    fresh = asyncio.TaskGroup()
    fresh.cancel()
    async with fresh:
        pass
    note('group cancel', repr(fresh))
    try:
        async with asyncio.timeout(0.001) as cm:
            await asyncio.sleep(1)
    except TimeoutError:
        note('timeout', cm.expired(), repr(cm))
    async with asyncio.timeout(None) as cm:
        note('timeout none', cm.when(), repr(cm))
    note('timeout sig', str(inspect.signature(asyncio.timeout)), str(inspect.signature(asyncio.timeout_at)))
    bound = asyncio.Lock()
    await bound.acquire()
    bound.release()
    note('bound loop', bound._loop is asyncio.get_running_loop())

    # Tasks, futures, coroutines, gather and ensure_future.
    loop_now = asyncio.get_running_loop()
    note('gather empty', await asyncio.gather())
    f_dup = loop_now.create_future()
    f_dup.set_result(99)
    note('gather dup', await asyncio.gather(f_dup, ok(10), f_dup))
    res_exc = await asyncio.gather(ok(1), boom(), return_exceptions=True)
    note('gather return_exc', res_exc[0], type(res_exc[1]).__name__, str(res_exc[1]))
    try:
        await asyncio.gather(ok(1), boom())
    except ValueError as err:
        note('gather raise', str(err))
    g_cancel = asyncio.gather(asyncio.sleep(10), asyncio.sleep(10), return_exceptions=True)
    await asyncio.sleep(0)
    g_cancel.cancel('stop-gather')
    try:
        await g_cancel
    except asyncio.CancelledError as err:
        note('gather cancelled', type(err).__name__, err.args)
    class CustomAwaitable:
        def __await__(self):
            return ok(42).__await__()
    note('ensure awaitable', await asyncio.ensure_future(CustomAwaitable()))
    attempt('ensure bad', lambda: asyncio.ensure_future(123))
    class DuckFut:
        _asyncio_future_blocking = False
    class NonFut:
        _asyncio_future_blocking = None
    note('isfuture', asyncio.isfuture(f_dup), asyncio.isfuture(DuckFut()), asyncio.isfuture(NonFut()), asyncio.isfuture(1))
    c_probe = ok(1)
    note('iscoroutine', asyncio.iscoroutine(c_probe), asyncio.iscoroutine(1))
    c_probe.close()
    t_named = asyncio.create_task(ok(7), name='ct')
    note('create_task', t_named.get_name(), await t_named)
    note('tasks sigs', str(inspect.signature(asyncio.gather)), str(inspect.signature(asyncio.ensure_future)),
         str(inspect.signature(asyncio.create_task)))
asyncio.run(sync_primitives())

with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    note('pkg getattr', asyncio.AbstractEventLoopPolicy is events._AbstractEventLoopPolicy,
         asyncio.DefaultEventLoopPolicy is unix_events._DefaultEventLoopPolicy,
         [w.category.__name__ for w in caught])
attempt('pkg getattr bad', lambda: getattr(asyncio, 'NoSuchAttrXYZ'))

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
