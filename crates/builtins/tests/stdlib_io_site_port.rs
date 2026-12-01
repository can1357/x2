//! The `io`, `copyreg`, `weakref`, `contextlib` and `site` ports against their sources.
//!
//! One program records the modules' surfaces (every name in namespace order with its kind or
//! value, the classes, `__all__`, docstrings) and behavior: `io`'s ABCs over `_io` and their
//! registrations, the `Reader`/`Writer` protocols, a `RawIOBase` subclass; `copyreg`'s tables,
//! extension registry and pickling of `complex` and unions; `WeakValueDictionary`,
//! `WeakKeyDictionary`, `WeakMethod`, `finalize` across a collection; `contextmanager`,
//! `suppress`, `ExitStack`, `redirect_stdout`, `ContextDecorator`; `site`'s variables and
//! `getsitepackages()` after its start-up work. It runs once with the ports and once with
//! `-X native_stdlib=off`; the records must be equal.
//!
//! Budget: two Match interpreters, normal GC.

mod support;
#[path = "support/port_report.rs"]
mod port_report;

const REPORT: &str = r#"
import builtins, sys
import io, copyreg, weakref, contextlib, site
import gc

out = []
def note(*parts):
    out.append(' | '.join(str(p) for p in parts))

def attempt(label, function):
    try:
        note(label, 'ok', repr(function()))
    except BaseException as error:
        note(label, 'raised', type(error).__name__, str(error))

def describe(value):
    kind = type(value).__name__
    if kind == 'builtin_function_or_method':
        return 'builtin'
    if isinstance(value, (int, str, bytes, float, tuple, type(None))):
        return kind + ' ' + repr(value)
    if kind == 'function':
        return 'function %s %s' % (value.__qualname__, value.__code__.co_firstlineno)
    return kind

def surface(module):
    note('doc', module.__name__, repr(module.__doc__))
    note('all', module.__name__, getattr(module, '__all__', None))
    for name, value in list(vars(module).items()):
        if name.startswith('__') and name.endswith('__') and name not in ('__all__', '__author__'):
            continue
        note('name', module.__name__, name, describe(value))
        if isinstance(value, type) and value.__module__ == module.__name__:
            note('class', name, value.__qualname__, type(value).__name__,
                 [base.__qualname__ for base in value.__mro__], list(vars(value)), repr(value.__doc__),
                 getattr(value, '__firstlineno__', None), sorted(getattr(value, '__abstractmethods__', ())))

for module in (io, copyreg, weakref, contextlib, site):
    surface(module)

# io
note('io', isinstance(io.StringIO(), io.TextIOBase), isinstance(io.BytesIO(), io.BufferedIOBase),
     issubclass(io.FileIO, io.RawIOBase), issubclass(io.BufferedRWPair, io.IOBase), io.IOBase.__doc__ == io._io._IOBase.__doc__,
     isinstance(io.StringIO(), io.Reader), isinstance(io.BytesIO(), io.Writer), io.Reader[str], io.SEEK_END)
class Custom(io.RawIOBase):
    def readinto(self, buffer):
        return 0
note('io subclass', Custom().read(), isinstance(Custom(), io.IOBase), type(io.IOBase).__name__)

# copyreg
note('copyreg', list(copyreg.dispatch_table), copyreg._HEAPTYPE, copyreg._new_type.__name__,
     copyreg.pickle_complex(1 + 2j), copyreg.__newobj__(list, [1]), copyreg._slotnames(type('S', (), {'__slots__': ('a', '__b')})))
copyreg.add_extension('port_report_mod', 'name', 0x7fffff01)
note('extension', copyreg._extension_registry, copyreg._inverted_registry)
copyreg.remove_extension('port_report_mod', 'name', 0x7fffff01)
attempt('pickle bad', lambda: copyreg.pickle(int, 3))
import pickle
note('pickle', pickle.loads(pickle.dumps(1 + 2j)), pickle.loads(pickle.dumps(int | str)))

# weakref
class Thing:
    def method(self):
        return 'm'
thing = Thing()
values = weakref.WeakValueDictionary(a=thing)
keys = weakref.WeakKeyDictionary({thing: 1})
method = weakref.WeakMethod(thing.method)
note('weakref', weakref.ProxyTypes, values['a'] is thing, keys[thing], method()(), isinstance(weakref.WeakSet(), weakref._collections_abc.MutableSet),
     len(values), list(keys.values()))
calls = []
finalizer = weakref.finalize(thing, calls.append, 'done')
note('finalize alive', finalizer.alive, finalizer.peek()[2:])
del thing, method
gc.collect()
note('finalize', calls, len(values), len(keys), finalizer.alive)

# contextlib
@contextlib.contextmanager
def managed(log):
    log.append('enter')
    try:
        yield 'value'
    finally:
        log.append('exit')
log = []
with managed(log) as value:
    log.append(value)
note('contextmanager', log, type(managed(log)).__name__, managed.__wrapped__.__name__)
with contextlib.suppress(KeyError):
    {}['x']
with contextlib.ExitStack() as stack:
    stack.callback(log.append, 'callback')
    stack.enter_context(managed(log))
note('exitstack', log[-3:])
buffer = io.StringIO()
with contextlib.redirect_stdout(buffer):
    print('redirected')
note('redirect', buffer.getvalue(), contextlib.nullcontext(5).__enter__(), isinstance(contextlib.closing(None), contextlib.AbstractContextManager))
attempt('contextmanager no yield', lambda: contextlib.contextmanager(lambda: iter(()))().__enter__())
class Decorated(contextlib.ContextDecorator):
    def __enter__(self): log.append('d-enter'); return self
    def __exit__(self, *exc): log.append('d-exit'); return False
@Decorated()
def decorated():
    log.append('body')
decorated()
note('decorator', log[-3:], contextlib.AbstractContextManager[int])

# site
note('site', site.PREFIXES == [sys.prefix, sys.exec_prefix], site.ENABLE_USER_SITE, type(site.USER_SITE).__name__,
     type(site.USER_BASE).__name__, site.getsitepackages() == site.getsitepackages(),
     [type(p).__name__ for p in site.getsitepackages()], hasattr(builtins, 'quit'), hasattr(builtins, 'help'),
     callable(site.addsitedir), site._get_implementation())

builtins.PORT_REPORT = out
"#;

#[test]
fn the_ports_report_what_the_sources_report() {
    port_report::assert_ports_match_sources(REPORT);
}
