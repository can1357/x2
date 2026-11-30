//! The `selectors` port against its source.
//!
//! One program records the module's surface (names in order, kinds, docstring, the members'
//! line numbers, the classes and their abstract methods), `SelectorKey` and its docs,
//! `DefaultSelector`, and behavior of every selector the platform has (register, modify,
//! select on a pipe, unregister, the mapping, errors). It runs once with the port and once
//! with `-X native_stdlib=off`; the records must be equal.
//!
//! Budget: two Match interpreters, normal GC.

mod support;

use objects::list::List;
use objects::{Gc, dict, intern, string};
use vm::import::{NativeStdlib, set_native_stdlib};
use vm::{call, function};

const REPORT: &str = r#"
import os, inspect
import selectors

out = []
def note(*parts):
    out.append(' | '.join(str(p) for p in parts))

def attempt(label, function):
    try:
        note(label, 'ok', repr(function()))
    except BaseException as error:
        note(label, 'raised', type(error).__name__, str(error))

note('names', [name for name in vars(selectors) if not name.startswith('__')])
note('doc', repr(selectors.__doc__))
for name, value in vars(selectors).items():
    if name.startswith('__'):
        continue
    kind = type(value).__name__
    shown = value.__name__ if kind == 'module' else value.__qualname__ if hasattr(value, '__qualname__') else repr(value)
    note('name', name, kind, shown)
    code = getattr(value, '__code__', None)
    if code is not None:
        note('code', name, code.co_firstlineno, code.co_filename == selectors.__file__)
    if isinstance(value, type):
        note('class', name, value.__module__, value.__qualname__, [base.__qualname__ for base in value.__mro__],
             list(vars(value)), repr(value.__doc__), getattr(value, '__firstlineno__', None),
             sorted(getattr(value, '__abstractmethods__', ())), type(value).__name__)
key = selectors.SelectorKey
note('key', key.__module__, key._fields, repr(key.__doc__), [getattr(key, f).__doc__ for f in key._fields])
note('default', selectors.DefaultSelector.__name__)
note('source', inspect.getsource(selectors.BaseSelector).splitlines()[0])
for name in ['SelectSelector', 'PollSelector', 'EpollSelector', 'DevpollSelector', 'KqueueSelector']:
    klass = getattr(selectors, name, None)
    if klass is None:
        note('absent', name)
        continue
    selector = klass()
    read, write = os.pipe()
    key = selector.register(read, selectors.EVENT_READ, 'data')
    note(name, 'register', key)
    note(name, 'empty', selector.select(0))
    os.write(write, b'x')
    note(name, 'ready', [(k.fd == read, events) for k, events in selector.select(1)])
    note(name, 'modify', selector.modify(read, selectors.EVENT_READ | selectors.EVENT_WRITE, 'more').events)
    note(name, 'map', len(selector.get_map()), read in selector.get_map(), list(selector.get_map()) == [read])
    attempt(name + ' twice', lambda: selector.register(read, selectors.EVENT_READ))
    attempt(name + ' bad events', lambda: selector.register(write, 0))
    note(name, 'unregister', selector.unregister(read).data)
    attempt(name + ' missing', lambda: selector.get_key(read))
    selector.close()
    os.close(read); os.close(write)
attempt('fileobj', lambda: selectors._fileobj_to_fd('x'))
attempt('negative', lambda: selectors._fileobj_to_fd(-1))
attempt('abstract', lambda: selectors.BaseSelector())

import builtins
builtins.PORT_REPORT = out
"#;

/// Runs `source` in a fresh interpreter whose ports follow `setting` and returns the lines it
/// leaves in `builtins.PORT_REPORT`.
fn report(setting: &NativeStdlib, source: &str) -> Vec<String> {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    set_native_stdlib(vm, setting).expect("switch");
    let unit = support::compile(vm, source, "<port report>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let name = string::from_str(&mut vm.rt, "port_report").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("__name__");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let builtins = Gc::<dict::Dict>::downcast(vm.builtins()).expect("the builtins namespace");
    let key = intern::intern_static(&mut vm.rt, "PORT_REPORT").expect("key");
    let lines = dict::lookup(&mut vm.rt, builtins, key).expect("lookup").expect("the report");
    let lines = Gc::<List>::exact(lines).expect("a list");
    (0..objects::list::len(lines))
        .map(|index| support::text(objects::list::item_at(lines, index).expect("in range")))
        .collect()
}

#[test]
fn the_port_reports_what_the_source_reports() {
    let source = report(&NativeStdlib::Off, REPORT);
    let ported = report(&NativeStdlib::On, REPORT);
    for (line, (expected, got)) in source.iter().zip(&ported).enumerate() {
        assert_eq!(got, expected, "record {line}");
    }
    assert_eq!(ported.len(), source.len());
}
