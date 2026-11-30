//! The `html` and `html.entities` ports against their sources.
//!
//! One program records both modules' namespaces in order (the submodule binding `entities`
//! included), the four entity dicts item by item in order, the identity of the names the
//! derived dicts share, `_invalid_charrefs` and `_invalid_codepoints` in iteration order,
//! `_charref`, and `escape`/`unescape` on named, numeric, invalid and partial references. It
//! runs once with the ports and once with `-X native_stdlib=off`; the records must be equal.
//!
//! Budget: two Match interpreters, normal GC.

#[path = "support/port_report.rs"]
mod port_report;
mod support;

const REPORT: &str = r#"
import builtins, sys
import html, html.entities as entities

out = []
def note(*parts):
    out.append(' | '.join(str(p) for p in parts))

def describe(value):
    kind = type(value).__name__
    if kind == 'function':
        return 'function %s %s %s' % (value.__qualname__, value.__code__.co_firstlineno, value.__defaults__)
    if isinstance(value, (dict, set)):
        return '%s %d' % (kind, len(value))
    return kind

for module in (html, entities):
    note('doc', module.__name__, repr(module.__doc__), module.__all__)
    note('names', module.__name__, [name for name in vars(module) if not name.startswith('__')])
    for name, value in vars(module).items():
        if not name.startswith('__'):
            note('name', module.__name__, name, describe(value))

note('entities', html.entities is entities, html._html5 is entities.html5, html._re is sys.modules['re'])
for name in ('name2codepoint', 'codepoint2name', 'entitydefs', 'html5'):
    table = getattr(entities, name)
    note(name, type(table).__name__, len(table), list(table.items()))
shared = all(entities.codepoint2name[code] is name and
             next(k for k in entities.entitydefs if k == name) is name
             for name, code in list(entities.name2codepoint.items()) if entities.codepoint2name[code] == name)
note('shared names', shared)
note('charrefs', list(html._invalid_charrefs.items()))
note('codepoints', list(html._invalid_codepoints))
note('charref', html._charref.pattern, html._charref.flags)
for text in ('a < b & "c" \'d\'', '&lt;&gt;&amp;&quot;', '&#62;&#x3e;&#X3E;&#0;&#128;&#xd800;&#x110000;&#1;&#11;',
             '&notit;&notin;&amp&ampx;&;&#;&#x;', 'no refs', '&AElig;&aelig&Aacute;'):
    note('escape', repr(html.escape(text)), repr(html.escape(text, False)))
    note('unescape', repr(html.unescape(text)))
try:
    html.unescape(3)
except TypeError as error:
    note('unescape int', type(error).__name__, error)

builtins.PORT_REPORT = out
"#;

#[test]
fn html_ports_match_their_sources() {
    port_report::assert_ports_match_sources(REPORT);
}
