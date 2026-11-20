//! Oracle-derived tests for `_string` and its pure-Python callers.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn execute(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<stdlib _string test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("set module name");
    let func = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, func, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

const SOURCE: &str = r#"
import _string
assert sorted(vars(_string)) == ['__doc__', '__loader__', '__name__', '__package__', '__spec__', 'formatter_field_name_split', 'formatter_parser'], ('_string public surface', sorted(vars(_string)))
assert _string.__doc__ == 'string helper module', ('_string module doc', _string.__doc__)
assert list(_string.formatter_parser('')) == [], 'empty format parser'
assert list(_string.formatter_parser('a{{b}}c')) == [('a{', None, None, None), ('b}', None, None, None), ('c', None, None, None)], 'escaped brace literal chunks'
assert list(_string.formatter_parser('pre{x[no]!r:>{w}}post')) == [('pre', 'x[no]', '>{w}', 'r'), ('post', None, None, None)], 'field conversion and nested width parser'
assert list(_string.formatter_parser('{}{x:{{}}}')) == [('', '', '', None), ('', 'x', '{{}}', None)], 'adjacent empty field and escaped spec braces'
assert list(_string.formatter_parser('\ud800{é!s}')) == [('\ud800', 'é', '', 's')], 'surrogate literal and Unicode field parser'
first, rest = _string.formatter_field_name_split('٠١.name[2][key]')
assert first == 1 and list(rest) == [(True, 'name'), (False, 2), (False, 'key')], 'Unicode decimal first field and mixed lookups'
first, rest = _string.formatter_field_name_split('[0]')
assert first == '' and list(rest) == [(False, 0)], 'automatic first field with index lookup'
class Text(str): pass
assert list(_string.formatter_parser(Text('{x}'))) == [('', 'x', '', None)], 'str subclass parser input'
for text, message in [('a{', "Single '{' encountered in format string"), ('}', "Single '}' encountered in format string"), ('{x!}', "unmatched '{' in format spec"), ('{x!rr}', "expected ':' after conversion specifier")]:
    it = _string.formatter_parser(text)
    assert iter(it) is it, ('formatter iterator identity', text)
    try:
        next(it)
    except ValueError as error:
        assert str(error) == message, ('format parser error', text, str(error), message)
    else:
        raise AssertionError(('expected parser error', text))
    if text == '{x!rr}':
        try:
            next(it)
        except ValueError as error:
            assert str(error) == "Single '}' encountered in format string", ('conversion failure remaining brace error', str(error))
        else:
            raise AssertionError('expected remaining brace error')
    assert list(it) == [], ('formatter iterator exhaustion after errors', text)
for text, message in [('a.', 'Empty attribute in format string'), ('a[]', 'Empty attribute in format string'), ('a[0', "Missing ']' in format string")]:
    first, rest = _string.formatter_field_name_split(text)
    assert first == 'a', ('field split remains lazy on invalid rest', text, first)
    try:
        next(rest)
    except ValueError as error:
        assert str(error) == message, ('field iterator error', text, str(error), message)
    else:
        raise AssertionError(('expected field error', text))
    assert list(rest) == [], ('field iterator exhaustion after error', text)
first, rest = _string.formatter_field_name_split('a[0]x')
assert next(rest) == (False, 0), 'field index emitted before trailing garbage error'
try:
    next(rest)
except ValueError as error:
    assert str(error) == "Only '.' or '[' may follow ']' in format field specifier", ('trailing field garbage error', str(error))
else:
    raise AssertionError('expected lazy field error')
for func in [_string.formatter_parser, _string.formatter_field_name_split]:
    try:
        func(42)
    except TypeError as error:
        assert str(error) == 'expected str, got int', ('parser non-str error', func.__name__, str(error))
    else:
        raise AssertionError('expected str validation')
    for args, suffix in [((), 'takes exactly one argument (0 given)'), (('a', 'b'), 'takes exactly one argument (2 given)')]:
        try:
            func(*args)
        except TypeError as error:
            assert str(error) == '_string.' + func.__name__ + '() ' + suffix, ('parser arity error', func.__name__, args, str(error))
        else:
            raise AssertionError('expected arity error')
    try:
        func(x='a')
    except TypeError as error:
        assert str(error) == '_string.' + func.__name__ + '() takes no keyword arguments', ('parser keyword error', func.__name__, str(error))
for it in [_string.formatter_parser(''), _string.formatter_field_name_split('')[1]]:
    try:
        type(it)()
    except TypeError as error:
        assert str(error) == "cannot create '" + type(it).__name__ + "' instances", ('private iterator construction error', type(it).__name__, str(error))
try:
    _string.formatter_field_name_split('999999999999999999999999999999')
except ValueError as error:
    assert str(error) == 'Too many decimal digits in format string', ('field decimal overflow error', str(error))
else:
    raise AssertionError('expected decimal overflow')
import string
formatter = string.Formatter()
assert formatter.format('{0[x]!r:>{width}}', {'x': 'a'}, width=5) == "  'a'", 'Formatter index, repr conversion and nested width'
assert formatter.format('{[0]} {.real}', ['x'], 3) == 'x 3', 'Formatter automatic numbering with index and attribute'
assert formatter.format('{é}', é='ok') == 'ok', 'Formatter Unicode keyword'
assert string.capwords(' a\tb\nC ') == 'A B C', 'capwords whitespace normalization'
assert string.capwords('a--b', '-') == 'A--B', 'capwords explicit separator preserves empty word'
assert string.Template('$who owes $$${amount}').substitute(who='Ada', amount=3) == 'Ada owes $3', 'Template substitute escaped dollar and braced field'
assert string.Template('$missing ${who}').safe_substitute(who='Ada') == '$missing Ada', 'Template safe_substitute missing field'
"#;

// Per-target budget by design: two Match interpreters, no driver/reentry matrix.
// One full stdlib fixture runs without stress; one native-only stress fixture
// consumes five parser tuples and three field components, without Python stdlib imports.
#[test]
fn replacement_iterators_and_string_callers() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    execute(vm, SOURCE);
    assert!(
        vm.registered_type(&builtins::stdlib::string::FORMATTER_ITERATOR)
            .is_some()
    );
    assert!(
        vm.registered_type(&builtins::stdlib::string::FIELD_NAME_ITERATOR)
            .is_some()
    );
}

#[test]
fn native_parser_roots_under_gc_stress() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, true));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    execute(
        vm,
        r#"
import _string
parser = _string.formatter_parser('a{x!r:>{w}}b')
first = next(parser)
key, rest = _string.formatter_field_name_split('٠١.name[2][key]')
assert key == 1, 'stress Unicode field number'
assert next(rest) == (True, 'name'), 'stress attribute component'
assert next(rest) == (False, 2), 'stress numeric component'
assert next(rest) == (False, 'key'), 'stress string component'
assert first == ('a', 'x', '>{w}', 'r'), 'stress saved parser tuple remains rooted'
assert next(parser) == ('b', None, None, None), 'stress parser source remains rooted'
assert list(parser) == [] and list(rest) == [], 'stress parser exhaustion'
assert list(_string.formatter_parser('a{{b}}c')) == [('a{', None, None, None), ('b}', None, None, None), ('c', None, None, None)], 'stress escaped literals'
parser = _string.formatter_parser('x{')
try:
    next(parser)
except ValueError as error:
    assert str(error) == "Single '{' encountered in format string", 'stress parser error state'
else:
    raise AssertionError('stress expected parser error')
assert list(parser) == [], 'stress parser exhaustion after error'
"#,
    );
}
