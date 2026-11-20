#!/usr/bin/env python3
"""Audit pristine CPython 3.15.2's non-limited, GIL-enabled release headers.

Run natively on Linux x86-64 and macOS arm64, with the target's installed
CPython headers (including its generated pyconfig.h) and Clang:

    python3 capi/tools/audit_headers.py --include /path/to/include/python3.15 \
        --out target/cp315-headers [--clang clang]

Each language emits *.headers.i (active header text and macro definitions),
*.ast.json (Clang's raw AST), *.inventory.json (file-scope declarations, record
fields, inline bodies' locations and syntactic member references), *.layouts.txt
(Clang record sizes, alignment, byte offsets and bit-field ranges), and
*.coverage.json (which installed headers were reached and why others were not).
The input units, compiler commands and header hashes are retained.
In C++, standalone records without a source-spellable file-scope tag or alias
are indexed in the AST but only laid out if Clang needs them.

The scope is Python.h plus the opt-in top-level headers in the generated
translation unit. pyexpat.h needs expat development headers, and py_curses.h
needs the configure-selected curses development headers (or curses.h when no
variant was selected). Install them in the Clang SDK/search path or supply
--system-include DIR, repeatable. Missing prerequisites are reported as skipped;
WITH_DTRACE also requires the generated pydtrace_probes.h, not synthesized here.
No unavailable optional feature or inactive config branch is forced on.
internal/pycore_*.h is not requested. This is header exposure, not an ABI
stability promise, a macro expansion for every call site, or proof a particular
wheel uses these paths. The guards catch incompatible and known x2
configurations, not arbitrary modifications: supply trusted pristine headers.
No object files are created and no probe is linked or run.
"""

import argparse
import functools
import hashlib
import json
import re
import shlex
import subprocess
from pathlib import Path

PIN = '3.15.2'
TU = r'''#include <Python.h>
#include <datetime.h>
#include <dynamic_annotations.h>
#include <errcode.h>
#include <frameobject.h>
#include <marshal.h>
#include <opcode.h>  /* also pulls in opcode_ids.h */
#include <osdefs.h>
#include <structmember.h>

#if PY_VERSION_HEX != 0x030f02f0
#  error "expected final CPython 3.15.2 headers"
#endif
#if defined(X2_CAPI) || defined(_Py_X2_LIVE_SIZE_FLAG)
#  error "use pristine CPython headers, not x2's C API headers"
#endif
#if defined(Py_LIMITED_API) || defined(Py_TARGET_ABI3T) || defined(Py_GIL_DISABLED) \
    || defined(Py_DEBUG) || defined(Py_REF_DEBUG) || defined(Py_TRACE_REFS) \
    || defined(Py_STATS) || defined(Py_BUILD_CORE) || defined(Py_BUILD_CORE_BUILTIN) \
    || defined(Py_BUILD_CORE_MODULE)
#  error "expected full, ordinary GIL release extension headers"
#endif
#if !(defined(__linux__) && defined(__x86_64__)) \
    && !(defined(__APPLE__) && defined(__aarch64__))
#  error "audit on Linux x86-64 or macOS arm64"
#endif
#if __SIZEOF_POINTER__ != 8 || __SIZEOF_LONG__ != 8 \
    || __BYTE_ORDER__ != __ORDER_LITTLE_ENDIAN__
#  error "expected LP64 little endian"
#endif

#if defined(WITH_DTRACE) && !__has_include(<pydtrace_probes.h>)
#  define X2_AUDIT_SKIP_DTRACE 1
#else
#  include <pydtrace.h>
#endif

#if __has_include(<expat.h>)
#  include <expat.h>
#  include <pyexpat.h>
#else
#  define X2_AUDIT_SKIP_EXPAT 1
#endif

/* Match py_curses.h's configure-selected include order. Let py_curses.h
   include its configured header itself, after its ncurses setup defines. */
#if defined(HAVE_NCURSESW_NCURSES_H)
#  define X2_AUDIT_CURSES_HEADER <ncursesw/ncurses.h>
#elif defined(HAVE_NCURSESW_CURSES_H)
#  define X2_AUDIT_CURSES_HEADER <ncursesw/curses.h>
#elif defined(HAVE_NCURSES_NCURSES_H)
#  define X2_AUDIT_CURSES_HEADER <ncurses/ncurses.h>
#elif defined(HAVE_NCURSES_CURSES_H)
#  define X2_AUDIT_CURSES_HEADER <ncurses/curses.h>
#elif defined(HAVE_NCURSES_H)
#  define X2_AUDIT_CURSES_HEADER <ncurses.h>
#elif defined(HAVE_CURSES_H)
#  define X2_AUDIT_CURSES_HEADER <curses.h>
#else
#  define X2_AUDIT_CURSES_HEADER <curses.h>
#  if __has_include(<curses.h>)
#    include <curses.h>
#  endif
#endif
#if __has_include(X2_AUDIT_CURSES_HEADER)
#  include <py_curses.h>
#else
#  define X2_AUDIT_SKIP_CURSES 1
#endif
'''
LINE_MARKER = re.compile(r'^#\s+\d+\s+("(?:[^"\\]|\\.)*")')
RECORD = {'RecordDecl', 'CXXRecordDecl'}
INDEXED_DECL = RECORD | {'FunctionDecl'}
FILE_SCOPE = {'TranslationUnitDecl', 'LinkageSpecDecl', 'ExternCContextDecl'}
RECORD_TYPE = {'RecordType', 'ElaboratedType', 'ParenType', 'AttributedType'}
REQUIRED_HEADERS = {
    'Python.h', 'pyconfig.h', 'datetime.h', 'dynamic_annotations.h', 'errcode.h',
    'frameobject.h', 'marshal.h', 'opcode.h', 'opcode_ids.h', 'osdefs.h', 'structmember.h',
}
OPTIONAL_HEADERS = {
    'pydtrace.h': ('DTRACE', 'WITH_DTRACE selected but generated pydtrace_probes.h is unavailable'),
    'pyexpat.h': ('EXPAT', 'expat.h is unavailable in the compiler search path'),
    'py_curses.h': ('CURSES', 'configured curses development header is unavailable'),
}
CONDITIONAL_HEADERS = {
    'cpython/pthread_stubs.h': 'requires HAVE_PTHREAD_STUBS rather than native pthreads',
    'cpython/pyatomic_msc.h': 'MSVC atomics backend, not selected by the target Clang',
    'cpython/pyatomic_std.h': 'standard atomics fallback, not selected when Clang uses its builtin backend',
    'cpython/pystats.h': 'requires Py_STATS, excluded by the ordinary release configuration',
    'pydtrace_probes.h': 'generated probes are only required and included with WITH_DTRACE',
}
SKIP_MARKER = re.compile(rb'^#define X2_AUDIT_SKIP_([A-Z]+) 1$')
CURSES_MARKER = re.compile(rb'^#define X2_AUDIT_CURSES_HEADER (<[^>]+>)$')


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + '\n', encoding='utf-8')


def run(command, output, commands):
    commands.append(command)
    with output.open('wb') as stream:
        result = subprocess.run(command, stdout=stream, stderr=subprocess.PIPE, check=False)
    if result.stderr:
        output.with_name(output.name + '.stderr').write_bytes(result.stderr)
    if result.returncode:
        raise ValueError(f'{shlex.join(command)} exited {result.returncode}\n'
                         f'{result.stderr.decode(errors="replace").rstrip()}')


def preprocessed_headers(source, output, header_path, installed):
    headers, skipped = set(), set()
    active = curses = None
    with source.open('rb') as raw, output.open('wb') as report:
        for line in raw:
            if line.startswith(b'# '):
                match = LINE_MARKER.match(line.decode(errors='replace'))
                if match:
                    active = header_path(json.loads(match[1]))
                    if active is not None:
                        headers.add(active)
            elif line.startswith(b'#define X2_AUDIT_'):
                if match := SKIP_MARKER.fullmatch(line.rstrip()):
                    skipped.add(match[1].decode())
                elif match := CURSES_MARKER.fullmatch(line.rstrip()):
                    curses = match[1].decode()
            if active is not None:
                report.write(line)
    unavailable = {name: reason for name, (marker, reason) in OPTIONAL_HEADERS.items()
                   if marker in skipped}
    if 'py_curses.h' in unavailable and curses:
        unavailable['py_curses.h'] += f': {curses}'
    required = (REQUIRED_HEADERS | OPTIONAL_HEADERS.keys()) - unavailable.keys()
    missing = required - headers
    not_reached = {name: unavailable.get(name, CONDITIONAL_HEADERS.get(
                       name, 'not reached by this translation unit; review its inclusion conditions'))
                   for name in sorted((installed | missing | unavailable.keys()) - headers)}
    return {'reached': sorted(headers), 'not_reached': not_reached,
            'missing_required': sorted(missing), 'curses_header': curses,
            'optional_prerequisites_unavailable': unavailable}


def expand_locations(ast):
    # JSONNodeDumper elides repeated file/line in source locations across the
    # entire serialized tree, including ranges and macro spelling/expansion
    # locations. Walk all properties in JSON order, not just `inner` children.
    filename = line = None

    def visit(value):
        nonlocal filename, line
        if isinstance(value, dict):
            if {'offset', 'col', 'tokLen'} <= value.keys():
                filename = value.setdefault('file', filename)
                line = value.setdefault('line', line)
            else:
                for item in value.values():
                    visit(item)
        elif isinstance(value, list):
            for item in value:
                visit(item)

    visit(ast)


def children(node):
    return node.get('inner', ())


def walk(node):
    yield node
    for child in children(node):
        yield from walk(child)


def file_scope(node):
    for child in children(node):
        if child.get('kind') in FILE_SCOPE:
            yield from file_scope(child)
        else:
            yield child


def typedef_record(node):
    # A typedef of a pointer/array/function is not an alias for that record.
    for child in children(node):
        kind = child.get('kind')
        if kind == 'RecordType':
            return child['decl']['id']
        if kind in RECORD_TYPE:
            record = typedef_record(child)
            if record is not None:
                return record
    return None


def ast_inventory(ast, header_path):
    expand_locations(ast)

    def location(node):
        loc = node.get('loc', {})
        loc = loc.get('expansionLoc', loc)
        path = header_path(loc.get('file'))
        if path is not None:
            return {'header': path, 'line': loc['line'], 'column': loc['col']}
        return None

    declarations, records, inlines, definitions, fields_by_id = [], [], [], set(), {}
    top_level = {node.get('id') for node in file_scope(ast)}
    aliases = {}
    for node in file_scope(ast):
        loc = location(node)
        if loc is None or node.get('isImplicit'):
            continue
        declarations.append(dict(loc, kind=node['kind'], name=node.get('name'),
                                 type=node.get('type', {}).get('qualType')))
        if node['kind'] == 'TypedefDecl':
            record = typedef_record(node)
            if record is not None:
                aliases.setdefault(record, []).append(node['name'])

    for node in walk(ast):
        kind = node.get('kind')
        if node.get('isImplicit') or kind not in INDEXED_DECL:
            continue
        loc = location(node)
        if loc is None:
            continue
        name = node.get('name')
        if kind in RECORD and node.get('completeDefinition'):
            record_id = node['id']
            if record_id in definitions:
                continue
            tag = node['tagUsed']
            names = aliases.get(record_id, [])
            label = f'{tag} {name}' if name else ', '.join(names)
            label = label or f'{tag} at {loc["header"]}:{loc["line"]}:{loc["column"]}'
            anchor = None
            if record_id in top_level:
                anchor = f'{tag} {name}' if name else (names[0] if names else None)
            fields = []
            for field in children(node):
                if field.get('kind') != 'FieldDecl':
                    continue
                f = {'name': field.get('name'), 'type': field['type']['qualType'],
                     'bit_field': field.get('isBitfield', False)}
                fields.append(f)
                fields_by_id[field['id']] = label
            item = dict(loc, record=label, aliases=names, layout_anchor=anchor, fields=fields)
            records.append(item)
            definitions.add(record_id)
        elif kind == 'FunctionDecl' and node.get('inline'):
            body = next((child for child in children(node)
                         if child.get('kind') in {'CompoundStmt', 'CXXTryStmt'}), None)
            if body is not None:
                inlines.append((dict(loc, name=name, type=node['type']['qualType'],
                                     storage=node.get('storageClass')), body))

    for info, body in inlines:
        # Syntactic references: this does not distinguish reads, writes, or
        # unevaluated operands, and does not expand an uncalled macro.
        refs = {(fields_by_id.get(expr.get('referencedMemberDecl')), expr['name'])
                for expr in walk(body) if expr.get('kind') == 'MemberExpr' and expr.get('name')}
        info['member_references'] = [{'record': rec, 'field': field}
                                     for rec, field in sorted(refs, key=lambda x: (x[0] or '', x[1]))]
    key = lambda item: (item['header'], item['line'], item['column'])
    return {'file_scope_declarations': sorted(declarations, key=key),
            'records': sorted(records, key=key),
            'inline_definitions': sorted((info for info, _ in inlines), key=key)}


def audit(out, base, stem, standard, language, header_path, installed, commands):
    unit = out / f'audit.{stem}'
    unit.write_text(TU, encoding='utf-8')
    clang = [*base, '-x', language, f'-std={standard}']
    preprocessed = out / f'{stem}.preprocessed'
    run([*clang, '-E', '-dD', str(unit)], preprocessed, commands)
    coverage = preprocessed_headers(preprocessed, out / f'{stem}.headers.i', header_path, installed)
    write_json(out / f'{stem}.coverage.json', coverage)
    if missing := coverage['missing_required']:
        raise ValueError(f'{stem}: expected headers not reached under --include: {missing}')

    ast_path = out / f'{stem}.ast.json'
    run([*clang, '-fsyntax-only', '-Xclang', '-ast-dump=json', str(unit)], ast_path, commands)
    with ast_path.open(encoding='utf-8') as stream:
        inventory = ast_inventory(json.load(stream), header_path)
    write_json(out / f'{stem}.inventory.json', inventory)
    anchors = {item['layout_anchor'] for item in inventory['records'] if item['layout_anchor']}
    if not {'struct _object', 'PyDateTime_CAPI'} <= anchors:
        raise ValueError(f'{stem}: expected PyObject and datetime records missing from Clang AST inventory')
    names = {item['name'] for item in inventory['inline_definitions']}
    if not {'Py_INCREF', 'Py_DECREF', '_Py_TYPE_impl'} <= names:
        raise ValueError(f'{stem}: expected reference-count/type inline definitions missing from Clang AST')

    layouts = out / f'{stem}.layouts.txt'
    if language == 'c++':
        # Complete C++ dumps can try to lay out dependent standard library
        # templates. Request normal layouts, forcing extension header types
        # (and their by-value nested members) via sizeof instead.
        unit = out / 'layouts.cc'
        asserts = ''.join(f'static_assert(sizeof({anchor}) > 0);\n' for anchor in sorted(anchors))
        unit.write_text(TU + '\n' + asserts, encoding='utf-8')
        flag = '-fdump-record-layouts'
    else:
        flag = '-fdump-record-layouts-complete'
    run([*clang, '-fsyntax-only', '-Xclang', flag, str(unit)], layouts, commands)
    if b'*** Dumping AST Record Layout' not in layouts.read_bytes():
        raise ValueError(f'{stem}: Clang did not emit record layouts')
    return set(coverage['reached'])


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--include', required=True, type=Path, help='pristine installed CPython include directory')
    parser.add_argument('--out', required=True, type=Path, help='new directory for compiler evidence')
    parser.add_argument('--clang', default='clang', help='Clang driver executable (default: clang)')
    parser.add_argument('--system-include', type=Path, action='append', default=[],
                        help='additional system development header directory (repeatable)')
    args = parser.parse_args()
    include = args.include.resolve()
    out = args.out.resolve()

    @functools.lru_cache(maxsize=None)
    def header_path(filename):
        if not filename or filename.startswith('<'):
            return None
        path = Path(filename)
        return path.relative_to(include).as_posix() if path.is_relative_to(include) else None

    try:
        for name in ('Python.h', 'pyconfig.h'):
            if not (include / name).is_file():
                raise ValueError(f'missing {include / name}')
        out.mkdir(parents=True)
        commands = []
        base = [args.clang, '-I', str(include), '-DNDEBUG', '-fno-color-diagnostics']
        for directory in args.system_include:
            base.extend(('-isystem', str(directory.resolve())))
        installed = {path.relative_to(include).as_posix()
                     for pattern in ('*.h', 'cpython/*.h')
                     for path in include.glob(pattern) if path.is_file()}
        try:
            run([args.clang, '--version'], out / 'clang-version.txt', commands)
            run([args.clang, '-dumpmachine'], out / 'clang-target.txt', commands)
            headers = audit(out, base, 'c', 'c17', 'c', header_path, installed, commands)
            headers |= audit(out, base, 'cc', 'c++17', 'c++', header_path, installed, commands)
            write_json(out / 'inputs.json', {'cpython_version': PIN, 'include': str(include),
                       'sha256': {name: hashlib.sha256((include / name).read_bytes()).hexdigest()
                                  for name in sorted(headers)}})
        finally:
            write_json(out / 'commands.json', commands)
    except (OSError, ValueError) as error:
        parser.exit(2, f'audit_headers: {error}\n')
    print(out)


if __name__ == '__main__':
    main()
