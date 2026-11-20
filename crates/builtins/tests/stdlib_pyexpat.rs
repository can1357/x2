//! `pyexpat` against CPython 3.15.2 (expat 2.8.1): every expected event log, error message
//! and position below was recorded by running the same program under the oracle.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use std::sync::{Mutex, PoisonError};

use abi::Value;
use objects::{Gc, call, dict, intern, string};

// Installing builtins claims the process-global signal bridge: serialize every VM.
static PROCESS: Mutex<()> = Mutex::new(());

// Budget by design: five serialized Match/non-reentry interpreters. Only the small
// native-only program stresses GC; the stdlib (`xml.*`, `plistlib`) programs run without
// stress on one driver.
fn execute(source: &str) {
    execute_configured(source, support::config(vm::Driver::Match, false, false));
}

fn execute_deep(source: &'static str) {
    support::deep(move || execute_configured(source, support::deep_config()));
}

fn execute_configured(source: &str, config: vm::VmConfig) {
    let _process = PROCESS.lock().unwrap_or_else(PoisonError::into_inner);
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "pyexpat", builtins::stdlib::pyexpat::init);
    let key = intern::intern_static(&mut vm.rt, "exec").expect("exec name");
    let builtins = Gc::<dict::Dict>::exact(vm.builtins()).expect("builtins namespace");
    let exec = dict::getitem(&mut vm.rt, builtins, key).expect("exec builtin");
    let source = string::from_str(&mut vm.rt, source).expect("Python source");
    let namespace = dict::new(&mut vm.rt).expect("globals");
    call::call(&mut vm.rt, exec, &[source, namespace], Value::NONE)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn native_parser_under_gc_stress() {
    execute_configured(
        r#"
import pyexpat
assert pyexpat.EXPAT_VERSION == 'expat_2.9.0' and pyexpat.version_info == (2, 9, 0)
reentrant = pyexpat.ParserCreate()
seen = []
def reenter(name, attrs):
    for call in (lambda: reentrant.Parse(b'<x/>', True), lambda: reentrant.ParseFile(None)):
        try:
            call()
        except RuntimeError as error:
            seen.append(str(error))
reentrant.StartElementHandler = reenter
reentrant.Parse(b'<a/>', True)
assert seen == ['cannot call Parse() from within a handler', 'cannot call ParseFile() from within a handler'], seen
for name, document in (('ExternalEntityRef', b'<!DOCTYPE a [<!ENTITY e SYSTEM "x">]><a>&e;</a>'), ('NotStandalone', b'<!DOCTYPE a SYSTEM "x"><a/>')):
    noted = pyexpat.ParserCreate()
    setattr(noted, name + 'Handler', lambda *args: 'bad')
    try:
        noted.Parse(document, True)
    except TypeError as error:
        assert str(error) == "'str' object cannot be interpreted as an integer"
        assert error.__notes__ == ["invalid '%s' event handler return value" % name], error.__notes__
    else:
        raise AssertionError(name)
assert pyexpat.errors.codes['mismatched tag'] == 7 and pyexpat.errors.messages[3] == 'no element found'
assert pyexpat.ErrorString(4) == 'not well-formed (invalid token)' and pyexpat.ErrorString(0) is None
assert pyexpat.model.XML_CTYPE_SEQ == 6
events = []
p = pyexpat.ParserCreate(namespace_separator='}')
p.buffer_text = True
p.StartElementHandler = lambda name, attrs: events.append(('start', name, attrs))
p.EndElementHandler = lambda name: events.append(('end', name))
p.CharacterDataHandler = lambda data: events.append(('data', data, p.buffer_used))
p.Parse(b'<r xmlns="urn:x" a="1">one &amp; two<c/></r>', True)
assert events == [('start', 'urn:x}r', {'a': '1'}), ('data', 'one & two', 0), ('start', 'urn:x}c', {}), ('end', 'urn:x}c'), ('end', 'urn:x}r')], events
q = pyexpat.ParserCreate()
try:
    q.Parse(b'<a><b></a>', True)
except pyexpat.ExpatError as error:
    assert (str(error), error.code, error.lineno, error.offset) == ('mismatched tag: line 1, column 8', 7, 1, 8)
    assert (q.ErrorCode, q.ErrorLineNumber, q.ErrorColumnNumber, q.ErrorByteIndex) == (7, 1, 8, 8)
else:
    raise AssertionError('ExpatError expected')
"#,
        support::config(vm::Driver::Match, false, true),
    );
}
#[test]
fn event_logs_and_error_matrix() {
    execute(
        r#"

import pyexpat as E
HANDLERS = ['StartElementHandler', 'EndElementHandler', 'CharacterDataHandler', 'ProcessingInstructionHandler', 'CommentHandler', 'StartNamespaceDeclHandler', 'EndNamespaceDeclHandler', 'StartCdataSectionHandler', 'EndCdataSectionHandler', 'DefaultHandlerExpand', 'XmlDeclHandler', 'StartDoctypeDeclHandler', 'EndDoctypeDeclHandler', 'EntityDeclHandler', 'UnparsedEntityDeclHandler', 'NotationDeclHandler', 'ElementDeclHandler', 'AttlistDeclHandler', 'SkippedEntityHandler', 'NotStandaloneHandler', 'ExternalEntityRefHandler']
def log(doc, handlers=HANDLERS, step=0, settings={}, **kw):
    p = E.ParserCreate(**kw)
    for k, v in settings.items():
        setattr(p, k, v)
    out = []
    for h in handlers:
        def f(*a, h=h):
            out.append((h[:-7], p.CurrentLineNumber, p.CurrentColumnNumber, p.CurrentByteIndex) + a)
            if h in ('NotStandaloneHandler', 'ExternalEntityRefHandler'):
                return 1
        setattr(p, h, f)
    try:
        if step:
            for i in range(0, len(doc), step):
                p.Parse(doc[i:i + step], False)
            p.Parse(b'', True)
        else:
            p.Parse(doc, True)
    except E.ExpatError as e:
        out.append(('ERROR', str(e), e.code, e.lineno, e.offset))
    return out

CASES = [
    (b'<?xml version="1.0"?>\n<r xmlns="urn:d" xmlns:a="urn:a" a:x="1" y="2"><a:b xmlns:c="urn:c"><c:i/></a:b>tail</r>', {'namespace_separator': '|'}, [('XmlDecl', 1, 0, 0, '1.0', None, -1), ('DefaultHandle', 1, 21, 21, '\n'), ('StartNamespaceDecl', 2, 0, 22, None, 'urn:d'), ('StartNamespaceDecl', 2, 0, 22, 'a', 'urn:a'), ('StartElement', 2, 0, 22, 'urn:d|r', {'urn:a|x': '1', 'y': '2'}), ('StartNamespaceDecl', 2, 47, 69, 'c', 'urn:c'), ('StartElement', 2, 47, 69, 'urn:a|b', {}), ('StartElement', 2, 68, 90, 'urn:c|i', {}), ('EndElement', 2, 74, 96, 'urn:c|i'), ('EndElement', 2, 74, 96, 'urn:a|b'), ('EndNamespaceDecl', 2, 74, 96, 'c'), ('CharacterData', 2, 80, 102, 'tail'), ('EndElement', 2, 84, 106, 'urn:d|r'), ('EndNamespaceDecl', 2, 84, 106, 'a'), ('EndNamespaceDecl', 2, 84, 106, None)]),
    (b'<a:r xmlns:a="A" a:x="1"/>', {'namespace_separator': ' ', 'settings': {'namespace_prefixes': True}}, [('StartNamespaceDecl', 1, 0, 0, 'a', 'A'), ('StartElement', 1, 0, 0, 'A r a', {'A x a': '1'}), ('EndElement', 1, 26, 26, 'A r a'), ('EndNamespaceDecl', 1, 26, 26, 'a')]),
    (b'<r><![CDATA[<x>&amp;\ny]]><!-- note --><?pi data here?>mixed <b>bold</b> text\r\nline2</r>', {}, [('StartElement', 1, 0, 0, 'r', {}), ('StartCdataSection', 1, 3, 3), ('CharacterData', 1, 12, 12, '<x>&amp;'), ('CharacterData', 1, 20, 20, '\n'), ('CharacterData', 2, 0, 21, 'y'), ('EndCdataSection', 2, 1, 22), ('Comment', 2, 4, 25, ' note '), ('ProcessingInstruction', 2, 17, 38, 'pi', 'data here'), ('CharacterData', 2, 33, 54, 'mixed '), ('StartElement', 2, 39, 60, 'b', {}), ('CharacterData', 2, 42, 63, 'bold'), ('EndElement', 2, 46, 67, 'b'), ('CharacterData', 2, 50, 71, ' text'), ('CharacterData', 2, 55, 76, '\n'), ('CharacterData', 3, 0, 78, 'line2'), ('EndElement', 3, 5, 83, 'r')]),
    (b'<?xml version="1.0" encoding="utf-8" standalone="yes"?>\n<!DOCTYPE r [\n<!ELEMENT r (a|b)*>\n<!ELEMENT a (#PCDATA|b)*>\n<!ELEMENT b EMPTY>\n<!ELEMENT d (a,(b|c)?,a+)>\n<!ATTLIST r x CDATA "1" y (p|q) #REQUIRED w CDATA #FIXED "f" t NMTOKENS "  a  b ">\n<!ENTITY e "v&#65;&amp;">\n<!ENTITY m "<b>in</b>">\n<!ENTITY % p "pp">\n<!ENTITY u SYSTEM "u.bin" NDATA g>\n<!NOTATION g SYSTEM "g.exe">\n<!-- c -->\n<?pi d?>\n]>\n<r t="x  y"><a>&e;&m;&lt;&#x41;&#66;</a></r>', {}, [('XmlDecl', 1, 0, 0, '1.0', 'utf-8', 1), ('DefaultHandle', 1, 55, 55, '\n'), ('StartDoctypeDecl', 2, 12, 68, 'r', None, None, 1), ('DefaultHandle', 2, 13, 69, '\n'), ('ElementDecl', 3, 16, 86, 'r', (5, 2, None, ((4, 0, 'a', ()), (4, 0, 'b', ())))), ('DefaultHandle', 3, 19, 89, '\n'), ('ElementDecl', 4, 22, 112, 'a', (3, 2, None, ((4, 0, 'b', ()),))), ('DefaultHandle', 4, 25, 115, '\n'), ('ElementDecl', 5, 12, 128, 'b', (1, 0, None, ())), ('DefaultHandle', 5, 18, 134, '\n'), ('ElementDecl', 6, 24, 159, 'd', (6, 0, None, ((4, 0, 'a', ()), (5, 1, None, ((4, 0, 'b', ()), (4, 0, 'c', ()))), (4, 3, 'a', ())))), ('DefaultHandle', 6, 26, 161, '\n'), ('AttlistDecl', 7, 20, 182, 'r', 'x', 'CDATA', '1', 0), ('AttlistDecl', 7, 32, 194, 'r', 'y', '(p|q)', None, 1), ('AttlistDecl', 7, 57, 219, 'r', 'w', 'CDATA', 'f', 1), ('AttlistDecl', 7, 72, 234, 'r', 't', 'NMTOKENS', 'a b', 0), ('DefaultHandle', 7, 82, 244, '\n'), ('EntityDecl', 8, 11, 256, 'e', 0, 'vA&amp;', None, None, None, None), ('DefaultHandle', 8, 25, 270, '\n'), ('EntityDecl', 9, 11, 282, 'm', 0, '<b>in</b>', None, None, None, None), ('DefaultHandle', 9, 23, 294, '\n'), ('EntityDecl', 10, 13, 308, 'p', 1, 'pp', None, None, None, None), ('DefaultHandle', 10, 18, 313, '\n'), ('UnparsedEntityDecl', 11, 32, 346, 'u', None, 'u.bin', None, 'g'), ('DefaultHandle', 11, 34, 348, '\n'), ('NotationDecl', 12, 20, 369, 'g', None, 'g.exe', None), ('DefaultHandle', 12, 28, 377, '\n'), ('Comment', 13, 0, 378, ' c '), ('DefaultHandle', 13, 10, 388, '\n'), ('ProcessingInstruction', 14, 0, 389, 'pi', 'd'), ('DefaultHandle', 14, 8, 397, '\n'), ('EndDoctypeDecl', 15, 1, 399), ('DefaultHandle', 15, 2, 400, '\n'), ('StartElement', 16, 0, 401, 'r', {'t': 'x y', 'x': '1', 'w': 'f'}), ('StartElement', 16, 12, 413, 'a', {}), ('CharacterData', 16, 15, 416, 'vA'), ('CharacterData', 16, 15, 416, '&'), ('StartElement', 16, 18, 419, 'b', {}), ('CharacterData', 16, 18, 419, 'in'), ('EndElement', 16, 18, 419, 'b'), ('CharacterData', 16, 21, 422, '<'), ('CharacterData', 16, 25, 426, 'A'), ('CharacterData', 16, 31, 432, 'B'), ('EndElement', 16, 36, 437, 'a'), ('EndElement', 16, 40, 441, 'r')]),
    (b'<r b="2" a="1" c="&#9;x\ty"/>', {'settings': {'ordered_attributes': True}}, [('StartElement', 1, 0, 0, 'r', ['b', '2', 'a', '1', 'c', '\tx y']), ('EndElement', 1, 28, 28, 'r')]),
    (b'<!DOCTYPE r [<!ATTLIST r d CDATA "def">]><r a="1"/>', {'settings': {'specified_attributes': True}}, [('StartDoctypeDecl', 1, 12, 12, 'r', None, None, 1), ('AttlistDecl', 1, 33, 33, 'r', 'd', 'CDATA', 'def', 0), ('EndDoctypeDecl', 1, 40, 40), ('StartElement', 1, 41, 41, 'r', {'a': '1'}), ('EndElement', 1, 51, 51, 'r')]),
    (b'<!DOCTYPE r SYSTEM "r.dtd"><r>&x;</r>', {}, [('NotStandalone', 1, 19, 19), ('StartDoctypeDecl', 1, 26, 26, 'r', 'r.dtd', None, 0), ('EndDoctypeDecl', 1, 26, 26), ('StartElement', 1, 27, 27, 'r', {}), ('SkippedEntity', 1, 30, 30, 'x', 0), ('EndElement', 1, 33, 33, 'r')]),
    (b'\xff\xfe<\x00?\x00x\x00m\x00l\x00 \x00v\x00e\x00r\x00s\x00i\x00o\x00n\x00=\x00"\x001\x00.\x000\x00"\x00 \x00e\x00n\x00c\x00o\x00d\x00i\x00n\x00g\x00=\x00"\x00u\x00t\x00f\x00-\x001\x006\x00"\x00?\x00>\x00<\x00r\x00>\x00\xe9\x00-N<\x00/\x00r\x00>\x00', {}, [('XmlDecl', 1, 1, 2, '1.0', 'utf-16', -1), ('StartElement', 1, 40, 80, 'r', {}), ('CharacterData', 1, 43, 86, 'é中'), ('EndElement', 1, 45, 90, 'r')]),
    (b'<?xml version="1.0" encoding="iso-8859-1"?><r>\xe9</r>', {}, [('XmlDecl', 1, 0, 0, '1.0', 'iso-8859-1', -1), ('StartElement', 1, 43, 43, 'r', {}), ('CharacterData', 1, 46, 46, 'é'), ('EndElement', 1, 47, 47, 'r')]),
    (b'<?xml version="1.0" encoding="cp1252"?><r>\x80</r>', {}, [('XmlDecl', 1, 0, 0, '1.0', 'cp1252', -1), ('StartElement', 1, 39, 39, 'r', {}), ('CharacterData', 1, 42, 42, '€'), ('EndElement', 1, 43, 43, 'r')]),
    (b'<r>hello\n<b>w\xc3\xa9rld</b> &amp; more</r>', {'step': 1, 'settings': {'buffer_text': True}}, [('StartElement', 1, 0, 0, 'r', {}), ('CharacterData', 1, 4, 4, 'h'), ('CharacterData', 1, 5, 5, 'e'), ('CharacterData', 1, 6, 6, 'l'), ('CharacterData', 1, 7, 7, 'l'), ('CharacterData', 1, 8, 8, 'o'), ('CharacterData', 2, 0, 9, '\n'), ('StartElement', 2, 0, 9, 'b', {}), ('CharacterData', 2, 4, 13, 'w'), ('CharacterData', 2, 5, 15, 'é'), ('CharacterData', 2, 6, 16, 'r'), ('CharacterData', 2, 7, 17, 'l'), ('CharacterData', 2, 8, 18, 'd'), ('EndElement', 2, 8, 18, 'b'), ('CharacterData', 2, 13, 23, ' '), ('CharacterData', 2, 21, 31, '& mo'), ('CharacterData', 2, 22, 32, 'r'), ('CharacterData', 2, 23, 33, 'e'), ('EndElement', 2, 23, 33, 'r')]),
    (b'<r>hello\n<b>w\xc3\xa9rld</b> &amp; more</r>', {'step': 3}, [('StartElement', 1, 0, 0, 'r', {}), ('CharacterData', 1, 3, 3, 'hel'), ('CharacterData', 1, 6, 6, 'lo'), ('CharacterData', 1, 8, 8, '\n'), ('StartElement', 2, 0, 9, 'b', {}), ('CharacterData', 2, 3, 12, 'wé'), ('CharacterData', 2, 5, 15, 'rld'), ('EndElement', 2, 8, 18, 'b'), ('CharacterData', 2, 12, 22, ' '), ('CharacterData', 2, 13, 23, '&'), ('CharacterData', 2, 18, 28, ' more'), ('EndElement', 2, 23, 33, 'r')]),
]
for doc, kw, expected in CASES:
    actual = log(doc, **kw)
    assert actual == expected, (doc, actual, expected)
def err(d, ns=None):
    p = E.ParserCreate(namespace_separator=ns)
    try:
        p.Parse(d, True)
        return None
    except E.ExpatError as e:
        return (str(e), e.code, e.lineno, e.offset, p.ErrorByteIndex)
ERRORS = [
    (b'', None, ('no element found: line 1, column 0', 3, 1, 0, 0)),
    (b'   ', None, ('no element found: line 1, column 3', 3, 1, 3, 3)),
    (b'<a>', None, ('no element found: line 1, column 3', 3, 1, 3, 3)),
    (b'<a></b>', None, ('mismatched tag: line 1, column 5', 7, 1, 5, 5)),
    (b'<a/><b/>', None, ('junk after document element: line 1, column 4', 9, 1, 4, 4)),
    (b'<a/>junk', None, ('junk after document element: line 1, column 4', 9, 1, 4, 4)),
    (b'<a', None, ('unclosed token: line 1, column 0', 5, 1, 0, 0)),
    (b'<a x=1/>', None, ('not well-formed (invalid token): line 1, column 5', 4, 1, 5, 5)),
    (b'<a x="1" x="2"/>', None, ('duplicate attribute: line 1, column 9', 8, 1, 9, 9)),
    (b'<a>&foo;</a>', None, ('undefined entity: line 1, column 3', 11, 1, 3, 3)),
    (b'<a>&#0;</a>', None, ('reference to invalid character number: line 1, column 3', 14, 1, 3, 3)),
    (b'<a><![CDATA[x</a>', None, ('unclosed CDATA section: line 1, column 17', 20, 1, 17, 17)),
    (b'<a><!-- x', None, ('unclosed token: line 1, column 3', 5, 1, 3, 3)),
    (b'<a>\xff</a>', None, ('not well-formed (invalid token): line 1, column 3', 4, 1, 3, 3)),
    (b'<a>]]></a>', None, ('not well-formed (invalid token): line 1, column 5', 4, 1, 5, 5)),
    (b'<1/>', None, ('not well-formed (invalid token): line 1, column 1', 4, 1, 1, 1)),
    (b'<a b="<"/>', None, ('not well-formed (invalid token): line 1, column 6', 4, 1, 6, 6)),
    (b'<a b="&"/>', None, ('not well-formed (invalid token): line 1, column 7', 4, 1, 7, 7)),
    (b'text', None, ('syntax error: line 1, column 0', 2, 1, 0, 0)),
    (b'  text', None, ('syntax error: line 1, column 2', 2, 1, 2, 2)),
    (b'<?xml version="1.0"?><?xml version="1.0"?><a/>', None, ('XML or text declaration not at start of entity: line 1, column 21', 17, 1, 21, 21)),
    (b' <?xml version="1.0"?><a/>', None, ('XML or text declaration not at start of entity: line 1, column 1', 17, 1, 1, 1)),
    (b'<?xml version="1.0" standalone="maybe"?><a/>', None, ('XML declaration not well-formed: line 1, column 32', 30, 1, 32, 32)),
    (b'<?xml version="1.0" encoding="utf-16"?><a/>', None, ('encoding specified in XML declaration is incorrect: line 1, column 30', 19, 1, 30, 30)),
    (b'<?xml?><a/>', None, ('XML declaration not well-formed: line 1, column 5', 30, 1, 5, 5)),
    (b'<a>\n  <b>\n</a>', None, ('mismatched tag: line 3, column 2', 7, 3, 2, 12)),
    (b'<!DOCTYPE a [<!ENTITY e "&e;">]><a>&e;</a>', None, ('recursive entity reference: line 1, column 35', 12, 1, 35, 35)),
    (b'<a>x<', None, ('unclosed token: line 1, column 4', 5, 1, 4, 4)),
    (b'<!-- a -- b --><a/>', None, ('not well-formed (invalid token): line 1, column 9', 4, 1, 9, 9)),
    (b'</a>', None, ('not well-formed (invalid token): line 1, column 1', 4, 1, 1, 1)),
    (b'<a>&am', None, ('unclosed token: line 1, column 3', 5, 1, 3, 3)),
    (b'<!DOCTYPE><a/>', None, ('not well-formed (invalid token): line 1, column 9', 4, 1, 9, 9)),
    (b'<!FOO x><a/>', None, ('syntax error: line 1, column 0', 2, 1, 0, 0)),
    (b'<a/>&amp;', None, ('not well-formed (invalid token): line 1, column 4', 4, 1, 4, 4)),
    (b'<a>&#x41g;</a>', None, ('not well-formed (invalid token): line 1, column 8', 4, 1, 8, 8)),
    (b'<a><!x></a>', None, ('not well-formed (invalid token): line 1, column 5', 4, 1, 5, 5)),
    (b'<?XmL x?><a/>', None, ('not well-formed (invalid token): line 1, column 5', 4, 1, 5, 5)),
    (b'<!DOCTYPE a [<!ENTITY e "<">]><a b="&e;"/>', None, ('not well-formed (invalid token): line 1, column 30', 4, 1, 30, 30)),
    (b'<!DOCTYPE a [<!ENTITY e "a<b">]><a>&e;</a>', None, ('unclosed token: line 1, column 35', 5, 1, 35, 35)),
    (b'<!DOCTYPE a [<!ENTITY e "<b>">]><a>&e;</b></a>', None, ('asynchronous entity: line 1, column 35', 13, 1, 35, 35)),
    (b'<!DOCTYPE a [<!ENTITY e "%p;">]><a/>', None, ('illegal parameter entity reference: line 1, column 25', 10, 1, 25, 25)),
    (b'<!DOCTYPE a [<!ELEMENT a (b>]><a/>', None, ('syntax error: line 1, column 27', 2, 1, 27, 27)),
    (b'<!DOCTYPE a [ junk ]><a/>', None, ('syntax error: line 1, column 14', 2, 1, 14, 14)),
    (b'<!DOCTYPE a SYSTEM><a/>', None, ('syntax error: line 1, column 18', 2, 1, 18, 18)),
    (b'<a\n x="1"\n x="2"/>', None, ('duplicate attribute: line 3, column 1', 8, 3, 1, 11)),
    (b'<a:b/>', '|', ('unbound prefix: line 1, column 0', 27, 1, 0, 0)),
    (b'<a xmlns:a=""/>', '|', ('must not undeclare prefix: line 1, column 0', 28, 1, 0, 0)),
    (b'<x:a xmlns:x="u"></y:a>', '|', ('mismatched tag: line 1, column 19', 7, 1, 19, 19)),
    (b'<a xmlns:xml="foo"/>', '|', ('reserved prefix (xml) must not be undeclared or bound to another namespace name: line 1, column 0', 38, 1, 0, 0)),
    (b'<a xmlns:xmlns="foo"/>', '|', ('reserved prefix (xmlns) must not be declared or undeclared: line 1, column 0', 39, 1, 0, 0)),
    (b'<a:b:c/>', '|', ('not well-formed (invalid token): line 1, column 4', 4, 1, 4, 4)),
    (b'<a xmlns:a="x" xmlns:b="x" a:c="1" b:c="2"/>', '|', ('duplicate attribute: line 1, column 0', 8, 1, 0, 0)),
]
for doc, ns, expected in ERRORS:
    actual = err(doc, ns)
    assert actual == expected, (doc, actual, expected)
"#,
    );
}
#[test]
fn billion_laughs_limit() {
    execute(
        r#"
import pyexpat
entities = ''.join('<!ENTITY l%d "%s">' % (i, ('&l%d;' % (i - 1)) * 10) for i in range(1, 10))
laughs = ('<!DOCTYPE r [<!ENTITY l0 "lol">' + entities + ']><r>&l9;</r>').encode()
bomb = pyexpat.ParserCreate()
bomb.SetBillionLaughsAttackProtectionActivationThreshold(1000)
try:
    bomb.Parse(laughs, True)
except pyexpat.ExpatError as error:
    assert (error.code, error.lineno, error.offset) == (43, 1, 531), (error.code, error.offset)
    assert str(error) == 'limit on input amplification factor (from DTD and entities) breached: line 1, column 531'
else:
    raise AssertionError('amplification limit expected')
"#,
    );
}
#[test]
fn elementtree_and_minidom_round_trips() {
    execute(
        r#"
import xml.etree.ElementTree as ET
from xml.dom import minidom
doc = '<root xmlns:h="urn:h" id="1"><h:item n="a&amp;b">text<![CDATA[<raw>]]></h:item><!-- c --><empty/>tail &#169;</root>'
tree = ET.fromstring(doc)
assert tree.tag == 'root' and tree.attrib == {'id': '1'}
item = tree[0]
assert item.tag == '{urn:h}item' and item.get('n') == 'a&b' and item.text == 'text<raw>'
assert ET.tostring(tree, encoding='unicode') == '<root xmlns:ns0="urn:h" id="1"><ns0:item n="a&amp;b">text&lt;raw&gt;</ns0:item><empty />tail \xa9</root>', ET.tostring(tree, encoding='unicode')
parser = ET.XMLPullParser(['start', 'end'])
for ch in '<a><b>x</b></a>':
    parser.feed(ch)
assert [(event, element.tag) for event, element in parser.read_events()] == [('start', 'a'), ('start', 'b'), ('end', 'b'), ('end', 'a')]
try:
    ET.fromstring('<a><b></a>')
except ET.ParseError as error:
    assert str(error) == 'mismatched tag: line 1, column 8' and error.position == (1, 8), (str(error), error.position)
else:
    raise AssertionError('ParseError expected')
dom = minidom.parseString('<?xml version="1.0"?><!DOCTYPE r [<!ENTITY e "ent">]><r a="1"><!--c--><?p d?><x>&e;</x><![CDATA[c]]></r>')
assert dom.toxml() == '<?xml version="1.0" ?><!DOCTYPE r [<!ENTITY e "ent">]><r a="1"><!--c--><?p d?><x>ent</x><![CDATA[c]]></r>', dom.toxml()
assert dom.documentElement.getAttribute('a') == '1'
"#,
    );
}
#[test]
fn plistlib_and_sax_round_trips() {
    execute_deep(
        r#"
import plistlib, xml.sax, xml.sax.handler
value = {'name': 'x2', 'n': 3, 'f': 1.5, 'ok': True, 'items': [1, 'two', b'\x00\x01'], 'nested': {'k': 'v'}}
data = plistlib.dumps(value, fmt=plistlib.FMT_XML)
assert plistlib.loads(data) == value
assert data.startswith(b'<?xml version="1.0" encoding="UTF-8"?>\n<!DOCTYPE plist PUBLIC')
class Handler(xml.sax.handler.ContentHandler):
    def __init__(self):
        super().__init__()
        self.events = []
    def startElement(self, name, attrs):
        self.events.append(('start', name, dict(attrs)))
    def endElement(self, name):
        self.events.append(('end', name))
    def characters(self, content):
        self.events.append(('chars', content))
handler = Handler()
xml.sax.parseString(b'<a x="1">t<b/>u</a>', handler)
assert handler.events == [('start', 'a', {'x': '1'}), ('chars', 't'), ('start', 'b', {}), ('end', 'b'), ('chars', 'u'), ('end', 'a')], handler.events
"#,
    );
}
