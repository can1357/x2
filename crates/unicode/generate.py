#!/usr/bin/env python3
"""Generate Unicode data with CPython 3.14.6 (stdlib only).

Usage: python3.14 crates/unicode/generate.py [--ucd /path/to/UCD.zip]
The optional archive avoids a download; its SHA-256 is always verified.
"""
import argparse
from fractions import Fraction
import hashlib
from pathlib import Path
import struct
import sys
import unicodedata as ud
import urllib.request
import zipfile
import io

LIMIT = 0x110000
VERSION = '16.0.0'
ARCHIVE_SHA256 = 'c86dd81f2b14a43b0cc064aa5f89aa7241386801e35c59c7984e579832634eb2'
ROOT = Path(__file__).resolve().parent / 'src' / 'tables'
CATEGORIES = 'Cn Lu Ll Lt Lm Lo Mn Mc Me Nd Nl No Pc Pd Ps Pe Pi Pf Po Sm Sc Sk So Zs Zl Zp Cc Cf Cs Co'.split()
BIDI = ['', 'L', 'R', 'AL', 'EN', 'ES', 'ET', 'AN', 'CS', 'NSM', 'BN', 'B', 'S', 'WS', 'ON', 'LRE', 'LRO', 'RLE', 'RLO', 'PDF', 'LRI', 'RLI', 'FSI', 'PDI']
WIDTH = ['N', 'Na', 'A', 'H', 'W', 'F']
FLAGS = ['isalpha', 'isdecimal', 'isdigit', 'isnumeric', 'isalnum', 'isspace', 'isprintable', 'islower', 'isupper', 'istitle', 'is_cased', 'is_case_ignorable', 'is_linebreak', 'is_whitespace']
PROPERTIES = ['category', 'bidirectional', 'combining', 'east_asian_width', 'mirrored', 'decomposition'] + FLAGS + ['is_titlecase', 'decimal', 'digit', 'numeric', 'lower', 'upper', 'title', 'casefold', 'name']
OFFSET = 14695981039346656037
PRIME = 1099511628211
MASK = (1 << 64) - 1


def hash_bytes(state, value):
    for byte in value:
        state = ((state ^ byte) * PRIME) & MASK
    return state


def fields(text):
    for line in text.splitlines():
        line = line.split('#', 1)[0].strip()
        if line:
            yield [part.strip() for part in line.split(';')]


def points(text):
    ends = text.split('..')
    return range(int(ends[0], 16), int(ends[-1], 16) + 1)


def trie(values, stem):
    blocks = []
    unique = {}
    top = []
    for start in range(0, LIMIT, 256):
        block = tuple(values[start:start + 256])
        if block not in unique:
            unique[block] = len(blocks)
            blocks.append(block)
        top.append(unique[block])
    assert max(values) < 65536 and len(blocks) < 65536
    save(stem + '_index.bin', struct.pack('<' + 'H' * len(top), *top))
    flat = [x for block in blocks for x in block]
    save(stem + '_blocks.bin', struct.pack('<' + 'H' * len(flat), *flat))


SIZES = {}


def save(name, data):
    (ROOT / name).write_bytes(data)
    SIZES[name] = len(data)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--ucd', type=Path)
    args = parser.parse_args()
    assert sys.implementation.name == 'cpython' and sys.version_info[:3] == (3, 14, 6)
    assert ud.unidata_version == VERSION
    archive = args.ucd.read_bytes() if args.ucd else urllib.request.urlopen(
        f'https://www.unicode.org/Public/zipped/{VERSION}/UCD.zip').read()
    assert hashlib.sha256(archive).hexdigest() == ARCHIVE_SHA256
    ucd = zipfile.ZipFile(io.BytesIO(archive))
    text = lambda path: ucd.read(path).decode('utf-8')
    derived = {prop: set() for prop in ['Cased', 'Case_Ignorable', 'Lowercase', 'Uppercase']}
    for row in fields(text('DerivedCoreProperties.txt')):
        if row[1] in derived:
            derived[row[1]].update(points(row[0]))
    numbers = {}
    for row in fields(text('extracted/DerivedNumericValues.txt')):
        fraction = Fraction(row[3])
        for cp in points(row[0]):
            numbers[cp] = fraction
    algorithms = []
    algorithm_points = set()
    algorithm_hash = OFFSET
    for row in fields(text('extracted/DerivedName.txt')):
        if row[1].endswith('*'):
            interval = points(row[0])
            prefix = row[1][:-1]
            emits_name = ud.name(chr(interval.start), None) is not None
            for cp in interval:
                expected = prefix + f'{cp:04X}'
                assert ud.lookup(expected) == chr(cp)
                assert ud.lookup(expected.lower()) == chr(cp)
                assert ud.name(chr(cp), None) == (expected if emits_name else None)
                algorithm_hash = hash_bytes(algorithm_hash, struct.pack('<I', cp))
            algorithms.append((interval.start, interval.stop - 1, prefix, emits_name))
            algorithm_points.update(interval)
    records = []
    record_ids = {}
    indices = []
    fractions = [None]
    fraction_ids = {None: 0}
    decompositions = bytearray(b'\0')
    decomposition_ids = {'': 0}
    mappings = {prop: bytearray() for prop in ['lower', 'upper', 'title', 'casefold']}
    names = []
    checksums = [OFFSET] * len(PROPERTIES)
    reverse_hash = OFFSET
    for cp in range(LIMIT):
        c = chr(cp)
        category = ud.category(c)
        bidi = ud.bidirectional(c)
        width = ud.east_asian_width(c)
        combining = ud.combining(c)
        mirrored = ud.mirrored(c)
        decomposition = ud.decomposition(c)
        decimal = ud.decimal(c, None)
        digit = ud.digit(c, None)
        numeric = ud.numeric(c, None)
        fraction = numbers.get(cp)
        assert (numeric is None) == (fraction is None)
        if fraction is not None:
            assert float(fraction) == numeric
        lower, upper, title = c.islower(), c.isupper(), c.istitle()
        cased = lower or upper or title
        # Probe the contextual final-sigma rule in both directions. This also
        # distinguishes cased+case-ignorable characters such as U+0345.
        ignorable = ('A\u03a3' + c + ('!' if cased else 'A')).lower()[1] == ('\u03c2' if cased else '\u03c3')
        linebreak = ('A' + c + 'B').splitlines() == ['A', 'B']
        whitespace = c.split() == [] and c.strip() == ''
        flags = [c.isalpha(), c.isdecimal(), c.isdigit(), c.isnumeric(), c.isalnum(), c.isspace(), c.isprintable(), lower, upper, title, cased, ignorable, linebreak, whitespace]
        # Independently validate every definition, including Python's extra
        # C0 whitespace and the category exceptions in printable().
        assert flags[:7] == [category.startswith('L'), decimal is not None, digit is not None, fraction is not None, category.startswith('L') or fraction is not None, category == 'Zs' or bidi in ('WS', 'B', 'S'), cp == 32 or category[0] not in 'CZ']
        assert lower == (cp in derived['Lowercase'])
        assert upper == (cp in derived['Uppercase'])
        assert title == (category == 'Lt' or upper)
        assert cased == (cp in derived['Cased'])
        assert ignorable == (cp in derived['Case_Ignorable'])
        assert linebreak == (cp in (10, 11, 12, 13, 28, 29, 30, 133, 0x2028, 0x2029))
        assert whitespace == c.isspace()
        if fraction not in fraction_ids:
            fraction_ids[fraction] = len(fractions)
            fractions.append(fraction)
        if decomposition not in decomposition_ids:
            decomposition_ids[decomposition] = len(decompositions)
            decompositions.extend(decomposition.encode('ascii') + b'\0')
        bitset = sum(int(flag) << i for i, flag in enumerate(flags)) | (mirrored << 14)
        record = struct.pack('<BBBBHBBHI', CATEGORIES.index(category), BIDI.index(bidi), WIDTH.index(width), combining, bitset, 255 if decimal is None else decimal, 255 if digit is None else digit, fraction_ids[fraction], decomposition_ids[decomposition])
        if record not in record_ids:
            record_ids[record] = len(records)
            records.append(record)
        indices.append(record_ids[record])
        canonical = [bytes([CATEGORIES.index(category)]), bytes([BIDI.index(bidi)]), bytes([combining]), bytes([WIDTH.index(width)]), bytes([mirrored]), decomposition.encode('ascii') + b'\0']
        canonical.extend(bytes([int(flag)]) for flag in flags)
        canonical.append(bytes([int(category == 'Lt')]))
        canonical += [bytes([255 if decimal is None else decimal]), bytes([255 if digit is None else digit]), struct.pack('<qQ', 0, 0) if fraction is None else struct.pack('<qQ', fraction.numerator, fraction.denominator)]
        for prop in mappings:
            mapped = tuple(map(ord, getattr(c, prop)()))
            assert 1 <= len(mapped) <= 3
            if mapped != (cp,):
                mappings[prop].extend(struct.pack('<IBIII', cp, len(mapped), *(mapped + (0,) * (3 - len(mapped)))))
            canonical.append(bytes([len(mapped)]) + struct.pack('<' + 'I' * len(mapped), *mapped))
        name = ud.name(c, None)
        canonical.append((name or '').encode('ascii') + b'\0')
        if name:
            assert ud.lookup(name) == c
            assert ud.lookup(name.lower()) == c
            reverse_hash = hash_bytes(reverse_hash, struct.pack('<I', cp))
            if cp not in algorithm_points and not 0xAC00 <= cp <= 0xD7A3:
                names.append((name, cp))
        for i, value in enumerate(canonical):
            checksums[i] = hash_bytes(checksums[i], value)
    ROOT.mkdir(parents=True, exist_ok=True)
    trie(indices, 'properties')
    save('records.bin', b''.join(records))
    save('ascii.bin', b''.join(records[i] for i in indices[:128]))
    save('numeric.bin', b''.join(struct.pack('<qQ', 0, 0) if f is None else struct.pack('<qQ', f.numerator, f.denominator) for f in fractions))
    save('decomposition.bin', decompositions)
    for prop, data in mappings.items():
        save(prop + '.bin', data)
    aliases = []
    for row in fields(text('NameAliases.txt')):
        cp, alias = int(row[0], 16), row[1]
        assert ud.lookup(alias) == chr(cp) and ud.lookup(alias.lower()) == chr(cp)
        aliases.append((alias, cp))
        names.append((alias, cp))
    aliases.sort()
    for alias, cp in aliases:
        reverse_hash = hash_bytes(reverse_hash, struct.pack('<I', cp))
    # Front coding in lexical blocks of 16: (prefix length, suffix length,
    # suffix bytes). Each block has an absolute byte offset. Aliases participate
    # in reverse lookup but never appear in the codepoint-to-name trie.
    names.sort()
    name_ids = [0] * LIMIT
    compressed = bytearray()
    offsets = bytearray()
    codepoints = bytearray()
    for i, (name, cp) in enumerate(names):
        assert len(name) < 128
        if i % 16 == 0:
            offsets.extend(struct.pack('<I', len(compressed)))
            previous = ''
        prefix = 0
        while prefix < min(len(name), len(previous)) and name[prefix] == previous[prefix]:
            prefix += 1
        suffix = name[prefix:].encode('ascii')
        compressed.extend(bytes([prefix, len(suffix)]) + suffix)
        codepoints.extend(struct.pack('<I', cp))
        previous = name
        if ud.name(chr(cp), None) == name:
            name_ids[cp] = i + 1
    trie(name_ids, 'names')
    save('names.bin', compressed)
    save('name_offsets.bin', offsets)
    save('name_codepoints.bin', codepoints)
    sequences = []
    sequence_hash = OFFSET
    for row in fields(text('NamedSequences.txt')):
        seq = tuple(int(c, 16) for c in row[1].split())
        assert ud.lookup(row[0]) == ''.join(map(chr, seq))
        assert ud.lookup(row[0].lower()) == ''.join(map(chr, seq))
        # CPython's escape grammar excludes named sequences.
        try:
            compile("'\\N{" + row[0] + "}'", '<unicode-generator>', 'eval')
        except SyntaxError:
            pass
        else:
            raise AssertionError(row[0])
        sequences.append((row[0], seq))
    sequences.sort()
    for _, seq in sequences:
        sequence_hash = hash_bytes(sequence_hash, bytes([len(seq)]) + b''.join(struct.pack('<I', cp) for cp in seq))
    def quote(value):
        return '"' + value.replace('\\', '\\\\').replace('"', '\\"') + '"'
    output = ['// Generated by generate.py; do not edit.', 'pub(super) const VERSION: &str = "16.0.0";', f'pub(super) const NAME_COUNT: usize = {len(names)};', 'pub(super) const ALGORITHMS: &[(u32, u32, &str, bool)] = &[']
    output += [f'    ({lo}, {hi}, {quote(prefix)}, {str(emits).lower()}),' for lo, hi, prefix, emits in algorithms]
    output += ['];', '#[cfg(test)]', 'pub(super) const CHECKSUMS: &[(&str, u64)] = &[']
    output += [f'    ({quote(prop)}, {checksum}),' for prop, checksum in zip(PROPERTIES, checksums, strict=True)]
    output += ['];', '#[cfg(test)]', f'pub(super) const REVERSE_CHECKSUM: u64 = {reverse_hash};', '#[cfg(test)]', f'pub(super) const ALGORITHM_CHECKSUM: u64 = {algorithm_hash};', '#[cfg(test)]', f'pub(super) const SEQUENCE_CHECKSUM: u64 = {sequence_hash};', '#[cfg(test)]', 'pub(super) const ALIASES: &[(&str, u32)] = &[']
    output += [f'    ({quote(alias)}, {cp}),' for alias, cp in aliases]
    output += ['];', 'pub(super) const SEQUENCES: &[(&str, &[u32])] = &[']
    output += [f'    ({quote(name)}, &{list(seq)}),' for name, seq in sequences]
    output += ['];']
    save('mod.rs', ('\n'.join(output) + '\n').encode())
    print(f'{len(records)} shared property records; {len(names)} names and aliases')
    for filename, size in sorted(SIZES.items()):
        print(f'{filename}: {size:,} bytes')
    print(f'Total: {sum(SIZES.values()):,} bytes')


if __name__ == '__main__':
    main()
