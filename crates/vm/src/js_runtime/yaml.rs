//! The single-document block collection production of Bun.YAML.parse. Scan borrowed
//! lines of any string width and materialize JS values directly. Single-line flow
//! collections, quoted escapes, block scalars (`|`/`>`) and anchors/aliases of whole nodes
//! are covered here; a token requiring the full YAML grammar (tags, merge keys, multi-line
//! flow, etc.) leaves the document to the grammar in TS. Nothing built here escapes until
//! the entire input matches.

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, MethodDef, NativeSig, PyResult, Rt};

use super::native_entry::{V1, V2, positional, value_entry, value_sig};
use super::ops_helpers::string_to_number;
use super::units::Unit;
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

/// End of a token, never a code point of the scanned input.
const EOF: u32 = u32::MAX;

fn at<U: Unit>(text: &[U], index: usize) -> u32 { text.get(index).map_or(EOF, |u| u.cp()) }

fn is(unit: &impl Unit, c: u8) -> bool { unit.cp() == u32::from(c) }

fn trim_start<U: Unit>(mut text: &[U]) -> &[U] {
    while let [first, rest @ ..] = text && is(first, b' ') { text = rest; }
    text
}

fn trim_end<U: Unit>(mut text: &[U]) -> &[U] {
    while let [rest @ .., last] = text && is(last, b' ') { text = rest; }
    text
}

fn skip_spaces<U: Unit>(text: &[U], pos: &mut usize) {
    while at(text, *pos) == u32::from(b' ') { *pos += 1; }
}

fn flow_indicator(c: u32) -> bool { matches!(c, 0x2c | 0x5b | 0x5d | 0x7b | 0x7d) }

/// A block separator is a colon followed by separation or end-of-line, not the colon in a URL.
fn separator<U: Unit>(text: &[U]) -> Option<usize> {
    (0..text.len()).find(|&i| is(&text[i], b':') && matches!(at(text, i + 1), EOF | 0x20))
}

fn sequence<U: Unit>(text: &[U]) -> bool { at(text, 0) == u32::from(b'-') && matches!(at(text, 1), EOF | 0x20) }

/// A plain scalar may start here in either context (`-` and `?` need a following check).
fn plain_start(c: u32) -> bool {
    matches!(c, 0x30..=0x39 | 0x41..=0x5a | 0x61..=0x7a | 0xa0..)
        || matches!(u8::try_from(c), Ok(b'_' | b'.' | b'+' | b'-' | b'~' | b'/' | b'$' | b'(' | b')' | b'=' | b';' | b'^' | b'\\' | b'<'))
}

/// The escaped code point of a simple double-quoted escape.
fn simple_escape(c: u32) -> Option<u32> {
    Some(match u8::try_from(c).ok()? {
        b'0' => 0, b'a' => 7, b'b' => 8, b't' => 9, b'n' => 10, b'v' => 11, b'f' => 12, b'r' => 13,
        b'e' => 0x1b, b' ' => 0x20, b'"' => 0x22, b'/' => 0x2f, b'\\' => 0x5c,
        b'N' => 0x85, b'_' => 0xa0, b'L' => 0x2028, b'P' => 0x2029,
        _ => return None,
    })
}

fn has_disallowed<U: Unit>(raw: &[U]) -> bool {
    raw.iter().any(|u| matches!(u.cp(), 0..=31 | 127..=159 | 0xd800..=0xdfff | 0xfeff | 0xfffe | 0xffff))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Chomp { Clip, Strip, Keep }

#[derive(Clone, Copy)]
struct BlockHeader {
    folding: bool,
    chomp: Chomp,
    explicit_indent: Option<usize>,
}

/// Parses a block scalar indicator (`|`, `>`, optional `-`/`+` chomp and `1..=9` indent
/// in either order). Any other trailing text declines to the full YAML grammar.
fn block_scalar_header<U: Unit>(token: &[U]) -> Option<BlockHeader> {
    let folding = match u8::try_from(at(token, 0)).ok()? {
        b'|' => false,
        b'>' => true,
        _ => return None,
    };
    let mut chomp = None;
    let mut explicit_indent = None;
    for unit in &token[1..] {
        match u8::try_from(unit.cp()).ok()? {
            b'-' if chomp.is_none() => chomp = Some(Chomp::Strip),
            b'+' if chomp.is_none() => chomp = Some(Chomp::Keep),
            c @ b'1'..=b'9' if explicit_indent.is_none() => explicit_indent = Some(usize::from(c - b'0')),
            _ => return None,
        }
    }
    Some(BlockHeader { folding, chomp: chomp.unwrap_or(Chomp::Clip), explicit_indent })
}

struct Lines<'a, U> {
    rest: &'a [U],
    line: &'a [U],
    indent: usize,
    /// Anchor names, parallel to the rooted `anchors` list of their nodes.
    names: Vec<&'a [U]>,
    anchors: Gc<List>,
}

impl<'a, U: Unit> Lines<'a, U> {
    /// Keep one significant line of lookahead. Empty `line` means EOF. Tabs, controls,
    /// noncharacters, BOMs and surrogates (lone halves) require the full scanner (including
    /// its error attribution).
    fn advance(&mut self) -> bool {
        while !self.rest.is_empty() {
            let (raw, rest) = self.rest.split_at(self.rest.iter().position(|u| is(u, b'\n')).unwrap_or(self.rest.len()));
            self.rest = rest.get(1..).unwrap_or(rest);
            let raw = match raw { [body @ .., last] if is(last, b'\r') => body, _ => raw };
            if has_disallowed(raw) { return false; }
            let line = trim_start(raw);
            self.indent = raw.len() - line.len();
            if at(line, 0) == u32::from(b'#') { continue; }
            // If this splits a quoted scalar, the scalar sees an unclosed token and declines.
            let end = line.windows(2).position(|w| is(&w[0], b' ') && is(&w[1], b'#')).unwrap_or(line.len());
            self.line = trim_end(&line[..end]);
            if self.line.is_empty() { continue; }
            let marker = |c: u8| self.line.len() >= 3 && self.line[..3].iter().all(|u| is(u, c));
            if self.indent == 0 && (marker(b'-') || marker(b'.')) { return false; }
            return true;
        }
        self.line = &[];
        true
    }

    fn anchor(&mut self, rt: &mut Rt, name: &'a [U], value: Value) -> PyResult<()> {
        list::append(rt, self.anchors, value)?;
        self.names.push(name);
        Ok(())
    }

    /// The node of the latest anchor `name`; None when it is undefined (or still open).
    fn alias(&self, name: &[U]) -> Option<Value> {
        let index = self.names.iter().rposition(|n| n.len() == name.len() && n.iter().zip(name).all(|(a, b)| a.cp() == b.cp()))?;
        list::item_at(self.anchors, index)
    }

    /// A resolved plain scalar; keys are its string form. Undefined declines.
    fn plain(rt: &mut Rt, text: &[U], key: bool) -> PyResult<Value> {
        // Only these first characters can spell a null, boolean or number.
        if matches!(u8::try_from(at(text, 0)), Ok(b'~' | b'n' | b'N' | b't' | b'T' | b'f' | b'F' | b'0'..=b'9' | b'.' | b'+' | b'-'))
            && let Some(bytes) = U::narrow(text)
            && let Some(value) = resolve(&bytes, None)
        {
            return if key { js_to_string(rt, value) } else { Ok(value) };
        }
        // A merge key merges in Bun. Do not use ordinary assignment for it.
        if key && text.len() == 2 && text.iter().all(|u| is(u, b'<')) { return Ok(Value::UNDEFINED); }
        U::text(rt, text, key)
    }

    /// The quoted scalar opening at `token[start]` and the index after its closing quote.
    /// None declines: it continues on another line, or has an escape the grammar rejects.
    fn quoted(rt: &mut Rt, token: &[U], start: usize, key: bool) -> PyResult<Option<(Value, usize)>> {
        let quote = token[start].cp();
        let mut i = start + 1;
        let mut segment = i;
        let mut built: Option<Vec<u32>> = None;
        loop {
            let c = at(token, i);
            if c == EOF { return Ok(None); }
            if c == quote {
                if quote == u32::from(b'\'') && at(token, i + 1) == quote {
                    built.get_or_insert_default().extend(token[segment..=i].iter().map(|u| u.cp()));
                    i += 2;
                    segment = i;
                    continue;
                }
                break;
            }
            i += 1;
            if quote != u32::from(b'"') || c != u32::from(b'\\') { continue; }
            let points = built.get_or_insert_default();
            points.extend(token[segment..i - 1].iter().map(|u| u.cp()));
            let escape = at(token, i);
            if let Some(point) = simple_escape(escape) {
                points.push(point);
                i += 1;
            } else {
                let digits = match u8::try_from(escape) { Ok(b'x') => 2, Ok(b'u') => 4, Ok(b'U') => 8, _ => return Ok(None) };
                let Some(hex) = token.get(i + 1..i + 1 + digits) else { return Ok(None) };
                let mut point = 0u32;
                for unit in hex {
                    let Some(digit) = char::from_u32(unit.cp()).and_then(|c| c.to_digit(16)) else { return Ok(None) };
                    point = (point << 4) | digit;
                }
                // Surrogate escapes pair up in the grammar; out-of-range ones are not code points.
                if matches!(point, 0xd800..=0xdfff | 0x11_0000..) { return Ok(None); }
                points.push(point);
                i += 1 + digits;
            }
            segment = i;
        }
        let value = match built {
            None => {
                let body = &token[start + 1..i];
                // A quoted merge key still merges in Bun. Do not use ordinary assignment for it.
                if key && body.len() == 2 && body.iter().all(|u| is(u, b'<')) { return Ok(None); }
                U::text(rt, body, key)?
            }
            Some(mut points) => {
                points.extend(token[segment..i].iter().map(|u| u.cp()));
                if key && points == [0x3c, 0x3c] { return Ok(None); }
                u32::text(rt, &points, key)?
            }
        };
        Ok(Some((value, i + 1)))
    }

    /// A single-line flow collection opening at `token[*pos]`, leaving `*pos` after it.
    /// Undefined declines: empty or implicit-pair entries, trailing commas, properties.
    fn flow(&mut self, rt: &mut Rt, token: &'a [U], pos: &mut usize, depth: usize) -> PyResult<Value> {
        if depth >= 64 { return Ok(Value::UNDEFINED); }
        let map = at(token, *pos) == u32::from(b'{');
        let close = u32::from(if map { b'}' } else { b']' });
        *pos += 1;
        abi::rooted(rt, 3, |rt, roots| {
            let result = if map { dict::new(rt)? } else { list::with_capacity(rt, 0)?.value(rt) };
            roots.set(0, result);
            skip_spaces(token, pos);
            if at(token, *pos) == close {
                *pos += 1;
                return Ok(result);
            }
            loop {
                if map {
                    let key = self.flow_node(rt, token, pos, true, depth)?;
                    if key.is_undefined() { return Ok(key); }
                    roots.set(1, key);
                    skip_spaces(token, pos);
                    if at(token, *pos) != u32::from(b':') { return Ok(Value::UNDEFINED); }
                    *pos += 1;
                    skip_spaces(token, pos);
                    let value = self.flow_node(rt, token, pos, false, depth)?;
                    if value.is_undefined() { return Ok(value); }
                    roots.set(2, value);
                    dict::setitem(rt, Gc::<Dict>::exact(result).unwrap(), roots[1], value)?;
                } else {
                    let value = self.flow_node(rt, token, pos, false, depth)?;
                    if value.is_undefined() { return Ok(value); }
                    roots.set(2, value);
                    skip_spaces(token, pos);
                    if at(token, *pos) == u32::from(b':') { return Ok(Value::UNDEFINED); }
                    list::append(rt, Gc::<List>::exact(result).unwrap(), value)?;
                }
                skip_spaces(token, pos);
                let c = at(token, *pos);
                *pos += 1;
                if c == close { return Ok(result); }
                if c != u32::from(b',') { return Ok(Value::UNDEFINED); }
                skip_spaces(token, pos);
                if at(token, *pos) == close { return Ok(Value::UNDEFINED); }
            }
        })
    }

    fn flow_node(&mut self, rt: &mut Rt, token: &'a [U], pos: &mut usize, key: bool, depth: usize) -> PyResult<Value> {
        let c = at(token, *pos);
        if c == u32::from(b'[') || c == u32::from(b'{') {
            return if key { Ok(Value::UNDEFINED) } else { self.flow(rt, token, pos, depth + 1) };
        }
        if c == u32::from(b'"') || c == u32::from(b'\'') {
            let Some((value, end)) = Self::quoted(rt, token, *pos, key)? else { return Ok(Value::UNDEFINED) };
            *pos = end;
            return Ok(value);
        }
        let next = at(token, *pos + 1);
        if !plain_start(c) || (c == u32::from(b'-') && (matches!(next, EOF | 0x20) || flow_indicator(next))) {
            return Ok(Value::UNDEFINED);
        }
        let start = *pos;
        let mut end = start;
        while *pos < token.len() {
            let c = token[*pos].cp();
            if flow_indicator(c) { break; }
            if c == u32::from(b':') && { let n = at(token, *pos + 1); matches!(n, EOF | 0x20) || flow_indicator(n) } { break; }
            *pos += 1;
            if c != u32::from(b' ') { end = *pos; }
        }
        Self::plain(rt, &token[start..end], key)
    }

    /// Undefined marks a scalar requiring the full grammar; null is a real YAML value.
    fn scalar(&mut self, rt: &mut Rt, token: &'a [U], key: bool) -> PyResult<Value> {
        let c = at(token, 0);
        if c == u32::from(b'\'') || c == u32::from(b'"') {
            return Ok(match Self::quoted(rt, token, 0, key)? {
                Some((value, end)) if end == token.len() => value,
                _ => Value::UNDEFINED,
            });
        }
        if !key && (c == u32::from(b'[') || c == u32::from(b'{')) {
            let mut pos = 0;
            let value = self.flow(rt, token, &mut pos, 0)?;
            return Ok(if pos == token.len() { value } else { Value::UNDEFINED });
        }
        if !key && c == u32::from(b'*') {
            let name = &token[1..];
            if name.is_empty() || name.iter().any(|u| u.cp() == 0x20 || flow_indicator(u.cp())) { return Ok(Value::UNDEFINED); }
            return Ok(self.alias(name).unwrap_or(Value::UNDEFINED));
        }
        if plain_start(c) && !sequence(token) && (key || separator(token).is_none()) {
            return Self::plain(rt, token, key);
        }
        Ok(Value::UNDEFINED)
    }

    /// Scans a literal (`|`) or folded (`>`) block scalar from `self.rest` and advances
    /// lookahead to the next significant line after it. Undefined declines to the full grammar.
    fn block_scalar(&mut self, rt: &mut Rt, parent_indent: usize, header: BlockHeader) -> PyResult<Value> {
        let mut detected_indent = header.explicit_indent.is_some();
        let mut text_indent = match header.explicit_indent {
            Some(explicit) => parent_indent + explicit,
            None => parent_indent + 1,
        };
        let mut did_read_content = false;
        let mut empty_lines = 0usize;
        let mut at_more_indented = false;
        let mut out: Vec<U> = Vec::new();
        let nl = U::ascii(b'\n');
        let sp = U::ascii(b' ');

        while !self.rest.is_empty() {
            let line_start = self.rest;
            let (raw, rest) = self.rest.split_at(
                self.rest.iter().position(|u| is(u, b'\n')).unwrap_or(self.rest.len()),
            );
            let next_rest = rest.get(1..).unwrap_or(rest);
            let raw = match raw { [body @ .., last] if is(last, b'\r') => body, _ => raw };

            let mut line_spaces = 0;
            while (!detected_indent || line_spaces < text_indent)
                && line_spaces < raw.len()
                && is(&raw[line_spaces], b' ')
            {
                line_spaces += 1;
            }

            if line_spaces == raw.len() {
                if rest.is_empty() && !raw.is_empty() && header.chomp == Chomp::Keep {
                    return Ok(Value::UNDEFINED);
                }
                if !detected_indent && line_spaces > text_indent {
                    text_indent = line_spaces;
                }
                empty_lines += 1;
                self.rest = next_rest;
                continue;
            }

            if line_spaces == 0 && raw.len() >= 3
                && (raw[..3].iter().all(|u| is(u, b'-')) || raw[..3].iter().all(|u| is(u, b'.')))
            {
                return Ok(Value::UNDEFINED);
            }

            if !detected_indent {
                if line_spaces <= parent_indent {
                    self.rest = line_start;
                    break;
                }
                if line_spaces < text_indent {
                    return Ok(Value::UNDEFINED);
                }
                text_indent = line_spaces;
                detected_indent = true;
            } else if line_spaces < text_indent {
                self.rest = line_start;
                break;
            }

            if has_disallowed(raw) {
                return Ok(Value::UNDEFINED);
            }
            self.rest = next_rest;
            let content = &raw[text_indent..];

            if header.folding {
                if at(content, 0) == u32::from(b' ') {
                    at_more_indented = true;
                    let breaks = if did_read_content { 1 + empty_lines } else { empty_lines };
                    out.resize(out.len() + breaks, nl);
                } else if at_more_indented {
                    at_more_indented = false;
                    out.resize(out.len() + empty_lines + 1, nl);
                } else if empty_lines == 0 {
                    if did_read_content {
                        out.push(sp);
                    }
                } else {
                    out.resize(out.len() + empty_lines, nl);
                }
            } else {
                let breaks = if did_read_content { 1 + empty_lines } else { empty_lines };
                out.resize(out.len() + breaks, nl);
            }
            out.extend_from_slice(content);
            did_read_content = true;
            empty_lines = 0;
        }

        match header.chomp {
            Chomp::Keep => {
                let breaks = if did_read_content { 1 + empty_lines } else { empty_lines };
                out.resize(out.len() + breaks, nl);
            }
            Chomp::Clip => {
                if did_read_content {
                    out.push(nl);
                }
            }
            Chomp::Strip => {}
        }

        if !self.advance() {
            return Ok(Value::UNDEFINED);
        }
        U::text(rt, &out, false)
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
                let line = self.line;
                let mut token = if array && sequence(line) {
                    trim_start(&line[1..])
                } else if !array && !sequence(line) {
                    let Some(colon) = separator(line) else { return Ok(Value::UNDEFINED); };
                    let key = self.scalar(rt, trim_end(&line[..colon]), true)?;
                    if key.is_undefined() { return Ok(key); }
                    roots.set(1, key);
                    trim_start(&line[colon + 1..])
                } else { return Ok(Value::UNDEFINED); };
                // `- key: value` and `- - item` open a compact collection at the entry's column.
                if array && (sequence(token) || separator(token).is_some() && !matches!(u8::try_from(at(token, 0)), Ok(b'"' | b'\'' | b'[' | b'{' | b'&' | b'*' | b'!'))) {
                    self.indent += (token.as_ptr() as usize - line.as_ptr() as usize) / size_of::<U>();
                    self.line = token;
                    let value = self.block(rt, depth + 1)?;
                    if value.is_undefined() { return Ok(value); }
                    roots.set(2, value);
                    list::append(rt, Gc::<List>::exact(result).unwrap(), value)?;
                    if self.line.is_empty() || self.indent < indent { return Ok(result); }
                    if self.indent != indent { return Ok(Value::UNDEFINED); }
                    continue;
                }
                // An anchor names the node that follows it: the rest of the line, or a nested block.
                let mut anchor: Option<&'a [U]> = None;
                if at(token, 0) == u32::from(b'&') {
                    let end = token.iter().position(|u| u.cp() == 0x20).unwrap_or(token.len());
                    let name = &token[1..end];
                    if name.is_empty() || name.iter().any(|u| flow_indicator(u.cp())) { return Ok(Value::UNDEFINED); }
                    anchor = Some(name);
                    token = trim_start(&token[end..]);
                    if at(token, 0) == u32::from(b'*') { return Ok(Value::UNDEFINED); }
                }
                let value = if let Some(header) = block_scalar_header(token) {
                    self.block_scalar(rt, indent, header)?
                } else {
                    if !self.advance() { return Ok(Value::UNDEFINED); }
                    if !self.line.is_empty() && self.indent > indent {
                        // Plain and quoted multiline folding, and compact collections, belong to the grammar.
                        if !token.is_empty() { return Ok(Value::UNDEFINED); }
                        self.block(rt, depth + 1)?
                    } else if token.is_empty() {
                        // An anchored empty node is left to the grammar.
                        if anchor.is_some() { return Ok(Value::UNDEFINED); }
                        Value::NONE
                    } else { self.scalar(rt, token, false)? }
                };
                if value.is_undefined() { return Ok(value); }
                roots.set(2, value);
                if let Some(name) = anchor { self.anchor(rt, name, value)?; }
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

fn parse_units<U: Unit>(rt: &mut Rt, text: &[U]) -> PyResult<Value> {
    abi::rooted(rt, 1, |rt, root| {
        let anchors = list::with_capacity(rt, 0)?;
        root.set(0, anchors.value(rt));
        let mut lines = Lines { rest: text, line: &[], indent: 0, names: Vec::new(), anchors };
        if !lines.advance() || lines.line.is_empty() { return Ok(Value::UNDEFINED); }
        let result = lines.block(rt, 0)?;
        Ok(if lines.line.is_empty() { result } else { Value::UNDEFINED })
    })
}

fn parse_blocks(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(text) = Gc::<Str>::exact(args[0]) else { return Ok(Value::UNDEFINED); };
    // The argument keeps the borrowed source alive; strings never move.
    if let Some(units) = string::narrow_units(&text) { return parse_units(rt, units); }
    if let Some(units) = string::ucs2_units(&text) { return parse_units(rt, units); }
    match string::ucs4_units(&text) { Some(units) => parse_units(rt, units), None => Ok(Value::UNDEFINED) }
}
