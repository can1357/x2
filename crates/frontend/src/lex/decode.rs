use std::borrow::Cow;
use std::str;

use xutf::{UnitSet, Utf8};

use crate::token::Span;
use crate::{SyntaxError, SyntaxErrorKind};

/// The CPython entry point whose source-decoding conventions are required.
#[derive(Clone, Copy, Debug, Default)]
pub enum SourceKind<'a> {
    /// `compile(bytes)`, `exec(bytes)`, `eval(bytes)`, and importlib source loaders.
    #[default]
    Bytes,
    /// Already-validated UTF-8 from a Python `str`; cookies and BOMs are literal text.
    Unicode,
    /// Direct script-file execution, including filename-bearing diagnostics.
    File {
        /// Filename used by CPython's native UTF-8 diagnostics.
        filename: &'a str,
    },
}

/// A failure returned by an injected strict text decoder.
#[derive(Debug)]
pub enum DecodeError {
    /// Looking up the requested encoding failed.
    UnknownEncoding,
    /// A `UnicodeDecodeError`, including its original message and byte range.
    Invalid {
        /// `str(exception)`, without a `SyntaxError` or `(unicode error)` prefix.
        message: Box<str>,
        /// Inclusive `UnicodeDecodeError.start`, relative to the supplied bytes.
        start: usize,
        /// Exclusive `UnicodeDecodeError.end`, relative to the supplied bytes.
        end: usize,
    },
    /// A codec exception mapped by the caller (all exceptions in file mode).
    Other {
        /// `str(exception)`, without an exception-class prefix.
        message: Box<str>,
    },
}

/// A caller-owned decoder implementing `codecs.lookup(name).decode(data, 'strict')`.
pub type SourceDecoder<'a> = dyn FnMut(&str, &[u8]) -> Result<String, DecodeError> + 'a;

/// Source-decoding policy and the interpreter's optional codec-registry bridge.
#[derive(Default)]
pub struct DecodeOptions<'a> {
    /// Decoder for encodings not handled natively; it must not normalize newlines.
    pub decoder: Option<&'a mut SourceDecoder<'a>>,
    /// Byte compilation by default; direct script execution selects `File`.
    pub source: SourceKind<'a>,
}

#[derive(Clone, Copy)]
enum Encoding<'a> {
    Utf8 { recoded: bool },
    Latin1,
    Ascii,
    External(&'a str),
}

/// File bytes → the decoded source every span refers to, without a codec registry.
pub fn decode(raw: &[u8]) -> Result<Cow<'_, str>, SyntaxError> {
    decode_with_options(raw, DecodeOptions::default())
}

/// Decode source using CPython's cookie rules and an optional strict codec bridge.
pub fn decode_with_options<'src>(
    raw: &'src [u8],
    options: DecodeOptions<'_>,
) -> Result<Cow<'src, str>, SyntaxError> {
    if !matches!(options.source, SourceKind::File { .. }) && raw.contains(&0) {
        return Err(error("source code string cannot contain null bytes", 0));
    }
    let unicode = matches!(options.source, SourceKind::Unicode);
    let (bytes, bom) = if unicode {
        (raw, false)
    } else {
        raw.strip_prefix(b"\xef\xbb\xbf")
            .map_or((raw, false), |rest| (rest, true))
    };
    let mut encoding = Encoding::Utf8 { recoded: false };
    let mut declared = bom;
    let mut encoding_name = "utf-8";
    // The cookie's line and the offset just past it (file-mode decode errors are relative).
    let mut cookie_at = (0, 0);
    let cookie_bytes = if matches!(options.source, SourceKind::File { .. }) {
        bytes.split(|&byte| byte == 0).next().unwrap_or_default()
    } else {
        bytes
    };
    if !unicode && let Some((written_name, line)) = source_cookie(cookie_bytes) {
        declared = true;
        cookie_at = (line, line_end(bytes, line));
        let folded: String = written_name
            .bytes()
            .map(|byte| {
                if byte == b'_' {
                    '-'
                } else {
                    char::from(byte).to_ascii_lowercase()
                }
            })
            .collect();
        let native_utf8 = folded == "utf-8" || folded.starts_with("utf-8-");
        let native_latin1 = ["latin-1", "iso-8859-1", "iso-latin-1"]
            .iter()
            .any(|prefix| {
                folded == *prefix
                    || folded
                        .strip_prefix(*prefix)
                        .is_some_and(|suffix| suffix.starts_with('-'))
            });
        encoding_name = if native_utf8 {
            "utf-8"
        } else if native_latin1 {
            "iso-8859-1"
        } else {
            written_name
        };
        if bom && !native_utf8 {
            return Err(error(
                format!("encoding problem: {encoding_name} with BOM"),
                line,
            ));
        }
        encoding = if native_utf8 {
            Encoding::Utf8 { recoded: false }
        } else if native_latin1 {
            Encoding::Latin1
        } else {
            match alias_name(&folded).as_ref() {
                "utf-8" | "utf-8-sig" | "utf8" | "utf" | "u8" | "utf8-ucs2" | "utf8-ucs4"
                | "cp65001" => Encoding::Utf8 { recoded: true },
                "latin-1" | "latin1" | "latin" | "l1" | "iso-8859-1" | "iso8859-1"
                | "iso-8859-1-1987" | "iso-ir-100" | "csisolatin1" | "iso8859" | "8859"
                | "cp819" | "ibm819" => Encoding::Latin1,
                "ascii" | "us-ascii" | "us" | "646" | "ansi-x3.4-1968" | "ansi-x3.4-1986"
                | "ansi-x3-4-1968" | "iso646-us" | "iso-646.irv-1991" | "iso-ir-6" | "cp367"
                | "ibm367" | "csascii" => Encoding::Ascii,
                _ => Encoding::External(written_name),
            }
        };
    }
    let text = match encoding {
        Encoding::Utf8 { recoded } => {
            if !recoded
                && matches!(options.source, SourceKind::File { .. })
                && let Some(at) = bytes.iter().position(|&byte| byte == 0)
            {
                let prefix = str::from_utf8(&bytes[..at]).map_err(|err| {
                    utf8_error(bytes, err, recoded, declared, cookie_at, options.source)
                })?;
                let prefix = universal_newlines(Cow::Borrowed(prefix));
                return Err(file_null_error(&prefix, prefix.len()));
            }
            match str::from_utf8(bytes) {
                Ok(text) => Cow::Borrowed(text),
                Err(err) => {
                    return Err(utf8_error(
                        bytes,
                        err,
                        recoded,
                        declared,
                        cookie_at,
                        options.source,
                    ));
                }
            }
        }
        Encoding::Ascii => {
            if let Some(at) = bytes.iter().position(|byte| !byte.is_ascii()) {
                let byte = bytes[at];
                if matches!(options.source, SourceKind::File { .. }) {
                    return Err(file_decode_error(at, cookie_at, |position| {
                        format!(
                            "'ascii' codec can't decode byte 0x{byte:02x} in position {position}: ordinal not in range(128)"
                        )
                    }));
                }
                let position = normalized_offset(bytes, at);
                return Err(error(
                    format!(
                        "'ascii' codec can't decode byte 0x{byte:02x} in position {position}: ordinal not in range(128)"
                    ),
                    0,
                ));
            }
            Cow::Borrowed(str::from_utf8(bytes).expect("ASCII is UTF-8"))
        }
        Encoding::Latin1 => {
            if bytes.is_ascii() {
                Cow::Borrowed(str::from_utf8(bytes).expect("ASCII is UTF-8"))
            } else {
                Cow::Owned(bytes.iter().map(|&byte| char::from(byte)).collect())
            }
        }
        Encoding::External(name) => {
            let Some(decoder) = options.decoder else {
                return Err(unknown_encoding(name));
            };
            let (input, appended_newline) = codec_input(bytes, options.source);
            let mut decoded = match decoder(name, &input) {
                Ok(decoded) => decoded,
                Err(failure) => {
                    return Err(codec_error(
                        decoder,
                        name,
                        &input,
                        options.source,
                        cookie_at,
                        failure,
                    ));
                }
            };
            if appended_newline && decoded.ends_with('\n') {
                decoded.pop();
            }
            // Byte compilation passes the recoded UTF-8 buffer to a C-string
            // tokenizer. Only an original raw NUL is rejected before recoding.
            if matches!(options.source, SourceKind::Bytes)
                && let Some(at) = decoded.find('\0')
            {
                decoded.truncate(at);
            }
            Cow::Owned(decoded)
        }
    };
    let text = universal_newlines(text);
    if u32::try_from(text.len()).is_err() {
        return Err(error("source is too large", 0));
    }
    if let Some(at) = text.find('\0') {
        if matches!(options.source, SourceKind::File { .. }) {
            return Err(file_null_error(&text, at));
        }
        return Err(error("source code string cannot contain null bytes", 0));
    }
    Ok(text)
}

fn source_cookie(bytes: &[u8]) -> Option<(&str, u32)> {
    let (first, rest) = physical_line(bytes);
    let cookie = cookie(first).map(|name| (name, 1)).or_else(|| {
        let offset = first
            .iter()
            .position(|byte| !matches!(byte, b' ' | b'\t' | b'\x0c'))
            .unwrap_or(first.len());
        let first = &first[offset..];
        if first.is_empty() || first[0] == b'#' {
            cookie(physical_line(rest).0).map(|name| (name, 2))
        } else {
            None
        }
    });
    cookie.map(|(name, line)| {
        (
            str::from_utf8(name).expect("encoding cookie names are ASCII"),
            line,
        )
    })
}

fn codec_input<'src>(bytes: &'src [u8], source: SourceKind<'_>) -> (Cow<'src, [u8]>, bool) {
    if !matches!(source, SourceKind::Bytes) {
        return (Cow::Borrowed(bytes), false);
    }
    let append = !bytes.ends_with(b"\n") && !bytes.ends_with(b"\r");
    if !append && !bytes.contains(&b'\r') {
        return (Cow::Borrowed(bytes), false);
    }
    let mut normalized = Vec::with_capacity(bytes.len() + usize::from(append));
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        if byte == b'\r' {
            normalized.push(b'\n');
            at += 1;
            if bytes.get(at) == Some(&b'\n') {
                at += 1;
            }
        } else {
            normalized.push(byte);
            at += 1;
        }
    }
    if append {
        normalized.push(b'\n');
    }
    (Cow::Owned(normalized), append)
}

fn codec_error(
    decoder: &mut SourceDecoder<'_>,
    name: &str,
    bytes: &[u8],
    source: SourceKind<'_>,
    cookie_at: (u32, usize),
    failure: DecodeError,
) -> SyntaxError {
    match failure {
        DecodeError::UnknownEncoding => unknown_encoding(name),
        DecodeError::Invalid {
            message,
            start,
            end,
        } => {
            if matches!(source, SourceKind::Bytes) {
                return error(message, 0);
            }
            if end == bytes.len()
                && start < end
                && !bytes.ends_with(b"\n")
                && !bytes.ends_with(b"\r")
            {
                // File tokenizers finalize an incremental decoder at EOF. Detect
                // buffered incomplete input without guessing codec-specific reasons.
                if let Err(DecodeError::Invalid {
                    message: pending, ..
                }) = decoder(name, &bytes[start..])
                {
                    let mut terminated = Vec::with_capacity(end - start + 1);
                    terminated.extend_from_slice(&bytes[start..]);
                    terminated.push(b'\n');
                    if let Err(DecodeError::Invalid {
                        message: complete, ..
                    }) = decoder(name, &terminated)
                        && pending != complete
                    {
                        if let Some(at) = bytes[..start].iter().position(|&byte| byte == 0)
                            && let Ok(prefix) = decoder(name, &bytes[..at])
                        {
                            let prefix = universal_newlines(Cow::Owned(prefix));
                            return file_null_error(&prefix, prefix.len());
                        }
                        let line = byte_line(bytes, start).saturating_sub(1).max(1);
                        return error(format!("(unicode error) {pending}"), line);
                    }
                }
            }
            // Past the cookie's line, CPython decodes from that line's newline on.
            let relative = cookie_at.1.checked_sub(1).filter(|&from| start >= cookie_at.1);
            let message = relative
                .and_then(|from| match decoder(name, &bytes[from..]) {
                    Err(DecodeError::Invalid { message, .. }) => Some(message),
                    _ => None,
                })
                .unwrap_or(message);
            file_decode_error(start, cookie_at, |_| message.to_string())
        }
        DecodeError::Other { message } => error(message, 0),
    }
}

fn unknown_encoding(name: &str) -> SyntaxError {
    error(format!("unknown encoding: {name}"), 0)
}

fn file_null_error(text: &str, at: usize) -> SyntaxError {
    if u32::try_from(text.len()).is_err() {
        return error("source is too large", 0);
    }
    let line_start = text[..at].rfind('\n').map_or(0, |start| start + 1);
    SyntaxError::new(
        SyntaxErrorKind::Syntax,
        "source code cannot contain null bytes",
        byte_line(text.as_bytes(), at),
        Span::new(line_start as u32, at as u32),
    )
}

/// A script file's decode error at byte `at`, as CPython's file tokenizer reports it: inside
/// the lines read to find the cookie (`cookie_at` = its line and the offset past it), a
/// `(unicode error)` on the cookie's line with the absolute position; after them, the codec's
/// own message with the position counted from the cookie line's newline, on line 0.
fn file_decode_error(
    at: usize,
    cookie_at: (u32, usize),
    message: impl FnOnce(usize) -> String,
) -> SyntaxError {
    let (line, end) = cookie_at;
    if at < end {
        error(format!("(unicode error) {}", message(at)), line)
    } else {
        error(message(at + 1 - end), 0)
    }
}

/// The offset just past physical line `line` (1 or 2) of `bytes`.
fn line_end(bytes: &[u8], line: u32) -> usize {
    let (_, mut rest) = physical_line(bytes);
    if line > 1 {
        rest = physical_line(rest).1;
    }
    bytes.len() - rest.len()
}

fn utf8_error(
    bytes: &[u8],
    err: str::Utf8Error,
    recoded: bool,
    declared: bool,
    cookie_at: (u32, usize),
    source: SourceKind<'_>,
) -> SyntaxError {
    let at = err.valid_up_to();
    let byte = bytes[at];
    let width = err.error_len().unwrap_or(bytes.len() - at);
    let line = byte_line(bytes, at);
    if let SourceKind::File { filename } = source {
        if recoded {
            if err.error_len().is_none()
                && let Some(at) = bytes[..at].iter().position(|&byte| byte == 0)
                && let Ok(prefix) = str::from_utf8(&bytes[..at])
            {
                let prefix = universal_newlines(Cow::Borrowed(prefix));
                return file_null_error(&prefix, prefix.len());
            }
            return if err.error_len().is_none() {
                error(
                    format!(
                        "(unicode error) {}",
                        utf8_message(byte, 0, width, "unexpected end of data")
                    ),
                    line.saturating_sub(1).max(1),
                )
            } else {
                file_decode_error(at, cookie_at, |position| {
                    utf8_message(byte, position, width, utf8_reason(byte))
                })
            };
        }
        if declared {
            let line_start = bytes[..at]
                .iter()
                .rposition(|byte| matches!(byte, b'\r' | b'\n'))
                .map_or(0, |start| start + 1);
            let nul_width = if err.error_len().is_none() {
                bytes[at..].iter().position(|&byte| byte == 0)
            } else {
                None
            };
            let reason = if nul_width.is_some() {
                "unexpected end of data"
            } else {
                utf8_reason(byte)
            };
            return error(
                format!(
                    "(unicode error) {}",
                    utf8_message(byte, at - line_start, nul_width.unwrap_or(width), reason)
                ),
                line,
            );
        }
        return error(
            format!(
                "Non-UTF-8 code starting with '\\x{byte:02x}' in file {filename} on line {line}, but no encoding declared; see https://peps.python.org/pep-0263/ for details"
            ),
            line,
        );
    }
    if !recoded {
        return error(
            format!(
                "Non-UTF-8 code starting with '\\x{byte:02x}' on line {line}, but no encoding declared; see https://peps.python.org/pep-0263/ for details"
            ),
            line,
        );
    }
    error(
        utf8_message(byte, normalized_offset(bytes, at), width, utf8_reason(byte)),
        0,
    )
}

fn utf8_reason(byte: u8) -> &'static str {
    if (0xc2..=0xf4).contains(&byte) {
        "invalid continuation byte"
    } else {
        "invalid start byte"
    }
}

fn utf8_message(byte: u8, position: usize, width: usize, reason: &str) -> String {
    if width == 1 {
        format!("'utf-8' codec can't decode byte 0x{byte:02x} in position {position}: {reason}")
    } else {
        let end = position + width - 1;
        format!("'utf-8' codec can't decode bytes in position {position}-{end}: {reason}")
    }
}

fn universal_newlines(text: Cow<'_, str>) -> Cow<'_, str> {
    const CR: UnitSet = UnitSet::new(b"\r");
    let Some(first) = CR.find::<Utf8>(text.as_bytes()) else {
        return text;
    };
    let mut normalized = String::with_capacity(text.len());
    let mut at = 0;
    let mut next = Some(first);
    while let Some(relative) = next {
        let end = at + relative;
        normalized.push_str(&text[at..end]);
        normalized.push('\n');
        at = end + 1;
        if text.as_bytes().get(at) == Some(&b'\n') {
            at += 1;
        }
        next = CR.find::<Utf8>(&text.as_bytes()[at..]);
    }
    normalized.push_str(&text[at..]);
    Cow::Owned(normalized)
}

fn normalized_offset(bytes: &[u8], at: usize) -> usize {
    at - bytes[..at]
        .windows(2)
        .filter(|pair| *pair == b"\r\n")
        .count()
}

fn alias_name(name: &str) -> Cow<'_, str> {
    if !name.starts_with('-') && !name.ends_with('-') && !name.contains("--") {
        return Cow::Borrowed(name);
    }
    let mut normalized = String::with_capacity(name.len());
    for part in name.split('-').filter(|part| !part.is_empty()) {
        if !normalized.is_empty() {
            normalized.push('-');
        }
        normalized.push_str(part);
    }
    Cow::Owned(normalized)
}

fn physical_line(bytes: &[u8]) -> (&[u8], &[u8]) {
    let end = bytes
        .iter()
        .position(|byte| matches!(byte, b'\r' | b'\n'))
        .unwrap_or(bytes.len());
    let mut next = end;
    if bytes.get(next) == Some(&b'\r') {
        next += 1;
    }
    if bytes.get(next) == Some(&b'\n') {
        next += 1;
    }
    (&bytes[..end], &bytes[next..])
}

fn cookie(line: &[u8]) -> Option<&[u8]> {
    let mut start = 0;
    while line
        .get(start)
        .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\x0c'))
    {
        start += 1;
    }
    if line.get(start) != Some(&b'#') {
        return None;
    }
    for at in start..line.len() {
        if !line[at..].starts_with(b"coding")
            || !line
                .get(at + 6)
                .is_some_and(|byte| matches!(byte, b':' | b'='))
        {
            continue;
        }
        let mut lo = at + 7;
        while line
            .get(lo)
            .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
        {
            lo += 1;
        }
        let mut hi = lo;
        while line
            .get(hi)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            hi += 1;
        }
        if lo != hi {
            return Some(&line[lo..hi]);
        }
    }
    None
}

fn byte_line(bytes: &[u8], at: usize) -> u32 {
    let mut line = 1;
    let mut previous_cr = false;
    for &byte in &bytes[..at] {
        if byte == b'\r' || byte == b'\n' && !previous_cr {
            line += 1;
        }
        previous_cr = byte == b'\r';
    }
    line
}

fn error(message: impl Into<Box<str>>, line: u32) -> SyntaxError {
    SyntaxError::new(SyntaxErrorKind::Syntax, message, line, Span::empty(0))
}
