//! The `logging` port against its source.
//!
//! One program records the module's surface (every name in namespace order with its kind,
//! the classes, `__all__`, the docstring), its data (the level tables, `_STYLES`, the root
//! logger and its manager, `lastResort`, `_lock`, `_handlers`, `_srcfile`, the fork weak set,
//! `currentframe`, the lazily imported `traceback`) and behavior: `basicConfig` to a stream,
//! records with `funcName`/`lineno` and `stacklevel`, `exception` and `stack_info`, the
//! three format styles and their errors, `addLevelName`, `LoggerAdapter`, callable filters,
//! the last-resort handler, `captureWarnings`, reprs, `disable` and `shutdown`. It runs once
//! with the ports and once with `-X native_stdlib=off`; the records must be equal.
//!
//! Budget: two Match interpreters, normal GC.

mod support;
#[path = "support/port_report.rs"]
mod port_report;

const REPORT: &str = r#"
import builtins, io, sys
import logging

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
    if isinstance(value, (int, str, bytes, float, type(None))):
        return kind + ' ' + repr(value)[:60]
    if isinstance(value, (tuple, list, dict)):
        return '%s len %d' % (kind, len(value))
    if kind == 'function':
        return 'function %s %s %s' % (value.__qualname__, value.__code__.co_firstlineno, [type(d).__name__ for d in value.__defaults__ or ()])
    return kind

note('doc', repr(logging.__doc__))
note('all', logging.__all__)
for name, value in list(vars(logging).items()):
    if name.startswith('__') and name.endswith('__') and name not in ('__all__', '__author__', '__status__'):
        continue
    if name == '_startTime':
        value = 'set'
    note('name', name, describe(value))
    if isinstance(value, type) and value.__module__ == 'logging':
        note('class', name, [base.__qualname__ for base in value.__mro__], list(vars(value)),
             repr(value.__doc__)[:80], getattr(value, '__firstlineno__', None))

note('levels', logging._levelToName, logging._nameToLevel, logging.getLevelName(30), logging.getLevelName('INFO'),
     logging.getLevelNamesMapping() == logging._nameToLevel)
note('styles', {key: (style.__name__, fmt) for key, (style, fmt) in logging._STYLES.items()}, logging.BASIC_FORMAT)
note('defaults', type(logging.root).__name__, logging.root.level, logging.root.name, logging.Logger.root is logging.root,
     type(logging.Logger.manager).__name__, logging.Logger.manager.root is logging.root, logging.lastResort is logging._defaultLastResort,
     logging.lastResort.level, logging._loggerClass is logging.Logger, logging._logRecordFactory is logging.LogRecord,
     type(logging._lock).__name__, type(logging._handlers).__name__, len(logging._handlerList), logging.currentframe.__name__,
     logging._srcfile == logging.__file__, type(logging._defaultFormatter).__name__, type(logging._str_formatter).__name__,
     type(logging._at_fork_reinit_lock_weakset).__name__, logging.raiseExceptions, logging._warnings_showwarning)
note('lazy', logging.traceback.__name__, logging.shutdown.__defaults__[0] is logging._handlerList)

stream = io.StringIO()
logging.basicConfig(stream=stream, level=logging.DEBUG, format='%(levelname)s:%(name)s:%(funcName)s:%(lineno)d:%(message)s')
log = logging.getLogger('port.report')
def emitter():
    log.info('hello %s', 'world')
    log.debug('debug %d', 3)
    log.warning('warn', stacklevel=2)
emitter()
try:
    1 / 0
except ZeroDivisionError:
    log.exception('failed')
log.error('stack', stack_info=True)
text = stream.getvalue()
note('basic', [line for line in text.splitlines() if line and not line.startswith('  ')][:8], 'Traceback' in text, 'ZeroDivisionError' in text)
note('hierarchy', log.parent is logging.root, logging.getLogger('port').getChild('report') is log, log.getEffectiveLevel(),
     log.isEnabledFor(logging.DEBUG), [h.__class__.__name__ for h in logging.root.handlers], logging.getLogger() is logging.root)
for style, fmt in (('%', '%(message)s/%(levelname)s'), ('{', '{message}/{levelname}'), ('$', '$message/$levelname')):
    record = logging.LogRecord('n', logging.INFO, 'path.py', 7, 'msg %s', ('x',), None)
    note('format', style, logging.Formatter(fmt, style=style).format(record), record.getMessage(), record.funcName, record.module)
attempt('bad style', lambda: logging.Formatter('%(message)s', style='?'))
attempt('bad format', lambda: logging.Formatter('{nope', style='{'))
logging.addLevelName(25, 'NOTICE')
note('addLevelName', logging.getLevelName(25), logging.getLevelName('NOTICE'), logging._checkLevel('NOTICE'))
attempt('checkLevel', lambda: logging._checkLevel('MISSING'))
adapter = logging.LoggerAdapter(log, {'extra': 1})
note('adapter', adapter.process('m', {}), adapter.name, adapter.getEffectiveLevel(), repr(adapter))
filtered = io.StringIO()
handler = logging.StreamHandler(filtered)
handler.addFilter(lambda record: 'keep' in record.msg)
log.addHandler(handler)
log.propagate = False
log.info('keep me'); log.info('drop me')
note('filter', filtered.getvalue(), repr(handler), handler.level, handler.name)
log.removeHandler(handler)
errors = io.StringIO()
saved = sys.stderr
sys.stderr = errors
try:
    logging.getLogger('nohandlers').propagate = False
    logging.getLogger('nohandlers').warning('to last resort')
finally:
    sys.stderr = saved
note('lastResort', errors.getvalue())
logging.captureWarnings(True)
import warnings
with warnings.catch_warnings():
    warnings.simplefilter('always')
    warnings.warn('captured')
logging.captureWarnings(False)
note('warnings', 'captured' in stream.getvalue(), logging._warnings_showwarning)
note('repr', repr(logging.root), repr(log), repr(logging.PlaceHolder(log).loggerMap), logging.LoggerAdapter[int])
note('disable', logging.disable(logging.CRITICAL), logging.root.manager.disable, logging.disable(logging.NOTSET))
logging.shutdown()

builtins.PORT_REPORT = out
"#;

#[test]
fn the_port_reports_what_the_source_reports() {
    port_report::assert_ports_match_sources(REPORT);
}
