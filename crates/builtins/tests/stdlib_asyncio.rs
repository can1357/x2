//! `asyncio` end to end: `asyncio.run`, `gather`, tasks, `Queue`, timeouts, a loopback
//! `start_server`/`open_connection` echo, a `types.coroutine` generator, cancellation,
//! `TaskGroup` (and `except*`), events with context variables, async generators, and
//! `unittest.IsolatedAsyncioTestCase` (debug mode: coroutine origin tracking). Expectations
//! recorded with CPython 3.14.6 (`exec` of the program under `<asyncio>`, printing `text`).
//!
//! `asyncio.to_thread` is not covered: x2 has one mutator and `_thread` cannot start threads.
//!
//! Budget: one normally bootstrapped Match interpreter, no GC stress, no driver matrix.

mod support;

use abi::Value;
use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn configured(config: vm::VmConfig) -> Box<vm::Interpreter> {
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}

/// Runs `source` as `__main__` under `filename`; returns its globals.
fn execute(vm: &mut VmThread, source: &str, filename: &str) -> Value {
    let unit = support::compile(vm, source, filename);
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let func = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, func, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    globals
}

/// `globals[name]`, a str.
fn global_text(vm: &mut VmThread, globals: Value, name: &'static str) -> String {
    let key = intern::intern_static(&mut vm.rt, name).expect("key");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let value = dict::getitem(&mut vm.rt, namespace, key).expect("global");
    support::text(value)
}

const PROGRAM: &str = r#"import asyncio, contextvars, io, types, unittest
results = []

async def worker(name, q, out):
    while True:
        item = await q.get()
        if item is None:
            q.task_done()
            return name
        out.append((name, item))
        q.task_done()

async def slow(n):
    await asyncio.sleep(0.01 * n)
    return n * 10

async def handle(reader, writer):
    data = await reader.readline()
    writer.write(data.upper())
    await writer.drain()
    writer.close()
    await writer.wait_closed()

@types.coroutine
def legacy():
    yield from asyncio.sleep(0)
    return "legacy"

var = contextvars.ContextVar("v", default=0)

async def setter(n, ev):
    var.set(n)
    await ev.wait()
    return var.get()

async def agen():
    for i in range(3):
        yield i
        await asyncio.sleep(0)

async def main():
    results.append(await asyncio.gather(slow(2), slow(1), slow(0)))
    t = asyncio.create_task(slow(1))
    results.append((t.done(), await t, t.done()))
    q = asyncio.Queue()
    out = []
    workers = [asyncio.create_task(worker(f"w{i}", q, out)) for i in range(2)]
    for i in range(5):
        await q.put(i)
    for _ in workers:
        await q.put(None)
    await q.join()
    results.append((sorted(await asyncio.gather(*workers)), sorted(x for _, x in out)))
    try:
        await asyncio.wait_for(asyncio.sleep(1), timeout=0.01)
    except TimeoutError:
        results.append("wait_for timeout")
    try:
        async with asyncio.timeout(0.01):
            await asyncio.sleep(1)
    except TimeoutError:
        results.append("timeout block")
    server = await asyncio.start_server(handle, "127.0.0.1", 0)
    port = server.sockets[0].getsockname()[1]
    reader, writer = await asyncio.open_connection("127.0.0.1", port)
    writer.write(b"hello\n")
    await writer.drain()
    results.append(await reader.readline())
    writer.close()
    await writer.wait_closed()
    server.close()
    await server.wait_closed()
    results.append(await legacy())
    results.append(bool(legacy.__code__.co_flags & 0x100))
    t = asyncio.create_task(asyncio.sleep(1))
    await asyncio.sleep(0)
    t.cancel()
    try:
        await t
    except asyncio.CancelledError:
        results.append("cancelled")
    async with asyncio.TaskGroup() as tg:
        a = tg.create_task(slow(1))
        b = tg.create_task(slow(0))
    results.append((a.result(), b.result()))
    ev = asyncio.Event()
    tasks = [asyncio.create_task(setter(i, ev)) for i in range(3)]
    await asyncio.sleep(0)
    ev.set()
    results.append((await asyncio.gather(*tasks), var.get()))
    results.append([x async for x in agen()])
    try:
        async with asyncio.TaskGroup() as tg:
            async def boom():
                raise ValueError("x")
            tg.create_task(boom())
    except* ValueError as eg:
        results.append(("group", [str(e) for e in eg.exceptions]))
    return "done"

results.append(asyncio.run(main()))

class AsyncCase(unittest.IsolatedAsyncioTestCase):
    async def test_sleep(self):
        await asyncio.sleep(0)

    async def test_gather(self):
        self.assertEqual(await asyncio.gather(asyncio.sleep(0, 1), asyncio.sleep(0, 2)), [1, 2])

stream = io.StringIO()
suite = unittest.defaultTestLoader.loadTestsFromTestCase(AsyncCase)
outcome = unittest.TextTestRunner(stream=stream, verbosity=2).run(suite)
results.append((outcome.testsRun, outcome.wasSuccessful()))
text = "\n".join(repr(item) for item in results)
"#;

const TEXT: &str = r"[20, 10, 0]
(False, 10, True)
(['w0', 'w1'], [0, 1, 2, 3, 4])
'wait_for timeout'
'timeout block'
b'HELLO\n'
'legacy'
True
'cancelled'
(10, 0)
([0, 1, 2], 0)
[0, 1, 2]
('group', ['x'])
'done'
(2, True)";

#[test]
fn asyncio_programs_match_cpython() {
    support::deep(|| {
        let mut interp = configured(support::deep_config());
        let vm = interp.main_context_mut();
        let globals = execute(vm, PROGRAM, "<asyncio>");
        assert_eq!(global_text(vm, globals, "text"), TEXT);
    });
}
