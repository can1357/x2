//! The `encodings.aliases` port against its source.
//!
//! One program records the module's surface (its globals, `__doc__`, `__file__`) and
//! `aliases` in order. It runs once with the port and once with `-X native_stdlib=off`; the
//! records must be equal.
//!
//! Budget: two Match interpreters, normal GC.

mod support;

use objects::list::List;
use objects::{Gc, dict, intern, string};
use vm::import::{NativeStdlib, set_native_stdlib};
use vm::{call, function};

const REPORT: &str = r#"
import encodings.aliases as module
import builtins, encodings

out = []
out.append(repr([name for name in vars(module) if name != '__loader__' and name != '__spec__']))
out.append(repr(module.__doc__))
out.append(repr(module.__file__ == module.__spec__.origin))
out.append(repr(len(module.aliases)))
for alias, codec in module.aliases.items():
    out.append(f'{alias!r}: {codec!r}')
out.append(repr(len({id(codec) for codec in module.aliases.values()}) <= 101))
out.append(repr(encodings.search_function('latin-1').name))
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
fn the_port_builds_what_the_source_builds() {
    let source = report(&NativeStdlib::Off, REPORT);
    let ported = report(&NativeStdlib::On, REPORT);
    assert!(source.len() > 396, "{} records", source.len());
    for (line, (expected, got)) in source.iter().zip(&ported).enumerate() {
        assert_eq!(got, expected, "record {line}");
    }
    assert_eq!(ported.len(), source.len());
}
