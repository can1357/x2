//! `unicodedata` against `CPython` 3.15.2, including the `ucd_3_2_0` view, IDNA and the
//! 3.15 block, grapheme-break, XID and `iter_graphemes` additions.
//!
//! By-design budget: four Match-driver interpreters. Property and normalization digests
//! cover a code-point sample (all of U+0000..U+07FF and every 89th/251st code point
//! above) plus generated combining sequences; the full code space is checked in the
//! `unicode` crate. The edge-case program covers argument errors, lookup, the 3.2.0
//! view and the stdlib `idna`/`punycode` codecs. One small native-only program runs
//! under GC stress.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn execute(gc_stress: bool, source: &str) {
    let mut interp = support::start(support::config(vm::Driver::Match, false, gc_stress));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "unicodedata", builtins::stdlib::unicodedata::init);
    run(vm, source);
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<unicodedata test>");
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
fn property_digests_match_cpython() {
    execute(false, PROPERTIES);
}

#[test]
fn normalization_digests_match_cpython() {
    execute(false, NORMALIZATION);
}

#[test]
fn errors_lookup_legacy_view_and_idna_match_cpython() {
    execute(false, CHECKS);
}

#[test]
fn native_results_survive_gc_stress() {
    execute(true, STRESS);
}

const PROPERTIES: &str = r"
import hashlib, unicodedata as u
def digest(db, points):
    h = hashlib.sha256()
    for cp in points:
        c = chr(cp)
        row = (db.category(c), db.bidirectional(c), db.combining(c), db.east_asian_width(c),
               db.mirrored(c), db.decomposition(c), db.decimal(c, None), db.digit(c, None),
               db.numeric(c, None), db.name(c, None))
        h.update(repr(row).encode('utf-8', 'surrogatepass'))
    return h.hexdigest()
points = list(range(0, 0x800)) + list(range(0x800, 0x110000, 89))
assert digest(u, points) == 'd6e81a7c7b65d27ae6038339f9cc10f62414694f024f42abb547be4c4ed3713b', 'current properties'
assert digest(u.ucd_3_2_0, points) == '566285320e19c10ab5ea2da69b28fc6f3d19a90288fe8aac4252f4fd227604e1', 'ucd_3_2_0 properties'
";

const NORMALIZATION: &str = r"
import hashlib, unicodedata as u
def digest(db, texts):
    h = hashlib.sha256()
    for text in texts:
        for form in ('NFC', 'NFD', 'NFKC', 'NFKD'):
            h.update(db.normalize(form, text).encode('utf-8', 'surrogatepass'))
            h.update(b'\x01' if db.is_normalized(form, text) else b'\x00')
    return h.hexdigest()
texts = [chr(cp) for cp in range(0x80, 0x3400, 3)] + [chr(cp) for cp in range(0x3400, 0x110000, 251)]
pool = [chr(cp) for cp in [0x41, 0x61, 0x300, 0x301, 0x316, 0x327, 0x323, 0x302, 0x308, 0x1100, 0x1161, 0x11a8, 0xac00, 0xc5, 0x1e0a, 0x212b, 0xfb01, 0x2f868, 0xf951, 0x0b47, 0x0b3e, 0x0344, 0x05b8, 0x05b9, 0x0f71, 0x0f72]]
state = 12345
for _ in range(600):
    state = (state * 1103515245 + 12345) % 2**31
    n = 1 + state % 6
    s = ''
    for _ in range(n):
        state = (state * 1103515245 + 12345) % 2**31
        s += pool[state % len(pool)]
    texts.append(s)
assert digest(u, texts) == '6cb8d68ba04a7e3011476838183a59b88015820a6b311e8770850c10df0f2bae', 'current normalization'
assert digest(u.ucd_3_2_0, texts) == '57a086a4024eea431740a63efde9d163005a55037610d25ef517aa8a6eadec0c', 'ucd_3_2_0 normalization'
";

const CHECKS: &str = r#"
import unicodedata
def check(source, expected):
    try:
        actual = repr(eval(source))
    except Exception as error:
        actual = type(error).__name__ + ': ' + str(error)
    assert actual == expected, (source, actual, expected)
check("unicodedata.category('ab')", 'TypeError: category(): argument must be a unicode character, not a string of length 2')
check('unicodedata.category(1)', 'TypeError: category() argument must be a unicode character, not int')
check('unicodedata.category(None)', 'TypeError: category() argument must be a unicode character, not None')
check("unicodedata.category('')", 'TypeError: category(): argument must be a unicode character, not a string of length 0')
check('unicodedata.category()', 'TypeError: unicodedata.category() takes exactly one argument (0 given)')
check("unicodedata.category('a', 'b')", 'TypeError: unicodedata.category() takes exactly one argument (2 given)')
check('unicodedata.category(chr=1)', 'TypeError: unicodedata.category() takes no keyword arguments')
check("unicodedata.decimal('a')", 'ValueError: not a decimal')
check("unicodedata.decimal('a', 7)", '7')
check('unicodedata.decimal()', 'TypeError: decimal expected at least 1 argument, got 0')
check("unicodedata.decimal('1', 2, 3)", 'TypeError: decimal expected at most 2 arguments, got 3')
check('unicodedata.decimal(1)', 'TypeError: decimal() argument 1 must be a unicode character, not int')
check("unicodedata.decimal('12')", 'TypeError: decimal(): argument 1 must be a unicode character, not a string of length 2')
check("unicodedata.digit('\\u00b2')", '2')
check("unicodedata.digit('x')", 'ValueError: not a digit')
check("unicodedata.numeric('\\u2155')", '0.2')
check("unicodedata.numeric('\\u5146')", '1000000000000.0')
check("unicodedata.numeric('x')", 'ValueError: not a numeric character')
check("unicodedata.numeric('x', None)", 'None')
check("unicodedata.name('\\x00')", 'ValueError: no such name')
check("unicodedata.name('\\x00', 'dflt')", "'dflt'")
check("unicodedata.name('a', default=1)", 'TypeError: unicodedata.name() takes no keyword arguments')
check("unicodedata.name('\\uac01')", "'HANGUL SYLLABLE GAG'")
check("unicodedata.name('\\u4e00')", "'CJK UNIFIED IDEOGRAPH-4E00'")
check("unicodedata.name('\\U00017000', None)", "'TANGUT IDEOGRAPH-17000'")
check("unicodedata.lookup('xyz')", 'KeyError: "undefined character name \'xyz\'"')
check("unicodedata.lookup('a' * 257)", "KeyError: 'name too long'")
check("unicodedata.lookup('\\u00e9' * 130)", "KeyError: 'name too long'")
check("unicodedata.lookup('A\\x00B')", 'KeyError: "undefined character name \'A\'"')
check("unicodedata.lookup(b'\\xff\\xfe')", 'KeyError: "undefined character name \'��\'"')
check("unicodedata.lookup(b'LATIN SMALL LETTER A')", "'a'")
check("unicodedata.lookup(bytearray(b'LATIN SMALL LETTER A'))", 'TypeError: lookup() argument must be read-only bytes-like object, not bytearray')
check('unicodedata.lookup(1)', "TypeError: a bytes-like object is required, not 'int'")
check("unicodedata.lookup('\\ud800')", "UnicodeEncodeError: 'utf-8' codec can't encode character '\\ud800' in position 0: surrogates not allowed")
check("unicodedata.lookup('cjk unified ideograph-4e00')", "'一'")
check("unicodedata.lookup('CJK UNIFIED IDEOGRAPH-04E00')", 'KeyError: "undefined character name \'CJK UNIFIED IDEOGRAPH-04E00\'"')
check("unicodedata.lookup('TANGUT IDEOGRAPH-17000')", "'𗀀'")
check("unicodedata.lookup('hangul syllable gag')", "'각'")
check("unicodedata.lookup('LATIN CAPITAL LETTER GHA')", "'Ƣ'")
check("unicodedata.lookup('KEYCAP NUMBER SIGN')", "'#️⃣'")
check("unicodedata.lookup('null')", "'\\x00'")
check("unicodedata.ucd_3_2_0.lookup('LATIN CAPITAL LETTER GHA')", 'KeyError: "undefined character name \'LATIN CAPITAL LETTER GHA\'"')
check("unicodedata.ucd_3_2_0.lookup('KEYCAP NUMBER SIGN')", 'KeyError: "undefined character name \'KEYCAP NUMBER SIGN\'"')
check("unicodedata.ucd_3_2_0.lookup('LATIN SMALL LETTER D WITH CURL')", "'ȡ'")
check("unicodedata.ucd_3_2_0.name('\\u0221')", 'ValueError: no such name')
check("unicodedata.ucd_3_2_0.category('\\u0221')", "'Cn'")
check("unicodedata.ucd_3_2_0.numeric('\\u09f4')", '1.0')
check("unicodedata.ucd_3_2_0.decimal('\\u0221', 'none')", "'none'")
check("unicodedata.normalize('NFX', 'a')", 'ValueError: invalid normalization form')
check("unicodedata.normalize('NFX', '')", "''")
check("unicodedata.normalize('NFC', b'a')", 'TypeError: normalize() argument 2 must be str, not bytes')
check("unicodedata.normalize(1, 'a')", 'TypeError: normalize() argument 1 must be str, not int')
check("unicodedata.normalize(None, 'a')", 'TypeError: normalize() argument 1 must be str, not None')
check("unicodedata.normalize('NFC')", 'TypeError: normalize expected 2 arguments, got 1')
check("unicodedata.normalize('NFC', 'a', 'b')", 'TypeError: normalize expected 2 arguments, got 3')
check("unicodedata.normalize('NFC', '\\ud800')", "'\\ud800'")
check("unicodedata.normalize('NFKC', '\\ufb01\\u2460')", "'fi1'")
check("unicodedata.normalize('NFD', '\\uac01\\u212b')", "'\u1100\u1161\u11a8A\u030a'")
check("unicodedata.ucd_3_2_0.normalize('NFC', '\\U0002f868')", "'𡍪'")
check("unicodedata.is_normalized('X', 'a')", 'ValueError: invalid normalization form')
check("unicodedata.is_normalized('X', '')", 'True')
check("unicodedata.is_normalized(1, 'a')", 'TypeError: is_normalized() argument 1 must be str, not int')
check("unicodedata.is_normalized('NFC', 1)", 'TypeError: is_normalized() argument 2 must be str, not int')
check("unicodedata.is_normalized('NFD', '\\u00c5')", 'False')
check("unicodedata.is_normalized('NFC', 'a\\u0316\\u0301')", 'False')
check('unicodedata.UCD()', "TypeError: cannot create 'unicodedata.UCD' instances")
check("unicodedata.UCD.category(unicodedata, 'a')", "TypeError: descriptor 'category' for 'unicodedata.UCD' objects doesn't apply to a 'module' object")
check("unicodedata.UCD.category(unicodedata.ucd_3_2_0, 'a')", "'Ll'")
check("unicodedata.ucd_3_2_0.category('a', 'b')", 'TypeError: UCD.category() takes exactly one argument (2 given)')
check('unicodedata.ucd_3_2_0.unidata_version', "'3.2.0'")
check('unicodedata.unidata_version', "'17.0.0'")
check("setattr(unicodedata.ucd_3_2_0, 'unidata_version', 'x')", 'AttributeError: readonly attribute')
check('type(unicodedata.ucd_3_2_0).__name__', "'UCD'")
check('type(unicodedata.ucd_3_2_0).__module__', "'unicodedata'")
check('unicodedata.UCD.__doc__', 'None')
check('unicodedata.category.__qualname__', "'category'")
check('unicodedata.ucd_3_2_0.category.__qualname__', "'UCD.category'")
check('unicodedata.category.__text_signature__', "'($self, chr, /)'")
check('unicodedata.decimal.__text_signature__', "'($self, chr, default=<unrepresentable>, /)'")
check("unicodedata.combining('\\u0301')", '230')
check("unicodedata.mirrored('(')", '1')
check("unicodedata.bidirectional('\\u05d0')", "'R'")
check("unicodedata.east_asian_width('\\u3042')", "'W'")
check("unicodedata.decomposition('\\u00c5')", "'0041 030A'")
check("unicodedata.ucd_3_2_0.decomposition('\\u0221')", "''")
check("'b\\u00fccher.example'.encode('idna')", "b'xn--bcher-kva.example'")
check("b'xn--bcher-kva.example'.decode('idna')", "'bücher.example'")
check("'b\\u00fccher'.encode('punycode')", "b'bcher-kva'")
check("'\\u2460.com'.encode('idna')", "b'1.com'")
check("'a..b'.encode('idna')", "UnicodeEncodeError: 'idna' codec can't encode character '\\x2e' in position 2: label empty")
check("'xn--a.com'.encode('idna')", "b'xn--a.com'")
check("'\\u0627\\u0031'.encode('idna')", "UnicodeEncodeError: 'idna' codec can't encode character '\\x31' in position 1: Violation of BIDI requirement 3")
check("'B\\u00fcCHER.EXAMPLE'.encode('idna')", "b'xn--bcher-kva.EXAMPLE'")
check("'xn--fa-hia.de'.encode('ascii').decode('idna')", "UnicodeDecodeError: 'idna' codec can't decode bytes in position 0-9: IDNA does not round-trip, 'b'xn--fa-hia'' != 'b'fass''")
check("'fa\\u00df.de'.encode('idna')", "b'fass.de'")
check("'\\U0001f600.com'.encode('idna')", "b'xn--e28h.com'")
check("'\\u200d.com'.encode('idna')", "UnicodeEncodeError: 'idna' codec can't encode character '\\u200d' in position 0: label empty")
check("'a\\u0301'.encode('idna')", "b'xn--1ca'")
check("'\\u0221.com'.encode('idna')", "b'xn--6la.com'")
check("'-a.com'.encode('idna')", "b'-a.com'")
check("'\\u00df'.isidentifier()", 'True')
check("unicodedata.block('a')", "'Basic Latin'")
check("unicodedata.block('\\U000e0080')", "'No_Block'")
check("unicodedata.block('\\U0010ffff')", "'Supplementary Private Use Area-B'")
check("unicodedata.block('ab')", 'TypeError: block(): argument must be a unicode character, not a string of length 2')
check('unicodedata.block(1)', 'TypeError: block() argument must be a unicode character, not int')
check('unicodedata.block()', 'TypeError: unicodedata.block() takes exactly one argument (0 given)')
check("unicodedata.grapheme_cluster_break('\\r')", "'CR'")
check("unicodedata.grapheme_cluster_break('\\U0001f1e6')", "'Regional_Indicator'")
check("unicodedata.grapheme_cluster_break('\\uac00')", "'LV'")
check("unicodedata.indic_conjunct_break('\\u094d')", "'Linker'")
check("unicodedata.indic_conjunct_break('\\u0915')", "'Consonant'")
check("unicodedata.indic_conjunct_break('a')", "'None'")
check("unicodedata.extended_pictographic('\\U0001f600')", 'True')
check("unicodedata.extended_pictographic('a')", 'False')
check("unicodedata.isxidstart('a')", 'True')
check("unicodedata.isxidstart('_')", 'False')
check("unicodedata.isxidcontinue('_')", 'True')
check("unicodedata.isxidstart('\\ud800')", 'False')
check("unicodedata.isxidcontinue('')", 'TypeError: isxidcontinue(): argument must be a unicode character, not a string of length 0')
check("hasattr(unicodedata.ucd_3_2_0, 'block')", 'False')
check("hasattr(unicodedata, 'Segment')", 'False')
check('unicodedata.block.__text_signature__', "'($module, chr, /)'")
check('unicodedata.iter_graphemes.__text_signature__', "'($module, unistr, start=0, end=sys.maxsize, /)'")
check("[str(s) for s in unicodedata.iter_graphemes('e\\u0301\\r\\n\\U0001f44d\\U0001f3fd\\U0001f1e6\\U0001f1e8\\U0001f1e6')]", "['e\u0301', '\\r\\n', '👍🏽', '🇦🇨', '🇦']")
check("list(unicodedata.iter_graphemes('e\\u0301\\r\\n\\U0001f44d\\U0001f3fd\\U0001f1e6\\U0001f1e8\\U0001f1e6'))", '[<Segment 0:2>, <Segment 2:4>, <Segment 4:6>, <Segment 6:8>, <Segment 8:9>]')
check("list(unicodedata.iter_graphemes('\\u0915\\u094d\\u0937\\u093f'))", '[<Segment 0:4>]')
check("list(unicodedata.iter_graphemes('\\U0001f468\\u200d\\U0001f469\\u200d\\U0001f467'))", '[<Segment 0:5>]')
check("list(unicodedata.iter_graphemes('a\\u0301b', 1))", '[<Segment 1:2>, <Segment 2:3>]')
check("list(unicodedata.iter_graphemes('abcdef', -2, 100))", '[<Segment 4:5>, <Segment 5:6>]')
check("list(unicodedata.iter_graphemes('abcdef', 2, -2))", '[<Segment 2:3>, <Segment 3:4>]')
check("list(unicodedata.iter_graphemes('abcdef', 4, 2))", '[]')
check("list(unicodedata.iter_graphemes('abcdef', True))", '[<Segment 1:2>, <Segment 2:3>, <Segment 3:4>, <Segment 4:5>, <Segment 5:6>]')
check("list(unicodedata.iter_graphemes('abcdef', -100, -1))", '[<Segment 0:1>, <Segment 1:2>, <Segment 2:3>, <Segment 3:4>, <Segment 4:5>]')
check("list(unicodedata.iter_graphemes(''))", '[]')
check("str(next(unicodedata.iter_graphemes('\\ud800x')))", "'\\ud800'")
check("[(s.start, s.end) for s in unicodedata.iter_graphemes('xy\\u0308z')]", '[(0, 1), (1, 3), (3, 4)]')
check('unicodedata.iter_graphemes(1)', 'TypeError: iter_graphemes() argument 1 must be str, not int')
check("unicodedata.iter_graphemes('a', 1.0)", "TypeError: 'float' object cannot be interpreted as an integer")
check("unicodedata.iter_graphemes('a', 10**30)", 'OverflowError: Python int too large to convert to C ssize_t')
check("unicodedata.iter_graphemes('a', 0, -10**30)", 'OverflowError: Python int too large to convert to C ssize_t')
check("unicodedata.iter_graphemes(unistr='a')", 'TypeError: unicodedata.iter_graphemes() takes no keyword arguments')
check('unicodedata.iter_graphemes()', 'TypeError: iter_graphemes expected at least 1 argument, got 0')
check("unicodedata.iter_graphemes('a', 0, 0, 0)", 'TypeError: iter_graphemes expected at most 3 arguments, got 4')
check("type(unicodedata.iter_graphemes('a')).__name__", "'GraphemeBreakIterator'")
check("type(unicodedata.iter_graphemes('a')).__module__", "'unicodedata'")
check("type(next(unicodedata.iter_graphemes('a'))).__qualname__", "'Segment'")
check("type(unicodedata.iter_graphemes('a'))()", "TypeError: cannot create 'unicodedata.GraphemeBreakIterator' instances")
check("type(next(unicodedata.iter_graphemes('a')))()", "TypeError: cannot create 'unicodedata.Segment' instances")
check("setattr(next(unicodedata.iter_graphemes('a')), 'start', 1)", 'AttributeError: readonly attribute')
check("type(next(unicodedata.iter_graphemes('a'))).start", "<member 'start' of 'unicodedata.Segment' objects>")
check("iter(unicodedata.iter_graphemes('a')).__class__.__name__", "'GraphemeBreakIterator'")
check("next(unicodedata.iter_graphemes('ab')) == next(unicodedata.iter_graphemes('ab'))", 'False')
check("__import__('pickle').dumps(next(unicodedata.iter_graphemes('a')))", "TypeError: cannot pickle 'unicodedata.Segment' object")
"#;

const STRESS: &str = r"
import unicodedata as u
old = u.ucd_3_2_0
for text in ['\u1e0a\u0323\u0307', '\uac01', '\ufb01\u2460', 'A\u030a\u0327']:
    for form in ('NFC', 'NFD', 'NFKC', 'NFKD'):
        scratch = [object() for _ in range(3)]
        assert u.normalize(form, text) == old.normalize(form, text), (form, text)
names = [u.name(chr(cp), None) for cp in range(0x41, 0x60)]
assert [u.lookup(n) for n in names if n] == [chr(cp) for cp in range(0x41, 0x60)]
assert u.ucd_3_2_0.unidata_version == '3.2.0'
segments = list(u.iter_graphemes('e\u0301\U0001f468\u200d\U0001f469x' * 20))
scratch = [object() for _ in range(100)]
assert [str(s) for s in segments] == ['e\u0301', '\U0001f468\u200d\U0001f469', 'x'] * 20
";
