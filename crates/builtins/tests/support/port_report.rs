//! The port-versus-source comparison of the port tests (ADR 0217): a report program, run once
//! with the native library modules and once without (`-X native_stdlib=off`), must record the
//! same lines. The program leaves its records, a list of strings, in `builtins.PORT_REPORT`.
//! A test crate includes this file with `#[path = "support/port_report.rs"] mod port_report;`
//! beside `mod support;`.

use objects::list::List;
use objects::{Gc, dict, intern, string};
use vm::import::{NativeStdlib, set_native_stdlib};
use vm::{call, function};

use crate::support;

/// The records of `program` run as module `port_report` in a fresh interpreter whose ports
/// follow `setting`. The module is in `sys.modules` under its name and, as a program's module
/// is, under `__main__`, so what the program defines pickles by reference and
/// `inspect.getmodule` finds a main module.
pub fn report(program: &str, setting: &NativeStdlib) -> Vec<String> {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    set_native_stdlib(vm, setting).expect("switch");
    let unit = support::compile(vm, program, "<port report>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let name = string::from_str(&mut vm.rt, "port_report").expect("name");
    let module = vm::module::new(&mut vm.rt, name).expect("module");
    let globals = vm::module::namespace(module).value(&vm.rt);
    let modules = Gc::<dict::Dict>::exact(vm.modules()).expect("sys.modules installed");
    let main = intern::intern_static(&mut vm.rt, "__main__").expect("key");
    let module = module.value(&vm.rt);
    for key in [name, main] {
        dict::setitem(&mut vm.rt, modules, key, module).expect("sys.modules entry");
    }
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let builtins = Gc::<dict::Dict>::downcast(vm.builtins()).expect("the builtins namespace");
    let key = intern::intern_static(&mut vm.rt, "PORT_REPORT").expect("key");
    let lines = dict::lookup(&mut vm.rt, builtins, key)
        .expect("lookup")
        .expect("the report");
    let lines = Gc::<List>::exact(lines).expect("a list");
    (0..objects::list::len(lines))
        .map(|index| support::text(objects::list::item_at(lines, index).expect("in range")))
        .collect()
}

/// Asserts that `program` records the same lines with and without the ports.
pub fn assert_ports_match_sources(program: &str) {
    let source = report(program, &NativeStdlib::Off);
    let ported = report(program, &NativeStdlib::On);
    for (line, (expected, got)) in source.iter().zip(&ported).enumerate() {
        assert_eq!(got, expected, "record {line}");
    }
    assert_eq!(ported.len(), source.len());
}
