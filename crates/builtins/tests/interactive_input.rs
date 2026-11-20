//! `compile()`'s incomplete-input flags and the stdlib's `codeop`/`code` consoles, against
//! CPython 3.14.6 (the program passes there unchanged).
//!
//! Budget: one Match interpreter, normal GC, one program importing the stdlib.

mod support;

use objects::{dict, intern, string};
use vm::{call, function};

const PROGRAM: &str = r##"
import codeop, code, io, sys
results = []
for source in ["if 1:", "if 1:\n  x = 1", "if 1:\n  x = 1\n", "x = (", "x = [1,\n2", "1+", "def f():\n  pass", "x = 1", "x = '''a", "@dec", "", "# only a comment"]:
    try:
        compiled = codeop.compile_command(source)
        results.append("more" if compiled is None else "code")
    except SyntaxError as error:
        results.append(type(error).__name__ + ": " + error.msg)
assert results == ["more", "more", "code", "more", "more", "SyntaxError: invalid syntax", "more", "code", "more", "more", "code", "code"], results
try:
    compile("if 1:", "<x>", "single", 0x4200)
except SyntaxError as error:
    assert type(error).__name__ == "_IncompleteInputError", type(error)
    assert (error.msg, error.lineno, error.offset, error.end_offset, error.text) == ("incomplete input", 1, 5, -1, "if 1:"), error.args
else:
    raise AssertionError("incomplete input must raise")
try:
    compile("if 1:\n  x = 1", "<x>", "single", 0x200)
except SyntaxError as error:
    assert (error.msg, error.lineno, error.offset) == ("invalid syntax", 2, 0), error.args
else:
    raise AssertionError("an open block must raise")
compile("if 1:\n  x = 1", "<x>", "single", 0x4000)
out = io.StringIO()
saved = sys.stdout
sys.stdout = out
try:
    console = code.InteractiveConsole()
    pushes = [console.push(line) for line in ["x = 5", "x * 2", "for i in range(2):", "  print(i)", ""]]
finally:
    sys.stdout = saved
assert pushes == [False, False, True, True, False], pushes
assert out.getvalue() == "10\n0\n1\n", repr(out.getvalue())
assert console.locals["x"] == 5
"##;

#[test]
fn codeop_and_interactive_console_see_cpython_incomplete_input() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let unit = support::compile(vm, PROGRAM, "<interactive>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let dictionary = objects::Gc::<dict::Dict>::exact(globals).expect("dict");
    let name = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let value = string::from_str(&mut vm.rt, "__main__").expect("value");
    dict::setitem(&mut vm.rt, dictionary, name, value).expect("global");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}
