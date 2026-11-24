//! The HTTP/1 grammar: message heads, chunk-size lines, tokens and field values, as llhttp
//! accepts them in its strict mode (x2's replacement for Node's `internalBinding('http_parser')`).
//!
//! [`parse_head`] reads the start line and header fields of a request or response, after
//! optional empty lines: names keep their case, values lose surrounding whitespace, lines end
//! in CRLF or a bare LF, and obsolete line folding is rejected.

use std::net::Ipv4Addr;

use objects::Gc;
use objects::string::{self, Str};

/// The methods llhttp knows (`http.METHODS`); a request with another method is malformed.
pub(super) const METHODS: [&str; 35] = [
    "ACL", "BIND", "CHECKOUT", "CONNECT", "COPY", "DELETE", "GET", "HEAD", "LINK", "LOCK", "M-SEARCH", "MERGE",
    "MKACTIVITY", "MKCALENDAR", "MKCOL", "MOVE", "NOTIFY", "OPTIONS", "PATCH", "POST", "PROPFIND", "PROPPATCH",
    "PURGE", "PUT", "QUERY", "REBIND", "REPORT", "SEARCH", "SOURCE", "SUBSCRIBE", "TRACE", "UNBIND", "UNLINK",
    "UNLOCK", "UNSUBSCRIBE",
];

/// Why a head is malformed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HeadError {
    Method,
    Url,
    Version,
    Status,
    HeaderToken,
    HeaderValue,
    Overflow,
    LineEnd,
    ContentLength,
    DuplicateLength,
    AmbiguousFraming,
    TransferEncoding,
}

type Field = ((usize, usize), (usize, usize));
const INLINE_HEADER_FIELDS: usize = 4;

/// A parsed head: offsets into the parsed slice.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Head {
    pub(super) body: usize,
    pub(super) major: u8,
    pub(super) minor: u8,
    /// The method (requests) or the reason phrase (responses).
    pub(super) first: (usize, usize),
    /// The target (requests).
    pub(super) second: (usize, usize),
    pub(super) status: u16,
    inline_fields: [Field; INLINE_HEADER_FIELDS],
    inline_len: usize,
    overflow: Vec<Field>,
}

impl Head {
    fn push_field(&mut self, field: Field) {
        if let Some(slot) = self.inline_fields.get_mut(self.inline_len) {
            *slot = field;
            self.inline_len += 1;
        } else {
            self.overflow.push(field);
        }
    }

    pub(super) fn fields(&self) -> impl Iterator<Item = &Field> {
        self.inline_fields[..self.inline_len].iter().chain(&self.overflow)
    }
}

const HTTP_TOKEN: [bool; 128] = {
    let mut table = [false; 128];
    let mut b = 0;
    while b < table.len() {
        table[b] = matches!(b as u8, b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z'
            | b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-'
            | b'.' | b'^' | b'_' | b'`' | b'|' | b'~');
        b += 1;
    }
    table
};
const HTTP_FIELD_VALUE: [bool; 128] = {
    let mut table = [false; 128];
    table[9] = true;
    let mut b = 0x20;
    while b < 0x7f {
        table[b] = true;
        b += 1;
    }
    table
};

/// RFC 9110 `tchar`.
pub(super) fn is_token(byte: u8) -> bool {
    byte.is_ascii() && HTTP_TOKEN[usize::from(byte)]
}

/// A field-value or reason-phrase byte: HTAB, visible ASCII, space and obs-text.
pub(super) fn is_text(byte: u8) -> bool {
    !byte.is_ascii() || HTTP_FIELD_VALUE[usize::from(byte)]
}

fn latin1_all(text: Gc<Str>, accept: impl Fn(u8) -> bool) -> bool {
    if let Some(bytes) = string::narrow_units(&text) {
        bytes.iter().copied().all(accept)
    } else {
        string::code_points(text).all(|c| u8::try_from(c).is_ok_and(&accept))
    }
}



// A fast path for URLs whose WHATWG serialization already matches the input.
pub(super) fn simple_http_url_parts(bytes: &[u8]) -> Option<(usize, usize, u16)> {
    const PREFIX: &[u8] = b"http://";
    let rest = bytes.strip_prefix(PREFIX)?;
    let colon = rest.iter().position(|&b| b == b':')?;
    let host = &rest[..colon];
    let last = host.rsplit(|&b| b == b'.').next()?;
    if !last.first().is_some_and(u8::is_ascii_lowercase) {
        if core::str::from_utf8(host).ok()?.parse::<Ipv4Addr>().is_err() {
            return None;
        }
    } else if !host.split(|&b| b == b'.').all(|label| {
        !label.is_empty()
            && !label.starts_with(b"xn--")
            && label.iter().all(|&b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    }) {
        return None;
    }

    let rest = &rest[colon + 1..];
    let slash = rest.iter().position(|&b| b == b'/')?;
    let digits = &rest[..slash];
    if digits.is_empty() || (digits.len() > 1 && digits[0] == b'0') {
        return None;
    }
    let mut port = 0_u16;
    for &digit in digits {
        if !digit.is_ascii_digit() {
            return None;
        }
        port = port.checked_mul(10)?.checked_add(u16::from(digit - b'0'))?;
    }
    // The URL serializer would remove the explicit default port.
    if port == 80 {
        return None;
    }
    if !rest[slash..].split(|&b| b == b'/').all(|part| {
        !matches!(part, b"." | b"..")
            && part.iter().all(|&b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9'
                | b'_' | b'~' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*'
                | b'+' | b',' | b';' | b'=' | b':' | b'.' | b'-'))
    }) {
        return None;
    }
    let host_end = PREFIX.len() + colon;
    Some((host_end, host_end + 1 + slash, port))
}


// What a head says about its message, beside its fields (`Framing::finish`).
pub(super) const CHUNKED: u8 = 1;
pub(super) const KEEP_ALIVE: u8 = 2;
pub(super) const UPGRADE: u8 = 4;
pub(super) const HOST: u8 = 8;
pub(super) const EXPECT: u8 = 16;
pub(super) const BODYLESS: u8 = 32;

#[derive(Default)]
pub(super) struct Framing {
    pub(super) length: Option<f64>,
    transfer: bool,
    chunked: bool,
    close: bool,
    keep_alive: bool,
    connection_upgrade: bool,
    upgrade: bool,
    flags: u8,
}

impl Framing {
    /// Interpret all fields, including those beyond the user-visible header-pair limit.
    pub(super) fn field(&mut self, name: &[u8], value: &[u8]) -> Result<(), HeadError> {
        match name.len() {
            4 if name.eq_ignore_ascii_case(b"host") => self.flags |= HOST,
            6 if name.eq_ignore_ascii_case(b"expect") => self.flags |= EXPECT,
            7 if name.eq_ignore_ascii_case(b"upgrade") => self.upgrade = true,
            10 if name.eq_ignore_ascii_case(b"connection") => {
                for token in value.split(|&b| b == b',').map(trim_token) {
                    if token.eq_ignore_ascii_case(b"close") {
                        self.close = true;
                    } else if token.eq_ignore_ascii_case(b"keep-alive") {
                        self.keep_alive = true;
                    } else if token.eq_ignore_ascii_case(b"upgrade") {
                        self.connection_upgrade = true;
                    }
                }
            }
            14 if name.eq_ignore_ascii_case(b"content-length") => {
                if value.is_empty() { return Err(HeadError::ContentLength); }
                let mut length = 0.0;
                for &digit in value {
                    if !digit.is_ascii_digit() { return Err(HeadError::ContentLength); }
                    length = length * 10.0 + f64::from(digit - b'0');
                }
                if self.length.replace(length).is_some_and(|previous| previous != length) {
                    return Err(HeadError::DuplicateLength);
                }
            }
            17 if name.eq_ignore_ascii_case(b"transfer-encoding") => {
                self.transfer = true;
                let last = value.rsplit(|&b| b == b',').next().unwrap_or_default();
                self.chunked = trim_token(last).eq_ignore_ascii_case(b"chunked");
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn finish(&self, head: &Head, response: bool) -> Result<u8, HeadError> {
        if !response && self.transfer {
            if self.length.is_some() { return Err(HeadError::AmbiguousFraming); }
            if !self.chunked { return Err(HeadError::TransferEncoding); }
        }
        let mut flags = self.flags;
        if self.chunked { flags |= CHUNKED; }
        if self.connection_upgrade && self.upgrade { flags |= UPGRADE; }
        let bodyless = response && (matches!(head.status, 204 | 304) || (100..200).contains(&head.status));
        if bodyless { flags |= BODYLESS; }
        let eof_body = response && !bodyless && !self.chunked && self.length.is_none();
        if !eof_body && !self.close && ((head.major, head.minor) >= (1, 1) || self.keep_alive) {
            flags |= KEEP_ALIVE;
        }
        Ok(flags)
    }
}

/// JS `trim` on a token from a validated Latin-1 field (other control bytes were rejected).
fn trim_token(mut value: &[u8]) -> &[u8] {
    while let [b' ' | b'\t' | 0xa0, rest @ ..] = value { value = rest; }
    while let [rest @ .., b' ' | b'\t' | 0xa0] = value { value = rest; }
    value
}

/// The next line from `from`: `(content end, next line start)`, or `None` when it is not
/// complete. A CR must end the line.
fn line(bytes: &[u8], from: usize) -> Result<Option<(usize, usize)>, HeadError> {
    let Some(newline) = bytes[from..].iter().position(|&b| b == b'\n') else { return Ok(None) };
    let newline = from + newline;
    let end = if newline > from && bytes[newline - 1] == b'\r' { newline - 1 } else { newline };
    if bytes[from..end].contains(&b'\r') {
        return Err(HeadError::LineEnd);
    }
    Ok(Some((end, newline + 1)))
}

/// `HTTP/<digit>.<digit>`.
fn version(text: &[u8]) -> Result<(u8, u8), HeadError> {
    match text {
        [b'H', b'T', b'T', b'P', b'/', major, b'.', minor] if major.is_ascii_digit() && minor.is_ascii_digit() => {
            Ok((major - b'0', minor - b'0'))
        }
        _ => Err(HeadError::Version),
    }
}

pub(super) fn parse_head(bytes: &[u8], response: bool, max: usize) -> Result<Option<Head>, HeadError> {
    let mut at = 0;
    while at < bytes.len() && (bytes[at] == b'\r' || bytes[at] == b'\n') {
        at += 1;
    }
    let incomplete = |at: usize| if bytes.len() - at > max { Err(HeadError::Overflow) } else { Ok(None) };
    let origin = at;
    let Some((end, mut next)) = line(bytes, at)? else { return incomplete(origin) };
    let start = &bytes[at..end];
    let mut head = Head {
        body: 0, major: 1, minor: 1, first: (0, 0), second: (0, 0), status: 0,
        inline_fields: [((0, 0), (0, 0)); INLINE_HEADER_FIELDS], inline_len: 0, overflow: Vec::new(),
    };
    if response {
        let (major, minor) = version(start.get(..8).ok_or(HeadError::Version)?)?;
        head.major = major;
        head.minor = minor;
        let rest = &start[8..];
        let [b' ', a, b, c, tail @ ..] = rest else { return Err(HeadError::Status) };
        if !(a.is_ascii_digit() && b.is_ascii_digit() && c.is_ascii_digit()) || (tail.first().is_some_and(|&t| t != b' ')) {
            return Err(HeadError::Status);
        }
        head.status = u16::from(a - b'0') * 100 + u16::from(b - b'0') * 10 + u16::from(c - b'0');
        if head.status < 100 {
            return Err(HeadError::Status);
        }
        let reason = tail.get(1..).unwrap_or(&[]);
        if !reason.iter().all(|&byte| is_text(byte)) {
            return Err(HeadError::Status);
        }
        let reason_start = at + 12 + usize::from(!tail.is_empty());
        head.first = (reason_start, end);
    } else {
        let method_end = start.iter().position(|&b| b == b' ').ok_or(HeadError::Method)?;
        if method_end == 0 || !start[..method_end].iter().all(|&b| is_token(b)) {
            return Err(HeadError::Method);
        }
        let rest = &start[method_end + 1..];
        let target_end = rest.iter().position(|&b| b == b' ').ok_or(HeadError::Version)?;
        let target = &rest[..target_end];
        if target.is_empty() || !target.iter().all(|&b| b > 0x20 && b != 0x7F) {
            return Err(HeadError::Url);
        }
        let (major, minor) = version(&rest[target_end + 1..])?;
        head.major = major;
        head.minor = minor;
        head.first = (at, at + method_end);
        head.second = (at + method_end + 1, at + method_end + 1 + target_end);
    }
    loop {
        if next - origin > max {
            return Err(HeadError::Overflow);
        }
        let Some((end, after)) = line(bytes, next)? else { return incomplete(origin) };
        let field = &bytes[next..end];
        if field.is_empty() {
            head.body = after;
            return Ok(Some(head));
        }
        let colon = field.iter().position(|&b| b == b':').ok_or(HeadError::HeaderToken)?;
        if colon == 0 || !field[..colon].iter().all(|&b| is_token(b)) {
            return Err(HeadError::HeaderToken);
        }
        let mut value_start = colon + 1;
        let mut value_end = field.len();
        while value_start < value_end && (field[value_start] == b' ' || field[value_start] == b'\t') {
            value_start += 1;
        }
        while value_end > value_start && (field[value_end - 1] == b' ' || field[value_end - 1] == b'\t') {
            value_end -= 1;
        }
        if !field[value_start..value_end].iter().all(|&byte| is_text(byte)) {
            return Err(HeadError::HeaderValue);
        }
        head.push_field(((next, next + colon), (next + value_start, next + value_end)));
        next = after;
    }
}

impl HeadError {
    /// llhttp's code and reason for the error.
    pub(super) const fn describe(self) -> (&'static str, &'static str) {
        match self {
            Self::Method => ("HPE_INVALID_METHOD", "Invalid method encountered"),
            Self::Url => ("HPE_INVALID_URL", "Invalid characters in url"),
            Self::Version => ("HPE_INVALID_VERSION", "Invalid HTTP version"),
            Self::Status => ("HPE_INVALID_STATUS", "Invalid status code"),
            Self::HeaderToken => ("HPE_INVALID_HEADER_TOKEN", "Invalid header field char"),
            Self::HeaderValue => ("HPE_INVALID_HEADER_TOKEN", "Invalid header value char"),
            Self::Overflow => ("HPE_HEADER_OVERFLOW", "Header overflow"),
            Self::LineEnd => ("HPE_CR_EXPECTED", "Missing expected CR after header value"),
            Self::ContentLength => ("HPE_INVALID_CONTENT_LENGTH", "Invalid character in Content-Length"),
            Self::DuplicateLength => ("HPE_UNEXPECTED_CONTENT_LENGTH", "Duplicate Content-Length"),
            Self::AmbiguousFraming => ("HPE_UNEXPECTED_CONTENT_LENGTH", "Transfer-Encoding can't be present with Content-Length"),
            Self::TransferEncoding => ("HPE_INVALID_TRANSFER_ENCODING", "Request has invalid `Transfer-Encoding`"),
        }
    }
}

/// Why a chunk-size line is malformed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ChunkError { Size, Overflow, LineEnd }

impl ChunkError {
    /// llhttp's code and reason for the error.
    pub(super) const fn describe(self) -> (&'static str, &'static str) {
        match self {
            Self::Size => ("HPE_INVALID_CHUNK_SIZE", "Invalid character in chunk size"),
            Self::Overflow => ("HPE_INVALID_CHUNK_SIZE", "Chunk size overflow"),
            Self::LineEnd => ("HPE_STRICT", "Expected LF after chunk size"),
        }
    }
}

/// Node's `checkIsHttpToken`: a non-empty string of `tchar`s.
pub(super) fn is_http_token(text: Gc<Str>) -> bool {
    string::len(text) != 0 && latin1_all(text, is_token)
}

/// Node's `checkInvalidHeaderChar`: a character outside HTAB, visible ASCII, space and
/// obs-text.
pub(super) fn has_invalid_header_char(text: Gc<Str>) -> bool {
    !latin1_all(text, is_text)
}

/// A chunk-size line, without the body. Keep the length exact in a JS Number.
pub(super) fn chunk_line(bytes: &[u8]) -> Result<Option<(usize, u64)>, ChunkError> {
    let Some(lf) = bytes.iter().position(|&byte| byte == b'\n') else {
        return if bytes.len() > 4096 { Err(ChunkError::Size) } else { Ok(None) };
    };
    let line = bytes[..lf].strip_suffix(b"\r").unwrap_or(&bytes[..lf]);
    let mut size = 0u64;
    let mut digits = 0;
    while let Some(&byte) = line.get(digits) {
        let value = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => break,
        };
        size = size * 16 + u64::from(value);
        if size >= 1 << 53 { return Err(ChunkError::Overflow); }
        digits += 1;
    }
    if digits == 0 { return Err(ChunkError::Size); }
    let rest = &line[digits..];
    if let Some(first) = rest.iter().position(|&b| !matches!(b, b' ' | b'\t')) {
        if rest[first] != b';' { return Err(ChunkError::Size); }
        if rest[first..].contains(&b'\r') { return Err(ChunkError::LineEnd); }
    }
    Ok(Some((lf + 1, size)))
}

#[cfg(test)]
mod tests {
    use super::{ChunkError, HeadError, chunk_line, is_text, is_token, parse_head, simple_http_url_parts};

    fn text<'a>(bytes: &'a [u8], range: (usize, usize)) -> &'a [u8] {
        &bytes[range.0..range.1]
    }

    #[test]
    fn request_heads() {
        let bytes = b"\r\nPOST /a?b=1 HTTP/1.1\r\nHost: x\r\nContent-Type:  text/plain \r\n\r\nbody";
        let head = parse_head(bytes, false, 16384).expect("valid").expect("complete");
        assert_eq!(text(bytes, head.first), b"POST");
        assert_eq!(text(bytes, head.second), b"/a?b=1");
        assert_eq!((head.major, head.minor), (1, 1));
        assert_eq!(head.fields().count(), 2);
        let &(name, value) = head.fields().nth(1).expect("content type");
        assert_eq!(text(bytes, name), b"Content-Type");
        assert_eq!(text(bytes, value), b"text/plain");
        assert_eq!(&bytes[head.body..], b"body");
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nHost: x\r\n", false, 16384), Ok(None));
        assert_eq!(parse_head(b"GET / HTTP/1.0\nA: b\n\n", false, 16384).expect("bare LF").expect("complete").minor, 0);
    }

    #[test]
    fn chunk_lengths_and_incomplete_extensions() {
        assert_eq!(chunk_line(b"A ;ext=val\r"), Ok(None));
        assert_eq!(chunk_line(b"A ;ext=val\r\nbody"), Ok(Some((12, 10))));
        assert_eq!(chunk_line(b"1fffffffffffff\n"), Ok(Some((15, (1 << 53) - 1))));
        assert_eq!(chunk_line(b"20000000000000\n"), Err(ChunkError::Overflow));
        assert_eq!(chunk_line(b"f x\n"), Err(ChunkError::Size));
        assert_eq!(chunk_line(b"f;foo\rbar\n"), Err(ChunkError::LineEnd));
    }

    #[test]
    fn header_fields_spill_without_reordering() {
        let bytes = b"GET / HTTP/1.1\r\nX: 1\r\nX: 2\r\nX: 3\r\nX: 4\r\nX: 5\r\n\r\n";
        let head = parse_head(bytes, false, 16384).expect("valid").expect("complete");
        let values: Vec<_> = head.fields().map(|&(_, value)| text(bytes, value)[0]).collect();
        assert_eq!(values.as_slice(), b"12345");
    }

    #[test]
    fn header_byte_classes() {
        for b in 0_u8..=255 {
            assert_eq!(is_token(b), b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
            assert_eq!(is_text(b), b == b'\t' || (b >= 0x20 && b != 0x7f));
        }
    }

    #[test]
    fn simple_http_urls() {
        assert_eq!(simple_http_url_parts(b"http://localhost:1234/"), Some((16, 21, 1234)));
        assert_eq!(simple_http_url_parts(b"http://127.0.0.1:0/a-b"), Some((16, 18, 0)));
        for url in [
            "http://localhost:80/",
            "http://localhost:00081/",
            "http://localhost:65536/",
            "http://LOCALHOST:81/",
            "http://[::1]:81/",
            "http://0x7f.1:81/",
            "http://xn--invalid:81/",
            "http://user@localhost:81/",
            "http://localhost:81/a/../b",
            "http://localhost:81/a%20b",
            "http://localhost:81/?query",
            "http://localhost:81/#fragment",
            "http://localhost:81/é",
        ] {
            assert_eq!(simple_http_url_parts(url.as_bytes()), None, "{url}");
        }
    }

    #[test]
    fn response_heads() {
        let bytes = b"HTTP/1.1 404 Not Found\r\nX: 1\r\n\r\n";
        let head = parse_head(bytes, true, 16384).expect("valid").expect("complete");
        assert_eq!(head.status, 404);
        assert_eq!(text(bytes, head.first), b"Not Found");
        let bare = parse_head(b"HTTP/1.1 200\r\n\r\n", true, 16384).expect("valid").expect("complete");
        assert_eq!((bare.status, bare.first.0, bare.first.1), (200, 12, 12));
    }

    #[test]
    fn malformed_heads() {
        assert_eq!(parse_head(b"G(T / HTTP/1.1\r\n\r\n", false, 100), Err(HeadError::Method));
        assert_eq!(parse_head(b"GET / HTTP/2\r\n\r\n", false, 100), Err(HeadError::Version));
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nBad Name: x\r\n\r\n", false, 100), Err(HeadError::HeaderToken));
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nA: b\r\n folded\r\n\r\n", false, 100), Err(HeadError::HeaderToken));
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nA: b\x01c\r\n\r\n", false, 100), Err(HeadError::HeaderValue));
        assert_eq!(parse_head(b"HTTP/1.1 2x0 OK\r\n\r\n", true, 100), Err(HeadError::Status));
        assert_eq!(parse_head(&[b'a'; 200], false, 100), Err(HeadError::Overflow));
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nA: b\rc\r\n\r\n", false, 100), Err(HeadError::LineEnd));
    }
}
