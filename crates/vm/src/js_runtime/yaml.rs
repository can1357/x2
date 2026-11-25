//! The single-document block collection production of Bun.YAML.parse. Scan borrowed
//! lines and materialize JS values directly; a token requiring the full YAML grammar
//! (flow style, aliases, folded lines, etc.) leaves the document to the grammar in TS.
//! Nothing built here escapes until the entire input matches.

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, MethodDef, NativeSig, PyResult, Rt};

use super::native_entry::{V1, V2, positional, value_entry, value_sig};
use super::ops_helpers::string_to_number;
use super::{js_to_string, number_value};

value_entry!(parse_entry, parse_blocks, text);
static PARSE_SIG: NativeSig = value_sig(parse_entry as *const (), V1);
pub(super) const PARSE: MethodDef = positional("parseYamlBlocks", 1, parse_blocks).with_sig(&PARSE_SIG);
value_entry!(resolve_entry, resolve_plain, text, tag);
static RESOLVE_SIG: NativeSig = value_sig(resolve_entry as *const (), V2);
pub(super) const RESOLVE: MethodDef = positional("resolveYamlPlain", 2, resolve_plain).with_sig(&RESOLVE_SIG);

/// Bun's plain scalar schema, shared with the full grammar. None means keep the string.
fn resolve(text: &[u8], tag: Option<&[u8]>) -> Option<Value> {
    match text {
        b"~" | b"null" | b"Null" | b"NULL" if matches!(tag, None | Some(b"!!null")) => Some(Value::NONE),
        b"true" | b"True" | b"TRUE" if matches!(tag, None | Some(b"!!bool")) => Some(Value::TRUE),
        b"false" | b"False" | b"FALSE" if matches!(tag, None | Some(b"!!bool")) => Some(Value::FALSE),
        [b'0'..=b'9' | b'.' | b'+' | b'-', ..] if matches!(tag, None | Some(b"!!int" | b"!!float")) => {
            let body = text.strip_prefix(b"-").or_else(|| text.strip_prefix(b"+")).unwrap_or(text);
            let signed = |v: f64| if text[0] == b'-' { -v } else { v };
            let f = match body {
                b".inf" | b".Inf" | b".INF" => signed(f64::INFINITY),
                b".nan" | b".NaN" | b".NAN" if body.len() == text.len() => f64::NAN,
                [b'0', radix @ (b'x' | b'o'), digits @ ..] => {
                    if digits.is_empty() || !digits.iter().all(|d| if *radix == b'x' {
                        d.is_ascii_hexdigit()
                    } else { matches!(d, b'0'..=b'7') }) { return None; }
                    signed(string_to_number(std::str::from_utf8(body).ok()?))
                }
                _ => {
                    // Rust's float grammar also admits `inf` and `NaN`; restrict it to YAML decimal spelling.
                    if !body.first().is_some_and(|c| c.is_ascii_digit() || *c == b'.') { return None; }
                    std::str::from_utf8(text).ok()?.parse::<f64>().ok()?
                }
            };
            Some(number_value(f))
        }
        _ => None,
    }
}

fn resolve_plain(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(text) = Gc::<Str>::exact(args[0]) else { return Ok(args[0]); };
    let Some(bytes) = string::narrow_units(&text) else { return Ok(args[0]); };
    let tag = Gc::<Str>::exact(args[1]);
    let tag = if args[1].is_none() { None } else {
        let Some(tag) = tag.as_ref().and_then(string::narrow_units) else { return Ok(args[0]); };
        Some(tag)
    };
    Ok(resolve(bytes, tag).unwrap_or(args[0]))
}

fn trim_start(mut text: &[u8]) -> &[u8] {
    while let [b' ', rest @ ..] = text { text = rest; }
    text
}

fn trim_end(mut text: &[u8]) -> &[u8] {
    while let [rest @ .., b' '] = text { text = rest; }
    text
}

/// A block separator is a colon followed by separation or end-of-line, not the colon in a URL.
fn separator(text: &[u8]) -> Option<usize> {
    text.iter().enumerate().position(|(i, b)| *b == b':' && matches!(text.get(i + 1), None | Some(b' ')))
}

fn sequence(text: &[u8]) -> bool { matches!(text, [b'-'] | [b'-', b' ', ..]) }

/// Undefined marks a scalar requiring the full grammar; null is a real YAML value.
fn scalar(rt: &mut Rt, token: &[u8], key: bool) -> PyResult<Value> {
    let bytes = match token {
        [q @ (b'\'' | b'"'), body @ .., end] if q == end && !body.contains(q) && (*q == b'\'' || !body.contains(&b'\\')) => body,
        [b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'.' | b'+' | b'-' | b'~' | 0xa0..=0xff, ..]
            if !sequence(token) && (key || separator(token).is_none()) => {
                if let Some(value) = resolve(token, None) {
                    return if key { js_to_string(rt, value) } else { Ok(value) };
                }
                token
            }
        _ => return Ok(Value::UNDEFINED),
    };
    // A quoted merge key still merges in Bun. Do not use ordinary assignment for it.
    if key && bytes == b"<<" { return Ok(Value::UNDEFINED); }
    if key { string::from_latin1_key(rt, bytes) } else { string::from_latin1(rt, bytes) }
}

struct Lines<'a> {
    rest: &'a [u8],
    line: &'a [u8],
    indent: usize,
}

impl Lines<'_> {
    /// Keep one significant line of lookahead. Empty `line` means EOF. Tabs, controls and
    /// bare CR require the full scanner (including its error attribution).
    fn advance(&mut self) -> bool {
        while !self.rest.is_empty() {
            let (raw, rest) = self.rest.split_at(self.rest.iter().position(|b| *b == b'\n').unwrap_or(self.rest.len()));
            self.rest = rest.strip_prefix(b"\n").unwrap_or(rest);
            let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
            if raw.iter().any(|b| matches!(b, 0..=31 | 127..=159)) { return false; }
            let line = trim_start(raw);
            self.indent = raw.len() - line.len();
            if line.starts_with(b"#") { continue; }
            // If this splits a quoted scalar, scalar() sees an unclosed token and declines.
            let end = line.windows(2).position(|w| w == b" #").unwrap_or(line.len());
            self.line = trim_end(&line[..end]);
            if self.line.is_empty() { continue; }
            if self.indent == 0 && (self.line.starts_with(b"---") || self.line.starts_with(b"...")) { return false; }
            return true;
        }
        self.line = &[];
        true
    }

    fn block(&mut self, rt: &mut Rt, depth: usize) -> PyResult<Value> {
        let indent = self.indent;
        let array = sequence(self.line);
        if !array && separator(self.line).is_none() { return Ok(Value::UNDEFINED); }
        // Stay below the full grammar's composeNode depth budget, including implicit key nodes.
        if depth >= 64 { return Ok(Value::UNDEFINED); }
        abi::rooted(rt, 3, |rt, roots| {
            let result = if array { list::with_capacity(rt, 0)?.value(rt) } else { dict::new(rt)? };
            roots.set(0, result);
            loop {
                let token = if array && sequence(self.line) {
                    trim_start(&self.line[1..])
                } else if !array && !sequence(self.line) {
                    let Some(colon) = separator(self.line) else { return Ok(Value::UNDEFINED); };
                    let key = scalar(rt, trim_end(&self.line[..colon]), true)?;
                    if key.is_undefined() { return Ok(key); }
                    roots.set(1, key);
                    trim_start(&self.line[colon + 1..])
                } else { return Ok(Value::UNDEFINED); };
                if !self.advance() { return Ok(Value::UNDEFINED); }
                let value = if !self.line.is_empty() && self.indent > indent {
                    // Plain and quoted multiline folding, and compact collections, belong to the grammar.
                    if !token.is_empty() { return Ok(Value::UNDEFINED); }
                    self.block(rt, depth + 1)?
                } else if token.is_empty() { Value::NONE } else { scalar(rt, token, false)? };
                if value.is_undefined() { return Ok(value); }
                roots.set(2, value);
                if array {
                    list::append(rt, Gc::<List>::exact(result).unwrap(), value)?;
                } else {
                    dict::setitem(rt, Gc::<Dict>::exact(result).unwrap(), roots[1], value)?;
                }
                if self.line.is_empty() || self.indent < indent { return Ok(result); }
                if self.indent != indent { return Ok(Value::UNDEFINED); }
            }
        })
    }
}

fn parse_blocks(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(text) = Gc::<Str>::exact(args[0]) else { return Ok(Value::UNDEFINED); };
    let Some(rest) = string::narrow_units(&text) else { return Ok(Value::UNDEFINED); };
    abi::rooted(rt, 1, |rt, root| {
        root.set(0, args[0]);
        let mut lines = Lines { rest, line: &[], indent: 0 };
        if !lines.advance() || lines.line.is_empty() { return Ok(Value::UNDEFINED); }
        let result = lines.block(rt, 0)?;
        Ok(if lines.line.is_empty() { result } else { Value::UNDEFINED })
    })
}
