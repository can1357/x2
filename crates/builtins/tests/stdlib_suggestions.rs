//! `_suggestions` against `CPython` 3.15.2: `_generate_suggestions` and the hints
//! `traceback` builds with it.
//!
//! By-design budget: two Match-driver interpreters. The checks program covers the metric
//! (case flips, long names, the 750-candidate limit, UTF-8 and surrogate handling), argument
//! errors and attribute hints; the hints program checks keyword-typo hints
//! (`Did you mean 'import'?`), which also need `SyntaxError._metadata` from the compiler.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn execute(source: &str) {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "_suggestions", builtins::stdlib::suggestions::init);
    run(vm, source);
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<suggestions test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let func = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, func, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn suggestions_match_cpython() {
    execute(CHECKS);
}

#[test]
fn keyword_typo_hints_match_cpython() {
    execute(HINTS);
}

const CHECKS: &str = r#"
import _suggestions, traceback, keyword
gen = _suggestions._generate_suggestions
results = []
def record(label, thunk):
    try:
        value = thunk()
    except BaseException as e:
        value = '%s: %s' % (type(e).__name__, e)
    results.append((label, repr(value)))
CASES = [
    (['append', 'extend', 'insert'], 'appendd'), (['abc'], 'abd'), (['abc'], 'abc'), ([], 'x'),
    (['Foo', 'foo'], 'FOO'), (['a' * 41, 'b'], 'a' * 42), (['ab', 'ac'], 'a\ud800'),
    (['x\ud800', 'y'], 'x'), (['\xe9t\xe9', 'ete'], 'et\xe9'), (['a', 1], 'b'), (('a',), 'a'),
    (['a'], 1), (['x%d' % i for i in range(749)], 'x5'), (['x%d' % i for i in range(750)], 'x5'),
    (keyword.kwlist, 'imprt'), (keyword.kwlist, 'whle'), (['self', 'cls'], 'slf'),
    (['getattr', 'setattr', 'hasattr'], 'gettattr'), (['ab', 'ba'], 'aa'),
]
for index, (candidates, item) in enumerate(CASES):
    record('case %d' % index, lambda: gen(candidates, item))
record('arity', lambda: gen([]))
record('kw', lambda: gen(candidates=[], item='a'))
record('meta', lambda: (_suggestions.__doc__, gen.__doc__, gen.__text_signature__, gen.__name__))
EXPECTED = [
    ('case 0', "'append'"),
    ('case 1', "'abc'"),
    ('case 2', 'None'),
    ('case 3', 'None'),
    ('case 4', "'Foo'"),
    ('case 5', "'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'"),
    ('case 6', '"UnicodeEncodeError: \'utf-8\' codec can\'t encode character \'\\\\ud800\' in position 1: surrogates not allowed"'),
    ('case 7', '"UnicodeEncodeError: \'utf-8\' codec can\'t encode character \'\\\\ud800\' in position 1: surrogates not allowed"'),
    ('case 8', "'été'"),
    ('case 9', '"TypeError: all elements in \'candidates\' must be strings"'),
    ('case 10', "'TypeError: candidates must be a list'"),
    ('case 11', "'TypeError: _generate_suggestions() argument 2 must be str, not int'"),
    ('case 12', "'x0'"),
    ('case 13', 'None'),
    ('case 14', "'import'"),
    ('case 15', "'while'"),
    ('case 16', "'self'"),
    ('case 17', "'getattr'"),
    ('case 18', "'ab'"),
    ('arity', "'TypeError: _generate_suggestions expected 2 arguments, got 1'"),
    ('kw', "'TypeError: _suggestions._generate_suggestions() takes no keyword arguments'"),
    ('meta', '(None, "Returns the candidate in candidates that\'s closest to item", \'($module, candidates, item, /)\', \'_generate_suggestions\')'),
]

assert len(results) == len(EXPECTED), (len(results), len(EXPECTED))
mismatches = [(label, actual, expected) for (label, actual), (_, expected) in zip(results, EXPECTED)
              if actual != expected]
for mismatch in mismatches:
    print(mismatch)
assert not mismatches, '%d mismatches, first: %r' % (len(mismatches), mismatches[0])
"#;

const HINTS: &str = r#"
import _suggestions, traceback, keyword
gen = _suggestions._generate_suggestions
results = []
def record(label, thunk):
    try:
        value = thunk()
    except BaseException as e:
        value = '%s: %s' % (type(e).__name__, e)
    results.append((label, repr(value)))
for source in ['imprt os', 'whle True: pass', 'fro x in y: pass', 'improt os']:
    def render():
        try:
            compile(source, '<s>', 'exec')
        except SyntaxError as e:
            return traceback.format_exception_only(e)[-1]
    record('syntax %r' % source, render)
for source in ['[].appendd', 'lenn', 'import os; os.pathh']:
    def hint():
        try:
            exec(source, {})
        except BaseException as e:
            return traceback.format_exception_only(e)[-1]
    record('hint %r' % source, hint)
EXPECTED = [
    ("syntax 'imprt os'", '"SyntaxError: invalid syntax. Did you mean \'import\'?\\n"'),
    ("syntax 'whle True: pass'", '"SyntaxError: invalid syntax. Did you mean \'while\'?\\n"'),
    ("syntax 'fro x in y: pass'", '"SyntaxError: invalid syntax. Did you mean \'for\'?\\n"'),
    ("syntax 'improt os'", '"SyntaxError: invalid syntax. Did you mean \'import\'?\\n"'),
    ("hint '[].appendd'", '"AttributeError: \'list\' object has no attribute \'appendd\'. Did you mean \'.append\' instead of \'.appendd\'?\\n"'),
    ("hint 'lenn'", '"NameError: name \'lenn\' is not defined\\n"'),
    ("hint 'import os; os.pathh'", '"AttributeError: module \'os\' has no attribute \'pathh\'. Did you mean \'.path\' instead of \'.pathh\'?\\n"'),
]

assert len(results) == len(EXPECTED), (len(results), len(EXPECTED))
mismatches = [(label, actual, expected) for (label, actual), (_, expected) in zip(results, EXPECTED)
              if actual != expected]
for mismatch in mismatches:
    print(mismatch)
assert not mismatches, '%d mismatches, first: %r' % (len(mismatches), mismatches[0])
"#;
