//! `_csv` against `CPython` 3.14.6: a dialect matrix, error messages and the stdlib `csv`.
//!
//! By-design budget: three Match-driver interpreters. The matrix builds 864 dialect
//! parameter sets (624 valid) and writes and reads back 12 rows and parses 18 inputs
//! under each, comparing one digest; the edge-case program checks argument binding,
//! validation and parser/writer errors plus `csv.DictReader`/`Sniffer`; one small
//! native-only program runs under GC stress.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn execute(gc_stress: bool, source: &str) {
    let mut interp = support::start(support::config(vm::Driver::Match, false, gc_stress));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "_csv", builtins::stdlib::csv::init);
    run(vm, source);
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<csv test>");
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
fn dialect_matrix_matches_cpython() {
    execute(false, MATRIX);
}

#[test]
fn errors_registry_and_stdlib_csv_match_cpython() {
    execute(false, CHECKS);
}

#[test]
fn native_reader_and_writer_survive_gc_stress() {
    execute(true, STRESS);
}

const MATRIX: &str = r#"
import _csv, hashlib, io, itertools
rows = [
    ['a', 'b', 'c'], ['', '', ''], [''], [None], [], ['x,y', 'q"uote', 'new\nline'], ['cr\rhere', 'tab\there', ' lead'],
    [1, 2.5, -3, None, True], ['esc\\ape', '"', '""', ','], ['  spaced ', 'é😀', '\x00'], [None, ''], ['', None],
]
inputs = [
    'a,b,c\r\n', '"a,b",c\n', 'a,"b""c",d\n', 'a, b, "c"\n', '"unterminated\n', '"x"y,z\n', 'a\\,b,c\n', '1,2.5,abc\n', ',,\n',
    '\n', 'a\rb\n', '"multi\nline",x\n', 'a;b;c\n', ' "q" , x\n', '"a"\r\n"b"\n', 'x\\\ny\n', '"esc\\"q",z\n', '3,"4",\n',
]
dialects = []
for delimiter in (',', ';', ' '):
    for quotechar in ('"', "'", None):
        for escapechar in (None, '\\'):
            for doublequote in (True, False):
                for quoting in range(6):
                    for skip in (False, True):
                        for strict in (False, True):
                            dialects.append(dict(delimiter=delimiter, quotechar=quotechar, escapechar=escapechar, doublequote=doublequote, quoting=quoting, skipinitialspace=skip, strict=strict, lineterminator='\n'))
h = hashlib.sha256()
def record(text):
    h.update(text.encode('utf-8', 'surrogatepass') + b'\0')
for params in dialects:
    try:
        d = _csv.Dialect(**params)
    except Exception as e:
        record('D ' + type(e).__name__ + str(e))
        continue
    record(repr((d.delimiter, d.quotechar, d.escapechar, d.doublequote, d.quoting, d.skipinitialspace, d.strict, d.lineterminator)))
    for row in rows:
        out = io.StringIO()
        try:
            _csv.writer(out, d).writerow(row)
            text = out.getvalue()
            record('W ' + text)
        except Exception as e:
            record('WE ' + type(e).__name__ + str(e))
            continue
        try:
            record('R ' + repr(list(_csv.reader(io.StringIO(text, newline=''), d))))
        except Exception as e:
            record('RE ' + type(e).__name__ + str(e))
    for text in inputs:
        r = _csv.reader(text.splitlines(keepends=True), d)
        try:
            record('P ' + repr(list(r)) + repr(r.line_num))
        except Exception as e:
            record('PE ' + type(e).__name__ + str(e) + repr(r.line_num))
assert len(dialects) == 864
assert h.hexdigest() == '1fa8fdddef7ebaf498aa4e80035a97ca3c9f3986e1c088f18a505bc813a6f495', h.hexdigest()
"#;

const CHECKS: &str = r#"
import _csv, csv, io
class Bad:
    def __str__(self): raise ValueError('bad str')
class Num:
    def __index__(self): return 3
    def __str__(self): return 'num'
class D(_csv.Dialect): pass
class Holder:
    delimiter = ';'
    quoting = _csv.QUOTE_ALL
def rows(text, **kw):
    r = _csv.reader(io.StringIO(text, newline=''), **kw)
    return list(r), r.line_num
def write(row, **kw):
    out = io.StringIO()
    w = _csv.writer(out, **kw)
    w.writerow(row)
    return out.getvalue()
def check(source, expected):
    try:
        actual = repr(eval(source))
    except BaseException as e:
        actual = type(e).__name__ + ': ' + str(e)
    assert actual == expected, (source, actual, expected)
check('_csv.reader([], foo=1)', "TypeError: this function got an unexpected keyword argument 'foo'")
check('_csv.Dialect(1, 2, 3, 4, 5, 6, 7, 8, 9, 10)', 'TypeError: function takes at most 9 arguments (10 given)')
check("_csv.Dialect('excel', delimiter=',', dialect='x')", "TypeError: argument for function given by name ('dialect') and position (1)")
check('_csv.reader()', 'TypeError: reader expected at least 1 argument, got 0')
check("_csv.reader([], 'excel', 3)", 'TypeError: reader expected at most 2 arguments, got 3')
check('_csv.reader(5)', "TypeError: 'int' object is not iterable")
check('_csv.writer()', 'TypeError: writer expected at least 1 argument, got 0')
check('_csv.writer(1)', 'TypeError: argument 1 must have a "write" method')
check('_csv.register_dialect()', 'TypeError: register_dialect expected at least 1 argument, got 0')
check('_csv.register_dialect(1)', 'TypeError: dialect name must be a string')
check("_csv.get_dialect('nope')", 'Error: unknown dialect')
check("_csv.unregister_dialect('nope')", 'Error: unknown dialect')
check("_csv.unregister_dialect(['x'])", "TypeError: cannot use 'list' as a dict key (unhashable type: 'list')")
check('_csv.get_dialect()', "TypeError: get_dialect() missing required argument 'name' (pos 1)")
check("_csv.get_dialect(name='excel').delimiter", "','")
check("_csv.get_dialect('excel', 'x')", 'TypeError: get_dialect() takes at most 1 argument (2 given)')
check('_csv.field_size_limit(1.5)', 'TypeError: limit must be an integer')
check('_csv.field_size_limit(True)', 'TypeError: limit must be an integer')
check('_csv.field_size_limit(1, 2)', 'TypeError: field_size_limit() takes at most 1 argument (2 given)')
check('_csv.field_size_limit(new_limit=2**70)', 'OverflowError: Python int too large to convert to C ssize_t')
check('_csv.field_size_limit(limit=3)', "TypeError: field_size_limit() got an unexpected keyword argument 'limit'")
check('_csv.field_size_limit()', '131072')
check('_csv.list_dialects(1)', 'TypeError: _csv.list_dialects() takes no arguments (1 given)')
check("_csv.Dialect(delimiter='ab')", 'TypeError: "delimiter" must be a unicode character, not a string of length 2')
check('_csv.Dialect(delimiter=1)', 'TypeError: "delimiter" must be a unicode character, not int')
check('_csv.Dialect(delimiter=None)', 'TypeError: "delimiter" must be a unicode character, not NoneType')
check('_csv.Dialect(quotechar=1)', 'TypeError: "quotechar" must be a unicode character or None, not int')
check("_csv.Dialect(quotechar='').quotechar", 'TypeError: "quotechar" must be a unicode character or None, not a string of length 0')
check('_csv.Dialect(quotechar=None).quoting', '3')
check('_csv.Dialect(quoting=7)', 'TypeError: bad "quoting" value')
check('_csv.Dialect(quoting=-1)', 'TypeError: bad "quoting" value')
check('_csv.Dialect(quoting=True)', 'TypeError: "quoting" must be an integer, not bool')
check('_csv.Dialect(quoting=2**40)', 'OverflowError: Python int too large to convert to C int')
check('_csv.Dialect(quoting=1.0)', 'TypeError: "quoting" must be an integer, not float')
check('_csv.Dialect(lineterminator=1)', 'TypeError: "lineterminator" must be a string, not int')
check('_csv.Dialect(lineterminator=None)', 'TypeError: "lineterminator" must be a string, not NoneType')
check("_csv.Dialect(delimiter='\\n')", 'ValueError: bad delimiter value')
check("_csv.Dialect(delimiter=' ').delimiter", "' '")
check("_csv.Dialect(escapechar=' ').escapechar", "' '")
check("_csv.Dialect(escapechar=' ', skipinitialspace=True).escapechar", 'ValueError: bad escapechar value')
check("_csv.Dialect(quotechar=' ').quotechar", "' '")
check("_csv.Dialect(delimiter='\\r', lineterminator='x')", 'ValueError: bad delimiter value')
check("_csv.Dialect(delimiter='x', lineterminator='x')", 'ValueError: bad delimiter or lineterminator value')
check("_csv.Dialect(escapechar='x', lineterminator='xy')", 'ValueError: bad escapechar or lineterminator value')
check("_csv.Dialect(delimiter=';', quotechar=';')", 'ValueError: bad delimiter or quotechar value')
check("_csv.Dialect(escapechar='\\\\', quotechar='\\\\')", 'ValueError: bad escapechar or quotechar value')
check("_csv.Dialect(escapechar=',')", 'ValueError: bad delimiter or escapechar value')
check('_csv.Dialect(quoting=_csv.QUOTE_NONE, quotechar=None).quotechar', 'None')
check('_csv.Dialect(quoting=_csv.QUOTE_ALL, quotechar=None)', 'TypeError: quotechar must be set if quoting enabled')
check('_csv.Dialect(Holder()).quoting', '1')
check('_csv.Dialect(Holder()).delimiter', "';'")
check("_csv.Dialect(Holder(), delimiter='|').delimiter", "'|'")
check('_csv.Dialect(doublequote=0).doublequote', 'False')
check('_csv.Dialect(strict=[1]).strict', 'True')
check("tuple(getattr(_csv.Dialect(), n) for n in ('delimiter', 'quotechar', 'escapechar', 'lineterminator', 'quoting', 'doublequote', 'skipinitialspace', 'strict'))", '(\',\', \'"\', None, \'\\r\\n\', 0, True, False, False)')
check("setattr(_csv.Dialect(), 'delimiter', ';')", "AttributeError: attribute 'delimiter' of '_csv.Dialect' objects is not writable")
check("setattr(_csv.Dialect(), 'strict', 1)", 'AttributeError: readonly attribute')
check('_csv.Dialect().__reduce__()', "TypeError: cannot pickle 'Dialect' instances")
check('_csv.Dialect().__reduce_ex__(2)', "TypeError: cannot pickle 'Dialect' instances")
check('D().__reduce_ex__(2)', "TypeError: cannot pickle 'D' instances")
check("_csv.Dialect('excel') is _csv.get_dialect('excel')", 'True')
check('type(_csv.Dialect(D())).__name__', "'D'")
check("type(_csv.Dialect(D(), delimiter=';')).__name__", "'Dialect'")
check("D(delimiter=';').delimiter", "';'")
check('type(_csv.reader([])).__name__', "'reader'")
check('_csv.Reader', "<class '_csv.reader'>")
check('_csv.Writer', "<class '_csv.writer'>")
check('_csv.Reader()', "TypeError: cannot create '_csv.reader' instances")
check('_csv.Error.__module__', "'_csv'")
check('_csv.Error.__mro__', "(<class '_csv.Error'>, <class 'Exception'>, <class 'BaseException'>, <class 'object'>)")
check('_csv.__doc__', "'CSV parsing and writing.\\n'")
check("sorted(k for k in dir(_csv) if not k.startswith('__'))", "['Dialect', 'Error', 'QUOTE_ALL', 'QUOTE_MINIMAL', 'QUOTE_NONE', 'QUOTE_NONNUMERIC', 'QUOTE_NOTNULL', 'QUOTE_STRINGS', 'Reader', 'Writer', '_dialects', 'field_size_limit', 'get_dialect', 'list_dialects', 'reader', 'register_dialect', 'unregister_dialect', 'writer']")
check('sorted(_csv.list_dialects())', "['excel', 'excel-tab', 'unix']")
check('sorted(type(_csv.Dialect()).__dict__)', "['__doc__', '__module__', '__new__', '__reduce__', '__reduce_ex__', 'delimiter', 'doublequote', 'escapechar', 'lineterminator', 'quotechar', 'quoting', 'skipinitialspace', 'strict']")
check('_csv.Dialect.__doc__', "'CSV dialect\\n\\nThe Dialect type records CSV parsing and generation options.\\n'")
check('_csv.writer.__text_signature__', '"($module, fileobj, /, dialect=\'excel\', **fmtparams)"')
check('_csv.get_dialect.__text_signature__', "'($module, /, name)'")
check('_csv.field_size_limit.__text_signature__', "'($module, /, new_limit=<unrepresentable>)'")
check("rows('a,b\\r\\nc,d\\r\\n')", "([['a', 'b'], ['c', 'd']], 2)")
check('rows(\'"a\\nb",c\\n\')', "([['a\\nb', 'c']], 2)")
check("rows('a\\rb\\n')", "([['a'], ['b']], 2)")
check("rows('a\\nb\\r\\n\\n')", "([['a'], ['b'], []], 3)")
check('rows(\'"abc"def\\n\')', "([['abcdef']], 1)")
check('rows(\'"abc"def\\n\', strict=True)', 'Error: \',\' expected after \'"\'')
check('rows(\'"abc\\n\', strict=True)', 'Error: unexpected end of data')
check('rows(\'"abc\')', "([['abc']], 1)")
check("rows('abc\\\\')", "([['abc\\\\']], 1)")
check("rows('abc\\\\', escapechar='\\\\')", "([['abc\\n']], 1)")
check("rows('ab\\\\\\ncd\\n', escapechar='\\\\')", "([['ab\\ncd']], 2)")
check('rows(\'"a\\\\"b",c\\n\', escapechar=\'\\\\\', doublequote=False)', '([[\'a"b\', \'c\']], 1)')
check('rows(\'1,2.5,"3",x\\n\', quoting=_csv.QUOTE_NONNUMERIC)', "ValueError: could not convert string to float: 'x'")
check('rows(\'1,"",,x\\n\', quoting=_csv.QUOTE_STRINGS)', "ValueError: could not convert string to float: 'x'")
check('rows(\'1,"",,x\\n\', quoting=_csv.QUOTE_NOTNULL)', "([['1', '', None, 'x']], 1)")
check('rows(\' a, "b"\\n\', skipinitialspace=True)', "([['a', 'b']], 1)")
check("rows('x' * 20 + '\\n')", "([['xxxxxxxxxxxxxxxxxxxx']], 1)")
check("list(_csv.reader([b'a,b']))", 'Error: iterator should return strings, not bytes (the file should be opened in text mode)')
check("list(_csv.reader(['a,b', 5]))", 'Error: iterator should return strings, not int (the file should be opened in text mode)')
check('_csv.field_size_limit(10)', '131072')
check("rows('x' * 20 + '\\n')", 'Error: field larger than field limit (10)')
check('_csv.field_size_limit(131072)', '10')
check("write(['a', None, 1.5, Num()])", "'a,,1.5,num\\r\\n'")
check("write(['a', None, 1.5, Num()], quoting=_csv.QUOTE_NONNUMERIC)", '\'"a","",1.5,num\\r\\n\'')
check("write(['a', None, 1.5], quoting=_csv.QUOTE_STRINGS)", '\'"a",,1.5\\r\\n\'')
check("write(['a', None, 1.5], quoting=_csv.QUOTE_NOTNULL)", '\'"a",,"1.5"\\r\\n\'')
check("write(['a', None, ''], quoting=_csv.QUOTE_ALL)", '\'"a","",""\\r\\n\'')
check("write([''])", '\'""\\r\\n\'')
check('write([None])', '\'""\\r\\n\'')
check("write([''], quoting=_csv.QUOTE_NONE)", 'Error: single empty field record must be quoted')
check('write([None], quoting=_csv.QUOTE_NOTNULL)', 'Error: single empty field record must be quoted')
check("write(['a,b'], quoting=_csv.QUOTE_NONE)", 'Error: need to escape, but no escapechar set')
check("write(['a,b'], quoting=_csv.QUOTE_NONE, escapechar='\\\\')", "'a\\\\,b\\r\\n'")
check('write([\'q"x\'], doublequote=False)', 'Error: need to escape, but no escapechar set')
check('write([\'q"x\'], doublequote=False, escapechar=\'\\\\\')', '\'q\\\\"x\\r\\n\'')
check("write(['', 'x'], delimiter=' ', skipinitialspace=True)", '\'"" x\\r\\n\'')
check("write([None, 'x'], delimiter=' ', skipinitialspace=True, quoting=_csv.QUOTE_NOTNULL)", 'Error: empty field must be quoted if delimiter is a space and skipinitialspace is true')
check("write(['', 'x'], delimiter=' ', skipinitialspace=True, quoting=_csv.QUOTE_NONE, escapechar='\\\\')", 'Error: empty field must be quoted if delimiter is a space and skipinitialspace is true')
check("write(['a\\rb', 'c\\nd', 'e!f'], lineterminator='!')", '\'"a\\rb","c\\nd","e!f"!\'')
check('write(5)', 'Error: iterable expected, not int')
check('write([Bad()])', 'ValueError: bad str')
check("write('abc')", "'a,b,c\\r\\n'")
check("_csv.writer(io.StringIO()).writerows([['a'], ['b', 'c']])", 'None')
check('_csv.writer(io.StringIO()).writerows(5)', "TypeError: 'int' object is not iterable")
check('_csv.writer(io.StringIO()).dialect.delimiter', "','")
check('_csv.reader([]).dialect.lineterminator', "'\\r\\n'")
check("_csv.register_dialect('mine', delimiter='|')", 'None')
check("_csv.get_dialect('mine').delimiter", "'|'")
check("_csv.register_dialect('mine2', 'mine', quoting=_csv.QUOTE_ALL)", 'None')
check("(_csv.get_dialect('mine2').delimiter, _csv.get_dialect('mine2').quoting)", "('|', 1)")
check('sorted(_csv.list_dialects())', "['excel', 'excel-tab', 'mine', 'mine2', 'unix']")
check("_csv.unregister_dialect(name='mine')", 'None')
check('sorted(_csv.list_dialects())', "['excel', 'excel-tab', 'mine2', 'unix']")
check("list(csv.DictReader(io.StringIO('h1,h2\\r\\n1,2\\r\\n3\\r\\n')))", "[{'h1': '1', 'h2': '2'}, {'h1': '3', 'h2': None}]")
check("csv.Sniffer().sniff('a;b;c\\n1;2;3\\n').delimiter", "';'")
check("csv.Sniffer().has_header('name,age\\nbob,3\\nann,4\\n')", 'True')
check('csv.excel.delimiter', "','")
check("csv.get_dialect('excel-tab').delimiter", "'\\t'")
"#;

const STRESS: &str = r#"
import _csv
class Sink:
    def __init__(self):
        self.lines = []
    def write(self, line):
        self.lines.append([line, [object()]][0])
sink = Sink()
writer = _csv.writer(sink, delimiter=';', quoting=_csv.QUOTE_NONNUMERIC)
writer.writerows([['a;b', 1, 2.5, None], ['q"x', 'line\nbreak']])
assert sink.lines == ['"a;b";1;2.5;""\r\n', '"q""x";"line\nbreak"\r\n'], sink.lines
reader = _csv.reader(sink.lines, delimiter=';', quoting=_csv.QUOTE_NONNUMERIC)
assert list(reader) == [['a;b', 1.0, 2.5, ''], ['q"x', 'line\nbreak']]
assert reader.line_num == 2
_csv.register_dialect('stress', delimiter='|', quotechar="'")
assert _csv.get_dialect('stress').quotechar == "'"
_csv.unregister_dialect('stress')
"#;
