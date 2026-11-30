//! The `subprocess` port against its source.
//!
//! One program records the module's surface (names in order, kinds, `__all__`, docstring,
//! the members' line numbers, the classes) and the values the module body computes
//! (`_mswindows`, `_can_fork_exec`, `_PIPE_BUF`, `_PopenSelector`, the capability probes) and
//! behavior (`run`, `check_output`, `call`, `getoutput`, `getstatusoutput`, text mode without an
//! encoding, which reads `locale`, `communicate` with input, timeouts, the exception classes,
//! `list2cmdline`, `_args_from_interpreter_flags`). It runs once with the port and once with
//! `-X native_stdlib=off`; the records must be equal. The port's implementation import
//! (`locale`) and its two hooks are left out of the name list, as the plan accepts.
//!
//! Budget: two Match interpreters, normal GC; a few short child processes.

mod support;

use objects::list::List;
use objects::{Gc, dict, intern, string};
use vm::import::{NativeStdlib, set_native_stdlib};
use vm::{call, function};

const REPORT: &str = r#"
import sys, os, inspect
import subprocess

out = []
def note(*parts):
    out.append(' | '.join(str(p) for p in parts))

def attempt(label, function):
    try:
        note(label, 'ok', repr(function()))
    except BaseException as error:
        note(label, 'raised', type(error).__name__, str(error))

hidden = {'locale', '__getattr__', '__dir__'}
note('names', [name for name in vars(subprocess) if name not in hidden and (not name.startswith('__') or name == '__all__')])
note('all', subprocess.__all__)
note('doc', repr(subprocess.__doc__))
for name, value in vars(subprocess).items():
    if name.startswith('__') or name in hidden:
        continue
    kind = type(value).__name__
    shown = value.__name__ if kind == 'module' else value.__qualname__ if hasattr(value, '__qualname__') else repr(value)
    note('name', name, 'function' if kind == 'builtin_function_or_method' else kind, shown)
    # `_text_encoding` is the port's one native function (it has no `__code__`).
    code = getattr(value, '__code__', None) if name != '_text_encoding' else None
    if code is not None:
        note('code', name, code.co_firstlineno, code.co_qualname, code.co_filename == subprocess.__file__)
    if isinstance(value, type) and value.__module__ == 'subprocess':
        note('class', name, value.__qualname__, [base.__qualname__ for base in value.__mro__],
             list(vars(value)), repr(value.__doc__), value.__firstlineno__, value.__static_attributes__)
note('dir', [name for name in dir(subprocess) if name not in hidden])
note('source', inspect.getsource(subprocess._cleanup).splitlines()[0], inspect.getsource(subprocess._del_safe).splitlines()[0],
     inspect.getsource(subprocess.Popen.communicate).splitlines()[0])
note('values', subprocess._mswindows, subprocess._can_fork_exec, subprocess._PIPE_BUF, subprocess._PopenSelector,
     subprocess._CAN_USE_PIDFD_OPEN, subprocess._CAN_USE_KQUEUE, subprocess._MAXIMUM_WAIT_TIMEOUT,
     subprocess._USE_POSIX_SPAWN, subprocess._HAVE_POSIX_SPAWN_CLOSEFROM, subprocess._active, subprocess.fcntl)
note('del_safe', subprocess._del_safe.waitpid is os.waitpid, subprocess._del_safe.ECHILD)
note('flags', subprocess._args_from_interpreter_flags(), subprocess._optim_args_from_interpreter_flags())
note('encoding', subprocess._text_encoding())
note('locale', subprocess.locale.__name__)
note('run', subprocess.run(['echo', 'hi'], capture_output=True))
note('text', subprocess.run(['printf', 'a\\nb'], stdout=subprocess.PIPE, text=True).stdout)
note('check_output', subprocess.check_output(['cat'], input=b'piped'))
note('call', subprocess.call(['sh', '-c', 'exit 3']))
attempt('check_call', lambda: subprocess.check_call(['sh', '-c', 'exit 4']))
attempt('signal', lambda: subprocess.run(['sh', '-c', 'kill -TERM $$'], check=True))
attempt('timeout', lambda: subprocess.run(['sleep', '5'], timeout=0.05))
note('getoutput', subprocess.getoutput('echo out'), subprocess.getstatusoutput('exit 2'))
process = subprocess.Popen(['cat'], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
note('communicate', process.communicate(b'round trip'), process.returncode, process.args)
note('list2cmdline', subprocess.list2cmdline(['a b', 'c"d', 'e\\']))
note('completed', repr(subprocess.CompletedProcess(['x'], 0, b'o', None)), subprocess.CompletedProcess[int])
note('popen alias', subprocess.Popen[bytes])
attempt('missing', lambda: subprocess.run(['/no/such/program/x2']))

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

/// Importing the port does not load `locale` until something reads it (a text-mode `Popen`
/// without an encoding, outside UTF-8 mode, or `subprocess.locale`); `locale` is then bound in
/// the namespace, after the source's names.
#[test]
fn locale_loads_on_first_use() {
    let lines = report(
        &NativeStdlib::On,
        "import sys, subprocess\nimport builtins\nout = ['locale' in sys.modules, 'locale' in vars(subprocess), 'locale' in dir(subprocess)]\nsubprocess.locale\nout += ['locale' in sys.modules, list(vars(subprocess))[-1]]\nbuiltins.PORT_REPORT = [str(item) for item in out]\n",
    );
    assert_eq!(lines, ["False", "False", "True", "True", "locale"]);
}
