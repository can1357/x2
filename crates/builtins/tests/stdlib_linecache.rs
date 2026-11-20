//! x2's own `linecache` (ADR 0165) against `CPython` 3.15.2.
//!
//! By-design budget: two Match-driver interpreters. The first program reads files through
//! every route of `updatecache` (plain, each PEP 263 cookie and BOM form, what
//! `tokenize.open` refuses, changed and removed files, `sys.path` lookup, a loader's
//! `get_source`, registered interactive code, a frozen module's `__file__`) and checks that
//! none of it imports `tokenize` or what `tokenize` imports. The second shows a warning with
//! its source line.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn execute(source: &str) {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    run(vm, source);
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<linecache test>");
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
fn source_files_are_read_like_cpython_without_tokenize() {
    execute(FILES);
}

#[test]
fn a_shown_warning_carries_its_source_line_without_tokenize() {
    execute(WARNING);
}

const FILES: &str = r#"
import sys, os, tempfile
import linecache

OWNED = hasattr(linecache, '_open_source')
before = set(sys.modules)

def write(directory, name, data):
    path = os.path.join(directory, name)
    with open(path, 'wb') as f:
        f.write(data)
    return path

with tempfile.TemporaryDirectory() as d:
    # Plain UTF-8, a final line without a newline, universal newlines.
    p = write(d, 'plain.py', b'a = 1\r\nb = "\xc3\xa9"\rc = 3\nlast')
    assert linecache.getlines(p) == ['a = 1\n', 'b = "\xe9"\n', 'c = 3\n', 'last\n'], linecache.getlines(p)
    assert linecache.getline(p, 2) == 'b = "\xe9"\n' and linecache.getline(p, 9) == '' and linecache.getline(p, 0) == ''
    size, mtime, lines, fullname = linecache.cache[p]
    assert (size, lines, fullname) == (26, linecache.getlines(p), p) and mtime == os.stat(p).st_mtime
    # Encoding cookies on the first or second line, a BOM, and their normal names.
    cases = [
        (b'# -*- coding: latin-1 -*-\nx = "\xe9"\n', ['# -*- coding: latin-1 -*-\n', 'x = "\xe9"\n']),
        (b'#!/usr/bin/python\n# vim: set fileencoding=iso-8859-15 :\nx = "\xa4"\n',
         ['#!/usr/bin/python\n', '# vim: set fileencoding=iso-8859-15 :\n', 'x = "\u20ac"\n']),
        (b'\n#coding=cp1252\n"\x80"\n', ['\n', '#coding=cp1252\n', '"\u20ac"\n']),
        (b'\xef\xbb\xbf# coding: utf-8\n"\xc3\xa9"\n', ['# coding: utf-8\n', '"\xe9"\n']),
        (b'\xef\xbb\xbfx = 1\n', ['x = 1\n']),
        (b'# coding: UTF_8-unix\n"\xc3\xa9"\n', ['# coding: UTF_8-unix\n', '"\xe9"\n']),
        (b'# coding: Latin_1-dos\n"\xe9"\n', ['# coding: Latin_1-dos\n', '"\xe9"\n']),
        (b'x = 1\n# coding: latin-1\n"\xc3\xa9"\n', ['x = 1\n', '# coding: latin-1\n', '"\xe9"\n']),
        (b'# encoding declarations: coding  latin-1, then coding=ascii\nx\n',
         ['# encoding declarations: coding  latin-1, then coding=ascii\n', 'x\n']),
        (b'', ['\n']),
        (b'\xef\xbb\xbf', ['\n']),
        (b'# nothing here\n', ['# nothing here\n']),
        # What tokenize.open() refuses is an empty result.
        (b'# coding: bogus-codec\nx\n', []),
        (b'\xef\xbb\xbf# coding: latin-1\nx\n', []),
        (b'x = "\xe9"\n', []),
        (b'# coding: ascii\n"\xc3\xa9"\n', []),
        (b'# coding: utf-8\nok = 1\nbad = "\xff"\n', []),
        (b'x = 1\x00\n', []),
        (b'\n\x00\n', []),
        (b'# coding: latin-1\n\n\n\x00\n', ['# coding: latin-1\n', '\n', '\n', '\x00\n']),
    ]
    for number, (data, expected) in enumerate(cases):
        p = write(d, f'case{number}.py', data)
        assert linecache.getlines(p) == expected, (number, data, linecache.getlines(p))
        assert (p in linecache.cache) == bool(expected), number
    # checkcache() drops entries whose file changed or went away; updatecache() rereads.
    p = write(d, 'changing.py', b'one\n')
    assert linecache.getlines(p) == ['one\n']
    write(d, 'changing.py', b'one\ntwo\n')
    assert linecache.getlines(p) == ['one\n']
    linecache.checkcache(p)
    assert p not in linecache.cache and linecache.getlines(p) == ['one\n', 'two\n']
    os.remove(p)
    linecache.checkcache()
    assert p not in linecache.cache and linecache.getlines(p) == []
    assert linecache.updatecache(os.path.join(d, 'missing.py')) == []
    assert linecache.getlines(d) == []
    # A relative name is looked up along sys.path.
    write(d, 'relative_module.py', b'# found\n')
    sys.path.append(d)
    try:
        assert linecache.getlines('relative_module.py') == ['# found\n']
    finally:
        sys.path.remove(d)
    # A loader's get_source() serves a file that does not exist.
    class Loader:
        def get_source(self, name):
            return 'from loader %s\nsecond' % name
    fake = os.path.join(d, 'virtual.py')
    assert linecache.lazycache(fake, {'__name__': 'virtual', '__loader__': Loader()}) is True
    assert linecache.cache[fake][0].__name__ == 'get_lines' if callable(linecache.cache[fake][0]) else True
    assert linecache.getlines(fake) == ['from loader virtual\n', 'second\n']
    assert linecache.lazycache('<string>', {'__name__': 'x', '__loader__': Loader()}) is False
    assert linecache.lazycache('', {'__name__': 'x', '__loader__': Loader()}) is False

# Code registered by the interpreter for `-c` and interactive input.
source = 'first = 1\ndef inner():\n    return 2\n'
code = compile(source, '<string-1>', 'exec')
linecache._register_code(code, source, '<string-1>')
assert linecache._getline_from_code(code, 1) == 'first = 1\n'
assert linecache._getlines_from_code(code) == ['first = 1\n', 'def inner():\n', '    return 2\n']
nested = [const for const in code.co_consts if isinstance(const, type(code))]
assert nested and linecache._getline_from_code(nested[0], 3) == '    return 2\n'
assert linecache._getline_from_code(code, 4) == '' and linecache._getline_from_code(code, 0) == ''
assert linecache._getlines_from_code(compile('x', '<other>', 'eval')) == []
# A `<...>` name has no source of its own, whatever was registered for its code.
assert linecache.getline('<string-1>', 1) == '' and linecache.getlines('<string-1>') == []
assert linecache.getlines('<stdin>') == [] and linecache.getlines('<frozen nothing>') == []
assert linecache.getlines('<frozen os>') == []
frozen = linecache.getlines('<frozen os>', vars(os))
assert frozen and frozen[0].startswith('r"""OS routines'), frozen[:1]
assert linecache.getlines('<frozen os>') is frozen
linecache.clearcache()
assert linecache.cache == {}
# CPython freezes linecache: its code is named for that, and its source is still found.
assert linecache.getline.__code__.co_filename == '<frozen linecache>', linecache.getline.__code__.co_filename
own = linecache.getlines('<frozen linecache>', vars(linecache))
assert own[21] == 'def getline(filename, lineno, module_globals=None):\n', own[21]
assert own[196] == '        with _open_source(fullname) as fp:\n' if OWNED else True
assert sorted(linecache.__all__) == ['checkcache', 'clearcache', 'getline', 'lazycache']
if OWNED:
    heavy = sorted({'tokenize', 're', 'enum', 'functools', 'collections', 'io'} & (set(sys.modules) - before))
    assert not heavy, heavy
assert OWNED, 'the pinned standard library linecache was imported, not x2\'s'
"#;

const WARNING: &str = r#"
import sys, os, io, tempfile, warnings
with tempfile.TemporaryDirectory() as d:
    path = os.path.join(d, 'warned.py')
    with open(path, 'wb') as f:
        f.write(b'# coding: latin-1\nimport warnings\nwarnings.warn("caf\xe9")  # \xe9\n')
    before = set(sys.modules)
    stream = io.StringIO()
    saved = sys.stderr
    sys.stderr = stream
    try:
        with warnings.catch_warnings():
            warnings.simplefilter('always')
            with open(path, 'rb') as f:
                source = f.read()
            exec(compile(source, path, 'exec'), {'__name__': 'warned'})
    finally:
        sys.stderr = saved
    shown = stream.getvalue()
    assert shown == f'{path}:3: UserWarning: caf\xe9\n  warnings.warn("caf\xe9")  # \xe9\n', shown
    heavy = sorted({'tokenize', 're', 'enum', 'functools'} & (set(sys.modules) - before))
    assert not heavy, heavy
"#;
