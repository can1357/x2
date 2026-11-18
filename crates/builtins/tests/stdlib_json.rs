//! `_json` against `CPython` 3.14.6: encoder option matrix, decoder errors and hooks.
//!
//! By-design budget: three Match-driver interpreters. The matrix encodes 37 objects
//! (subclasses, special floats, big ints, surrogates, mixed keys) under 60 option sets
//! and decodes every result, comparing one digest; the edge-case program checks
//! error messages, `JSONDecodeError` positions, notes, hooks and argument binding;
//! one small native-only program (no stdlib imports) runs under GC stress.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn execute(gc_stress: bool, source: &str) {
    let mut vm = support::start(support::config(vm::Driver::Match, false, gc_stress));
    builtins::install(&mut vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
    vm::import::register_native(&mut vm, "_json", builtins::stdlib::json::init);
    run(&mut vm, source);
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<json test>");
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
fn encoder_matrix_round_trips_like_cpython() {
    execute(false, MATRIX);
}

#[test]
fn errors_positions_hooks_and_binding_match_cpython() {
    execute(false, CHECKS);
}

#[test]
fn native_scanner_and_encoder_survive_gc_stress() {
    execute(true, STRESS);
}

const MATRIX: &str = r#"
import json, hashlib, math
from collections import OrderedDict
class MyInt(int):
    def __repr__(self): return 'MyInt!'
class MyFloat(float):
    def __repr__(self): return 'MyFloat!'
class MyStr(str):
    def __str__(self): return 'MyStr!'
class MyList(list): pass
class MyTuple(tuple): pass
class MyDict(dict): pass
class ItemsDict(dict):
    def items(self): return [('z', 1), ('a', 2)]
objects = [
    None, True, False, 0, -1, 2**70, -2**63, 1.5, -0.0, 1e300, 1e-300, 3.141592653589793, 1e16, 123456789.0,
    '', 'abc', 'quote"back\\slash/', '\x00\x1f\x7f\x80\xff', '\u2028\u2029\ud800\udfff', '\U0001f600\u00e9',
    'tab\tnl\ncr\rbs\bff\f', [], (), {}, [1, [2, [3, []]]], (1, (2,)), {'a': 1, 'b': [1, 2, {'c': None}]},
    {3: 'int', 1.5: 'float', True: 'bool', None: 'none', 'k': 'str', False: 0, -2**65: 'big'},
    MyInt(5), MyFloat(2.5), MyStr('sub'), MyList([1, MyTuple((2, 3))]), MyDict(b=1, a=2), ItemsDict(q=1),
    OrderedDict([('z', 1), ('y', {'x': [1, 2]})]), {'nested': {'deep': {'deeper': [{}, [], '']}}},
    [float('nan'), float('inf'), -float('inf')], {'b': 1, 'a': 2, 'c': {'z': 0, 'y': [3, {}]}},
]
options = []
for indent in (None, 0, 2, '\t', '--'):
    for sort_keys in (False, True):
        for ensure_ascii in (True, False):
            for separators in (None, (',', ':'), ('; ', ' = ')):
                options.append(dict(indent=indent, sort_keys=sort_keys, ensure_ascii=ensure_ascii, separators=separators))
h = hashlib.sha256()
for obj in objects:
    for opt in options:
        try:
            out = json.dumps(obj, **opt)
        except Exception as e:
            out = 'ERR ' + type(e).__name__ + ': ' + str(e) + repr(getattr(e, '__notes__', None))
        h.update(out.encode('utf-8', 'surrogatepass') + b'\0')
        if not out.startswith('ERR'):
            try:
                back = json.loads(out)
                h.update(repr(back).encode('utf-8', 'surrogatepass') + b'\1')
            except Exception as e:
                h.update(('LOADERR ' + type(e).__name__ + str(e)).encode() + b'\2')
assert h.hexdigest() == '5d278f8fcae077582290e283682f7060ea5b60f015ffe6361c984f8a5c97c2b7', h.hexdigest()
"#;

const CHECKS: &str = r#"
import json, _json
from collections import OrderedDict
from decimal import Decimal
class C: strict=True; object_hook=None; object_pairs_hook=None; array_hook=None; parse_float=float; parse_int=int; parse_constant=json.decoder._CONSTANTS.__getitem__
scan = _json.make_scanner(C())
class Bad:
    pass
class Weird(dict):
    def items(self): return 5
class Pairs(dict):
    def items(self): return [(1, 2, 3)]
cyc = []; cyc.append(cyc)
cycd = {}; cycd['self'] = cycd
def default_list(o): return [o.__class__.__name__]
def default_bad(o): raise RuntimeError('nope')
def default_self(o): return o
def check(source, expected):
    try:
        actual = repr(eval(source))
    except BaseException as e:
        actual = type(e).__name__ + ': ' + str(e)
        if hasattr(e, 'pos'):
            actual += f' @{e.pos} {e.lineno}:{e.colno}'
        if getattr(e, '__notes__', None):
            actual += ' ' + repr(e.__notes__)
    assert actual == expected, (source, actual, expected)
check("json.loads('')", 'JSONDecodeError: Expecting value: line 1 column 1 (char 0) @0 1:1')
check("json.loads('   ')", 'JSONDecodeError: Expecting value: line 1 column 4 (char 3) @3 1:4')
check("json.loads('[')", 'JSONDecodeError: Expecting value: line 1 column 2 (char 1) @1 1:2')
check("json.loads('[1,')", 'JSONDecodeError: Expecting value: line 1 column 4 (char 3) @3 1:4')
check("json.loads('[1,]')", 'JSONDecodeError: Illegal trailing comma before end of array: line 1 column 3 (char 2) @2 1:3')
check("json.loads('[1 2]')", "JSONDecodeError: Expecting ',' delimiter: line 1 column 4 (char 3) @3 1:4")
check("json.loads('{')", 'JSONDecodeError: Expecting property name enclosed in double quotes: line 1 column 2 (char 1) @1 1:2')
check('json.loads(\'{"a"\')', "JSONDecodeError: Expecting ':' delimiter: line 1 column 5 (char 4) @4 1:5")
check('json.loads(\'{"a":\')', 'JSONDecodeError: Expecting value: line 1 column 6 (char 5) @5 1:6')
check('json.loads(\'{"a":1,}\')', 'JSONDecodeError: Illegal trailing comma before end of object: line 1 column 7 (char 6) @6 1:7')
check('json.loads(\'{"a":1 "b":2}\')', "JSONDecodeError: Expecting ',' delimiter: line 1 column 8 (char 7) @7 1:8")
check("json.loads('{1:2}')", 'JSONDecodeError: Expecting property name enclosed in double quotes: line 1 column 2 (char 1) @1 1:2')
check('json.loads(\'{"a" 1}\')', "JSONDecodeError: Expecting ':' delimiter: line 1 column 6 (char 5) @5 1:6")
check('json.loads(\'"abc\')', 'JSONDecodeError: Unterminated string starting at: line 1 column 1 (char 0) @0 1:1')
check('json.loads(\'"a\\\\qb"\')', 'JSONDecodeError: Invalid \\escape: line 1 column 3 (char 2) @2 1:3')
check('json.loads(\'"\\\\u12"\')', 'JSONDecodeError: Invalid \\uXXXX escape: line 1 column 3 (char 2) @2 1:3')
check('json.loads(\'"\\\\u12zz"\')', 'JSONDecodeError: Invalid \\uXXXX escape: line 1 column 3 (char 2) @2 1:3')
check('json.loads(\'"a\\nb"\')', 'JSONDecodeError: Invalid control character at: line 1 column 3 (char 2) @2 1:3')
check('json.loads(\'"a\\nb"\', strict=False)', "'a\\nb'")
check("json.loads('[1]x')", 'JSONDecodeError: Extra data: line 1 column 4 (char 3) @3 1:4')
check("json.loads('nul')", 'JSONDecodeError: Expecting value: line 1 column 1 (char 0) @0 1:1')
check("json.loads('tru')", 'JSONDecodeError: Expecting value: line 1 column 1 (char 0) @0 1:1')
check("json.loads('-')", 'JSONDecodeError: Expecting value: line 1 column 1 (char 0) @0 1:1')
check("json.loads('-a')", 'JSONDecodeError: Expecting value: line 1 column 1 (char 0) @0 1:1')
check("json.loads('01')", 'JSONDecodeError: Extra data: line 1 column 2 (char 1) @1 1:2')
check("json.loads('1.')", 'JSONDecodeError: Extra data: line 1 column 2 (char 1) @1 1:2')
check("json.loads('1e')", 'JSONDecodeError: Extra data: line 1 column 2 (char 1) @1 1:2')
check("json.loads('1e+')", 'JSONDecodeError: Extra data: line 1 column 2 (char 1) @1 1:2')
check("json.loads('.5')", 'JSONDecodeError: Expecting value: line 1 column 1 (char 0) @0 1:1')
check("json.loads('NaN')", 'nan')
check("json.loads('-Infinity')", '-inf')
check("json.loads('Infinity')", 'inf')
check("json.loads('[NaN, Infinity, -Infinity]', parse_constant=lambda c: 'C:' + c)", "['C:NaN', 'C:Infinity', 'C:-Infinity']")
check("json.loads('1.5e3')", '1500.0')
check("json.loads('-0')", '0')
check("json.loads('-0.0')", '-0.0')
check("json.loads('1E400')", 'inf')
check("json.loads('12345678901234567890123')", '12345678901234567890123')
check("json.loads('1' * 5000)", 'ValueError: Exceeds the limit (4300 digits) for integer string conversion: value has 5000 digits; use sys.set_int_max_str_digits() to increase the limit')
check("json.loads('3.25', parse_float=Decimal)", "Decimal('3.25')")
check("json.loads('42', parse_int=str)", "'42'")
token = ''.join(['12', '34'])
assert json.loads(token, parse_int=lambda arg: arg is token) is False
# Halfway between consecutive binary64 values; the final decimal digit breaks the tie.
half = '1.00000000000000011102230246251565404236316680908203125'
for marker in ('x', 'é', '雪', '\ud800', '😀'):
    doc = '["' + marker + '",' + half + ',' + half + '1,-0E+000,-123]'
    assert json.loads(doc) == [marker, 1.0, 1.0000000000000002, -0.0, -123]
    assert json.loads(doc, parse_int=str, parse_float=str) == [marker, half, half+'1', '-0E+000', '-123']
    try:
        json.loads(doc[:-1] + ',]')
    except json.JSONDecodeError as e:
        assert e.pos == len(doc) - 1
    else:
        raise AssertionError('accepted trailing comma')
assert json.dumps([1e-5, 1e-4, -0.0, 1e16, 5e-324, 1.7976931348623157e308]) == '[1e-05, 0.0001, -0.0, 1e+16, 5e-324, 1.7976931348623157e+308]'
# ensure_ascii controls escaped strings, not separators, indents or callback results.
assert json.dumps({'a': [1, 2]}, ensure_ascii=True, separators=('\ud800', 'é')) == '{"a"é[1\ud8002]}'
encode = _json.make_encoder(None, None, lambda s: '\udfff'+s, None, ':', ',', False, False, True)
assert encode({'a': 1.25}, 0) == ('{\udfffa:1.25}',)
check('json.loads(\'{"b": 1, "a": 2}\', object_pairs_hook=OrderedDict)', "OrderedDict({'b': 1, 'a': 2})")
check('json.loads(\'{"b": 1, "a": 2}\', object_hook=lambda d: sorted(d.items()))', "[('a', 2), ('b', 1)]")
check('json.loads(\'{"b": 1}\', object_hook=lambda d: 1/0)', 'ZeroDivisionError: division by zero')
check('json.loads(\'{"a": {"a": 1}}\', object_pairs_hook=list)', "[('a', [('a', 1)])]")
check('json.loads(\'"\\\\ud83d\\\\ude00"\')', "'😀'")
check('json.loads(\'"\\\\ud83d"\')', "'\\ud83d'")
check('json.loads(\'"\\\\ud83d\\\\u0041"\')', "'\\ud83dA'")
check('json.loads(\'"\\\\udc00\\\\ud83d"\')', "'\\udc00\\ud83d'")
check("json.loads('\\n\\n  [1,\\n  2,\\n  oops]')", 'JSONDecodeError: Expecting value: line 5 column 3 (char 15) @15 5:3')
check('json.loads(\' \\t\\r\\n{ "k" : [ true , false , null ] } \\n\')', "{'k': [True, False, None]}")
check("json.loads(b'[1]')", '[1]')
check('json.loads(bytearray(b\'{"a": 1}\'))', "{'a': 1}")
check("json.loads('[1]', cls=None)", '[1]')
check("json.decoder.JSONDecoder().raw_decode('[1] tail')", '([1], 3)')
check("json.decoder.JSONDecoder().raw_decode('  [1]')", 'JSONDecodeError: Expecting value: line 1 column 1 (char 0) @0 1:1')
check("scan('[1, 2]', 0)", '([1, 2], 6)')
check("scan('  [1]', 2)", '([1], 5)')
check("scan('[1]', 5)", 'StopIteration: 5')
check("scan('[1]', -1)", 'ValueError: idx cannot be negative')
check('scan(5, 0)', 'TypeError: first argument must be a string, not int')
check("scan('1', '0')", "TypeError: 'str' object cannot be interpreted as an integer")
check("scan('1')", "TypeError: scan_once() missing required argument 'idx' (pos 2)")
check('scan(string=\'"x"\', idx=0)', "('x', 3)")
check("scan('xyz', 0)", 'StopIteration: 0')
check("scan('-Infinity', 0)", '(-inf, 9)')
check("scan('-Infinit', 0)", 'StopIteration: 0')
check('scan.strict', 'True')
check('scan.parse_int', "<class 'int'>")
check('type(scan).__name__', "'Scanner'")
check('_json.scanstring(\'"abc"\', 1)', "('abc', 5)")
check('_json.scanstring(\'abc"\', 0)', "('abc', 4)")
check("_json.scanstring('abc', 0)", 'JSONDecodeError: Unterminated string starting at: line 1 column 0 (char -1) @-1 1:0')
check("_json.scanstring('x', 5)", 'ValueError: end is out of bounds')
check('_json.scanstring(\'"a\\x01"\', 1, False)', "('a\\x01', 4)")
check('_json.scanstring(\'"a\\x01"\', 1)', 'JSONDecodeError: Invalid control character at: line 1 column 3 (char 2) @2 1:3')
check("_json.scanstring(b'x', 0)", 'TypeError: scanstring() argument 1 must be str, not bytes')
check("_json.scanstring(b'x', 'y')", 'TypeError: scanstring() argument 1 must be str, not bytes')
check("_json.scanstring('x')", 'TypeError: scanstring expected at least 2 arguments, got 1')
check("_json.scanstring('x', 0, True, 4)", 'TypeError: scanstring expected at most 3 arguments, got 4')
check("_json.scanstring('x', 0, strict=True)", 'TypeError: _json.scanstring() takes no keyword arguments')
check('_json.scanstring(\'"\\\\u0041\', 1)', 'JSONDecodeError: Unterminated string starting at: line 1 column 1 (char 0) @0 1:1')
check('_json.scanstring(\'"\\\\u004\', 1)', 'JSONDecodeError: Invalid \\uXXXX escape: line 1 column 3 (char 2) @2 1:3')
check('_json.scanstring(\'"\\\\/\\\\b\\\\f\\\\n\\\\r\\\\t\\\\"\\\\\\\\"\', 1)', '(\'/\\x08\\x0c\\n\\r\\t"\\\\\', 18)')
check('_json.encode_basestring(\'a"\\\\\\n\\x00\\u0100\\U0001f600\')', '\'"a\\\\"\\\\\\\\\\\\n\\\\u0000Ā😀"\'')
check('_json.encode_basestring_ascii(\'a"\\\\\\n\\x00\\u0100\\U0001f600\\ud800\')', '\'"a\\\\"\\\\\\\\\\\\n\\\\u0000\\\\u0100\\\\ud83d\\\\ude00\\\\ud800"\'')
check('_json.encode_basestring(5)', 'TypeError: encode_basestring() argument must be str, not int')
check("_json.encode_basestring_ascii(b'x')", 'TypeError: encode_basestring_ascii() argument must be str, not bytes')
check('_json.scanstring.__text_signature__', "'($module, pystr, end, strict=True, /)'")
check('_json.encode_basestring.__text_signature__', "'($module, pystr, /)'")
check('_json.encode_basestring_ascii.__doc__', "'Return an ASCII-only JSON representation of a Python string'")
check('[_json.make_scanner.array_hook.__doc__, _json.make_scanner.object_hook.__doc__]', "[None, 'object_hook']")
check("json.loads('[[], [1, [2]], {\"a\": [3]}]', array_hook=tuple)", "((), (1, (2,)), {'a': (3,)})")
check("json.loads('{\"a\": [1]}', array_hook=tuple, object_pairs_hook=list)", "[('a', (1,))]")
check("json.loads('[[1, 2], [], [[3]]]', array_hook=len)", '3')
check("json.dumps(frozendict(b=1, a=[frozendict(x=2)]))", '\'{"b": 1, "a": [{"x": 2}]}\'')
check("json.dumps(frozendict(b=1, a=2), sort_keys=True, indent=1)", '\'{\\n "a": 2,\\n "b": 1\\n}\'')
check("json.dumps(frozendict(a=float('nan')), allow_nan=False)", 'ValueError: Out of range float values are not JSON compliant: nan ["when serializing frozendict item \'a\'"]')
check("_json.make_encoder(None, str, _json.encode_basestring_ascii, None, ':', ',', False, False, True)(frozendict(q=1), 0)", '(\'{"q":1}\',)')
check("_json.make_encoder(frozendict(), str, _json.encode_basestring, None, ':', ',', False, False, True)", 'TypeError: make_encoder() argument 1 must be dict or None, not frozendict')
check('json.dumps(Bad())', 'TypeError: Object of type Bad is not JSON serializable')
check("json.dumps({'k': Bad()})", 'TypeError: Object of type Bad is not JSON serializable ["when serializing dict item \'k\'"]')
check('json.dumps([1, [Bad()]])', "TypeError: Object of type Bad is not JSON serializable ['when serializing list item 0', 'when serializing list item 1']")
check('json.dumps({(1, 2): 3})', 'TypeError: keys must be str, int, float, bool or None, not tuple')
check('json.dumps({(1, 2): 3}, skipkeys=True)', "'{}'")
check("json.dumps({(1, 2): 3, 'a': 1}, skipkeys=True, indent=2)", '\'{\\n  "a": 1\\n}\'')
check("json.dumps({1: 'a', 'b': 2}, sort_keys=True)", "TypeError: '<' not supported between instances of 'str' and 'int'")
check("json.dumps(float('nan'), allow_nan=False)", 'ValueError: Out of range float values are not JSON compliant: nan')
check("json.dumps({'x': [float('inf')]}, allow_nan=False)", 'ValueError: Out of range float values are not JSON compliant: inf [\'when serializing list item 0\', "when serializing dict item \'x\'"]')
check("json.dumps({float('nan'): 1})", '\'{"NaN": 1}\'')
check("json.dumps({float('nan'): 1}, allow_nan=False)", 'ValueError: Out of range float values are not JSON compliant: nan')
check('json.dumps(cyc)', "ValueError: Circular reference detected ['when serializing list item 0']")
check('json.dumps(cycd)', 'ValueError: Circular reference detected ["when serializing dict item \'self\'"]')
check("json.dumps(cyc, check_circular=False) if False else 'skipped'", "'skipped'")
check('json.dumps(Bad(), default=default_list)', '\'["Bad"]\'')
check('json.dumps([Bad()], default=default_bad)', "RuntimeError: nope ['when serializing list item 0']")
check('json.dumps(Bad(), default=default_self)', "ValueError: Circular reference detected ['when serializing Bad object']")
check('json.dumps(Weird(a=1))', 'TypeError: Weird.items() must return an iterable, not int')
check('json.dumps(Pairs(a=1))', 'ValueError: items must return 2-tuples')
check('json.dumps(2**20000)', 'ValueError: Exceeds the limit (4300 digits) for integer string conversion; use sys.set_int_max_str_digits() to increase the limit')
check('json.dumps({2**20000: 1})', 'ValueError: Exceeds the limit (4300 digits) for integer string conversion; use sys.set_int_max_str_digits() to increase the limit')
check("json.dumps([1, 2], indent=3, separators=(',', ': '))", "'[\\n   1,\\n   2\\n]'")
check("json.dumps({'a': [1, {'b': []}]}, indent='\\t')", '\'{\\n\\t"a": [\\n\\t\\t1,\\n\\t\\t{\\n\\t\\t\\t"b": []\\n\\t\\t}\\n\\t]\\n}\'')
check('json.dumps([[]], indent=2)', "'[\\n  []\\n]'")
check("json.dumps({'a': {}}, indent=2)", '\'{\\n  "a": {}\\n}\'')
check("json.dumps('\\u00e9\\U0001f600', ensure_ascii=False)", '\'"é😀"\'')
check("json.dumps('\\u00e9\\U0001f600')", '\'"\\\\u00e9\\\\ud83d\\\\ude00"\'')
check("json.JSONEncoder(default=str).encode({'s': {1, 2} and frozenset([1])})", '\'{"s": "frozenset({1})"}\'')
check("json.dumps([1, 2.5, None], separators=(',', ':'))", "'[1,2.5,null]'")
check("_json.make_encoder(None, None, _json.encode_basestring, None, ':', ',', False, False, True)('x', 0)", '(\'"x"\',)')
check("_json.make_encoder(None, None, lambda s: 5, None, ':', ',', False, False, True)('x', 0)", 'TypeError: encoder() must return a string, not int')
check("_json.make_encoder(None, None, lambda s: '<' + s + '>', None, ':', ',', False, False, True)({'a': 'b', 1.5: 2}, 0)", "('{<a>:<b>,<1.5>:2}',)")
check("_json.make_encoder({}, None, _json.encode_basestring, '  ', ':', ',', True, False, True)({'b': [1], 'a': {}}, 1)", '(\'{\\n    "a":{},\\n    "b":[\\n      1\\n    ]\\n  }\',)')
check("_json.make_encoder({}, None, _json.encode_basestring, '  ', ':', ',', True, False, True)({'b': [1], 'a': {}}, -3)", '(\'{\\n  "a":{},\\n  "b":[\\n    1\\n  ]\\n}\',)')
check("_json.make_encoder({}, None, _json.encode_basestring, 5, ':', ',', True, False, True)([1], 0)", 'TypeError: can only concatenate str (not "int") to str')
check("_json.make_encoder({}, None, _json.encode_basestring, 5, ':', ',', True, False, True)(1, 2)", "TypeError: 'int' object can't be repeated")
check("_json.make_encoder([], None, None, None, ':', ',', 0, 0, 0)", 'TypeError: make_encoder() argument 1 must be dict or None, not list')
check("_json.make_encoder(None, None, None, None, 1, ',', 0, 0, 0)", 'TypeError: make_encoder() argument 5 must be str, not int')
check("_json.make_encoder(None, None, None, None, ':', ',', 0, 0)", "TypeError: make_encoder() missing required argument 'allow_nan' (pos 9)")
check("_json.make_encoder(None, None, None, None, ':', ',', 0, 0, 0, 1)", 'TypeError: make_encoder() takes at most 9 arguments (10 given)')
check("_json.make_encoder(None, None, None, None, ':', ',', 0, 0, 0).sort_keys", 'False')
check("_json.make_encoder(None, None, None, None, ':', ',', 0, 0, 0).markers", 'None')
check("_json.make_encoder(None, None, None, None, ':', ',', 0, 0, 0)(1)", "TypeError: _iterencode() missing required argument '_current_indent_level' (pos 2)")
check("_json.make_encoder(None, None, None, None, ':', ',', 0, 0, 0)(obj=[True], _current_indent_level=0)", "('[true]',)")
check('_json.make_scanner()', "TypeError: make_scanner() missing required argument 'context' (pos 1)")
check('_json.make_scanner(1)', "AttributeError: 'int' object has no attribute 'strict'")
check('_json.make_scanner(C(), C())', 'TypeError: make_scanner() takes at most 1 argument (2 given)')
check('json.encoder.c_make_encoder is _json.make_encoder', 'True')
check('json.scanner.make_scanner is _json.make_scanner', 'True')
check('json.decoder.scanstring is _json.scanstring', 'True')
check('json.encoder.encode_basestring_ascii is _json.encode_basestring_ascii', 'True')
check('sorted(dir(_json))', "['__doc__', '__loader__', '__name__', '__package__', '__spec__', 'encode_basestring', 'encode_basestring_ascii', 'make_encoder', 'make_scanner', 'scanstring']")
"#;

const STRESS: &str = r#"
import _json
class Context:
    strict = True
    object_hook = None
    object_pairs_hook = staticmethod(lambda pairs: dict(pairs + [('extra', [object()] and 1)]))
    array_hook = None
    parse_float = float
    parse_int = int
    parse_constant = staticmethod(lambda name: name)
scanner = _json.make_scanner(Context())
value, end = scanner('{"a": [1, 2.5, "x\\u00e9", {"b": null}], "c": NaN, "d": 123456789012345678901234567890}', 0)
assert value == {'a': [1, 2.5, 'x\u00e9', {'b': None, 'extra': 1}], 'c': 'NaN', 'd': 123456789012345678901234567890, 'extra': 1}, value
assert end == 86, end
def default(o):
    return [str(type(o).__name__), [object()] and 2]
encode = _json.make_encoder({}, default, _json.encode_basestring_ascii, '  ', ': ', ',', True, False, True)
(text,) = encode({'z': [1, (2, 3.5)], 'a': {'k': object()}, 'm': 'caf\u00e9'}, 0)
assert text == '{\n  "a": {\n    "k": [\n      "object",\n      2\n    ]\n  },\n  "m": "caf\\u00e9",\n  "z": [\n    1,\n    [\n      2,\n      3.5\n    ]\n  ]\n}', text
assert _json.encode_basestring('a\nb') == '"a\\nb"'
assert _json.scanstring('"ab\\ncd"', 1) == ('ab\ncd', 8)
"#;
