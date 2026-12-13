//! String transformations that carry text, search positions or callback effects across iterations.

use super::{Family, Input};

/// Stateful text and regexp operations with matching code point or UTF-16 observations.
pub(super) const FAMILIES: &[Family] = &[
    Family {
        name: "split-join",
        py: (
            r"t_runs = (':', '::', ':::', '::::')
t_middle = 'a'",
            r"t_raw = t_runs[x & 3] + t_middle + t_runs[y & 3]
t_sep = '-' if i < pivot else '$&'
t_line = t_sep.join(t_raw.split('::'))
t_middle = t_line[(z + salt) % len(t_line)]
v = len(t_line) * 65536 + ord(t_middle) * 256 + ord(t_line[-2])",
        ),
        ts: (
            r"const t_runs = [':', '::', ':::', '::::'];
let t_middle = 'a';",
            r"const t_raw = t_runs[x & 3] + t_middle + t_runs[y & 3];
const t_sep = i < pivot ? '-' : '$&';
const t_line = t_raw.split('::').join(t_sep);
t_middle = t_line.charAt((z + salt) % t_line.length);
v = t_line.length * 65536 + t_middle.charCodeAt(0) * 256 + t_line.charCodeAt(t_line.length - 2);",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               state| {
            // Greedy, nonoverlapping pairs, including across a carried colon. Join inserts
            // literal '$&', unlike JS replaceAll, which would reinsert the match.
            let mut raw = *b"::::a::::";
            if i != 0 {
                raw[4] = state[0] as u8;
            }
            let mut input = &raw[3 - (x & 3) as usize..6 + (y & 3) as usize];
            let mut line = [0; 9];
            let mut len = 0;
            while let Some((&ch, rest)) = input.split_first() {
                input = rest;
                if ch == b':' && input.first() == Some(&b':') {
                    input = &input[1..];
                    if i < pivot {
                        line[len] = b'-';
                    } else {
                        line[len] = b'$';
                        len += 1;
                        line[len] = b'&';
                    }
                } else {
                    line[len] = ch;
                }
                len += 1;
            }
            state[0] = u32::from(line[(z + salt) as usize % len]);
            len as u32 * 65536 + state[0] * 256 + u32::from(line[len - 2])
        },
    },
    Family {
        name: "surrogate-slice",
        py: (
            r"t_tiles = ('A', 'é', '日', 'Z', '\U0001d11e', '\U00010348', '\U00020bb7', '\U00024b62')
t_deck = 'Aé日Z'",
            r"if i == pivot: t_deck = ''.join(t_tiles[4:])
t_cut = 1 + x % 3
t_deck = t_deck[-t_cut:] + t_deck[:-t_cut]
t_next = t_tiles[y & 3]
if i >= pivot:
    t_next = chr((ord(t_deck[0]) & ~1023) | (ord(t_tiles[4 + (y & 3)]) & 1023))
t_deck = t_deck[1:] + t_next
v = ord(t_deck[0]) * 8191 + ord(t_deck[z & 3]) * 31 + ord(t_deck[-1])",
        ),
        ts: (
            r"const t_tiles = ['A', 'é', '日', 'Z', '\u{1d11e}', '\u{10348}', '\u{20bb7}', '\u{24b62}'];
let t_deck = 'Aé日Z';",
            r"if (i === pivot) t_deck = t_tiles.slice(4).join('');
const t_width = i < pivot ? 1 : 2;
const t_cut = (1 + x % 3) * t_width;
t_deck = t_deck.slice(-t_cut) + t_deck.slice(0, -t_cut);
const t_next = i < pivot ? t_tiles[y & 3] : t_deck.slice(0, 1) + t_tiles[4 + (y & 3)].slice(-1);
t_deck = t_deck.slice(t_width) + t_next;
v = t_deck.codePointAt(0)! * 8191 + t_deck.codePointAt((z & 3) * t_width)! * 31 + t_deck.codePointAt(3 * t_width)!;",
        ),
        eval: |Input {
                   x, y, z, i, pivot, ..
               },
               state| {
            // Keep scalars, not UTF-16 units. The new low surrogate contributes ten bits.
            let tiles = if i < pivot {
                [65, 233, 26085, 90]
            } else {
                [0x1d11e, 0x10348, 0x20bb7, 0x24b62]
            };
            let deck = &mut state[..4];
            if i == 0 || i == pivot {
                deck.copy_from_slice(&tiles);
            }
            deck.rotate_right((x % 3) as usize);
            let next = tiles[(y & 3) as usize];
            deck[3] = if i < pivot {
                next
            } else {
                (deck[3] & !1023) | (next & 1023)
            };
            deck[0] * 8191 + deck[(z & 3) as usize] * 31 + deck[3]
        },
    },
    Family {
        name: "case-scan",
        py: (
            r"t_words = ('\tPass ', ' Miss\n', '\tsss\t', '  sky ', '\tstraße ', ' ßeta\n', ' Maßß ', '\tﬃsh ')
t_prev = 'PASS'",
            r"t_word = t_words[(x & 3) + (0 if i < pivot else 4)].strip().upper()
t_line = t_prev + t_word
t_prev = t_word
t_first = t_line.find('SS', y & 7)
t_last = t_line.rfind('SS')
v = (t_first + 1) * 65536 + (t_last + 1) * 4096 + len(t_line) * 256 + ord(t_line[z % len(t_line)])",
        ),
        ts: (
            r"const t_words = ['\tPass ', ' Miss\n', '\tsss\t', '  sky ', '\tstraße ', ' ßeta\n', ' Maßß ', '\tﬃsh '];
let t_prev = 'PASS';",
            r"const t_word = t_words[(x & 3) + (i < pivot ? 0 : 4)].trim().toUpperCase();
const t_line = t_prev + t_word;
t_prev = t_word;
const t_first = t_line.indexOf('SS', y & 7);
const t_last = t_line.lastIndexOf('SS');
v = (t_first + 1) * 65536 + (t_last + 1) * 4096 + t_line.length * 256 + t_line.charCodeAt(z % t_line.length);",
        ),
        eval: |Input {
                   x, y, z, i, pivot, ..
               },
               state| {
            const WORDS: [&[u8]; 8] = [
                b"PASS", b"MISS", b"SSS", b"SKY", b"STRASSE", b"SSETA", b"MASSSS", b"FFISH",
            ];
            let prev = WORDS[state[0] as usize];
            state[0] = (x & 3) + if i < pivot { 0 } else { 4 };
            let word = WORDS[state[0] as usize];
            let mut line = [0; 14];
            let len = prev.len() + word.len();
            line[..prev.len()].copy_from_slice(prev);
            line[prev.len()..len].copy_from_slice(word);
            let pairs = line[..len].windows(2);
            let first = pairs
                .clone()
                .enumerate()
                .skip((y & 7) as usize)
                .find(|(_, pair)| *pair == b"SS");
            let last = pairs.rev().position(|pair| pair == b"SS");
            first.map_or(0, |(j, _)| j as u32 + 1) * 65536
                + last.map_or(0, |j| (len - 1 - j) as u32) * 4096
                + len as u32 * 256
                + u32::from(line[z as usize % len])
        },
    },
    Family {
        name: "regex-cursor",
        py: (
            r"import re as t_re
t_rx = t_re.compile(r'([A-Z])([0-9]+)([a-z])?')
t_codes = ('A1', 'B27', 'D04', 'X9')
t_pos = 0",
            r"t_sep = ':' if i < pivot else ('qλ' if z & 1 else 'λλλλ')
t_row = t_codes[x & 3] + t_sep + t_codes[y & 3]
t_hit = t_rx.search(t_row, t_pos)
if t_hit is None:
    t_pos = 0
    v = len(t_row)
else:
    t_pos = t_hit.end()
    v = t_hit.start() * 16777216 + t_pos * 1048576 + ord(t_hit[1]) * 8192 + int(t_hit[2]) * 128 + ord(t_hit[3] or '_')",
        ),
        ts: (
            r"const t_rx = /([A-Z])([0-9]+)([a-z])?/g;
const t_codes = ['A1', 'B27', 'D04', 'X9'];",
            r"const t_sep = i < pivot ? ':' : (z & 1 ? 'qλ' : 'λλλλ');
const t_row = t_codes[x & 3] + t_sep + t_codes[y & 3];
const t_hit = t_rx.exec(t_row);
if (t_hit === null) {
  v = t_row.length + t_rx.lastIndex;
} else {
  v = t_hit.index * 16777216 + t_rx.lastIndex * 1048576 + t_hit[1].charCodeAt(0) * 8192 + Number(t_hit[2]) * 128 + (t_hit[3] ?? '_').charCodeAt(0);
}",
        ),
        eval: |Input {
                   x, y, z, i, pivot, ..
               },
               state| {
            // Each new subject has exactly two candidate starts, but the old end position
            // may now be inside a field. Global exec resets the cursor only on failure.
            let codes = [(65, 1, 2), (66, 27, 3), (68, 4, 3), (88, 9, 2)];
            let left = codes[(x & 3) as usize];
            let right = codes[(y & 3) as usize];
            let suffix = i >= pivot && z & 1 != 0;
            let second = left.2
                + if i < pivot {
                    1
                } else if suffix {
                    2
                } else {
                    4
                };
            let (start, (letter, number, width)) = if state[0] == 0 {
                (0, left)
            } else if state[0] <= second {
                (second, right)
            } else {
                state[0] = 0;
                return second + right.2;
            };
            let captured = start == 0 && suffix;
            state[0] = start + width + u32::from(captured);
            start * 16777216
                + state[0] * 1048576
                + letter * 8192
                + number * 128
                + if captured { 113 } else { 95 }
        },
    },
    Family {
        name: "escape-sub",
        py: (
            r"import re as t_re
t_rx = t_re.compile(r'\\([nt\\])')
t_parts = (r'\n', r'\t', r'\\', r'\x')
t_acc = 0
def t_decode(t_match):
    nonlocal t_acc
    t_key = t_match[1]
    t_acc = (t_acc * 17 + ord(t_key) + t_match.start()) & 65535
    return '\n' if t_key == 'n' else '\t' if t_key == 't' else '\\'",
            r"t_raw = t_parts[x & 3] + r'\n' + t_parts[y & 3]
if i < pivot:
    t_line = t_raw.replace(r'\n', '\n', 1)
else:
    t_line = t_rx.sub(t_decode, t_raw)
t_acc = (t_acc * 33 + ord(t_line[z % len(t_line)])) & 65535
v = t_acc * 4096 + len(t_line) * 256 + ord(t_line[-1])",
        ),
        ts: (
            r"const t_rx = /\\([nt\\])/g;
const t_parts = ['\\n', '\\t', '\\\\', '\\x'];
let t_acc = 0;
function t_decode(t_match: string, t_key: string, t_pos: number) {
  t_acc = (t_acc * 17 + t_key.charCodeAt(0) + t_pos) & 65535;
  return t_key === 'n' ? '\n' : t_key === 't' ? '\t' : '\\';
}",
            r"const t_raw = t_parts[x & 3] + '\\n' + t_parts[y & 3];
const t_line = i < pivot ? t_raw.replace('\\n', '\n') : t_raw.replace(t_rx, t_decode);
t_acc = (t_acc * 33 + t_line.charCodeAt(z % t_line.length)) & 65535;
v = t_acc * 4096 + t_line.length * 256 + t_line.charCodeAt(t_line.length - 1);",
        ),
        eval: |Input {
                   x, y, z, i, pivot, ..
               },
               state| {
            // Initially only the first newline escape expands. Then each recognized pair
            // invokes the decoder at its original offset, not its offset in the output.
            let key = |n: u32| b"nt\\x"[(n & 3) as usize];
            let mut line = [0; 6];
            let mut len = 0;
            let mut replaced = false;
            for (j, ch) in [key(x), b'n', key(y)].into_iter().enumerate() {
                if i >= pivot && ch != b'x' {
                    state[0] = (state[0] * 17 + u32::from(ch) + 2 * j as u32) & 65535;
                    line[len] = match ch {
                        b'n' => b'\n',
                        b't' => b'\t',
                        _ => b'\\',
                    };
                } else if i < pivot && ch == b'n' && !replaced {
                    line[len] = b'\n';
                    replaced = true;
                } else {
                    line[len] = b'\\';
                    len += 1;
                    line[len] = ch;
                }
                len += 1;
            }
            state[0] = (state[0] * 33 + u32::from(line[z as usize % len])) & 65535;
            state[0] * 4096 + len as u32 * 256 + u32::from(line[len - 1])
        },
    },
];
