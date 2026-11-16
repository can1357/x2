//! Stateful CJK codecs: CPython's `_codecs_iso2022` family and HZ (`_codecs_cn`).
//!
//! The coded character sets come from the stateless EUC tables: JIS X 0208 and JIS X 0212
//! from EUC-JP, KS X 1001 from EUC-KR, GB 2312 from GB2312, and JIS X 0213 from
//! EUC-JIS-2004, whose 0x8F plane-2 rows are disjoint from the JIS X 0212 rows it also
//! carries. JIS X 0201 and the ISO 8859 single shifts are algorithmic. The state is CPython's
//! eight `MultibyteCodec_State` bytes: designations G0–G3, then the flags.

use super::Mode;
use super::mapping::{self, Encoded};

/// Index in `NAMES` of the first stateful codec.
pub(super) const FIRST: usize = 16;
/// Index in `NAMES` of HZ.
pub(super) const HZ: usize = 23;

const EUC_JP: usize = 2;
const EUC_JIS_2004: usize = 4;
const EUC_KR: usize = 7;
const GB2312: usize = 10;

/// CPython's `MultibyteCodec_State`: G0–G3 designation marks, then the flags byte.
pub(super) type State = [u8; 8];

/// Why a codec step stopped before the end of its input.
pub(super) enum Stop {
    /// The input ends inside a sequence.
    Incomplete,
    /// This many units at the current position are invalid.
    Invalid(usize),
    /// The state names a set without a decoder (only a corrupt `setstate` does that).
    Internal,
}

const ESC: u8 = 0x1b;
const SO: u8 = 0x0e;
const SI: u8 = 0x0f;
const LF: u8 = 0x0a;
const ASCII: u8 = b'B';
const DBCS: u8 = 0x80;
const FLAGS: usize = 4;
const SHIFTED: u8 = 1;
const ESC_THROUGHOUT: u8 = 2;

const NO_SHIFT: u8 = 1;
const USE_G2: u8 = 2;
const JISX0208_EXT: u8 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edition {
    Y2000,
    Y2004,
}

/// A coded character set an ISO-2022 codec can designate.
#[derive(Clone, Copy)]
enum Set {
    Ksx1001,
    Jisx0208,
    Jisx0212,
    Roman,
    Kana,
    Gb2312,
    /// JIS X 0213 plane 1.
    Plane1(Edition),
    /// JIS X 0213 plane 1, used only for combining pairs.
    Plane1Pairs(Edition),
    /// JIS X 0213 plane 2.
    Plane2(Edition),
    /// G2 single shifts (ISO 8859-1 and -7): decoded by the SS2 path, never encoded.
    SingleShift,
}

struct Designation {
    mark: u8,
    plane: u8,
    width: u8,
    set: Set,
}

const fn dbcs(mark: u8, plane: u8, set: Set) -> Designation {
    Designation {
        mark: mark | DBCS,
        plane,
        width: 2,
        set,
    }
}
const fn sbcs(mark: u8, plane: u8, set: Set) -> Designation {
    Designation {
        mark,
        plane,
        width: 1,
        set,
    }
}

const KSX1001_G0: Designation = dbcs(b'C', 0, Set::Ksx1001);
const KSX1001_G1: Designation = dbcs(b'C', 1, Set::Ksx1001);
const JISX0208: Designation = dbcs(b'B', 0, Set::Jisx0208);
const JISX0208_O: Designation = dbcs(b'@', 0, Set::Jisx0208);
const JISX0212: Designation = dbcs(b'D', 0, Set::Jisx0212);
const JISX0201_R: Designation = sbcs(b'J', 0, Set::Roman);
const JISX0201_K: Designation = sbcs(b'I', 0, Set::Kana);
const GB2312_G0: Designation = dbcs(b'A', 0, Set::Gb2312);
const JISX0213_2000_1: Designation = dbcs(b'O', 0, Set::Plane1(Edition::Y2000));
const JISX0213_2000_1_PAIRS: Designation = dbcs(b'O', 0, Set::Plane1Pairs(Edition::Y2000));
const JISX0213_2000_2: Designation = dbcs(b'P', 0, Set::Plane2(Edition::Y2000));
const JISX0213_2004_1: Designation = dbcs(b'Q', 0, Set::Plane1(Edition::Y2004));
const JISX0213_2004_1_PAIRS: Designation = dbcs(b'Q', 0, Set::Plane1Pairs(Edition::Y2004));
const JISX0213_2004_2: Designation = dbcs(b'P', 0, Set::Plane2(Edition::Y2004));
const ISO8859_1: Designation = sbcs(b'A', 2, Set::SingleShift);
const ISO8859_7: Designation = sbcs(b'F', 2, Set::SingleShift);

struct Config {
    flags: u8,
    sets: &'static [Designation],
}

/// CPython's configurations, in `NAMES` order from [`FIRST`].
static CONFIGS: [Config; 7] = [
    Config {
        flags: 0,
        sets: &[KSX1001_G1],
    },
    Config {
        flags: NO_SHIFT | JISX0208_EXT,
        sets: &[JISX0208, JISX0201_R, JISX0208_O],
    },
    Config {
        flags: NO_SHIFT | JISX0208_EXT,
        sets: &[JISX0208, JISX0212, JISX0201_R, JISX0208_O],
    },
    Config {
        flags: NO_SHIFT | USE_G2 | JISX0208_EXT,
        sets: &[
            JISX0208, JISX0212, KSX1001_G0, GB2312_G0, JISX0201_R, JISX0208_O, ISO8859_1, ISO8859_7,
        ],
    },
    Config {
        flags: NO_SHIFT | JISX0208_EXT,
        sets: &[
            JISX0213_2004_1_PAIRS,
            JISX0208,
            JISX0213_2004_1,
            JISX0213_2004_2,
        ],
    },
    Config {
        flags: NO_SHIFT | JISX0208_EXT,
        sets: &[
            JISX0213_2000_1_PAIRS,
            JISX0208,
            JISX0213_2000_1,
            JISX0213_2000_2,
        ],
    },
    Config {
        flags: NO_SHIFT | JISX0208_EXT,
        sets: &[JISX0208, JISX0212, JISX0201_R, JISX0201_K, JISX0208_O],
    },
];

/// Whether codec `n` keeps state between calls.
pub(super) const fn is_stateful(n: usize) -> bool {
    n >= FIRST
}

/// The state a fresh encoder starts from.
pub(super) fn encoder_init(n: usize) -> State {
    let mut state = State::default();
    if n != HZ {
        state[0] = ASCII;
        state[1] = ASCII;
    }
    state
}

/// The state a fresh decoder starts from.
pub(super) fn decoder_init(n: usize) -> State {
    let mut state = State::default();
    if n != HZ {
        state[..3].fill(ASCII);
    }
    state
}

/// CPython 3.14's decoder reset: back to ASCII, unshifted; other designations survive.
pub(super) const fn decoder_reset(n: usize, state: &mut State) {
    if n == HZ {
        state[0] = 0;
    } else {
        state[0] = ASCII;
        state[FLAGS] &= !SHIFTED;
    }
}

/// Appends the bytes that return the encoder to its initial shift state.
pub(super) fn encoder_reset(n: usize, state: &mut State, out: &mut Vec<u8>) {
    if n == HZ {
        if state[0] != 0 {
            out.extend_from_slice(b"~}");
            state[0] = 0;
        }
        return;
    }
    if state[FLAGS] & SHIFTED != 0 {
        out.push(SI);
        state[FLAGS] &= !SHIFTED;
    }
    if state[0] != ASCII {
        out.extend_from_slice(&[ESC, b'(', b'B']);
        state[0] = ASCII;
    }
}

/// Encodes `input` from `*pos` until it ends or a character cannot be encoded; `Final`
/// mode ends a pending combining sequence instead of waiting for its second character.
pub(super) fn encode(
    n: usize,
    state: &mut State,
    input: &[u32],
    pos: &mut usize,
    out: &mut Vec<u8>,
    mode: Mode,
) -> Result<(), Stop> {
    if n == HZ {
        return hz_encode(state, input, pos, out);
    }
    let config = &CONFIGS[n - FIRST];
    while let Some(&c) = input.get(*pos) {
        if c < 0x80 {
            if state[0] != ASCII {
                out.extend_from_slice(&[ESC, b'(', b'B']);
                state[0] = ASCII;
            }
            if state[FLAGS] & SHIFTED != 0 {
                out.push(SI);
                state[FLAGS] &= !SHIFTED;
            }
            out.push(c as u8);
            *pos += 1;
            continue;
        }
        let mut found = None;
        for designation in config.sets {
            let result = match lookup(designation.set, c, Next::Single) {
                Lookup::Multiple => {
                    let next = match input.get(*pos + 1) {
                        Some(&second) => Next::Pair(second),
                        None if matches!(mode, Mode::Incremental) => return Err(Stop::Incomplete),
                        None => Next::Flush,
                    };
                    lookup(designation.set, c, next)
                }
                other => other,
            };
            if let Lookup::Code(code, used) = result {
                found = Some((designation, code, used));
                break;
            }
        }
        let Some((designation, code, used)) = found else {
            return Err(Stop::Invalid(1));
        };
        designate(designation, state, out);
        if designation.width == 1 {
            out.push(code as u8);
        } else {
            out.extend_from_slice(&code.to_be_bytes());
        }
        *pos += used;
    }
    Ok(())
}

/// Emits the shift and designation escapes that make `designation` current.
fn designate(designation: &Designation, state: &mut State, out: &mut Vec<u8>) {
    let mark = designation.mark & !DBCS;
    if designation.plane == 0 {
        if state[FLAGS] & SHIFTED != 0 {
            out.push(SI);
            state[FLAGS] &= !SHIFTED;
        }
        if state[0] != designation.mark {
            if designation.width == 1 {
                out.extend_from_slice(&[ESC, b'(', mark]);
            } else if designation.mark == ASCII | DBCS {
                out.extend_from_slice(&[ESC, b'$', mark]);
            } else {
                out.extend_from_slice(&[ESC, b'$', b'(', mark]);
            }
            state[0] = designation.mark;
        }
    } else {
        if state[1] != designation.mark {
            if designation.width == 1 {
                out.extend_from_slice(&[ESC, b')', mark]);
            } else {
                out.extend_from_slice(&[ESC, b'$', b')', mark]);
            }
            state[1] = designation.mark;
        }
        if state[FLAGS] & SHIFTED == 0 {
            out.push(SO);
            state[FLAGS] |= SHIFTED;
        }
    }
}

/// What follows the character being encoded, for sets with combining pairs.
#[derive(Clone, Copy)]
enum Next {
    /// First attempt: the character alone.
    Single,
    /// The character and the one after it.
    Pair(u32),
    /// End of input: the character's own code.
    Flush,
}

/// What a set makes of a character.
enum Lookup {
    /// The code and how many characters it covers.
    Code(u16, usize),
    Unmapped,
    /// The character starts a combining pair: look at the next one.
    Multiple,
}

/// The 94×94 code of a GR byte pair.
const fn code(lead: u8, trail: u8) -> u16 {
    u16::from_be_bytes([lead & 0x7f, trail & 0x7f])
}

/// The 94×94 code of a two-byte EUC encoding with both bytes in GR.
fn gr(encoded: Option<Encoded>) -> Option<u16> {
    match *encoded?.as_slice() {
        [a @ 0xa1..=0xfe, b @ 0xa1..=0xfe] => Some(code(a, b)),
        _ => None,
    }
}

fn single(code: Option<u16>) -> Lookup {
    code.map_or(Lookup::Unmapped, |code| Lookup::Code(code, 1))
}

fn lookup(set: Set, c: u32, next: Next) -> Lookup {
    match set {
        Set::Ksx1001 => single(gr(mapping::encode(EUC_KR, c))),
        Set::Jisx0208 => single(if c == 0xff3c {
            Some(0x2140)
        } else {
            gr(mapping::encode(EUC_JP, c))
        }),
        Set::Jisx0212 => single(
            mapping::encode(EUC_JP, c).and_then(|e| match *e.as_slice() {
                [0x8f, a @ 0xa1..=0xfe, b @ 0xa1..=0xfe] => Some(code(a, b)),
                _ => None,
            }),
        ),
        Set::Roman => single(match c {
            0..0x80 if c != 0x5c && c != 0x7e => Some(c as u16),
            0xa5 => Some(0x5c),
            0x203e => Some(0x7e),
            _ => None,
        }),
        Set::Kana => single((0xff61..=0xff9f).contains(&c).then(|| (c - 0xff40) as u16)),
        Set::Gb2312 => single(gr(mapping::encode(GB2312, c))),
        Set::Plane1(edition) => match jisx0213(edition, c, next) {
            Lookup::Code(code, _) if code & 0x8000 != 0 => Lookup::Unmapped,
            other => other,
        },
        Set::Plane1Pairs(edition) => match (next, jisx0213(edition, c, next)) {
            (Next::Single, Lookup::Multiple) => Lookup::Multiple,
            (Next::Pair(_), Lookup::Code(code, 2)) => Lookup::Code(code, 2),
            _ => Lookup::Unmapped,
        },
        Set::Plane2(edition) => match jisx0213(edition, c, next) {
            Lookup::Code(code, _) if code & 0x8000 != 0 => Lookup::Code(code & 0x7fff, 1),
            Lookup::Multiple => Lookup::Multiple,
            _ => Lookup::Unmapped,
        },
        Set::SingleShift => Lookup::Unmapped,
    }
}

/// BMP characters JIS X 0213:2000 lacks (added in 2004).
const Y2000_UNMAPPED: [u32; 10] = [
    0x9b1c, 0x4ff1, 0x525d, 0x541e, 0x5653, 0x59f8, 0x5c5b, 0x5e77, 0x7626, 0x7e6b,
];
/// Plane-1 codes JIS X 0213:2000 lacks.
const Y2000_UNDEFINED: [[u8; 2]; 10] = [
    [0x2e, 0x21],
    [0x2f, 0x7e],
    [0x4f, 0x54],
    [0x4f, 0x7e],
    [0x74, 0x27],
    [0x7e, 0x7a],
    [0x7e, 0x7b],
    [0x7e, 0x7c],
    [0x7e, 0x7d],
    [0x7e, 0x7e],
];

/// Whether row byte `lead` (0x21-based) is one of JIS X 0213 plane 2's rows.
const fn plane2_row(lead: u8) -> bool {
    matches!(lead - 0x20, 1 | 3 | 4 | 5 | 8 | 12..=15 | 78..=94)
}

/// The JIS X 0213 code of an EUC-JIS-2004 encoding; plane 2 carries 0x8000.
fn jisx0213_code(encoded: Option<Encoded>) -> Option<u16> {
    let encoded = encoded?;
    match *encoded.as_slice() {
        [0x8f, a @ 0xa1..=0xfe, b @ 0xa1..=0xfe] if plane2_row(a & 0x7f) => {
            Some(0x8000 | code(a, b))
        }
        _ => gr(Some(encoded)),
    }
}

/// CPython's `jisx0213_encoder`.
fn jisx0213(edition: Edition, c: u32, next: Next) -> Lookup {
    let base = || single(jisx0213_code(mapping::encode(EUC_JIS_2004, c)));
    match next {
        Next::Single if c >= 0x10000 => {
            if c >> 16 != 2 || (edition == Edition::Y2000 && c == 0x20b9f) {
                Lookup::Unmapped
            } else {
                base()
            }
        }
        Next::Single => {
            if edition == Edition::Y2000 && Y2000_UNMAPPED.contains(&c) {
                Lookup::Unmapped
            } else if edition == Edition::Y2000 && c == 0x9b1d {
                Lookup::Code(0x8000 | 0x7d3b, 1)
            } else if mapping::pair(EUC_JIS_2004, c, None).is_some() {
                Lookup::Multiple
            } else if c == 0xff3c || c == 0xff5e {
                // EUC-JIS-2004 spells these through JIS X 0208 fallbacks JIS X 0213 lacks.
                Lookup::Unmapped
            } else {
                base()
            }
        }
        Next::Pair(second) => match jisx0213_code(mapping::pair(EUC_JIS_2004, c, Some(second))) {
            Some(code) => Lookup::Code(code, 2),
            None => base(),
        },
        Next::Flush => base(),
    }
}

/// Decodes `data` from `*pos` until it ends or a sequence is incomplete or invalid.
pub(super) fn decode(
    n: usize,
    state: &mut State,
    data: &[u8],
    pos: &mut usize,
    out: &mut Vec<u32>,
) -> Result<(), Stop> {
    if n == HZ {
        return hz_decode(state, data, pos, out);
    }
    let config = &CONFIGS[n - FIRST];
    while let Some(&c) = data.get(*pos) {
        let rest = &data[*pos..];
        if state[FLAGS] & ESC_THROUGHOUT != 0 {
            out.push(c.into());
            *pos += 1;
            if is_escape_end(c) {
                state[FLAGS] &= !ESC_THROUGHOUT;
            }
            continue;
        }
        match c {
            ESC => {
                let &second = rest.get(1).ok_or(Stop::Incomplete)?;
                if matches!(second, b'(' | b')' | b'$' | b'.' | b'&') {
                    *pos += designation(config, state, rest)?;
                } else if config.flags & USE_G2 != 0 && second == b'N' {
                    let &third = rest.get(2).ok_or(Stop::Incomplete)?;
                    out.push(single_shift(state[2], third)?);
                    *pos += 3;
                } else {
                    out.push(ESC.into());
                    state[FLAGS] |= ESC_THROUGHOUT;
                    *pos += 1;
                }
            }
            SI | SO if config.flags & NO_SHIFT == 0 => {
                if c == SI {
                    state[FLAGS] &= !SHIFTED;
                } else {
                    state[FLAGS] |= SHIFTED;
                }
                *pos += 1;
            }
            LF => {
                state[FLAGS] &= !SHIFTED;
                out.push(LF.into());
                *pos += 1;
            }
            0x80.. => return Err(Stop::Invalid(1)),
            _ => {
                let charset = if state[FLAGS] & SHIFTED != 0 {
                    state[1]
                } else {
                    state[0]
                };
                if c < 0x20 || charset == ASCII {
                    out.push(c.into());
                    *pos += 1;
                    continue;
                }
                let Some(designation) = config.sets.iter().find(|d| d.mark == charset) else {
                    return Err(Stop::Invalid(1));
                };
                let width = usize::from(designation.width);
                let Some(bytes) = rest.get(..width) else {
                    return Err(Stop::Incomplete);
                };
                let lead = bytes[0];
                let trail = bytes.get(1).copied().unwrap_or(0);
                let points =
                    decode_set(designation.set, lead, trail).ok_or(Stop::Invalid(width))?;
                out.extend_from_slice(&points[..=usize::from(points[1] != 0)]);
                *pos += width;
            }
        }
    }
    Ok(())
}

const fn is_escape_end(c: u8) -> bool {
    c == b'@' || c.is_ascii_uppercase()
}

/// CPython's `iso2022processesc`: applies the designation at the start of `rest` and
/// returns its length.
fn designation(config: &Config, state: &mut State, rest: &[u8]) -> Result<usize, Stop> {
    let mut length = 0;
    let mut i = 1;
    while i < 16 {
        let &c = rest.get(i).ok_or(Stop::Incomplete)?;
        if is_escape_end(c) {
            length = i + 1;
            break;
        }
        // CPython skips the `&@` revision prefix and then also takes its loop step.
        if config.flags & JISX0208_EXT != 0 && rest.get(i..i + 2) == Some(b"&@".as_slice()) {
            i += 3;
        } else {
            i += 1;
        }
    }
    let (charset, slot) = match (length, rest.get(1..length)) {
        (0, _) => return Err(Stop::Invalid(1)),
        (3, Some(&[b'$', mark])) | (4, Some(&[b'$', b'(', mark])) => (mark | DBCS, 0),
        (3, Some(&[b'(', mark])) => (mark, 0),
        (3, Some(&[b')', mark])) => (mark, 1),
        (3, Some(&[b'.', mark])) if config.flags & USE_G2 != 0 => (mark, 2),
        (4, Some(&[b'$', b')', mark])) => (mark | DBCS, 1),
        (6, Some(&[_, _, ESC, b'$', b'B'])) if config.flags & JISX0208_EXT != 0 => {
            (ASCII | DBCS, 0)
        }
        _ => return Err(Stop::Invalid(length)),
    };
    if charset != ASCII && !config.sets.iter().any(|d| d.mark == charset) {
        return Err(Stop::Invalid(length));
    }
    state[slot] = charset;
    Ok(length)
}

/// CPython's `iso2022processg2`: one character through the G2 set.
fn single_shift(g2: u8, c: u8) -> Result<u32, Stop> {
    match g2 {
        b'A' if c < 0x80 => Ok(u32::from(c) + 0x80),
        b'F' => iso8859_7(u32::from(c ^ 0x80)).ok_or(Stop::Invalid(3)),
        ASCII if c < 0x80 => Ok(c.into()),
        b'A' | ASCII => Err(Stop::Invalid(3)),
        _ => Err(Stop::Internal),
    }
}

fn iso8859_7(c: u32) -> Option<u32> {
    if c < 0xa0 || (c < 0xc0 && 0x288f_3bc9_u32 & (1 << (c - 0xa0)) != 0) {
        Some(c)
    } else if (0xb4..=0xfe).contains(&c) && (c >= 0xd4 || 0xbfff_fd77_u32 & (1 << (c - 0xb4)) != 0)
    {
        Some(0x02d0 + c)
    } else {
        match c {
            0xa1 => Some(0x2018),
            0xa2 => Some(0x2019),
            0xaf => Some(0x2015),
            _ => None,
        }
    }
}

/// The 94×94 position as a GR EUC byte pair, when both bytes are graphic.
fn gr_bytes(lead: u8, trail: u8) -> Option<[u8; 2]> {
    ((0x21..=0x7e).contains(&lead) && (0x21..=0x7e).contains(&trail))
        .then_some([lead | 0x80, trail | 0x80])
}

/// The code points `table` decodes from `data`, without the consumed length.
fn decoded(table: usize, data: &[u8]) -> Option<[u32; 2]> {
    mapping::decode(table, data).map(|(points, _)| points)
}

/// One character (or a JIS X 0213 pair, second slot nonzero) of a designated set.
fn decode_set(set: Set, lead: u8, trail: u8) -> Option<[u32; 2]> {
    let alone = |c: u32| Some([c, 0]);
    match set {
        Set::Ksx1001 if [lead, trail] == [0x24, 0x54] => alone(0x3164),
        Set::Ksx1001 => decoded(EUC_KR, &gr_bytes(lead, trail)?),
        Set::Jisx0208 if [lead, trail] == [0x21, 0x40] => alone(0xff3c),
        Set::Jisx0208 => decoded(EUC_JP, &gr_bytes(lead, trail)?),
        Set::Jisx0212 => {
            let [a, b] = gr_bytes(lead, trail)?;
            decoded(EUC_JP, &[0x8f, a, b])
        }
        Set::Roman => alone(match lead {
            0x5c => 0xa5,
            0x7e => 0x203e,
            _ => lead.into(),
        }),
        Set::Kana => (0x21..=0x5f)
            .contains(&lead)
            .then(|| [0xfec0 + u32::from(lead | 0x80), 0]),
        Set::Gb2312 => decoded(GB2312, &gr_bytes(lead, trail)?),
        Set::Plane1(edition) | Set::Plane1Pairs(edition) => {
            let bytes = gr_bytes(lead, trail)?;
            if edition == Edition::Y2000 && Y2000_UNDEFINED.contains(&[lead, trail]) {
                None
            } else if [lead, trail] == [0x21, 0x40] {
                alone(0xff3c)
            } else if [lead, trail] == [0x22, 0x32] {
                // EUC-JIS-2004 maps this to U+FF5E; JIS X 0213 itself says U+007E.
                alone(0x7e)
            } else {
                decoded(EUC_JIS_2004, &bytes)
            }
        }
        Set::Plane2(_) => {
            let [a, b] = gr_bytes(lead, trail)?;
            if plane2_row(lead) {
                decoded(EUC_JIS_2004, &[0x8f, a, b])
            } else {
                None
            }
        }
        Set::SingleShift => None,
    }
}

fn hz_encode(
    state: &mut State,
    input: &[u32],
    pos: &mut usize,
    out: &mut Vec<u8>,
) -> Result<(), Stop> {
    while let Some(&c) = input.get(*pos) {
        if c < 0x80 {
            if state[0] != 0 {
                out.extend_from_slice(b"~}");
                state[0] = 0;
            }
            if c == u32::from(b'~') {
                out.extend_from_slice(b"~~");
            } else {
                out.push(c as u8);
            }
        } else {
            let code = gr(mapping::encode(GB2312, c)).ok_or(Stop::Invalid(1))?;
            if state[0] == 0 {
                out.extend_from_slice(b"~{");
                state[0] = 1;
            }
            out.extend_from_slice(&code.to_be_bytes());
        }
        *pos += 1;
    }
    Ok(())
}

fn hz_decode(
    state: &mut State,
    data: &[u8],
    pos: &mut usize,
    out: &mut Vec<u32>,
) -> Result<(), Stop> {
    while let Some(&c) = data.get(*pos) {
        if c == b'~' {
            let &second = data.get(*pos + 1).ok_or(Stop::Incomplete)?;
            match (second, state[0]) {
                (b'~', 0) => out.push(u32::from(b'~')),
                (b'{', 0) => state[0] = 1,
                (b'\n', 0) => {}
                (b'}', 1) => state[0] = 0,
                _ => return Err(Stop::Invalid(1)),
            }
            *pos += 2;
        } else if c & 0x80 != 0 {
            return Err(Stop::Invalid(1));
        } else if state[0] == 0 {
            out.push(c.into());
            *pos += 1;
        } else {
            let &trail = data.get(*pos + 1).ok_or(Stop::Incomplete)?;
            let bytes = gr_bytes(c, trail).ok_or(Stop::Invalid(1))?;
            let [point, _] = decoded(GB2312, &bytes).ok_or(Stop::Invalid(1))?;
            out.push(point);
            *pos += 2;
        }
    }
    Ok(())
}
