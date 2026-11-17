#!/usr/bin/env python3
"""Generate Unicode data with CPython 3.15.2 (stdlib only).

Usage: python3.15 crates/unicode/generate.py [--ucd /path/to/UCD.zip]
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
VERSION = '17.0.0'
ARCHIVE_SHA256 = '2066d1909b2ea93916ce092da1c0ee4808ea3ef8407c94b4f14f5b7eb263d28e'
ROOT = Path(__file__).resolve().parent / 'src' / 'tables'
CATEGORIES = 'Cn Lu Ll Lt Lm Lo Mn Mc Me Nd Nl No Pc Pd Ps Pe Pi Pf Po Sm Sc Sk So Zs Zl Zp Cc Cf Cs Co'.split()
BIDI = ['', 'L', 'R', 'AL', 'EN', 'ES', 'ET', 'AN', 'CS', 'NSM', 'BN', 'B', 'S', 'WS', 'ON', 'LRE', 'LRO', 'RLE', 'RLO', 'PDF', 'LRI', 'RLI', 'FSI', 'PDI']
WIDTH = ['N', 'Na', 'A', 'H', 'W', 'F']
FORMS = ['NFC', 'NFD', 'NFKC', 'NFKD']
# CPython's quick-check byte: two bits per property (0 yes, 1 maybe, 2 no).
QUICK_CHECKS = ['NFD_QC', 'NFKD_QC', 'NFC_QC', 'NFKC_QC']
OLD_PROPERTIES = ['category', 'bidirectional', 'combining', 'east_asian_width', 'mirrored', 'decomposition', 'decimal', 'digit', 'numeric', 'name']
GRAPHEME_BREAK = ['Other', 'CR', 'LF', 'Control', 'Extend', 'ZWJ', 'Regional_Indicator', 'Prepend', 'SpacingMark', 'L', 'V', 'T', 'LV', 'LVT']
CONJUNCT_BREAK = ['None', 'Linker', 'Consonant', 'Extend']
SEGMENTATION_PROPERTIES = ['block', 'grapheme_cluster_break', 'indic_conjunct_break', 'extended_pictographic', 'isxidstart', 'isxidcontinue']
SEQUENCE_COUNT = 20000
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


def trie(stem, *columns):
    # Every column gets its own 256-code-point index; all columns share one
    # deduplicated block store, so a second database version costs only the
    # blocks in which it differs.
    blocks = []
    unique = {}
    for column, values in columns:
        assert max(values) < 65536
        top = []
        for start in range(0, LIMIT, 256):
            block = tuple(values[start:start + 256])
            if block not in unique:
                unique[block] = len(blocks)
                blocks.append(block)
            top.append(unique[block])
        save(column + '_index.bin', struct.pack('<' + 'H' * len(top), *top))
    assert len(blocks) < 65536
    flat = [x for block in blocks for x in block]
    save(stem + '_blocks.bin', struct.pack('<' + 'H' * len(flat), *flat))


def utf32(text):
    return text.encode('utf-32-le', 'surrogatepass')


def sequences_for(pool):
    # A 64-bit LCG (Knuth's MMIX constants) shared with the Rust tests.
    state = 0
    for _ in range(SEQUENCE_COUNT):
        state = (state * 6364136223846793005 + 1442695040888963407) & MASK
        length = 1 + (state >> 33) % 8
        chars = []
        for _ in range(length):
            state = (state * 6364136223846793005 + 1442695040888963407) & MASK
            chars.append(chr(pool[(state >> 33) % len(pool)]))
        yield ''.join(chars)


SIZES = {}


def save(name, data):
    (ROOT / name).write_bytes(data)
    SIZES[name] = len(data)


def segmentation(text):
    """Tables for blocks, grapheme breaks and XID (the 3.15 additions).

    Returns the Rust metadata lines; every answer comes from the oracle and is
    cross-checked against the UCD source files.
    """
    block_ranges = []
    expected_blocks = {}
    for row in fields(text('Blocks.txt')):
        interval = points(row[0])
        block_ranges.append((interval.start, interval.stop - 1, row[1]))
        for cp in interval:
            expected_blocks[cp] = row[1]
    block_ranges.sort()
    expected_break = {}
    for row in fields(text('auxiliary/GraphemeBreakProperty.txt')):
        for cp in points(row[0]):
            expected_break[cp] = row[1]
    core = {'InCB': {}, 'XID_Start': set(), 'XID_Continue': set()}
    for row in fields(text('DerivedCoreProperties.txt')):
        if row[1] == 'InCB':
            core['InCB'].update(dict.fromkeys(points(row[0]), row[2]))
        elif row[1] in ('XID_Start', 'XID_Continue'):
            core[row[1]].update(points(row[0]))
    pictographic = set()
    for row in fields(text('emoji/emoji-data.txt')):
        if row[1] == 'Extended_Pictographic':
            pictographic.update(points(row[0]))
    grapheme_values = []
    checksums = [OFFSET] * len(SEGMENTATION_PROPERTIES)
    representatives = {}
    for cp in range(LIMIT):
        c = chr(cp)
        block = ud.block(c)
        assert block == expected_blocks.get(cp, 'No_Block'), hex(cp)
        gcb = ud.grapheme_cluster_break(c)
        assert gcb == expected_break.get(cp, 'Other'), hex(cp)
        incb = ud.indic_conjunct_break(c)
        assert incb == core['InCB'].get(cp, 'None'), hex(cp)
        ep = ud.extended_pictographic(c)
        assert ep == (cp in pictographic), hex(cp)
        xids, xidc = ud.isxidstart(c), ud.isxidcontinue(c)
        assert xids == (cp in core['XID_Start']) and xidc == (cp in core['XID_Continue']), hex(cp)
        # str.isidentifier is defined over exactly these two properties.
        assert c.isidentifier() == (xids or c == '_'), hex(cp)
        assert ('_' + c).isidentifier() == xidc, hex(cp)
        value = GRAPHEME_BREAK.index(gcb) | CONJUNCT_BREAK.index(incb) << 4 | ep << 6 | xids << 7 | xidc << 8
        grapheme_values.append(value)
        representatives.setdefault(value & 0x7F, []).append(cp)
        answers = [block.encode('ascii') + b'\0', bytes([GRAPHEME_BREAK.index(gcb)]), bytes([CONJUNCT_BREAK.index(incb)]), bytes([ep]), bytes([xids]), bytes([xidc])]
        for i, answer in enumerate(answers):
            checksums[i] = hash_bytes(checksums[i], answer)
    trie('grapheme', ('grapheme', grapheme_values))
    # Grapheme sequences draw from up to three code points of every distinct
    # (break, conjunct break, pictographic) class; each sequence contributes
    # its cluster end offsets as little-endian u32 values and a 0xFFFFFFFF.
    pool = sorted(cp for members in representatives.values() for cp in members[:3])
    grapheme_hash = OFFSET
    for sequence in sequences_for(pool):
        ends = [segment.end for segment in ud.iter_graphemes(sequence)]
        grapheme_hash = hash_bytes(grapheme_hash, b''.join(struct.pack('<I', end) for end in ends) + b'\xff\xff\xff\xff')
    # Blocks are disjoint sorted ranges, searched by binary search; code
    # points outside every range answer 'No_Block'.
    output = ['pub const BLOCKS: &[(u32, u32, &str)] = &[']
    output += [f'    ({lo}, {hi}, "{name}"),' for lo, hi, name in block_ranges]
    output += ['];', '#[cfg(test)]', 'pub const SEGMENTATION_CHECKSUMS: &[(&str, u64)] = &[']
    output += [f'    ("{prop}", {checksum}),' for prop, checksum in zip(SEGMENTATION_PROPERTIES, checksums, strict=True)]
    output += ['];', '#[cfg(test)]', f'pub const GRAPHEME_POOL: &[u32] = &{pool};', '#[cfg(test)]', f'pub const GRAPHEME_CHECKSUM: u64 = {grapheme_hash};']
    return output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--ucd', type=Path)
    args = parser.parse_args()
    assert sys.implementation.name == 'cpython' and sys.version_info[:3] == (3, 15, 2)
    assert ud.unidata_version == VERSION
    archive = args.ucd.read_bytes() if args.ucd else urllib.request.urlopen(
        f'https://www.unicode.org/Public/{VERSION}/ucd/UCD.zip').read()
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
    quickchecks = [0] * LIMIT
    for row in fields(text('DerivedNormalizationProps.txt')):
        if len(row) > 2 and row[1] in QUICK_CHECKS:
            shift = QUICK_CHECKS.index(row[1]) * 2
            for cp in points(row[0]):
                assert not (quickchecks[cp] >> shift) & 3
                quickchecks[cp] |= ('MN'.index(row[2]) + 1) << shift
    exclusions = {int(row[0], 16) for row in fields(text('CompositionExclusions.txt'))}
    old = ud.ucd_3_2_0
    assert old.unidata_version == '3.2.0'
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
    old_indices = []
    numeric_overrides = []
    compositions = []
    normalization_hashes = [OFFSET] * (2 * len(FORMS))
    normalized_hashes = [OFFSET] * (2 * len(FORMS))
    old_checksums = [OFFSET] * len(OLD_PROPERTIES)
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
        quickcheck = quickchecks[cp]
        for i, form in enumerate(QUICK_CHECKS):
            # A single character is normalized exactly when its quick check
            # is not "no", unless "maybe" needs the full algorithm.
            answer = (quickcheck >> (2 * i)) & 3
            if answer != 1:
                assert ud.is_normalized(form[:-3], c) == (answer == 0), (hex(cp), form)
        parts = decomposition.split()
        if len(parts) == 2 and not parts[0].startswith('<') and cp not in exclusions:
            first, second = (int(part, 16) for part in parts)
            if ud.combining(chr(first)) == 0:
                compositions.append((first, second, cp))
        bitset = sum(int(flag) << i for i, flag in enumerate(flags)) | (mirrored << 14)
        record = struct.pack('<BBBBHBBHIB', CATEGORIES.index(category), BIDI.index(bidi), WIDTH.index(width), combining, bitset, 255 if decimal is None else decimal, 255 if digit is None else digit, fraction_ids[fraction], decomposition_ids[decomposition], quickcheck)
        if record not in record_ids:
            record_ids[record] = len(records)
            records.append(record)
        indices.append(record_ids[record])
        # The 3.2.0 view shares the record format and tables; only the
        # answers of ucd_3_2_0 replace the current ones (flags other than
        # mirrored and the quick checks are unused for this view).
        old_category = old.category(c)
        old_decomposition = old.decomposition(c)
        old_decimal = old.decimal(c, None)
        old_digit = old.digit(c, None)
        old_numeric = old.numeric(c, None)
        old_name = old.name(c, None)
        assert old_name == (None if old_category == 'Cn' else ud.name(c, None)), hex(cp)
        assert old_decomposition == ('' if old_category == 'Cn' else decomposition), hex(cp)
        # 3.2.0 numeric values are plain doubles (one exceeds i64), so the
        # record keeps the current fraction and assigned characters whose
        # value changed get an explicit override; unassigned ones have none.
        if old_category == 'Cn':
            assert old_numeric is None
        elif old_numeric != numeric:
            numeric_overrides.append((cp, old_numeric))
        old_bitset = (bitset & ~(1 << 14)) | (old.mirrored(c) << 14)
        old_record = struct.pack('<BBBBHBBHIB', CATEGORIES.index(old_category), BIDI.index(old.bidirectional(c)), WIDTH.index(old.east_asian_width(c)), old.combining(c), old_bitset, 255 if old_decimal is None else old_decimal, 255 if old_digit is None else old_digit, fraction_ids[fraction], decomposition_ids[old_decomposition], quickcheck)
        if old_record not in record_ids:
            record_ids[old_record] = len(records)
            records.append(old_record)
        old_indices.append(record_ids[old_record])
        old_canonical = [bytes([CATEGORIES.index(old_category)]), bytes([BIDI.index(old.bidirectional(c))]), bytes([old.combining(c)]), bytes([WIDTH.index(old.east_asian_width(c))]), bytes([old.mirrored(c)]), old_decomposition.encode('ascii') + b'\0', bytes([255 if old_decimal is None else old_decimal]), bytes([255 if old_digit is None else old_digit]), b'\xff' * 8 if old_numeric is None else struct.pack('<d', old_numeric), (old_name or '').encode('ascii') + b'\0']
        for i, value in enumerate(old_canonical):
            old_checksums[i] = hash_bytes(old_checksums[i], value)
        for version, database in enumerate((ud, old)):
            for i, form in enumerate(FORMS):
                slot = version * len(FORMS) + i
                normalization_hashes[slot] = hash_bytes(normalization_hashes[slot], utf32(database.normalize(form, c)) + b'\xff\xff\xff\xff')
                normalized_hashes[slot] = hash_bytes(normalized_hashes[slot], bytes([database.is_normalized(form, c)]))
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
    trie('properties', ('properties', indices), ('properties_3_2_0', old_indices))
    save('records.bin', b''.join(records))
    compositions.sort()
    save('composition.bin', b''.join(struct.pack('<III', *row) for row in compositions))
    # ucd_3_2_0's normalization replaces a few decompositions by single
    # code points (CPython's normalization_3_2_0); recover them by probing.
    corrections = []
    for cp in range(LIMIT):
        c = chr(cp)
        if old.category(c) != 'Cn' and ud.decomposition(c) and old.normalize('NFD', c) != ud.normalize('NFD', c):
            corrected = old.normalize('NFD', c)
            assert len(corrected) == 1, hex(cp)
            corrections.append((cp, ord(corrected)))
    # Sequences over characters that interact during normalization: every
    # composition participant, every non-starter, conjoining jamo and a few
    # fixed characters (Hangul syllables, ASCII, corrected ideographs).
    pool = {cp for row in compositions for cp in row}
    pool.update(cp for cp in range(LIMIT) if ud.combining(chr(cp)))
    pool.update(range(0x1100, 0x1114))
    pool.update(range(0x1160, 0x1177))
    pool.update(range(0x11A7, 0x11C4))
    pool.update([0x20, 0x41, 0x61, 0xAC00, 0xAC01, 0xAC1C, 0xD7A3])
    pool.update(cp for cp, _ in corrections)
    pool = sorted(pool)
    sequence_normalization = [OFFSET] * (2 * len(FORMS))
    sequence_normalized = [OFFSET] * (2 * len(FORMS))
    for sequence in sequences_for(pool):
        for version, database in enumerate((ud, old)):
            for i, form in enumerate(FORMS):
                slot = version * len(FORMS) + i
                sequence_normalization[slot] = hash_bytes(sequence_normalization[slot], utf32(database.normalize(form, sequence)) + b'\xff\xff\xff\xff')
                sequence_normalized[slot] = hash_bytes(sequence_normalized[slot], bytes([database.is_normalized(form, sequence)]))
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
    trie('names', ('names', name_ids))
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
    output = ['// Generated by generate.py; do not edit.', f'pub const VERSION: &str = "{VERSION}";', 'pub const VERSION_3_2_0: &str = "3.2.0";', f'pub const NAME_COUNT: usize = {len(names)};', 'pub const NORMALIZATION_3_2_0: &[(u32, u32)] = &[']
    output += [f'    ({cp}, {corrected}),' for cp, corrected in corrections]
    output += ['];', 'pub const NUMERIC_3_2_0: &[(u32, Option<f64>)] = &[']
    output += [f'    ({cp}, {"None" if value is None else f"Some({value!r})"}),' for cp, value in numeric_overrides]
    output += ['];', 'pub const ALGORITHMS: &[(u32, u32, &str, bool)] = &[']
    output += [f'    ({lo}, {hi}, {quote(prefix)}, {str(emits).lower()}),' for lo, hi, prefix, emits in algorithms]
    output += ['];', '#[cfg(test)]', 'pub const CHECKSUMS: &[(&str, u64)] = &[']
    output += [f'    ({quote(prop)}, {checksum}),' for prop, checksum in zip(PROPERTIES, checksums, strict=True)]
    output += ['];', '#[cfg(test)]', 'pub const CHECKSUMS_3_2_0: &[(&str, u64)] = &[']
    output += [f'    ({quote(prop)}, {checksum}),' for prop, checksum in zip(OLD_PROPERTIES, old_checksums, strict=True)]
    output += ['];', '#[cfg(test)]', '/// Per (version, form): every code point normalized, then `is_normalized`.', 'pub const NORMALIZATION_CHECKSUMS: [[(u64, u64); 4]; 2] = [']
    output += ['    [' + ', '.join(f'({normalization_hashes[v * 4 + i]}, {normalized_hashes[v * 4 + i]})' for i in range(4)) + '],' for v in range(2)]
    output += ['];', '#[cfg(test)]', '/// Per (version, form): the generated sequences normalized, then `is_normalized`.', 'pub const SEQUENCE_CHECKSUMS: [[(u64, u64); 4]; 2] = [']
    output += ['    [' + ', '.join(f'({sequence_normalization[v * 4 + i]}, {sequence_normalized[v * 4 + i]})' for i in range(4)) + '],' for v in range(2)]
    output += ['];', '#[cfg(test)]', f'pub const SEQUENCE_COUNT: usize = {SEQUENCE_COUNT};', '#[cfg(test)]', f'pub const REVERSE_CHECKSUM: u64 = {reverse_hash};', '#[cfg(test)]', f'pub const ALGORITHM_CHECKSUM: u64 = {algorithm_hash};', '#[cfg(test)]', f'pub const SEQUENCE_CHECKSUM: u64 = {sequence_hash};', '#[cfg(test)]', 'pub const ALIASES: &[(&str, u32)] = &[']
    output += [f'    ({quote(alias)}, {cp}),' for alias, cp in aliases]
    output += ['];', 'pub const SEQUENCES: &[(&str, &[u32])] = &[']
    output += [f'    ({quote(name)}, &{list(seq)}),' for name, seq in sequences]
    output += ['];']
    output += segmentation(text)
    save('mod.rs', ('\n'.join(output) + '\n').encode())
    print(f'{len(records)} shared property records; {len(names)} names and aliases')
    for filename, size in sorted(SIZES.items()):
        print(f'{filename}: {size:,} bytes')
    print(f'Total: {sum(SIZES.values()):,} bytes')


if __name__ == '__main__':
    main()
