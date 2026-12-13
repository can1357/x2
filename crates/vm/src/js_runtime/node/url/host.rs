//! Hosts of the URL Standard: the host parser and serializer, IPv4 and IPv6 addresses,
//! domain to ASCII and to Unicode, and Punycode decoding (RFC 3492, as `node:punycode`
//! computes it).
//!
//! Domain to ASCII is the URL Standard's with `beStrict` false: an ASCII domain is only
//! lowercased, any other runs UTS #46 ToASCII through ICU (`uidna_nameToASCII`) with
//! CheckBidi, CheckJoiners and nontransitional processing; the CheckHyphens and
//! VerifyDnsLength errors are ignored and UseSTD3ASCIIRules is off. The URL and legacy
//! parsers call it.

use std::fmt::Write as _;
use std::sync::LazyLock;

use super::encode::{self, C0};

/// A parsed host. A domain, an opaque host and the empty host are all their serialized
/// text; the two addresses are numbers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Host {
    /// A domain (ASCII), an opaque host (percent-encoded) or the empty host.
    Name(String),
    /// An IPv4 address.
    Ipv4(u32),
    /// An IPv6 address: its eight pieces.
    Ipv6([u16; 8]),
}

impl Host {
    /// The host serializer.
    pub(crate) fn serialize(&self, out: &mut String) {
        match self {
            Self::Name(name) => out.push_str(name),
            Self::Ipv4(address) => serialize_ipv4(*address, out),
            Self::Ipv6(pieces) => {
                out.push('[');
                serialize_ipv6(pieces, out);
                out.push(']');
            }
        }
    }

    /// Whether this is the empty host.
    pub(crate) fn is_empty(&self) -> bool {
        matches!(self, Self::Name(name) if name.is_empty())
    }
}

const fn is_forbidden_host(cp: u32) -> bool {
    matches!(
        cp,
        0x00 | 0x09 | 0x0A | 0x0D | 0x20 | 0x23 | 0x2F | 0x3A | 0x3C | 0x3E | 0x3F | 0x40 | 0x5B | 0x5C | 0x5D | 0x5E | 0x7C
    )
}

const fn is_forbidden_domain(cp: u32) -> bool {
    is_forbidden_host(cp) || cp <= 0x1F || cp == 0x25 || cp == 0x7F
}

/// The host parser: `input` is the host's code points, `opaque` for a non-special URL.
pub(crate) fn parse(input: &[u32], opaque: bool) -> Option<Host> {
    if input.first() == Some(&u32::from(b'[')) {
        if input.last() != Some(&u32::from(b']')) || input.len() < 2 {
            return None;
        }
        return parse_ipv6(&input[1..input.len() - 1]).map(Host::Ipv6);
    }
    if opaque {
        if input.iter().any(|&cp| is_forbidden_host(cp)) {
            return None;
        }
        let mut out = String::with_capacity(input.len());
        for &cp in input {
            encode::code_point(cp, C0, &mut out);
        }
        return Some(Host::Name(out));
    }
    let domain = percent_decode_utf8(input);
    let ascii = domain_to_ascii(&domain)?;
    if ends_in_a_number(&ascii) {
        return parse_ipv4(&ascii).map(Host::Ipv4);
    }
    Some(Host::Name(ascii))
}

/// UTF-8 decode without BOM (lossy) of the percent-decoding of `input`'s UTF-8 encoding.
fn percent_decode_utf8(input: &[u32]) -> Vec<u32> {
    if input.iter().all(|&cp| cp < 0x80 && cp != u32::from(b'%')) {
        return input.to_vec();
    }
    let mut bytes = Vec::with_capacity(input.len());
    for &cp in input {
        let scalar = char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER);
        let mut buffer = [0; 4];
        bytes.extend_from_slice(scalar.encode_utf8(&mut buffer).as_bytes());
    }
    let bytes = encode::percent_decode(&bytes);
    String::from_utf8_lossy(&bytes).chars().map(u32::from).collect()
}

/// `domain to ASCII` (be-strict false): the lowercase ASCII domain, or `None` when the
/// domain is invalid.
pub(crate) fn domain_to_ascii(domain: &[u32]) -> Option<String> {
    let result = to_ascii(domain);
    if result.is_empty() || result.chars().any(|c| is_forbidden_domain(u32::from(c))) {
        return None;
    }
    Some(result)
}

/// Node's `internal/idna` `toASCII` (ada's `idna::to_ascii`), which the legacy `url.parse`
/// uses: an ASCII domain lowercased whatever ToASCII would say of it (`xn--a` stays, as the
/// URL Standard keeps it for web compatibility), anything else through UTS #46 with the
/// URL Standard's parameters; `""` on an error.
pub(crate) fn to_ascii(domain: &[u32]) -> String {
    if domain.iter().all(|&cp| cp < 0x80) {
        return domain.iter().map(|&cp| char::from(cp as u8).to_ascii_lowercase()).collect();
    }
    uts46_to_ascii(domain).unwrap_or_default()
}

/// The UTS #46 errors the URL Standard's ToASCII ignores (`CheckHyphens` and
/// `VerifyDnsLength` off).
const IGNORED_ERRORS: u32 = icu::UIDNA_ERROR_EMPTY_LABEL
    | icu::UIDNA_ERROR_LABEL_TOO_LONG
    | icu::UIDNA_ERROR_DOMAIN_NAME_TOO_LONG
    | icu::UIDNA_ERROR_LEADING_HYPHEN
    | icu::UIDNA_ERROR_TRAILING_HYPHEN
    | icu::UIDNA_ERROR_HYPHEN_3_4;

/// The URL Standard's UTS #46 processor, opened once per process (ICU's `UIDNA` is
/// immutable and usable from any thread); `None` if ICU cannot open it.
fn uts46() -> Option<*const icu::UIDNA> {
    /// The processor's address, 0 when ICU could not open it.
    static IDNA: LazyLock<usize> = LazyLock::new(|| {
        let options = icu::UIDNA_CHECK_BIDI
            | icu::UIDNA_CHECK_CONTEXTJ
            | icu::UIDNA_NONTRANSITIONAL_TO_ASCII
            | icu::UIDNA_NONTRANSITIONAL_TO_UNICODE;
        let mut status = icu::U_ZERO_ERROR;
        // SAFETY: plain options and a status out-parameter; the result is never closed, so it
        // stays valid for the process.
        let idna = unsafe { icu::uidna_openUTS46(options, &raw mut status) };
        if icu::failure(status) { 0 } else { idna as usize }
    });
    (*IDNA != 0).then_some(*IDNA as *const icu::UIDNA)
}

/// UTS #46 ToASCII of `domain` with the URL Standard's parameters, or `None` on an error
/// it does not ignore.
fn uts46_to_ascii(domain: &[u32]) -> Option<String> {
    let idna = uts46()?;
    let mut units: Vec<u16> = Vec::with_capacity(domain.len() + 4);
    for &cp in domain {
        let mut buffer = [0u16; 2];
        units.extend_from_slice(char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER).encode_utf16(&mut buffer));
    }
    let length = i32::try_from(units.len()).ok()?;
    let mut info = icu::UIDNAInfo::new();
    let ascii = icu::fill_u16(|dest, capacity, status| {
        info = icu::UIDNAInfo::new();
        // SAFETY: `idna` is the live processor, `units` holds `length` units, `dest` has room
        // for `capacity` and `info` is a sized record.
        unsafe { icu::uidna_nameToASCII(idna, units.as_ptr(), length, dest, capacity, &raw mut info, status) }
    })
    .ok()?;
    if info.errors & !IGNORED_ERRORS != 0 {
        return None;
    }
    String::from_utf16(&ascii).ok()
}

/// The domain to Unicode of an ASCII host: its valid `xn--` labels decoded (Node's
/// `url.domainToUnicode` and `url.format(url, { unicode: true })`).
pub(crate) fn domain_to_unicode(domain: &str) -> Vec<u32> {
    let mut out = Vec::with_capacity(domain.len());
    let (prefix, rest) = match domain.split_once('@') {
        Some((user, rest)) => (Some(user), rest.split('@').next().unwrap_or("")),
        None => (None, domain),
    };
    if let Some(user) = prefix {
        out.extend(user.chars().map(u32::from));
        out.push(u32::from(b'@'));
    }
    for (index, label) in rest.split(['.', '\u{3002}', '\u{FF0E}', '\u{FF61}']).enumerate() {
        if index > 0 {
            out.push(u32::from(b'.'));
        }
        match label_to_unicode(label) {
            Some(points) => out.extend(points),
            None => out.extend(label.chars().map(u32::from)),
        }
    }
    out
}

/// The Unicode form of an `xn--` label when it is a valid one: it decodes, and ToASCII of
/// the result gives the label back (Node keeps an invalid label, such as `xn--a` or one
/// that decodes to mapped code points, as it is).
fn label_to_unicode(label: &str) -> Option<Vec<u32>> {
    let lower = label.to_ascii_lowercase();
    let tail = lower.strip_prefix("xn--")?;
    let decoded = decode(tail.as_bytes())?;
    (uts46_to_ascii(&decoded)? == lower).then_some(decoded)
}

const MAX_INT: i64 = 2_147_483_647;
const BASE: i64 = 36;
const T_MIN: i64 = 1;
const T_MAX: i64 = 26;
const SKEW: i64 = 38;
const DAMP: i64 = 700;
const INITIAL_BIAS: i64 = 72;
const INITIAL_N: i64 = 128;

const fn adapt(delta: i64, points: i64, first: bool) -> i64 {
    let mut delta = if first { delta / DAMP } else { delta >> 1 };
    delta += delta / points;
    let mut k = 0;
    while delta > ((BASE - T_MIN) * T_MAX) >> 1 {
        delta /= BASE - T_MIN;
        k += BASE;
    }
    k + (BASE - T_MIN + 1) * delta / (delta + SKEW)
}

const fn threshold(k: i64, bias: i64) -> i64 {
    if k <= bias {
        T_MIN
    } else if k >= bias + T_MAX {
        T_MAX
    } else {
        k - bias
    }
}

const fn basic_to_digit(cp: u32) -> i64 {
    match cp {
        0x30..=0x39 => 26 + (cp - 0x30) as i64,
        0x41..=0x5A => (cp - 0x41) as i64,
        0x61..=0x7A => (cp - 0x61) as i64,
        _ => BASE,
    }
}

/// `punycode.decode`: the code points of a Punycode label (without `xn--`); `None` where
/// `punycode` throws a `RangeError`.
pub(crate) fn decode(input: &[u8]) -> Option<Vec<u32>> {
    let mut output: Vec<u32> = Vec::with_capacity(input.len());
    let basic = input.iter().rposition(|&b| b == b'-').unwrap_or(0);
    for &b in &input[..basic] {
        if b >= 0x80 {
            return None;
        }
        output.push(u32::from(b));
    }
    let mut i: i64 = 0;
    let mut n = INITIAL_N;
    let mut bias = INITIAL_BIAS;
    let mut index = if basic > 0 { basic + 1 } else { 0 };
    while index < input.len() {
        let old = i;
        let mut w: i64 = 1;
        let mut k = BASE;
        loop {
            let &byte = input.get(index)?;
            index += 1;
            let digit = basic_to_digit(u32::from(byte));
            if digit >= BASE || digit > (MAX_INT - i) / w {
                return None;
            }
            i += digit * w;
            let t = threshold(k, bias);
            if digit < t {
                break;
            }
            if w > MAX_INT / (BASE - t) {
                return None;
            }
            w *= BASE - t;
            k += BASE;
        }
        let out = output.len() as i64 + 1;
        bias = adapt(i - old, out, old == 0);
        if i / out > MAX_INT - n {
            return None;
        }
        n += i / out;
        i %= out;
        // `String.fromCodePoint` throws a `RangeError` past U+10FFFF.
        if n > 0x10_FFFF {
            return None;
        }
        output.insert(usize::try_from(i).ok()?, u32::try_from(n).ok()?);
        i += 1;
    }
    Some(output)
}

/// Whether the last label of an ASCII domain is a number, so the host is IPv4.
pub(crate) fn ends_in_a_number(input: &str) -> bool {
    ends_in_a_number_bytes(input.as_bytes())
}

/// [`ends_in_a_number`] of ASCII bytes. The last label (or the one before a single
/// trailing empty label, `a.1.`) is a number when the IPv4 number parser takes it, decimal,
/// `0x` hex or `0` octal, or it is all digits: either way, digits only or `0x` and hex digits.
pub(crate) fn ends_in_a_number_bytes(input: &[u8]) -> bool {
    let input = input.strip_suffix(b".").unwrap_or(input);
    let start = input.iter().rposition(|&b| b == b'.').map_or(0, |dot| dot + 1);
    let last = &input[start..];
    match last {
        [] => false,
        [b'0', b'x' | b'X', hex @ ..] => hex.iter().all(u8::is_ascii_hexdigit),
        digits => digits.iter().all(u8::is_ascii_digit),
    }
}

/// The IPv4 number parser; values past `u64` saturate (they fail the range checks anyway).
fn ipv4_number(input: &str) -> Option<u64> {
    if input.is_empty() {
        return None;
    }
    let bytes = input.as_bytes();
    let (digits, radix) = if bytes.len() >= 2 && bytes[0] == b'0' && (bytes[1] | 0x20) == b'x' {
        (&bytes[2..], 16)
    } else if bytes.len() >= 2 && bytes[0] == b'0' {
        (&bytes[1..], 8)
    } else {
        (bytes, 10)
    };
    let mut value: u64 = 0;
    for &b in digits {
        let digit = char::from(b).to_digit(radix)?;
        value = value.saturating_mul(u64::from(radix)).saturating_add(u64::from(digit));
    }
    Some(value)
}

/// The IPv4 parser.
fn parse_ipv4(input: &str) -> Option<u32> {
    let mut parts: Vec<&str> = input.split('.').collect();
    if parts.last() == Some(&"") && parts.len() > 1 {
        parts.pop();
    }
    if parts.len() > 4 {
        return None;
    }
    let mut numbers = [0u64; 4];
    for (slot, part) in numbers.iter_mut().zip(&parts) {
        *slot = ipv4_number(part)?;
    }
    let numbers = &numbers[..parts.len()];
    let (&last, rest) = numbers.split_last()?;
    if rest.iter().any(|&n| n > 255) || last >= 256u64.pow(5 - numbers.len() as u32) {
        return None;
    }
    let mut ipv4 = last;
    for (counter, &n) in rest.iter().enumerate() {
        ipv4 += n * 256u64.pow(3 - counter as u32);
    }
    u32::try_from(ipv4).ok()
}

fn serialize_ipv4(address: u32, out: &mut String) {
    let [a, b, c, d] = address.to_be_bytes();
    let _ = write!(out, "{a}.{b}.{c}.{d}");
}

const fn hex_value(cp: u32) -> Option<u32> {
    match cp {
        0x30..=0x39 => Some(cp - 0x30),
        0x41..=0x46 => Some(cp - 0x41 + 10),
        0x61..=0x66 => Some(cp - 0x61 + 10),
        _ => None,
    }
}

/// The IPv6 parser.
fn parse_ipv6(input: &[u32]) -> Option<[u16; 8]> {
    let mut address = [0u16; 8];
    let mut piece = 0usize;
    let mut compress: Option<usize> = None;
    let mut pointer = 0usize;
    let at = |i: usize| input.get(i).copied();
    let colon = u32::from(b':');
    let dot = u32::from(b'.');
    if at(0) == Some(colon) {
        if at(1) != Some(colon) {
            return None;
        }
        pointer = 2;
        piece = 1;
        compress = Some(piece);
    }
    while pointer < input.len() {
        if piece == 8 {
            return None;
        }
        if at(pointer) == Some(colon) {
            if compress.is_some() {
                return None;
            }
            pointer += 1;
            piece += 1;
            compress = Some(piece);
            continue;
        }
        let mut value: u32 = 0;
        let mut length = 0;
        while length < 4 {
            let Some(digit) = at(pointer).and_then(hex_value) else { break };
            value = value * 0x10 + digit;
            pointer += 1;
            length += 1;
        }
        if at(pointer) == Some(dot) {
            if length == 0 {
                return None;
            }
            pointer -= length;
            if piece > 6 {
                return None;
            }
            let mut seen = 0;
            while let Some(c) = at(pointer) {
                let mut ipv4_piece: Option<u32> = None;
                if seen > 0 {
                    if c == dot && seen < 4 {
                        pointer += 1;
                    } else {
                        return None;
                    }
                }
                if !at(pointer).is_some_and(|c| (0x30..=0x39).contains(&c)) {
                    return None;
                }
                while let Some(c) = at(pointer).filter(|c| (0x30..=0x39).contains(c)) {
                    let number = c - 0x30;
                    ipv4_piece = match ipv4_piece {
                        None => Some(number),
                        Some(0) => return None,
                        Some(previous) => Some(previous * 10 + number),
                    };
                    if ipv4_piece > Some(255) {
                        return None;
                    }
                    pointer += 1;
                }
                let part = ipv4_piece.unwrap_or(0);
                address[piece] = (u32::from(address[piece]) * 0x100 + part) as u16;
                seen += 1;
                if seen == 2 || seen == 4 {
                    piece += 1;
                }
            }
            if seen != 4 {
                return None;
            }
            break;
        } else if at(pointer) == Some(colon) {
            pointer += 1;
            at(pointer)?;
        } else if at(pointer).is_some() {
            return None;
        }
        address[piece] = value as u16;
        piece += 1;
    }
    if let Some(compress) = compress {
        let mut swaps = piece - compress;
        piece = 7;
        while piece != 0 && swaps > 0 {
            address.swap(piece, compress + swaps - 1);
            piece -= 1;
            swaps -= 1;
        }
    } else if piece != 8 {
        return None;
    }
    Some(address)
}

/// The first piece of the longest run (two or more) of zero pieces, the first on ties.
fn compressed_piece(address: &[u16; 8]) -> Option<usize> {
    let (mut longest, mut longest_size) = (None, 1);
    let (mut found, mut found_size) = (None, 0);
    for (index, &piece) in address.iter().enumerate() {
        if piece != 0 {
            if found_size > longest_size {
                longest = found;
                longest_size = found_size;
            }
            found = None;
            found_size = 0;
        } else {
            if found.is_none() {
                found = Some(index);
            }
            found_size += 1;
        }
    }
    if found_size > longest_size { found } else { longest }
}

fn serialize_ipv6(address: &[u16; 8], out: &mut String) {
    let compress = compressed_piece(address);
    let mut ignore0 = false;
    for (index, &piece) in address.iter().enumerate() {
        if ignore0 && piece == 0 {
            continue;
        }
        ignore0 = false;
        if compress == Some(index) {
            out.push_str(if index == 0 { "::" } else { ":" });
            ignore0 = true;
            continue;
        }
        let _ = write!(out, "{piece:x}");
        if index != 7 {
            out.push(':');
        }
    }
}
