//! The HTTP/1 grammar: message heads, chunk-size lines, tokens and field values, as llhttp
//! accepts them in its strict mode (x2's replacement for Node's `internalBinding('http_parser')`).
//!
//! [`parse_head`] reads the start line and header fields of a request or response, after
//! optional empty lines: names keep their case, values lose surrounding whitespace, lines end
//! in CRLF, and obsolete line folding is rejected. The lenient mode (`insecureHTTPParser`,
//! llhttp's lenient flags) also takes bare LF and a CR without LF as line ends, any byte but
//! CR and LF in values, folded lines, any HTTP version, and `Transfer-Encoding` with
//! `Content-Length`.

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
    MethodSpace,
    Url,
    Constant,
    Version,
    VersionEnd,
    Status,
    ResponseStatus,
    StatusCr,
    StatusLf,
    HeaderToken,
    FieldChar,
    HeaderValue,
    Fold,
    HeadersLf,
    ValueCr,
    ValueLf,
    Overflow,
    ContentLength,
    EmptyLength,
    LengthOverflow,
    DuplicateLength,
    LengthWithTransfer,
    TransferWithLength,
    TransferValue,
    TransferEncoding,
}

type Field = ((usize, usize), (usize, usize));

/// A malformed head, and the offset in the parsed bytes where llhttp stops (`bytesParsed`).
pub(super) type Fault = (HeadError, usize);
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

    fn last_field(&mut self) -> Option<&mut Field> {
        match self.overflow.last_mut() {
            Some(field) => Some(field),
            None => self.inline_fields[..self.inline_len].last_mut(),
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
/// A request whose `Transfer-Encoding` does not end in `chunked`: llhttp fails it after
/// the head's callback.
pub(super) const INVALID_TRANSFER: u8 = 64;
/// A lenient request whose `Transfer-Encoding` does not end in `chunked`: its body ends with
/// the connection.
pub(super) const UNFRAMED: u8 = 128;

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
    pub(super) fn field(&mut self, bytes: &[u8], field: Field, lenient: bool) -> Result<(), Fault> {
        let ((name_start, name_end), (value_start, value_end)) = field;
        let (name, value) = (&bytes[name_start..name_end], &bytes[value_start..value_end]);
        // llhttp checks a field against the framing so far at the byte after its colon.
        let after_colon = name_end + 1;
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
                if value.is_empty() { return Err((HeadError::EmptyLength, value_start + 2)); }
                if self.transfer && !lenient { return Err((HeadError::LengthWithTransfer, after_colon)); }
                let mut length = 0_u64;
                for (index, &digit) in value.iter().enumerate() {
                    if !digit.is_ascii_digit() {
                        let blanks = value[index..].iter().take_while(|&&b| b == b' ' || b == b'\t').count();
                        return Err((HeadError::ContentLength, value_start + index + blanks));
                    }
                    length = length
                        .checked_mul(10)
                        .and_then(|length| length.checked_add(u64::from(digit - b'0')))
                        .ok_or((HeadError::LengthOverflow, value_start + index + 1))?;
                }
                if self.length.replace(length as f64).is_some() {
                    return Err((HeadError::DuplicateLength, value_start));
                }
            }
            17 if name.eq_ignore_ascii_case(b"transfer-encoding") => {
                if self.length.is_some() && !lenient { return Err((HeadError::TransferWithLength, after_colon)); }
                // llhttp notes the field once a value byte arrives: an empty one is absent.
                if value.is_empty() { return Ok(()); }
                self.transfer = true;
                let mut start = value_start;
                let mut here = false;
                for segment in value.split(|&b| b == b',') {
                    let token = trim_token(segment);
                    if !token.is_empty() {
                        if self.chunked && !lenient {
                            let at = if here { start } else { value_start + 1 };
                            return Err((HeadError::TransferValue, at));
                        }
                        self.chunked = token.eq_ignore_ascii_case(b"chunked");
                        here = true;
                    }
                    start += segment.len() + 1;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn finish(&self, head: &Head, response: bool, lenient: bool) -> u8 {
        let mut flags = self.flags;
        // An upgrade ends at its head before llhttp looks at `Transfer-Encoding`.
        let upgrade = self.connection_upgrade && self.upgrade;
        if !response && self.transfer && !self.chunked && !upgrade {
            flags |= if lenient { UNFRAMED } else { INVALID_TRANSFER };
        }
        if self.chunked { flags |= CHUNKED; }
        if upgrade { flags |= UPGRADE; }
        let bodyless = response && (matches!(head.status, 204 | 304) || (100..200).contains(&head.status));
        if bodyless { flags |= BODYLESS; }
        let eof_body = response && !bodyless && !self.chunked && self.length.is_none();
        if !eof_body && !self.close && ((head.major, head.minor) >= (1, 1) || self.keep_alive) {
            flags |= KEEP_ALIVE;
        }
        flags
    }
}

/// JS `trim` on a token from a validated Latin-1 field (other control bytes were rejected).
fn trim_token(mut value: &[u8]) -> &[u8] {
    while let [b' ' | b'\t' | 0xa0, rest @ ..] = value { value = rest; }
    while let [rest @ .., b' ' | b'\t' | 0xa0] = value { value = rest; }
    value
}

/// How a line ended: where its content ends and the next line starts.
enum LineEnd {
    /// Not yet in the bytes.
    Incomplete,
    /// CRLF, or any line end the lenient mode takes.
    End(usize, usize),
    /// A bare LF.
    BareLf,
    /// A CR followed by another byte.
    LoneCr,
}

/// The end of the line whose content runs from `from` up to the first CR or LF.
fn line_end(bytes: &[u8], from: usize, lenient: bool) -> LineEnd {
    let Some(offset) = bytes[from..].iter().position(|&b| b == b'\r' || b == b'\n') else {
        return LineEnd::Incomplete;
    };
    let at = from + offset;
    if bytes[at] == b'\n' {
        return if lenient { LineEnd::End(at, at + 1) } else { LineEnd::BareLf };
    }
    match bytes.get(at + 1) {
        None => LineEnd::Incomplete,
        Some(b'\n') => LineEnd::End(at, at + 2),
        Some(_) if lenient => LineEnd::End(at, at + 1),
        Some(_) => LineEnd::LoneCr,
    }
}

/// The versions llhttp accepts without leniency.
fn known_version(major: u8, minor: u8) -> bool {
    matches!((major, minor), (0, 9) | (1, 0) | (1, 1) | (2, 0))
}

/// `HTTP/<digit>.<digit>` at the start of `text`.
fn version(text: &[u8], lenient: bool) -> Result<(u8, u8), HeadError> {
    let Some(rest) = text.strip_prefix(b"HTTP/") else {
        return Err(HeadError::Constant);
    };
    match rest {
        [major, b'.', minor, ..] if major.is_ascii_digit() && minor.is_ascii_digit() => {
            let (major, minor) = (major - b'0', minor - b'0');
            if lenient || known_version(major, minor) { Ok((major, minor)) } else { Err(HeadError::Version) }
        }
        _ => Err(HeadError::Version),
    }
}

/// Parses the head at the start of `bytes`: `Ok(None)` until it is complete.
pub(super) fn parse_head(bytes: &[u8], response: bool, max: usize, lenient: bool) -> Result<Option<Head>, Fault> {
    let mut at = 0;
    while at < bytes.len() && (bytes[at] == b'\r' || bytes[at] == b'\n') {
        at += 1;
    }
    let incomplete = |at: usize| if bytes.len() - at > max { Err((HeadError::Overflow, bytes.len())) } else { Ok(None) };
    let origin = at;
    // llhttp fails at the first byte that cannot begin the start line, complete or not.
    if response {
        let seen = &bytes[at..bytes.len().min(at + 5)];
        if let Some(bad) = seen.iter().zip(b"HTTP/").position(|(a, b)| a != b) {
            return Err((HeadError::Constant, at + bad));
        }
    } else {
        let seen = &bytes[at..];
        let token = seen.iter().position(|&b| !is_token(b)).unwrap_or(seen.len());
        if !METHODS.iter().any(|known| known.as_bytes().starts_with(&seen[..token])) {
            request_line(seen, lenient).map_err(|(error, offset)| (error, at + offset))?;
        }
    }
    let (end, mut next) = match line_end(bytes, at, lenient) {
        LineEnd::Incomplete => return incomplete(origin),
        LineEnd::End(end, next) => (end, next),
        LineEnd::BareLf | LineEnd::LoneCr if !response => {
            // The request line is checked up to the version, which then wants its CRLF.
            let at_lf = bytes[at..].iter().position(|&b| b == b'\r' || b == b'\n').map_or(bytes.len(), |n| at + n);
            request_line(&bytes[at..at_lf], lenient).map_err(|(error, offset)| (error, at + offset))?;
            return Err((HeadError::VersionEnd, at_lf + 1));
        }
        LineEnd::BareLf | LineEnd::LoneCr => {
            let at_lf = bytes[at..].iter().position(|&b| b == b'\r' || b == b'\n').map_or(bytes.len(), |n| at + n);
            let error = if bytes[at_lf] == b'\n' { HeadError::StatusCr } else { HeadError::StatusLf };
            return Err((error, at_lf + 1));
        }
    };
    let start = &bytes[at..end];
    let mut head = Head {
        body: 0, major: 1, minor: 1, first: (0, 0), second: (0, 0), status: 0,
        inline_fields: [((0, 0), (0, 0)); INLINE_HEADER_FIELDS], inline_len: 0, overflow: Vec::new(),
    };
    if response {
        let (major, minor) = version(start, lenient).map_err(|_| (HeadError::Version, at + 8))?;
        head.major = major;
        head.minor = minor;
        let rest = &start[8.min(start.len())..];
        let [b' ', rest @ ..] = rest else { return Err((HeadError::Version, at + 8)) };
        let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
        if digits < 3 {
            return Err((HeadError::Status, at + 9 + digits));
        }
        let tail = &rest[3..];
        if tail.first().is_some_and(|&t| t != b' ') {
            return Err((HeadError::ResponseStatus, at + 12));
        }
        let [a, b, c, ..] = *rest else { return Err((HeadError::Status, at + 9)) };
        head.status = u16::from(a - b'0') * 100 + u16::from(b - b'0') * 10 + u16::from(c - b'0');
        if head.status < 100 {
            return Err((HeadError::Status, at + 12));
        }
        let reason_start = at + 12 + usize::from(!tail.is_empty());
        head.first = (reason_start, end);
    } else {
        let (method_end, target_end, major, minor) = request_line(start, lenient).map_err(|(error, offset)| (error, at + offset))?;
        head.major = major;
        head.minor = minor;
        head.first = (at, at + method_end);
        head.second = (at + method_end + 1, at + target_end);
    }
    loop {
        if next - origin > max {
            return Err((HeadError::Overflow, next));
        }
        let Some(&first) = bytes.get(next) else { return incomplete(origin) };
        match first {
            b'\r' => match bytes.get(next + 1) {
                None => return incomplete(origin),
                Some(b'\n') => {
                    head.body = next + 2;
                    return Ok(Some(head));
                }
                Some(_) if lenient => {
                    head.body = next + 1;
                    return Ok(Some(head));
                }
                Some(_) => return Err((HeadError::HeadersLf, next + 1)),
            },
            b'\n' if lenient => {
                head.body = next + 1;
                return Ok(Some(head));
            }
            b'\n' => return Err((HeadError::FieldChar, next + 1)),
            b' ' | b'\t' => {
                // An obsolete line folding: the lenient mode continues the last value.
                if !lenient {
                    return Err((HeadError::Fold, next));
                }
                let (end, after) = match line_end(bytes, next, lenient) {
                    LineEnd::End(end, after) => (end, after),
                    _ => return incomplete(origin),
                };
                let Some(last) = head.last_field() else { return Err((HeadError::HeaderToken, next)) };
                let content = &bytes[next..end];
                let leading = content.len() - content.trim_ascii_start().len();
                if leading < content.len() {
                    if last.1.0 == last.1.1 {
                        last.1.0 = next + leading;
                    }
                    last.1.1 = end - (content.len() - content.trim_ascii_end().len());
                }
                next = after;
                continue;
            }
            _ => {}
        }
        let colon = bytes[next..].iter().position(|&b| !is_token(b)).map_or(bytes.len(), |n| next + n);
        if colon == bytes.len() {
            return incomplete(origin);
        }
        if colon == next || bytes[colon] != b':' {
            return Err((HeadError::HeaderToken, colon));
        }
        let mut value_start = colon + 1;
        while value_start < bytes.len() && (bytes[value_start] == b' ' || bytes[value_start] == b'\t') {
            value_start += 1;
        }
        let (mut value_end, after) = match line_end(bytes, value_start, lenient) {
            LineEnd::Incomplete => return incomplete(origin),
            LineEnd::End(end, after) => (end, after),
            LineEnd::BareLf | LineEnd::LoneCr => {
                let at = bytes[value_start..].iter().position(|&b| b == b'\r' || b == b'\n').map_or(bytes.len(), |n| value_start + n);
                return Err(if bytes[at] == b'\n' { (HeadError::ValueCr, at) } else { (HeadError::ValueLf, at + 1) });
            }
        };
        if !lenient && let Some(bad) = bytes[value_start..value_end].iter().position(|&byte| !is_text(byte)) {
            return Err((HeadError::HeaderValue, value_start + bad));
        }
        while value_end > value_start && (bytes[value_end - 1] == b' ' || bytes[value_end - 1] == b'\t') {
            value_end -= 1;
        }
        head.push_field(((next, colon), (value_start, value_end)));
        next = after;
    }
}

/// The request line without its line end: the method's end, the target's end, and the
/// version.
fn request_line(start: &[u8], lenient: bool) -> Result<(usize, usize, u8, u8), Fault> {
    let method_end = start.iter().position(|&b| !is_token(b)).unwrap_or(start.len());
    let method = &start[..method_end];
    if !METHODS.iter().any(|known| known.as_bytes() == method) {
        // llhttp matches methods byte by byte; an unknown leading capital still counts.
        let matched = METHODS
            .iter()
            .map(|known| known.bytes().zip(method).take_while(|(a, b)| a == *b).count())
            .max()
            .unwrap_or(0);
        let leading = usize::from(start.first().is_some_and(u8::is_ascii_uppercase));
        return Err((HeadError::Method, matched.max(leading)));
    }
    if start.get(method_end) != Some(&b' ') {
        return Err((HeadError::MethodSpace, method_end));
    }
    let target_start = method_end + 1;
    let target_end = start[target_start..].iter().position(|&b| b == b' ').map_or(start.len(), |n| target_start + n);
    if target_end == target_start {
        return Err((HeadError::Url, target_start));
    }
    if let Some(bad) = start[target_start..target_end].iter().position(|&b| b <= 0x20 || b == 0x7F) {
        return Err((HeadError::Url, target_start + bad + 1));
    }
    let rest = start.get(target_end + 1..).unwrap_or_default();
    let (major, minor) = version(rest, lenient).map_err(|error| {
        let offset = if error == HeadError::Constant { 0 } else { 8 };
        (error, target_end + 1 + offset)
    })?;
    if rest.len() != 8 {
        return Err((HeadError::VersionEnd, target_end + 9));
    }
    Ok((method_end, target_end, major, minor))
}

impl HeadError {
    /// llhttp's code and reason for the error.
    pub(super) const fn describe(self) -> (&'static str, &'static str) {
        match self {
            Self::Method => ("HPE_INVALID_METHOD", "Invalid method encountered"),
            Self::MethodSpace => ("HPE_INVALID_METHOD", "Expected space after method"),
            Self::Url => ("HPE_INVALID_URL", "Invalid characters in url"),
            Self::Constant => ("HPE_INVALID_CONSTANT", "Expected HTTP/, RTSP/ or ICE/"),
            Self::Version => ("HPE_INVALID_VERSION", "Invalid HTTP version"),
            Self::VersionEnd => ("HPE_INVALID_VERSION", "Expected CRLF after version"),
            Self::Status => ("HPE_INVALID_STATUS", "Invalid status code"),
            Self::ResponseStatus => ("HPE_INVALID_STATUS", "Invalid response status"),
            Self::StatusCr => ("HPE_CR_EXPECTED", "Missing expected CR after response line"),
            Self::StatusLf => ("HPE_LF_EXPECTED", "Missing expected LF after response line"),
            Self::HeaderToken => ("HPE_INVALID_HEADER_TOKEN", "Invalid header token"),
            Self::FieldChar => ("HPE_INVALID_HEADER_TOKEN", "Invalid header field char"),
            Self::HeaderValue => ("HPE_INVALID_HEADER_TOKEN", "Invalid header value char"),
            Self::Fold => ("HPE_INVALID_HEADER_TOKEN", "Unexpected whitespace after header value"),
            Self::HeadersLf => ("HPE_STRICT", "Expected LF after headers"),
            Self::ValueCr => ("HPE_CR_EXPECTED", "Missing expected CR after header value"),
            Self::ValueLf => ("HPE_LF_EXPECTED", "Missing expected LF after header value"),
            Self::Overflow => ("HPE_HEADER_OVERFLOW", "Header overflow"),
            Self::ContentLength => ("HPE_INVALID_CONTENT_LENGTH", "Invalid character in Content-Length"),
            Self::EmptyLength => ("HPE_INVALID_CONTENT_LENGTH", "Empty Content-Length"),
            Self::LengthOverflow => ("HPE_INVALID_CONTENT_LENGTH", "Content-Length overflow"),
            Self::DuplicateLength => ("HPE_UNEXPECTED_CONTENT_LENGTH", "Duplicate Content-Length"),
            Self::LengthWithTransfer => ("HPE_INVALID_CONTENT_LENGTH", "Content-Length can't be present with Transfer-Encoding"),
            Self::TransferWithLength => ("HPE_INVALID_TRANSFER_ENCODING", "Transfer-Encoding can't be present with Content-Length"),
            Self::TransferValue => ("HPE_INVALID_TRANSFER_ENCODING", "Invalid `Transfer-Encoding` header value"),
            Self::TransferEncoding => ("HPE_INVALID_TRANSFER_ENCODING", "Request has invalid `Transfer-Encoding`"),
        }
    }
}

/// Why a chunk-size line is malformed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ChunkError { Size, Overflow, LineEnd, Cr, Extensions }

impl ChunkError {
    /// llhttp's (or Node's, for the extensions limit) code and reason for the error.
    pub(super) const fn describe(self) -> (&'static str, &'static str) {
        match self {
            Self::Size => ("HPE_INVALID_CHUNK_SIZE", "Invalid character in chunk size"),
            Self::Overflow => ("HPE_INVALID_CHUNK_SIZE", "Chunk size overflow"),
            Self::LineEnd => ("HPE_STRICT", "Expected LF after chunk size"),
            Self::Cr => ("HPE_CR_EXPECTED", "Missing expected CR after chunk size"),
            Self::Extensions => ("HPE_CHUNK_EXTENSIONS_OVERFLOW", "Chunk extensions overflow"),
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

/// The most chunk-extension bytes (names and values) Node accepts per chunk.
const MAX_CHUNK_EXTENSIONS: usize = 16 * 1024;

/// A chunk-size line, without the body: the bytes it took and the size, or the error and
/// the offset where llhttp stops. Keep the length exact in a JS Number.
pub(super) fn chunk_line(bytes: &[u8], lenient: bool) -> Result<Option<(usize, u64)>, (ChunkError, usize)> {
    let mut size = 0u64;
    let mut digits = 0;
    while let Some(&byte) = bytes.get(digits) {
        let value = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => break,
        };
        size = size * 16 + u64::from(value);
        if size >= 1 << 53 { return Err((ChunkError::Overflow, digits + 1)); }
        digits += 1;
    }
    if digits == bytes.len() { return Ok(None); }
    if digits == 0 { return Err((ChunkError::Size, 1)); }
    let mut at = digits;
    if lenient {
        while matches!(bytes.get(at), Some(b' ' | b'\t')) { at += 1; }
    }
    if bytes.get(at) == Some(&b';') {
        let end = bytes[at..].iter().position(|&b| b == b'\r' || b == b'\n').map_or(bytes.len(), |n| at + n);
        let extensions = bytes[at..end].iter().filter(|&&b| !matches!(b, b';' | b'=' | b'"')).count();
        if extensions > MAX_CHUNK_EXTENSIONS { return Err((ChunkError::Extensions, end + 1)); }
        at = end;
    }
    match (bytes.get(at), bytes.get(at + 1)) {
        (None, _) | (Some(b'\r'), None) => Ok(None),
        (Some(b'\r'), Some(b'\n')) => Ok(Some((at + 2, size))),
        (Some(b'\n'), _) if lenient => Ok(Some((at + 1, size))),
        (Some(b'\r'), Some(_)) if lenient => Ok(Some((at + 1, size))),
        (Some(b'\n'), _) => Err((ChunkError::Cr, at + 1)),
        (Some(b'\r'), Some(_)) => Err((ChunkError::LineEnd, at + 1)),
        (Some(_), _) => Err((ChunkError::Size, at + 1)),
    }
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
        let head = parse_head(bytes, false, 16384, false).expect("valid").expect("complete");
        assert_eq!(text(bytes, head.first), b"POST");
        assert_eq!(text(bytes, head.second), b"/a?b=1");
        assert_eq!((head.major, head.minor), (1, 1));
        assert_eq!(head.fields().count(), 2);
        let &(name, value) = head.fields().nth(1).expect("content type");
        assert_eq!(text(bytes, name), b"Content-Type");
        assert_eq!(text(bytes, value), b"text/plain");
        assert_eq!(&bytes[head.body..], b"body");
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nHost: x\r\n", false, 16384, false), Ok(None));
        assert_eq!(parse_head(b"GET / HTTP/1.0\nA: b\n\n", false, 16384, false).map_err(|(error, _)| error), Err(HeadError::VersionEnd));
        assert_eq!(parse_head(b"GET / HTTP/1.0\nA: b\n\n", false, 16384, true).expect("bare LF").expect("complete").minor, 0);
    }

    #[test]
    fn chunk_lengths_and_incomplete_extensions() {
        assert_eq!(chunk_line(b"A;ext=val\r", false), Ok(None));
        assert_eq!(chunk_line(b"A;ext=val\r\nbody", false), Ok(Some((11, 10))));
        assert_eq!(chunk_line(b"1fffffffffffff\r\n", false), Ok(Some((16, (1 << 53) - 1))));
        assert_eq!(chunk_line(b"20000000000000\r\n", false).map_err(|(error, _)| error), Err(ChunkError::Overflow));
        assert_eq!(chunk_line(b"f x\r\n", false).map_err(|(error, _)| error), Err(ChunkError::Size));
        assert_eq!(chunk_line(b"f \r\n", true), Ok(Some((4, 15))));
        assert_eq!(chunk_line(b"f\n", false).map_err(|(error, _)| error), Err(ChunkError::Cr));
        assert_eq!(chunk_line(b"f\n", true), Ok(Some((2, 15))));
        assert_eq!(chunk_line(b"f;foo\rbar\n", false).map_err(|(error, _)| error), Err(ChunkError::LineEnd));
        let long = [b"1;".as_slice(), &[b'a'; 16 * 1024 + 1]].concat();
        assert_eq!(chunk_line(&long, false).map_err(|(error, _)| error), Err(ChunkError::Extensions));
    }

    #[test]
    fn header_fields_spill_without_reordering() {
        let bytes = b"GET / HTTP/1.1\r\nX: 1\r\nX: 2\r\nX: 3\r\nX: 4\r\nX: 5\r\n\r\n";
        let head = parse_head(bytes, false, 16384, false).expect("valid").expect("complete");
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
        let head = parse_head(bytes, true, 16384, false).expect("valid").expect("complete");
        assert_eq!(head.status, 404);
        assert_eq!(text(bytes, head.first), b"Not Found");
        let bare = parse_head(b"HTTP/1.1 200\r\n\r\n", true, 16384, false).expect("valid").expect("complete");
        assert_eq!((bare.status, bare.first.0, bare.first.1), (200, 12, 12));
    }

    #[test]
    fn malformed_heads() {
        assert_eq!(parse_head(b"G(T / HTTP/1.1\r\n\r\n", false, 100, false).map_err(|(error, _)| error), Err(HeadError::Method));
        assert_eq!(parse_head(b"GET\r\n\r\n", false, 100, false).map_err(|(error, _)| error), Err(HeadError::MethodSpace));
        assert_eq!(parse_head(b"GET / HTTP/1.2\r\n\r\n", false, 100, false).map_err(|(error, _)| error), Err(HeadError::Version));
        assert_eq!(parse_head(b"GET /a b HTTP/1.1\r\n\r\n", false, 100, false).map_err(|(error, _)| error), Err(HeadError::Constant));
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nBad Name: x\r\n\r\n", false, 100, false).map_err(|(error, _)| error), Err(HeadError::HeaderToken));
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nA: b\r\n folded\r\n\r\n", false, 100, false).map_err(|(error, _)| error), Err(HeadError::Fold));
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nA: b\x01c\r\n\r\n", false, 100, false).map_err(|(error, _)| error), Err(HeadError::HeaderValue));
        assert_eq!(parse_head(b"HTTP/1.1 2x0 OK\r\n\r\n", true, 100, false).map_err(|(error, _)| error), Err(HeadError::Status));
        assert_eq!(parse_head(b"HTTP/1.1 2000 OK\r\n\r\n", true, 100, false).map_err(|(error, _)| error), Err(HeadError::ResponseStatus));
        let long = [b"GET /".as_slice(), &[b'a'; 200]].concat();
        assert_eq!(parse_head(&long, false, 100, false).map_err(|(error, _)| error), Err(HeadError::Overflow));
        assert_eq!(parse_head(b"hi", true, 100, false).map_err(|(error, _)| error), Err(HeadError::Constant));
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nA: b\rc\r\n\r\n", false, 100, false).map_err(|(error, _)| error), Err(HeadError::ValueLf));
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nA: b\nc: d\r\n\r\n", false, 100, false).map_err(|(error, _)| error), Err(HeadError::ValueCr));
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nA: b\r\n\n", false, 100, false).map_err(|(error, _)| error), Err(HeadError::FieldChar));
    }

    #[test]
    fn folded_values_in_lenient_mode() {
        let bytes = b"HTTP/1.1 200 OK\r\nA: b;\r\n c\r\n\r\n";
        let head = parse_head(bytes, true, 100, true).expect("valid").expect("complete");
        let &(_, value) = head.fields().next().expect("A");
        assert_eq!(text(bytes, value), b"b;\r\n c");
    }
}
