//! The `signal` port against its source.
//!
//! One program records the module's surface (every name in namespace order with its kind;
//! `_globals` and `_wraps` deleted), the `Signals`, `Handlers` and `Sigmasks` enumerations
//! (members in order, module, boundary, metaclass) and behavior: member identity with the
//! module's constants, reprs, `signal`/`getsignal` round trips returning `Handlers` members,
//! a raised signal's handler argument, `pthread_sigmask`, `sigpending`, `valid_signals`,
//! `strsignal`, an invalid signal number, and the wrapped functions' docs. It runs once with
//! the ports and once with `-X native_stdlib=off`; the records must be equal.
//!
//! Budget: two Match interpreters, normal GC.

mod support;
#[path = "support/port_report.rs"]
mod port_report;

const REPORT: &str = r#"
import builtins, signal

out = []
def note(*parts):
    out.append(' | '.join(str(p) for p in parts))

def describe(value):
    kind = type(value).__name__
    if isinstance(value, (int, str, type(None))):
        return kind + ' ' + repr(value)[:60]
    if kind == 'function':
        return 'function %s %s %s' % (value.__qualname__, value.__code__.co_firstlineno, repr(value.__doc__)[:60])
    return kind

note('doc', repr(signal.__doc__))
for name, value in list(vars(signal).items()):
    if name.startswith('__') and name.endswith('__'):
        continue
    note('name', name, describe(value))
for enumeration in (signal.Signals, signal.Handlers, getattr(signal, 'Sigmasks', None)):
    if enumeration is None:
        continue
    note('enum', enumeration.__name__, enumeration.__module__, enumeration.__qualname__, [base.__name__ for base in enumeration.__mro__],
         list(enumeration.__members__.items()), repr(enumeration.__doc__), getattr(enumeration, '_boundary_', None), type(enumeration).__name__)
note('members', signal.SIGINT is signal.Signals.SIGINT, signal.SIG_DFL is signal.Handlers.SIG_DFL, repr(signal.SIGTERM),
     str(signal.SIGTERM), format(signal.SIGTERM), signal.Signals(2), signal.Signals['SIGABRT'], signal.SIGIOT is signal.SIGABRT)
previous = signal.signal(signal.SIGUSR1, lambda number, frame: None)
note('signal', previous, type(signal.getsignal(signal.SIGUSR1)).__name__, signal.signal(signal.SIGUSR1, signal.SIG_IGN).__class__.__name__,
     signal.getsignal(signal.SIGUSR1), signal.signal(signal.SIGUSR1, previous), signal.getsignal(signal.SIGUSR1))
received = []
signal.signal(signal.SIGUSR2, lambda number, frame: received.append(number))
signal.raise_signal(signal.SIGUSR2)
note('raised', received, type(received[0]).__name__)
signal.signal(signal.SIGUSR2, signal.SIG_DFL)
note('mask', sorted(signal.pthread_sigmask(signal.SIG_BLOCK, [])), signal.sigpending(), len(signal.valid_signals()) > 20,
     type(next(iter(signal.valid_signals()))).__name__, signal.strsignal(signal.SIGINT))
try:
    signal.signal(-5, signal.SIG_DFL)
except ValueError as error:
    note('error', type(error).__name__, error)
note('docs', signal.signal.__doc__ == signal._signal.signal.__doc__, signal.getsignal.__name__, signal.sigwait.__module__)

builtins.PORT_REPORT = out
"#;

#[test]
fn the_port_reports_what_the_source_reports() {
    port_report::assert_ports_match_sources(REPORT);
}
