//! The `token`, `_opcode_metadata`, `opcode`, `dis`, `tokenize`, `annotationlib`, `ast` and
//! `inspect` ports against their sources.
//!
//! One program records the modules' surfaces (every name in namespace order with its kind,
//! the classes, `__all__`, docstrings), their data (`opname`, the `has*` lists,
//! `_inline_cache_entries`, `tok_name`, the tokenize patterns, `deoptmap`, the leftover loop
//! variables) and behavior: `dis.dis`, `get_instructions`, `Bytecode`, `code_info`;
//! `generate_tokens`, `detect_encoding`, a tokenize error; `ast.parse`/`dump`/`unparse`/
//! `literal_eval`; `get_annotations` in three formats, `ForwardRef`; `inspect.signature` and
//! binding, the predicates, `getfullargspec`, `getsource` of ported members, frames and
//! `FrameInfo`, generator states, `getattr_static`, `getmembers`, `getclosurevars`,
//! `BufferFlags`, `markcoroutinefunction`. It runs once with the ports and once with
//! `-X native_stdlib=off`; the records must be equal.
//!
//! tokenize's prefix patterns are recorded by length: they join a set's members, whose order
//! follows the process's hash seed.
//!
//! Budget: two Match interpreters, normal GC.

mod support;
#[path = "support/port_report.rs"]
mod port_report;

const REPORT: &str = r#"
import builtins, io, sys
import token, opcode, _opcode_metadata, dis, tokenize, annotationlib, ast, inspect

out = []
def note(*parts):
    out.append(' | '.join(str(p) for p in parts))

def attempt(label, function):
    try:
        note(label, 'ok', repr(function()))
    except BaseException as error:
        note(label, 'raised', type(error).__name__, str(error))

def describe(value):
    kind = type(value).__name__
    if kind == 'builtin_function_or_method':
        return 'builtin'
    if isinstance(value, str) and '|rb|' in value.lower().replace('(', '|'):
        # The string prefixes come from a set: their order follows the process's hash seed.
        return 'str with %d chars' % len(value)
    if isinstance(value, (int, str, bytes, float, type(None))):
        return kind + ' ' + repr(value)[:60]
    if isinstance(value, (tuple, list, dict, set, frozenset)) or kind == 'frozendict':
        return '%s len %d' % (kind, len(value))
    if kind == 'function':
        return 'function %s %s' % (value.__qualname__, value.__code__.co_firstlineno)
    return kind

def surface(module):
    note('doc', module.__name__, repr(module.__doc__))
    note('all', module.__name__, getattr(module, '__all__', None))
    for name, value in list(vars(module).items()):
        if name.startswith('__') and name.endswith('__') and name not in ('__all__', '__author__', '__credits__'):
            continue
        note('name', module.__name__, name, describe(value))
        if isinstance(value, type) and value.__module__ == module.__name__:
            note('class', name, value.__qualname__, type(value).__name__,
                 [base.__qualname__ for base in value.__mro__], list(vars(value)), repr(value.__doc__)[:80],
                 getattr(value, '__firstlineno__', None))

for module in (token, _opcode_metadata, opcode, dis, tokenize, annotationlib, ast, inspect):
    surface(module)

# data
note('opcode data', opcode.opname[:5], opcode.opmap['LOAD_CONST'], opcode.hasconst[:3], opcode._inline_cache_entries,
     opcode.m is opcode._specialized_opmap, opcode.op, opcode.i, opcode.EXTENDED_ARG)
note('token data', token.tok_name[1], token.NT_OFFSET, token.EXACT_TOKEN_TYPES['**='], token.ISTERMINAL(3), token.__all__[-3:])
note('tokenize data', tokenize.Number[:40], len(tokenize.endpats), sorted(tokenize.single_quoted)[:4],
     tokenize.cookie_re.pattern, tokenize.tabsize, tokenize.__all__[-7:])
note('dis data', dis.CONVERT_VALUE, dis._all_opname[:3], dis.deoptmap.get('LOAD_ATTR_SLOT'), dis.UNKNOWN, dis.disco is dis.disassemble,
     dis.Positions(1), dis._Instruction.opname.__doc__, dis._INT_OVERFLOW, dis.name, dis.op)

# behavior
def sample(a, b=2, *args, c, d=4, **kwargs):
    'doc'
    x = a + b
    return [x for _ in range(c)]
buffer = io.StringIO()
dis.dis(sample, file=buffer)
note('dis', len(buffer.getvalue().splitlines()), buffer.getvalue().splitlines()[0].split()[-2:])
instructions = list(dis.get_instructions(sample))
note('instructions', [i.opname for i in instructions][:6], type(instructions[0]).__name__, instructions[0].positions._fields,
     dis.Bytecode(sample).info().splitlines()[0], dis.pretty_flags(sample.__code__.co_flags), dis.code_info(sample).splitlines()[1])
tokens = list(tokenize.generate_tokens(io.StringIO('x = 1 + 2  # c\nif x:\n    y = "s"\n').readline))
note('tokenize', [(token.tok_name[t.type], t.string) for t in tokens][:10], tokens[0]._fields)
note('detect', tokenize.detect_encoding(io.BytesIO(b'# -*- coding: latin-1 -*-\nx=1\n').readline))
attempt('tokenize error', lambda: list(tokenize.generate_tokens(io.StringIO('"""unterminated\n').readline)))
tree = ast.parse('def f(a: int, *, b=1) -> str:\n    return f"{a!r}" + str(b)\n')
note('ast', ast.dump(tree)[:120], ast.unparse(tree), ast.literal_eval('[1, (2, 3), {"a": None}]'),
     ast.get_docstring(ast.parse('"""doc"""')), [type(n).__name__ for n in ast.walk(tree)][:6])
attempt('literal_eval', lambda: ast.literal_eval('__import__("os")'))
class WithAnn:
    x: int
    y: 'Undefined'
note('annotations', annotationlib.get_annotations(WithAnn, format=annotationlib.Format.FORWARDREF),
     annotationlib.get_annotations(WithAnn, format=annotationlib.Format.STRING), annotationlib.Format.VALUE,
     repr(annotationlib.ForwardRef('int')), annotationlib.ForwardRef('int').evaluate(), annotationlib.type_repr(list[int]))
attempt('annotations value', lambda: annotationlib.get_annotations(WithAnn))
sig = inspect.signature(sample)
note('signature', sig, [p.kind.name for p in sig.parameters.values()], sig.bind(1, c=3).arguments,
     inspect.Parameter.POSITIONAL_ONLY, inspect._POSITIONAL_ONLY is inspect.Parameter.POSITIONAL_ONLY)
attempt('bind error', lambda: sig.bind())
note('predicates', inspect.isfunction(sample), inspect.isbuiltin(len), inspect.isclass(int), inspect.ismodule(inspect),
     inspect.ismemberdescriptor(type.__dict__['__dict__']), inspect.isgetsetdescriptor(type.__dict__['__dict__']),
     inspect.isgeneratorfunction(sample), inspect.CO_GENERATOR, inspect.CO_COROUTINE, inspect.TPFLAGS_IS_ABSTRACT)
note('argspec', inspect.getfullargspec(sample), type(inspect.getfullargspec(sample)).__module__)
note('source', inspect.getsource(inspect.getsource).splitlines()[0], inspect.getsourcefile(inspect.ismodule) == inspect.__file__,
     inspect.getsourcelines(dis.pretty_flags)[1], inspect.getmodule(dis.dis).__name__)
frame = inspect.currentframe()
info = inspect.getframeinfo(frame)
note('frames', type(info).__name__, info.function, type(inspect.stack()[0]).__name__, inspect.stack()[0]._fields[:3],
     inspect.FrameInfo.__mro__[1].__name__)
def gen():
    yield 1
g = gen()
note('states', inspect.getgeneratorstate(g), next(g), inspect.getgeneratorstate(g), inspect.GEN_CLOSED)
class Static:
    attr = 5
    @property
    def prop(self):
        raise AssertionError('not called')
note('static', inspect.getattr_static(Static(), 'attr'), type(inspect.getattr_static(Static(), 'prop')).__name__,
     inspect.getattr_static(Static, 'missing', 'default'), [n for n, _ in inspect.getmembers(Static) if not n.startswith('__')])
note('closure', inspect.getclosurevars(sample), inspect.cleandoc('  a\n    b'), inspect.BufferFlags.SIMPLE, inspect.ClosureVars._fields)
note('unwrap', inspect.unwrap(inspect.unwrap) is inspect.unwrap, inspect.markcoroutinefunction(lambda: 1).__name__)

builtins.PORT_REPORT = out
"#;

#[test]
fn the_ports_report_what_the_sources_report() {
    port_report::assert_ports_match_sources(REPORT);
}
