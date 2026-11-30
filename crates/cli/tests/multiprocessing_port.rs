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
