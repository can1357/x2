//! The `multiprocessing` ports (roadmap 3.16–3.17, ADR 0217) against their upstream source:
//! each script runs once with the ports and once with `-X native_stdlib=off`, and the two
//! outputs must match byte for byte; probes check what the ports leave unimported.

mod support;

use std::process::Command;

/// Runs `script` with `args` before it; returns stdout of a successful run.
fn run(script: &str, args: &[&str]) -> String {
    let directory = std::env::temp_dir().join(format!("x2-multiprocessing-port-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("scratch directory");
    let path = directory.join(format!("script-{:x}.py", fnv(script)));
    std::fs::write(&path, script).expect("write script");
    let output = Command::new(support::x2())
        .args(args)
        .arg(&path)
        .env_remove("X2_NATIVE_STDLIB")
        .env_remove("X2_STDLIB")
        .env_remove("X2_MP_START_METHOD")
        .env_remove("PYTHONPATH")
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?}: {stderr}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A file name for the script (FNV-1a), so the two runs share the same source file.
fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// `multiprocessing.pool`: the namespace, the Rust `ExceptionWithTraceback` (surface, the
/// traceback text, pickling as `rebuild_exc`, a subclass's own `__reduce__`), and a forked
/// pool's results and the error a failing task sends back; and importing the pool loads
/// `traceback` only with the source.
#[test]
fn pool_behaves_as_the_source_without_importing_traceback() {
    let script = r#"
import pickle, sys
import multiprocessing.pool as mpp
print([k for k in vars(mpp) if (not k.startswith('__') or k == '__all__') and k != 'traceback'])
E = mpp.ExceptionWithTraceback
print(E.__module__, E.__qualname__, E.__firstlineno__, E.__static_attributes__, E.__doc__)
print([k for k in vars(E) if k not in ('__dict__', '__weakref__')])
def boom(x):
    if x == 3:
        raise ValueError(f'bad {x}')
    return x * x
def pair(a, b):
    return a - b
try:
    raise KeyError('k')
except KeyError as caught:
    wrapped = E(caught, caught.__traceback__)
print(type(wrapped.exc).__name__, wrapped.tb.startswith('\n"""\nTraceback'), wrapped.tb.endswith('"""'))
back = pickle.loads(pickle.dumps(wrapped))
print(type(back).__name__, back, type(back.__cause__).__name__, back.__cause__.tb == wrapped.tb)
class Sub(E):
    def __reduce__(self):
        return (str, ('sub',))
print(pickle.loads(pickle.dumps(Sub(ValueError(), None))))
plain = E(ValueError('none'), None)
print(repr(plain.tb))
if __name__ == '__main__':
    ctx = __import__('multiprocessing').get_context('fork')
    with ctx.Pool(2) as pool:
        print(pool.map(boom, [1, 2]), pool.starmap(pair, [(5, 1), (2, 9)], chunksize=1))
        print(pool.apply_async(boom, (4,)).get(), list(pool.imap(boom, range(3))), sorted(pool.imap_unordered(boom, range(3))))
        try:
            pool.map(boom, range(5))
        except ValueError as e:
            text = e.__cause__.tb
            print('ValueError', e, type(e.__cause__).__name__, 'raise ValueError' in text, text.count('Traceback'))
        r = pool.map_async(boom, [3])
        r.wait()
        print(r.ready(), r.successful())
    print(isinstance(mpp.AsyncResult, type), mpp.AsyncResult is mpp.ApplyResult, mpp.ApplyResult[int], mpp.traceback.__name__)
    with mpp.ThreadPool(2) as tp:
        print(tp.map(boom, [5, 6]))
"#;
    assert_eq!(run(script, &[]), run(script, &["-X", "native_stdlib=off"]));
    let probe = "import sys, multiprocessing.pool\n\
                 print(type(multiprocessing.pool.ExceptionWithTraceback.__reduce__).__name__, 'traceback' in sys.modules)\n";
    assert_eq!(run(probe, &[]), "method_descriptor False\n");
    assert_eq!(run(probe, &["-X", "native_stdlib=off"]), "function True\n");
}

/// `multiprocessing.util`: the namespace in source order, its constants and helpers,
/// `Finalize` and the after-fork registry, `ForkAwareLocal` pickling, and
/// `_args_from_interpreter_flags` read on demand as `subprocess`'s; importing it loads
/// `subprocess` only with the source.
#[test]
fn util_behaves_as_the_source_without_importing_subprocess() {
    let script = r#"
import pickle
from multiprocessing import util
print([k for k in vars(util) if not k.startswith('__') and k != '_args_from_interpreter_flags'])
print(util.__all__, util.SUBDEBUG, util.SUBWARNING, util.LOGGER_NAME, util.DEFAULT_LOGGING_FORMAT)
print(util.abstract_sockets_supported, util._SUN_PATH_MAX, util._SUN_PATH_LEN_RESERVED, util._TMPPYMP_PREFIX, util.MAXFD > 0, util._exiting, util.is_exiting())
print(util.is_abstract_socket_namespace(b'\0x'), util.is_abstract_socket_namespace('x'), util.is_abstract_socket_namespace(''))
print('_args_from_interpreter_flags' in dir(util))
import subprocess
print(util._args_from_interpreter_flags is subprocess._args_from_interpreter_flags)
class Box: pass
box = Box()
seen = []
util.register_after_fork(box, lambda obj: seen.append(obj is box))
util._run_after_forkers()
f = util.Finalize(box, seen.append, args=('final',), exitpriority=3)
print(seen, f.still_active(), repr(f).split(' ')[0])
f()
print(seen, f.still_active())
local = util.ForkAwareLocal()
print(type(pickle.loads(pickle.dumps(local))).__name__, util.ForkAwareThreadLock().__enter__())
"#;
    assert_eq!(run(script, &[]), run(script, &["-X", "native_stdlib=off"]));
    let probe = "import sys, multiprocessing.util\nprint('subprocess' in sys.modules)\n";
    assert_eq!(run(probe, &[]), "False\n");
    assert_eq!(run(probe, &["-X", "native_stdlib=off"]), "True\n");
}

/// `multiprocessing.popen_fork`: the namespace and `Popen`'s surface, children that exit, fail,
/// are polled and waited on with timeouts, terminated, killed and interrupted, and the resource
/// tracker's inherited fd kept for a child it ran in; a forked process imports the resource
/// tracker only with the source.
#[test]
fn popen_fork_behaves_as_the_source_without_importing_the_tracker() {
    let script = r#"
import inspect, os, signal, sys, time
import multiprocessing as mp
from multiprocessing import popen_fork
print(list(vars(popen_fork))[-6:], popen_fork.__all__)
P = popen_fork.Popen
print(P.method, P.__static_attributes__, P.__qualname__, P.__module__, P.__firstlineno__)
print([str(inspect.signature(getattr(P, n))) for n in ['__init__', 'poll', 'wait', '_send_signal', '_launch', 'duplicate_for_child']])
def ok(): pass
def bad(): sys.exit(7)
def sleepy(): time.sleep(30)
if __name__ == '__main__':
    ctx = mp.get_context('fork')
    for target in (ok, bad):
        p = ctx.Process(target=target); p.start(); p.join(); print(target.__name__, p.exitcode, type(p._popen).__name__)
    p = ctx.Process(target=sleepy); p.start(); print(p._popen.wait(0.05), p._popen.poll()); p.terminate(); p.join(); print('terminate', p.exitcode)
    p = ctx.Process(target=sleepy); p.start(); p.kill(); p.join(); print('kill', p.exitcode)
    p = ctx.Process(target=ok); p.start(); p.join()
    print(p._popen.wait(1), p._popen.poll(), p._popen.duplicate_for_child(5))
    p._popen._send_signal(signal.SIGTERM); p._popen.close(); print('closed')
    q = ctx.SimpleQueue()
    def child_tracker(q):
        from multiprocessing import resource_tracker
        q.put(resource_tracker._resource_tracker._fd is not None)
    from multiprocessing import resource_tracker
    resource_tracker.ensure_running()
    p = ctx.Process(target=child_tracker, args=(q,)); p.start(); print('tracker fd kept:', q.get()); p.join()
    print(resource_tracker._fork_intent.__dict__)
"#;
    assert_eq!(run(script, &[]), run(script, &["-X", "native_stdlib=off"]));
    let probe = "import multiprocessing as mp, sys\n\
                 def f(): pass\n\
                 if __name__ == '__main__':\n\
                 \x20   p = mp.get_context('fork').Process(target=f); p.start(); p.join()\n\
                 \x20   print('multiprocessing.resource_tracker' in sys.modules, p.exitcode)\n";
    assert_eq!(run(probe, &[]), "False 0\n");
    assert_eq!(run(probe, &["-X", "native_stdlib=off"]), "True 0\n");
}
