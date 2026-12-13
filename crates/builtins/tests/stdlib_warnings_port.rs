//! The `warnings` and `_py_warnings` ports against their sources.
//!
//! One program records both modules' surfaces (every name in namespace order with its kind,
//! the classes, `__all__`, docstrings) and behavior: `codecs.open` deprecation warnings
//! (category, line, registry, stacklevel, repeated warnings, `error` filter), `filterwarnings`,
//! `simplefilter`, `catch_warnings(record=True)`, `formatwarning`, `deprecated`, `reload`, and
//! pure-Python fallback when `_warnings` is blocked in `sys.modules`. It runs once with the
//! ports and once with `-X native_stdlib=off`; the records must be equal.
//!
//! Budget: two Match interpreters, normal GC.

mod support;
#[path = "support/port_report.rs"]
mod port_report;

const REPORT: &str = r#"
import builtins, codecs, importlib, io, os, sys, tempfile
import _py_warnings, warnings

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
    if isinstance(value, (int, str, bytes, float, type(None))):
        return kind + ' ' + repr(value)[:60]
    if isinstance(value, (tuple, list, dict)):
        return '%s len %d' % (kind, len(value))
    if kind == 'function':
        return 'function %s %s' % (value.__qualname__, value.__code__.co_firstlineno)
    return kind

for module in (_py_warnings, warnings):
    note('doc', module.__name__, repr(module.__doc__))
    note('all', module.__name__, module.__all__)
    for name, value in list(vars(module).items()):
        if name.startswith('__') and name.endswith('__') and name != '__all__':
            continue
        note('name', module.__name__, name, describe(value))
        if isinstance(value, type) and value.__module__ == module.__name__:
            note('class', module.__name__, name, [base.__qualname__ for base in value.__mro__],
                 list(vars(value)), getattr(value, '__firstlineno__', None))

note('wm', _py_warnings._wm is warnings, type(warnings._lock).__name__,
     warnings._showwarning_orig is _py_warnings.showwarning,
     warnings._formatwarning_orig is _py_warnings.formatwarning)

# codecs.open deprecation warning: category, line, registry, stacklevel, repeated warnings, error filter
with tempfile.NamedTemporaryFile('w', delete=False) as tf:
    tf.write('hello')
    path = tf.name
try:
    def open_once():
        with codecs.open(path, 'r', 'utf-8') as fh:
            return fh.read()

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter('default')
        text1 = open_once()
        text2 = open_once()
    note('codecs default', text1, text2, len(caught),
         [(w.category.__name__, str(w.message), w.filename, w.lineno > 0) for w in caught])

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter('always')
        open_once()
        open_once()
    note('codecs always', len(caught),
         [(w.category.__name__, str(w.message), w.lineno) for w in caught])

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter('once')
        open_once()
        open_once()
    note('codecs once', len(caught), caught[0].category.__name__)

    with warnings.catch_warnings():
        warnings.simplefilter('error')
        attempt('codecs error', open_once)
finally:
    os.unlink(path)

# stacklevel, filters, formatwarning, deprecated
def emit_level(level):
    warnings.warn('msg', UserWarning, stacklevel=level)

with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    emit_level(1)
    emit_level(2)
note('stacklevel', len(caught), caught[0].lineno != caught[1].lineno,
     [w.category.__name__ for w in caught])

note('format', warnings.formatwarning('hello', UserWarning, 'f.py', 42, line='x = 1'))

@warnings.deprecated('old func')
def old_fn(x):
    return x + 1

with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    val = old_fn(5)
note('deprecated', val, old_fn.__deprecated__, len(caught),
     caught[0].category.__name__, str(caught[0].message))

# reload preserves surface and module link
importlib.reload(warnings)
note('reload', _py_warnings._wm is warnings, type(warnings._lock).__name__)

# blocking _warnings falls back to pure-Python warnings.py
saved_native = sys.modules.get('_warnings')
saved_warnings = sys.modules.pop('warnings')
sys.modules['_warnings'] = None
try:
    fallback = importlib.import_module('warnings')
    note('fallback', type(fallback.warn).__name__, fallback.warn is _py_warnings.warn,
         type(fallback._lock).__name__)
finally:
    sys.modules['warnings'] = saved_warnings
    if saved_native is not None:
        sys.modules['_warnings'] = saved_native
    else:
        sys.modules.pop('_warnings', None)
    _py_warnings._set_module(saved_warnings)

builtins.PORT_REPORT = out
"#;

#[test]
fn the_ports_report_what_the_sources_report() {
    port_report::assert_ports_match_sources(REPORT);
}
