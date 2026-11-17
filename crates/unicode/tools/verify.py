#!/usr/bin/env python3
"""Compare every Unicode-database-dependent answer of an interpreter with CPython 3.15.2.

Each property is evaluated for every code point 0..0x10FFFF (surrogates included);
the answers are joined and digested with SHA-256. The digests of the oracle are
committed in expected.json next to this script.

    python3.15 verify.py bless          # oracle half: rewrite expected.json
    python3.15 verify.py check X2      # run this script under X2, compare
    X2 verify.py digest                # print the digests as JSON (used by check)
    PY verify.py dump PROPERTY          # one answer per line, for diagnosis

`check` reports every property whose digest differs and, for each, the first
differing code points with both answers (by running `dump` under both).
"""
import hashlib
import json
import os
import subprocess
import sys
import unicodedata as ud

LIMIT = 0x110000
EXPECTED = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'expected.json')
ORACLE_VERSION = (3, 15, 2)
SEQUENCE_COUNT = 50000


def optional(function):
    def answer(c):
        try:
            return function(c)
        except ValueError:
            return '<ValueError>'
    return answer


def lookup(database):
    def answer(c):
        name = database.name(c, None)
        if name is None:
            return ''
        return '%s %s' % (database.lookup(name) == c, database.lookup(name.lower()) == c)
    return answer


def database_properties(prefix, database):
    table = {
        'category': database.category,
        'bidirectional': database.bidirectional,
        'combining': database.combining,
        'east_asian_width': database.east_asian_width,
        'mirrored': database.mirrored,
        'decomposition': database.decomposition,
        'decimal': optional(database.decimal),
        'digit': optional(database.digit),
        'numeric': optional(database.numeric),
        'name': optional(database.name),
        'lookup': lookup(database),
    }
    for form in ('NFC', 'NFD', 'NFKC', 'NFKD'):
        table['normalize_' + form] = (lambda form: lambda c: database.normalize(form, c))(form)
        table['is_normalized_' + form] = (lambda form: lambda c: database.is_normalized(form, c))(form)
        # Pair each character with a combining acute and a Hangul jamo to
        # exercise composition across characters.
        table['normalize_pair_' + form] = (lambda form: lambda c: database.normalize(form, c + '\u0301\u1161'))(form)
    return {prefix + key: value for key, value in table.items()}


def str_properties():
    table = {}
    for method in ('isalpha', 'isdecimal', 'isdigit', 'isnumeric', 'isalnum', 'isspace',
                   'isprintable', 'islower', 'isupper', 'istitle', 'isidentifier',
                   'lower', 'upper', 'title', 'casefold', 'capitalize', 'swapcase'):
        table['str.' + method] = (lambda method: lambda c: getattr(c, method)())(method)
    table['str.isidentifier_continue'] = lambda c: ('_' + c).isidentifier()
    table['str.title_context'] = lambda c: ('a' + c + 'a').title()
    table['str.istitle_context'] = lambda c: ('A' + c + 'a').istitle()
    table['str.final_sigma'] = lambda c: ('A\u03a3' + c).lower() + ('A\u03a3' + c + 'A').lower()
    table['str.splitlines'] = lambda c: '|'.join(('A' + c + 'B').splitlines())
    table['str.split'] = lambda c: '|'.join(('A' + c + 'B').split())
    table['str.strip'] = lambda c: (c + 'A' + c).strip()
    table['str.isascii'] = lambda c: c.isascii()
    table['str.upper_lower'] = lambda c: c.upper().lower() + c.lower().upper()
    return table


def segmentation_properties():
    return {
        'block': lambda c: ud.block(c),
        'grapheme_cluster_break': lambda c: ud.grapheme_cluster_break(c),
        'indic_conjunct_break': lambda c: ud.indic_conjunct_break(c),
        'extended_pictographic': lambda c: ud.extended_pictographic(c),
        'isxidstart': lambda c: ud.isxidstart(c),
        'isxidcontinue': lambda c: ud.isxidcontinue(c),
        'iter_graphemes_pair': lambda c: ','.join(str(s.end) for s in ud.iter_graphemes(c + '\u0301' + c)),
    }


def properties():
    table = {}
    table.update(database_properties('', ud))
    table.update(database_properties('ucd_3_2_0.', ud.ucd_3_2_0))
    table.update(str_properties())
    table.update(segmentation_properties())
    return table


def answers(function):
    for cp in range(LIMIT):
        value = function(chr(cp))
        yield value if isinstance(value, str) else repr(value)


def grapheme_sequences():
    # Characters of every distinct grapheme class, in deterministic LCG sequences.
    seen = {}
    for cp in range(LIMIT):
        c = chr(cp)
        key = (ud.grapheme_cluster_break(c), ud.indic_conjunct_break(c), ud.extended_pictographic(c))
        members = seen.setdefault(key, [])
        if len(members) < 4:
            members.append(c)
    pool = sorted(c for members in seen.values() for c in members)
    state = 0
    for _ in range(SEQUENCE_COUNT):
        state = (state * 6364136223846793005 + 1442695040888963407) & 0xFFFFFFFFFFFFFFFF
        length = 1 + (state >> 33) % 10
        chars = []
        for _ in range(length):
            state = (state * 6364136223846793005 + 1442695040888963407) & 0xFFFFFFFFFFFFFFFF
            chars.append(pool[(state >> 33) % len(pool)])
        text = ''.join(chars)
        start = (state >> 40) % (length + 1)
        yield '%s:%d %s' % (text, start, ','.join('%d-%d' % (s.start, s.end) for s in ud.iter_graphemes(text, start)))


def stream(prop):
    if prop == 'iter_graphemes_sequences':
        return grapheme_sequences()
    return answers(properties()[prop])


def property_names():
    return sorted(properties()) + ['iter_graphemes_sequences']


def digest(prop):
    h = hashlib.sha256()
    for answer in stream(prop):
        h.update(answer.encode('utf-8', 'surrogatepass') + b'\0')
    return h.hexdigest()


def all_digests():
    result = {'unidata_version': ud.unidata_version}
    for prop in property_names():
        try:
            result[prop] = digest(prop)
        except Exception as error:
            result[prop] = 'error: %s: %s' % (type(error).__name__, error)
    return result


def run(interpreter, *args):
    output = subprocess.run([interpreter, os.path.abspath(__file__), *args], check=True,
                            capture_output=True).stdout
    return output.decode('utf-8', 'surrogatepass')


def main():
    command = sys.argv[1] if len(sys.argv) > 1 else ''
    if command == 'bless':
        assert sys.implementation.name == 'cpython' and sys.version_info[:3] == ORACLE_VERSION
        with open(EXPECTED, 'w') as handle:
            json.dump(all_digests(), handle, indent=1, sort_keys=True)
            handle.write('\n')
    elif command == 'digest':
        print(json.dumps(all_digests(), sort_keys=True))
    elif command == 'dump':
        out = sys.stdout.buffer
        for answer in stream(sys.argv[2]):
            out.write(answer.encode('utf-8', 'surrogatepass').replace(b'\n', b'\\n') + b'\n')
    elif command == 'check':
        assert sys.implementation.name == 'cpython' and sys.version_info[:3] == ORACLE_VERSION
        x2 = sys.argv[2]
        with open(EXPECTED) as handle:
            expected = json.load(handle)
        actual = json.loads(run(x2, 'digest'))
        failures = sorted(key for key in expected if actual.get(key) != expected[key])
        for prop in failures:
            print('MISMATCH', prop)
            if prop == 'unidata_version' or actual.get(prop, '').startswith('error'):
                print('  oracle %r, x2 %r' % (expected[prop], actual.get(prop)))
                continue
            mine = run(x2, 'dump', prop).split('\n')
            theirs = run(sys.executable, 'dump', prop).split('\n')
            shown = 0
            for index, (a, b) in enumerate(zip(theirs, mine)):
                if a != b:
                    print('  %06X oracle %r x2 %r' % (index, a, b))
                    shown += 1
                    if shown == 20:
                        break
        print('%d properties checked, %d mismatched' % (len(expected), len(failures)))
        sys.exit(1 if failures else 0)
    else:
        sys.exit(__doc__)


if __name__ == '__main__':
    main()
