//! The canonical-URL scan: an ASCII input the parser would serialize unchanged gets its
//! component offsets from one pass, and its href is the input string itself.
//!
//! The scan accepts a subset of canonical URLs and answers `None` for everything else,
//! which then takes the full parser: a special scheme in lowercase, no credentials, a
//! lowercase ASCII domain that is not an IPv4 address, a port without leading zeros that
//! is not the scheme's default, and a path, query and fragment
//! whose code points none of their percent-encode sets contain, without `.` or `..`
//! segments.

use super::encode::{self, FRAGMENT, PATH, QUERY, SPECIAL_QUERY};
use super::host;
use super::whatwg::{self, HAS_FRAGMENT, HAS_HOST, HAS_PORT, HAS_QUERY, Offsets};

/// The offsets of `input` if it is a canonical URL the scan understands.
pub(crate) fn canonical(input: &[u8]) -> Option<Offsets> {
    let scheme_end = input.iter().position(|&b| b == b':')?;
    let scheme = &input[..scheme_end];
    if !scheme.first().is_some_and(u8::is_ascii_lowercase)
        || !scheme.iter().all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    let scheme = core::str::from_utf8(scheme).ok()?;
    if !whatwg::is_special(scheme) || input.get(scheme_end + 1..scheme_end + 3) != Some(b"//") {
        return None;
    }
    let authority = scheme_end + 3;
    let mut at = Offsets {
        scheme_end: scheme_end as u32,
        username_start: authority as u32,
        username_end: authority as u32,
        password_start: authority as u32,
        password_end: authority as u32,
        host_start: authority as u32,
        flags: HAS_HOST,
        ..Offsets::default()
    };
    if scheme == "file" {
        if input.get(authority) != Some(&b'/') || starts_with_drive_letter(&input[authority + 1..]) {
            return None;
        }
        (at.host_end, at.port_end, at.path_start) = (authority as u32, authority as u32, authority as u32);
        return tail(input, authority, true, at);
    }
    let end = authority + input[authority..].iter().position(|&b| matches!(b, b'/' | b'?' | b'#')).unwrap_or(input.len() - authority);
    // The parser inserts the `/` of an empty path: not canonical.
    if input.get(end) != Some(&b'/') {
        return None;
    }
    let host_end = authority + input[authority..end].iter().position(|&b| b == b':').unwrap_or(end - authority);
    let domain = &input[authority..host_end];
    if domain.is_empty()
        || !domain.iter().all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
        || host::ends_in_a_number_bytes(domain)
    {
        return None;
    }
    at.host_end = host_end as u32;
    if host_end < end {
        let digits = &input[host_end + 1..end];
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) || (digits.len() > 1 && digits[0] == b'0') || digits.len() > 5 {
            return None;
        }
        let port = digits.iter().fold(0u32, |port, &digit| port * 10 + u32::from(digit - b'0'));
        let port = u16::try_from(port).ok()?;
        if whatwg::default_port(scheme) == Some(port) {
            return None;
        }
        at.flags |= HAS_PORT;
    }
    (at.port_end, at.path_start) = (end as u32, end as u32);
    tail(input, end, true, at)
}

fn starts_with_drive_letter(path: &[u8]) -> bool {
    path.len() >= 2 && path[0].is_ascii_alphabetic() && matches!(path[1], b':' | b'|')
}

/// Scans the path, query and fragment from `start` (a `/`) and completes `at`.
pub(crate) fn tail(input: &[u8], start: usize, special: bool, mut at: Offsets) -> Option<Offsets> {
    if input.get(start) != Some(&b'/') {
        return None;
    }
    let mut index = start + 1;
    let mut segment = index;
    loop {
        let byte = input.get(index).copied();
        if matches!(byte, None | Some(b'/' | b'?' | b'#')) {
            let text = &input[segment..index];
            if is_dot_segment(text) {
                return None;
            }
            if byte != Some(b'/') {
                break;
            }
            segment = index + 1;
        } else {
            let byte = byte.unwrap_or(0);
            if !(0x21..=0x7E).contains(&byte) || (special && byte == b'\\') || encode::encodes(byte, PATH) {
                return None;
            }
        }
        index += 1;
    }
    at.query_start = index as u32;
    if input.get(index) == Some(&b'?') {
        at.flags |= HAS_QUERY;
        let set = if special { SPECIAL_QUERY } else { QUERY };
        index += 1;
        while let Some(&byte) = input.get(index) {
            if byte == b'#' {
                break;
            }
            if !(0x21..=0x7E).contains(&byte) || encode::encodes(byte, set) {
                return None;
            }
            index += 1;
        }
    }
    at.fragment_start = index as u32;
    if input.get(index) == Some(&b'#') {
        at.flags |= HAS_FRAGMENT;
        if !input[index + 1..].iter().all(|&byte| (0x21..=0x7E).contains(&byte) && !encode::encodes(byte, FRAGMENT)) {
            return None;
        }
    }
    Some(at)
}

/// `.`, `..` and their `%2e` spellings, which the path state resolves.
fn is_dot_segment(segment: &[u8]) -> bool {
    if segment.len() > 6 || !matches!(segment.first(), Some(b'.' | b'%')) {
        return false;
    }
    let mut lower = [0u8; 6];
    for (slot, &byte) in lower.iter_mut().zip(segment) {
        *slot = byte.to_ascii_lowercase();
    }
    matches!(&lower[..segment.len()], b"." | b".." | b"%2e" | b"%2e." | b".%2e" | b"%2e%2e")
}
