//! `_json` against `CPython` 3.14.6: encoder option matrix, decoder errors and hooks.
//!
//! By-design budget: five Match-driver interpreters. The matrix encodes 37 objects
//! (subclasses, special floats, big ints, surrogates, mixed keys) under 60 option sets
//! and decodes every result, comparing one digest; the edge-case program checks
//! error messages, `JSONDecodeError` positions, notes, hooks and argument binding;
//! one small native-only program (no stdlib imports) runs under GC stress; the last program
//! checks what x2's own `json` package changed (ADR 0165): `decode` through `_json.decode`
//! with its fallbacks, and the patterns made on first use.
//! The scanner program decodes 4,000 generated documents (valid and broken, narrow and wide,
//! every number form, whitespace runs around the sixteen-byte blocks) with four decoder
//! configurations and compares one digest of the results and errors, then checks key
//! identity across the key cache and a decoder re-entered from its own hook.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn execute(gc_stress: bool, source: &str) {
    let mut interp = support::start(support::config(vm::Driver::Match, false, gc_stress));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "_json", builtins::stdlib::json::init);
    run(vm, source);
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

#[test]
fn owned_package_decodes_and_makes_patterns_like_cpython() {
    execute(false, OWNED);
}

#[test]
fn scanner_decodes_generated_documents_like_cpython() {
    execute(false, SCANNER);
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
# CPython's names and `decode`, which x2's own `json.decoder` calls (ADR 0165).
check('sorted(dir(_json))', "['__doc__', '__loader__', '__name__', '__package__', '__spec__', 'decode', 'encode_basestring', 'encode_basestring_ascii', 'make_encoder', 'make_scanner', 'scanstring']")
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

const OWNED: &str = r#"
import sys
import json
import json.decoder, json.encoder, json.scanner
OWNED = getattr(json.decoder, 'c_decode', None) is not None
if OWNED:
    import _json
    assert 're' not in sys.modules, 'import json imported re'
    assert json.decoder.c_decode is _json.decode
    for module, names in ((json.decoder, ('FLAGS', 'HEXDIGITS', 'STRINGCHUNK', 'WHITESPACE')),
                          (json.scanner, ('NUMBER_RE',)),
                          (json.encoder, ('ESCAPE', 'ESCAPE_ASCII', 'HAS_UTF8'))):
        for name in names:
            assert name not in vars(module), name

def error(function, *args, **kwargs):
    try:
        function(*args, **kwargs)
    except Exception as e:
        return e
    raise AssertionError('no error')

# decode: whitespace, the two errors, their chaining.
assert json.loads(' \t\n\r[1, 2.5, {"a": null}] \n\r\t ') == [1, 2.5, {'a': None}]
assert json.loads('"x"') == 'x' and json.loads(' 7 ') == 7
for doc, message, pos, lineno, colno in (
    ('', 'Expecting value', 0, 1, 1),
    (' \n ', 'Expecting value', 3, 2, 2),
    ('[1] x', 'Extra data', 4, 1, 5),
    ('[1]\n\n  ]', 'Extra data', 7, 3, 3),
    ('nul', 'Expecting value', 0, 1, 1),
    ('\n\n  -', 'Expecting value', 4, 3, 3),
    ('[1,]', 'Illegal trailing comma before end of array', 2, 1, 3),
    ('{"a" 1}', "Expecting ':' delimiter", 5, 1, 6),
    ('["a', 'Unterminated string starting at', 1, 1, 2),
):
    for decode in (json.loads, json.JSONDecoder().decode, json.JSONDecoder(strict=False).decode):
        e = error(decode, doc)
        assert type(e) is json.JSONDecodeError, (doc, e)
        assert (e.msg, e.pos, e.lineno, e.colno, e.doc) == (message, pos, lineno, colno, doc), (doc, e)
        assert str(e) == f'{message}: line {lineno} column {colno} (char {pos})'
        if message == 'Expecting value':
            assert type(e.__context__) is StopIteration and e.__context__.value == pos, doc
            assert e.__suppress_context__ is True and e.__cause__ is None
        else:
            assert e.__context__ is None and e.__suppress_context__ is False, (doc, e.__context__)
e = error(json.loads, '\ufeff[]')
assert (e.msg, e.pos) == ('Unexpected UTF-8 BOM (decode using utf-8-sig)', 0)

# decode: what is not a str goes through the regular expression, as in CPython.
decoder = json.JSONDecoder()
for value, message in ((b'1', 'cannot use a string pattern on a bytes-like object'),
                       (bytearray(b'[]'), 'cannot use a string pattern on a bytes-like object'),
                       (1, "expected string or bytes-like object, got 'int'"),
                       (None, "expected string or bytes-like object, got 'NoneType'")):
    e = error(decoder.decode, value)
    assert type(e) is TypeError and str(e) == message, (value, e)
class Text(str):
    pass
assert decoder.decode(Text(' {"k": [true]} ')) == {'k': [True]}
assert json.loads(b' [1] ') == [1] and json.loads(bytearray(b'"\xc3\xa9"')) == '\xe9'
assert json.loads('[1]'.encode('utf-16')) == [1]

# decode: overriding raw_decode or scan_once is honoured, per class and per instance.
calls = []
class Raw(json.JSONDecoder):
    def raw_decode(self, s, idx=0):
        calls.append(('raw', idx))
        return super().raw_decode(s, idx)
assert Raw().decode('  [1]  ') == [1] and calls == [('raw', 2)]
assert json.loads(' 2', cls=Raw) == 2 and calls[-1] == ('raw', 1)
plain = json.JSONDecoder()
plain.raw_decode = lambda s, idx=0: ('instance', len(s))
assert plain.decode('[1, 2]') == 'instance'
del plain.raw_decode
assert plain.decode('[1, 2]') == [1, 2]
plain.scan_once = lambda s, idx: ('scan', idx + 3)
assert plain.decode(' [] ') == 'scan'
plain.scan_once = json.scanner.py_make_scanner(plain)
assert plain.decode(' [1, {"a": "b"}] ') == [1, {'a': 'b'}]
e = error(plain.decode, '[1] 2')
assert (e.msg, e.pos) == ('Extra data', 4)
class Watch(json.JSONDecoder):
    seen = []
    def __getattribute__(self, name):
        Watch.seen.append(name)
        return super().__getattribute__(name)
assert Watch().decode('[]') == [] and Watch.seen[-2:] == ['raw_decode', 'scan_once'], Watch.seen
class Short(json.JSONDecoder):
    def raw_decode(self, s, idx=0):
        return 'value', 1
e = error(Short().decode, 'abc')
assert (e.msg, e.pos) == ('Extra data', 1)
class Bad(json.JSONDecoder):
    def raw_decode(self, s, idx=0):
        return 'only'
e = error(Bad().decode, 'abc')
assert type(e) is ValueError and str(e) == 'too many values to unpack (expected 2)', e
original = json.JSONDecoder.raw_decode
json.JSONDecoder.raw_decode = lambda self, s, idx=0: ('patched', len(s))
try:
    assert json.loads('[1]') == 'patched' and json.JSONDecoder().decode('{}') == 'patched'
finally:
    json.JSONDecoder.raw_decode = original
assert json.loads('[1]') == [1]
assert decoder.decode(' [1] ', _w=json.decoder.WHITESPACE.match) == [1]

# decode: hooks and the scanner's own errors pass through.
assert json.loads(' {"a": [1.5, 2]} ', object_hook=lambda d: sorted(d.items()), parse_float=str,
                  parse_int=lambda t: -int(t)) == [('a', ['1.5', -2])]
assert json.loads(' [[], [1]] ', array_hook=tuple) == ((), (1,))
assert json.loads('[NaN]', parse_constant=lambda name: name * 2) == ['NaNNaN']
def stop(pairs):
    raise StopIteration(1)
e = error(json.loads, ' {}', object_pairs_hook=stop)
assert (type(e), e.msg, e.pos) == (json.JSONDecodeError, 'Expecting value', 1)
def boom(d):
    raise KeyError('hook')
e = error(json.loads, '{}', object_hook=boom)
assert type(e) is KeyError and e.args == ('hook',)
e = error(json.JSONDecoder().scan_once, '', 0)
assert type(e) is StopIteration and e.value == 0

# The patterns exist once asked for, and missing names fail as on any module.
import re
assert 're' in sys.modules
flags = re.VERBOSE | re.MULTILINE | re.DOTALL
assert json.decoder.FLAGS == flags and type(json.decoder.FLAGS) is re.RegexFlag
assert (json.decoder.WHITESPACE.pattern, json.decoder.WHITESPACE.flags & flags) == ('[ \\t\\n\\r]*', flags)
assert json.decoder.STRINGCHUNK.pattern == '(.*?)(["\\\\\\x00-\\x1f])'
assert json.decoder.HEXDIGITS.pattern == '[0-9A-Fa-f]{4}'
assert json.scanner.NUMBER_RE.pattern == '(-?(?:0|[1-9][0-9]*))(\\.[0-9]+)?([eE][-+]?[0-9]+)?'
assert json.scanner.NUMBER_RE.flags & flags == flags
assert json.encoder.ESCAPE.pattern == '[\\x00-\\x1f\\\\"\\b\\f\\n\\r\\t]'
assert json.encoder.ESCAPE_ASCII.pattern == '([\\\\"]|[^\\ -~])'
assert json.encoder.HAS_UTF8.pattern == b'[\x80-\xff]'
from json.decoder import WHITESPACE, STRINGCHUNK
assert WHITESPACE is json.decoder.WHITESPACE and 'WHITESPACE' in vars(json.decoder)
for module in (json.decoder, json.encoder, json.scanner):
    e = error(getattr, module, 'nope')
    assert type(e) is AttributeError and str(e) == f"module '{module.__name__}' has no attribute 'nope'", e
e = error(getattr, json, 'nope')
assert type(e) is AttributeError and str(e) == "module 'json' has no attribute 'nope'", e

# The pure-Python implementations, which make their patterns themselves.
assert json.decoder.py_scanstring('"a\\u00e9\\ud83d\\ude00\\n" tail', 1) == ('a\xe9\U0001f600\n', 23)
e = error(json.decoder.py_scanstring, '"a\\x"', 1)
assert (e.msg, e.pos) == ("Invalid \\escape: 'x'", 3)
e = error(json.decoder.py_scanstring, '"\\u12"', 1)
assert (e.msg, e.pos) == ('Invalid \\uXXXX escape', 2)
scan = json.scanner.py_make_scanner(json.JSONDecoder())
assert scan(' [1, -2.5e3, {"a": null, "b": [true, false]}, "s"]', 1) == ([1, -2500.0, {'a': None, 'b': [True, False]}, 's'], 50)
assert json.decoder.JSONObject(('{ "a" : 1 , "b":[ ] }', 1), True, scan, None, None) == ({'a': 1, 'b': []}, 21)
assert json.decoder.JSONArray(('[ 1 , [ ] ]', 1), scan, None) == ([1, []], 11)
assert json.encoder.py_encode_basestring('a"\\\n\x00\xe9') == '"a\\"\\\\\\n\\u0000\xe9"'
assert json.encoder.py_encode_basestring_ascii('a"\n\xe9\u20ac\U0001f600') == '"a\\"\\n\\u00e9\\u20ac\\ud83d\\ude00"'
assert json.dumps({'k': [1, 2.5, None, 'x']}) == '{"k": [1, 2.5, null, "x"]}'
assert ''.join(json.JSONEncoder(indent=1).iterencode({'k': [1, 'x']})) == '{\n "k": [\n  1,\n  "x"\n ]\n}'
assert OWNED, 'the pinned standard library json was imported, not x2\'s'
"#;

const SCANNER: &str = r#"
import json, hashlib

state = 0x2545F4914F6CDD1D
def rnd(n):
    global state
    state = (state * 6364136223846793005 + 1442695040888963407) & 0xFFFFFFFFFFFFFFFF
    return (state >> 33) % n

WS = [' ', '\n', '\t', '\r', '  ', '\n    ', ' ' * 15, ' ' * 16, ' ' * 17, '\n' + ' ' * 31, '\r\n' + '\t' * 33, '']
KEYS = ['a', 'key', 'type', 'coordinates', 'k' * 63, 'k' * 64, 'k' * 65, 'caf\xe9', 'esc\\n', 'q\\"', '\\u00e9',
        '', 'x y', 'geometry', 'properties', 'name', '\u20ac', 'id', 'Id', 'ID']
NUMBERS = ['0', '-0', '1', '-1', '12', '123456789', '9223372036854775807', '-9223372036854775808',
           '9223372036854775808', '123456789012345678901234567890', '0.0', '-0.0', '1.5', '-65.613616999999977',
           '43.420273000000009', '1e5', '1E5', '1e+5', '1e-5', '1.5e300', '1e400', '-1e400', '1e-400',
           '0.1', '0.30000000000000004', '9007199254740993', '9007199254740993.0', '5e-324', '2.5e-324',
           '1.7976931348623157e308', '1.7976931348623159e308', '123456789012345678901234567890.5',
           '0.000000000000000000000000000001234567890123456789', '1234567890123456789e-19', '4.9e-324',
           '100000000000000000000000', '1e22', '1e23', '8.5e-309', '0e0', '0E-999999999999999999999']
BROKEN = ['01', '1.', '1.e5', '1e', '1e+', '-', '--1', '+1', '.5', '1.5.5', '0x10', 'nul', 'tru', 'fals', 'NaN',
          'Infinity', '-Infinity', '-Inf', 'N', '"unterminated', '"bad\\x"', '"\\u12"', '"ctl\x01"', "'single'",
          '\x0b1', '\xa01', '\u20281', '1 2', '[1,]', '{"a":1,}', '{,}', '{"a" 1}', '{"a":}', '{1:2}', '[1 2]', '', ' ']
SCALARS = ['null', 'true', 'false', '"s"', '"caf\xe9"', '"\\ud83d\\ude00"', '"\\ud83d"', '"a\\tb"', '""', '"\u20ac"']

def value(depth):
    kind = rnd(10 if depth < 4 else 6)
    if kind < 3:
        return NUMBERS[rnd(len(NUMBERS))]
    if kind < 5:
        return SCALARS[rnd(len(SCALARS))]
    if kind == 5:
        return BROKEN[rnd(len(BROKEN))] if rnd(6) == 0 else NUMBERS[rnd(len(NUMBERS))]
    w = lambda: WS[rnd(len(WS))]
    if kind < 8:
        return '[' + w() + (',' + w()).join(value(depth + 1) + w() for _ in range(rnd(5))) + ']'
    members = []
    for _ in range(rnd(6)):
        members.append('"' + KEYS[rnd(len(KEYS))] + '"' + w() + ':' + w() + value(depth + 1) + w())
    return '{' + w() + (',' + w()).join(members) + '}'

def outcome(function, *args, **kwargs):
    try:
        return repr(function(*args, **kwargs))
    except json.JSONDecodeError as e:
        return f'JSONDecodeError({e.msg!r}, {e.pos}, {e.lineno}, {e.colno})'
    except Exception as e:
        return f'{type(e).__name__}({e})'

digest = hashlib.sha256()
decoders = [json.loads, json.JSONDecoder(strict=False).decode,
            json.JSONDecoder(parse_float=lambda t: 'F' + t, parse_int=lambda t: 'I' + t).decode,
            json.JSONDecoder(object_pairs_hook=tuple, array_hook=tuple).decode]
for case in range(4000):
    doc = WS[rnd(len(WS))] + value(0) + WS[rnd(len(WS))]
    if case % 7 == 3:
        doc = doc[:rnd(len(doc) + 1)]
    decode = decoders[case % len(decoders)]
    digest.update(outcome(decode, doc).encode('utf-8', 'surrogatepass'))
    digest.update(outcome(json.JSONDecoder().scan_once, doc, rnd(4)).encode('utf-8', 'surrogatepass'))
assert digest.hexdigest() == 'f5eaf0a3e5e2dbcf45a93770f3efa86b950c1111a1b482b4e229cec535b66c9a', digest.hexdigest()

# Equal keys of one document are one object, whatever the key cache does with them.
def same_keys(doc, loads=json.loads):
    first, second, third = loads(doc)
    for a, b, c in zip(sorted(first), sorted(second), sorted(third)):
        assert a == b == c and a is b and b is c, (a, b, c)
many = {f'key{i}': i for i in range(300)}
many.update({'k' * n: n for n in (63, 64, 65, 200)})
many.update({'caf\xe9': 1, 'tab\t': 2, 'quote"': 3, '\u20ac': 4, '': 5})
for ensure_ascii in (True, False):
    text = json.dumps([many, many, many], ensure_ascii=ensure_ascii)
    same_keys(text)
    same_keys(text)
    decoder = json.JSONDecoder()
    same_keys(text, decoder.decode)
    same_keys(' ' + text, decoder.decode)
    same_keys(text, lambda doc: decoder.scan_once(doc, 0)[0])
alternating = json.dumps([{f'key{i % 150}': i} for i in range(450)])
keys = [next(iter(d)) for d in json.loads(alternating)]
for i in range(150):
    assert keys[i] is keys[i + 150] is keys[i + 300], i

# A decoder used again inside its own hook, and after its own errors.
inner_results = []
def hook(d):
    if 'outer' in d:
        inner_results.append(nested.decode('[1, {"inner": [2, 3]}, 4]'))
        try:
            nested.decode('[1, 2, {"inner": [5, 6,')
        except json.JSONDecodeError as e:
            inner_results.append((e.msg, e.pos))
    return d
nested = json.JSONDecoder(object_hook=hook)
assert nested.decode('[0, {"a": [1, 2], "outer": [3, {"b": 4}], "z": 5}, 6]') == [0, {'a': [1, 2], 'outer': [3, {'b': 4}], 'z': 5}, 6]
assert inner_results == [[1, {'inner': [2, 3]}, 4], ('Expecting value', 23)], inner_results
plain = json.JSONDecoder()
for _ in range(3):
    try:
        plain.decode('[1, 2, [3, 4, {"a": [5, 6, }]]')
    except json.JSONDecodeError as e:
        assert (e.msg, e.pos) == ('Expecting value', 27)
    assert plain.decode('[7, [8], {"a": [9]}]') == [7, [8], {'a': [9]}]
big = json.dumps(list(range(5000)))
assert plain.decode(big) == list(range(5000)) and plain.decode('[1, [2]]') == [1, [2]]
"#;
