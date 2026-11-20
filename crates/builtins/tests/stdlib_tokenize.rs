//! CPython 3.15.2 oracle fixtures for the native tokenizer and real `tokenize.py`.
//!
//! Design counts: one Match driver, two non-stress interpreters (general fixtures
//! and callers; isolated CJK-codec coverage), plus one native-only stress
//! interpreter. Its program uses two iterators, three input lines and ten returned
//! tokens; no matrix.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn interpreter(config: vm::VmConfig) -> Box<vm::Interpreter> {
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}

fn execute(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<stdlib _tokenize test>");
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

const SOURCE: &str = r#"
import _tokenize
T = _tokenize.TokenizerIter
assert sorted(vars(_tokenize)) == ['TokenizerIter', '__doc__', '__loader__', '__name__', '__package__', '__spec__']
assert T.__module__ == '_tokenize' and T.__doc__ is None

def tokens(source, extra=True):
    return list(T(iter(source.splitlines(True)).__next__, extra_tokens=extra))

assert tokens('') == [(0, '', (1, 0), (1, 0), '')]
assert tokens('', False) == []
assert tokens('x') == [(1, 'x', (1, 0), (1, 1), 'x'), (4, '', (1, 1), (1, 2), 'x'), (0, '', (2, 0), (2, 0), '')]
assert tokens('x\r\n') == [(1, 'x', (1, 0), (1, 1), 'x\r\n'), (4, '\r\n', (1, 1), (1, 3), 'x\r\n'), (0, '', (2, 0), (2, 0), '')]
assert tokens('# hi') == [(65, '# hi', (1, 0), (1, 4), '# hi'), (66, '', (1, 4), (1, 5), '# hi'), (0, '', (2, 0), (2, 0), '')]
assert tokens('a = 1 #hi\n', False) == [(1, 'a', (1, 0), (1, 1), 'a = 1 #hi\n'), (22, '=', (1, 2), (1, 3), 'a = 1 #hi\n'), (2, '1', (1, 4), (1, 5), 'a = 1 #hi\n'), (4, '#hi', (1, 6), (1, 9), 'a = 1 #hi\n'), (0, '', (1, -1), (1, -1), 'a = 1 #hi\n')]

source = 'é = (\n  0xCA_FE, # note\n  .5e+2j,\n)\n'
assert tokens(source) == [
    (1, 'é', (1, 0), (1, 1), 'é = (\n'),
    (55, '=', (1, 2), (1, 3), 'é = (\n'),
    (55, '(', (1, 4), (1, 5), 'é = (\n'),
    (66, '\n', (1, 5), (1, 6), 'é = (\n'),
    (2, '0xCA_FE', (2, 2), (2, 9), '  0xCA_FE, # note\n'),
    (55, ',', (2, 9), (2, 10), '  0xCA_FE, # note\n'),
    (65, '# note', (2, 11), (2, 17), '  0xCA_FE, # note\n'),
    (66, '\n', (2, 17), (2, 18), '  0xCA_FE, # note\n'),
    (2, '.5e+2j', (3, 2), (3, 8), '  .5e+2j,\n'),
    (55, ',', (3, 8), (3, 9), '  .5e+2j,\n'),
    (66, '\n', (3, 9), (3, 10), '  .5e+2j,\n'),
    (55, ')', (4, 0), (4, 1), ')\n'),
    (4, '\n', (4, 1), (4, 2), ')\n'),
    (0, '', (5, 0), (5, 0), ''),
]
source = 'if True:\n\tvalue = """first\nsecond"""\nelse:\n\tvalue = b"x"\n'
result = tokens(source)
assert result[4] == (5, '\t', (2, 0), (2, 1), '\tvalue = """first\n')
assert result[7] == (3, '"""first\nsecond"""', (2, 9), (3, 9), '\tvalue = """first\nsecond"""\n')
assert result[9] == (6, '', (4, 0), (4, 0), 'else:\n')
assert result[-2:] == [(6, '', (6, 0), (6, 0), ''), (0, '', (6, 0), (6, 0), '')]
source = 'f"a{{b}}{x!r:>{w}}"\n'
result = tokens(source)
assert [(x[0], x[1], x[2], x[3]) for x in result] == [
    (59, 'f"', (1, 0), (1, 2)), (60, 'a{', (1, 2), (1, 4)),
    (60, 'b}', (1, 5), (1, 7)), (55, '{', (1, 8), (1, 9)),
    (1, 'x', (1, 9), (1, 10)), (55, '!', (1, 10), (1, 11)),
    (1, 'r', (1, 11), (1, 12)), (55, ':', (1, 12), (1, 13)),
    (60, '>', (1, 13), (1, 14)), (55, '{', (1, 14), (1, 15)),
    (1, 'w', (1, 15), (1, 16)), (55, '}', (1, 16), (1, 17)),
    (60, '', (1, 17), (1, 17)), (55, '}', (1, 17), (1, 18)),
    (61, '"', (1, 18), (1, 19)), (4, '\n', (1, 19), (1, 20)),
    (0, '', (2, 0), (2, 0))]
assert all(x[4] == source for x in result[:-1])
assert [(x[0], x[1]) for x in tokens('t"{x:}"')] == [(62, 't"'), (55, '{'), (1, 'x'), (55, ':'), (63, ''), (55, '}'), (64, '"'), (4, ''), (0, '')]
source = 'f"""a\nb{x}\nc"""\n'
result = tokens(source)
assert result[1] == (60, 'a\nb', (1, 4), (2, 1), 'f"""a\nb{x}\n')
assert result[5] == (60, '\nc', (2, 4), (3, 1), 'b{x}\nc"""\n')

calls = []
lines = iter(['a\n', 'b\n', ''])
def readline():
    calls.append(1)
    return next(lines)
it = T(readline, extra_tokens=True)
assert calls == [] and iter(it) is it
assert next(it) == (1, 'a', (1, 0), (1, 1), 'a\n') and len(calls) == 1
assert next(it)[0] == 4 and len(calls) == 1
assert next(it) == (1, 'b', (2, 0), (2, 1), 'b\n') and len(calls) == 2
assert [x[0] for x in it] == [4, 0] and len(calls) == 3
try:
    next(it)
except StopIteration as error:
    assert error.args == ('EOF',)
else:
    raise AssertionError('expected exhaustion')

for values, message in [([b'x\n'], 'readline() returned a non-string object'), ([None], 'readline() returned a non-string object')]:
    it = T(iter(values).__next__, extra_tokens=True)
    try:
        next(it)
    except TypeError as error:
        assert str(error) == message
    else:
        raise AssertionError('expected callback type error')
try:
    next(T(iter(['x\n']).__next__, encoding='utf-8', extra_tokens=True))
except TypeError as error:
    assert str(error) == 'readline() returned a non-bytes object'
else:
    raise AssertionError('expected bytes callback')

for args, kwargs, message in [
    ((), {}, 'tokenizeriter() takes exactly 1 positional argument (0 given)'),
    ((lambda: '',), {}, "tokenizeriter() missing required argument 'extra_tokens' (pos 2)"),
    ((lambda: '', True), {}, 'tokenizeriter() takes exactly 1 positional argument (2 given)'),
    ((lambda: '',), {'extra_tokens': True, 'encoding': None}, "tokenizeriter() argument 'encoding' must be str, not None"),
]:
    try:
        T(*args, **kwargs)
    except TypeError as error:
        assert str(error) == message
    else:
        raise AssertionError('expected constructor validation')
try:
    tokens('"bad\n')
except SyntaxError as error:
    assert error.msg == 'unterminated string literal (detected at line 1)'
    assert (error.lineno, error.offset, error.text) == (1, 1, '"bad')
else:
    raise AssertionError('expected string error')
try:
    tokens('(\n')
except SyntaxError as error:
    assert (error.msg, error.lineno, error.offset) == ('unexpected EOF in multi-line statement', 1, 0)
else:
    raise AssertionError('expected incomplete bracket')
try:
    tokens('x\x00\n')
except SyntaxError as error:
    assert (error.msg, error.lineno, error.offset, error.text) == ('source code cannot contain null bytes', 1, 0, 'x')
else:
    raise AssertionError('expected NUL error')

# Exercise unchanged Lib/tokenize.py, including encoding detection and TokenInfo.
import tokenize
for source in ['x', 'x\r\n', 'é = 1 # comment\n', 'if x:\n  y\nz\n', 'f"{x:>{w}}"\n', 't"hi {name}"\n']:
    result = list(tokenize.generate_tokens(iter(source.splitlines(True)).__next__))
    assert [tuple(x) for x in result] == tokens(source)
    assert all(type(x).__name__ == 'TokenInfo' for x in result)
    assert tokenize.untokenize(result) == source
result = list(tokenize.tokenize(iter([b'# coding: latin-1\n', b'\xe9 = 1\n']).__next__))
assert tuple(result[0]) == (68, 'iso-8859-1', (0, 0), (0, 0), '')
assert tuple(result[3]) == (1, 'é', (2, 0), (2, 1), 'é = 1\n')
assert list(T(iter([b'\xe9\r\n']).__next__, encoding='latin-1', extra_tokens=True)) == [(1, 'é', (1, 0), (1, 1), 'é\r\n'), (4, '\r\n', (1, 1), (1, 3), 'é\r\n'), (0, '', (2, 0), (2, 0), '')]
for encoding, source, literal, newline in [
    ('cp1252', b'# coding: ascii\r\n"\x80"\r\n', '"€"', '\r\n'),
    ('latin-1', b'# coding: ascii\n"\xe9"\n', '"é"', '\n'),
]:
    result = list(T(iter(source.splitlines(True)).__next__, encoding=encoding, extra_tokens=True))
    assert [record for record in result if record[0] == 3] == [
        (3, literal, (2, 0), (2, 3), literal + newline),
    ]
    assert result[-2] == (4, newline, (2, 3), (2, 3 + len(newline)), literal + newline)
assert [record[1] for record in tokens('# coding: nonexistent-encoding\né\n') if record[0] == 1] == ['é']

# The payload must retain a callable whose only owner is the iterator itself.
import gc
class Reader:
    def __init__(self):
        self.lines = iter(['retained\n'])
    def __call__(self):
        return next(self.lines)
it = T(Reader(), extra_tokens=True)
gc.collect()
assert next(it) == (1, 'retained', (1, 0), (1, 8), 'retained\n')
gc.collect()
assert [x[0] for x in it] == [4, 0]
def broken_readline():
    raise RuntimeError('callback failure')
try:
    next(T(broken_readline, extra_tokens=True))
except RuntimeError as error:
    assert str(error) == 'callback failure'
else:
    raise AssertionError('expected original callback exception')
"#;

#[test]
fn native_tokenizer_and_python_callers() {
    let mut interp = interpreter(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    execute(vm, SOURCE);
    assert!(
        vm.registered_type(&builtins::stdlib::tokenize::TOKENIZER_ITER)
            .is_some()
    );
}

#[test]
fn explicit_shift_jis_encoding_overrides_source_cookie() {
    let mut interp = interpreter(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    execute(
        vm,
        r#"
from _tokenize import TokenizerIter
source = b'# coding: latin-1\n"\x82\xa0"\n'
result = list(TokenizerIter(iter(source.splitlines(True)).__next__, encoding='shift_jis', extra_tokens=True))
assert [record for record in result if record[0] == 3] == [
    (3, '"あ"', (2, 0), (2, 3), '"あ"\n'),
]
assert result[-2] == (4, '\n', (2, 3), (2, 4), '"あ"\n')
"#,
    );
}

#[test]
fn native_callback_and_encoding_roots_survive_gc_stress() {
    let mut interp = interpreter(support::config(vm::Driver::Match, false, true));
    let vm = interp.main_context_mut();
    execute(
        vm,
        r"
from _tokenize import TokenizerIter
class Reader:
    def __init__(self):
        self.lines = iter(['name = 1\n', '# comment\n'])
    def __call__(self):
        return next(self.lines)
tokens = TokenizerIter(Reader(), extra_tokens=True)
first = next(tokens)
remaining = list(tokens)
assert first == (1, 'name', (1, 0), (1, 4), 'name = 1\n')
assert [token[0] for token in remaining] == [55, 2, 4, 65, 66, 0]
encoded = TokenizerIter(iter([b'\xe9\n']).__next__, encoding='latin-' + str(1), extra_tokens=True)
assert [token[1] for token in encoded] == ['é', '\n', '']
",
    );
}
