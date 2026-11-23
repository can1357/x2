//! `JSON.parse` and `JSON.stringify`.

use std::fmt::Write as _;

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt};

use super::collections::{is_map, is_set};
use super::ops_helpers::{get_prop, lookup_array_index, number_to_text, set_index, to_text};
use super::{
    add_natives, arg, int_value, is_callable, js_to_number, js_to_string, name, new_str,
    number_value, own_keys, syntax_error, type_error, utf16_units,
};

static JSON_FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("parse", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: parse }),
    MethodDef::method("stringify", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: stringify }),
];

/// The `JSON` namespace dict.
pub fn install(rt: &mut Rt) -> PyResult<Value> {
    let json = dict::new(rt)?;
    add_natives(rt, Gc::<Dict>::exact(json).expect("fresh dict"), JSON_FUNCTIONS)?;
    Ok(json)
}

// ---------------------------------------------------------------------------------------
// stringify.
// ---------------------------------------------------------------------------------------

/// Serialization state.
struct Writer {
    /// The containers being serialized (cycle detection).
    stack: Vec<Value>,
    /// The indent unit (`""` for compact output).
    gap: String,
    /// The replacer function, or `undefined`.
    replacer: Value,
    /// The allow-list of keys from an array replacer, if any.
    allow: Option<Gc<List>>,
}

/// Appends `text` as a JSON string literal.
fn quote_into(out: &mut String, units: &[u16]) {
    out.push('"');
    let mut index = 0;
    while index < units.len() {
        let unit = units[index];
        match unit {
            0x22 => out.push_str("\\\""),
            0x5C => out.push_str("\\\\"),
            0x08 => out.push_str("\\b"),
            0x0C => out.push_str("\\f"),
            0x0A => out.push_str("\\n"),
            0x0D => out.push_str("\\r"),
            0x09 => out.push_str("\\t"),
            u if u < 0x20 => {
                let _ = write!(out, "\\u{u:04x}");
            }
            0xD800..=0xDBFF if units.get(index + 1).is_some_and(|l| (0xDC00..0xE000).contains(l)) => {
                let cp = 0x1_0000 + ((u32::from(unit) - 0xD800) << 10) + (u32::from(units[index + 1]) - 0xDC00);
                out.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
                index += 1;
            }
            0xD800..=0xDFFF => {
                let _ = write!(out, "\\u{unit:04x}");
            }
            u => out.push(char::from_u32(u32::from(u)).unwrap_or('\u{fffd}')),
        }
        index += 1;
    }
    out.push('"');
}

impl Writer {
    /// Serializes `value` found under `key` of `holder`; `false` when it is omitted.
    fn value(&mut self, rt: &mut Rt, out: &mut String, holder: Value, key: Value, value: Value, indent: &str) -> PyResult<bool> {
        let mut value = value;
        if super::bigint::integer(value).is_some() || !super::ops_helpers::is_primitive(value) {
            let to_json = name(rt, "toJSON")?;
            let method = get_prop(rt, value, to_json)?;
            if is_callable(rt, method) {
                value = super::call_this(rt, method, value, &[key])?;
            }
        }
        if !self.replacer.is_undefined() {
            value = super::call_this(rt, self.replacer, holder, &[key, value])?;
        }
        if value.is_undefined()
            || super::symbols::is_symbol(rt, value)
            || (is_callable(rt, value) && Gc::<Dict>::downcast(value).is_none())
        {
            return Ok(false);
        }
        if super::bigint::integer(value).is_some() {
            return Err(type_error(rt, "Do not know how to serialize a BigInt"));
        }
        if value.is_none() {
            out.push_str("null");
            return Ok(true);
        }
        if value.is_bool() {
            out.push_str(if value.as_bool() { "true" } else { "false" });
            return Ok(true);
        }
        if value.is_int() {
            let _ = write!(out, "{}", value.as_int());
            return Ok(true);
        }
        if value.is_float() || value.is_bigint() {
            let f = js_to_number(rt, value)?;
            out.push_str(&if f.is_finite() { number_to_text(f) } else { "null".into() });
            return Ok(true);
        }
        if let Some(text) = Gc::<Str>::exact(value) {
            quote_into(out, &utf16_units(text));
            return Ok(true);
        }
        if self.stack.contains(&value) {
            return Err(type_error(rt, "Converting circular structure to JSON"));
        }
        self.stack.push(value);
        let inner = format!("{indent}{}", self.gap);
        let result = abi::rooted(rt, 1, |rt, roots| {
            // This may be a replacer's fresh result or a property removed by a child callback.
            roots.set(0, value);
            if Gc::<List>::downcast(value).is_some() || Gc::<Tuple>::downcast(value).is_some() {
                self.array(rt, out, value, &inner, indent)
            } else if is_map(rt, value) || is_set(rt, value) {
                out.push_str("{}");
                Ok(())
            } else {
                self.object(rt, out, value, &inner, indent)
            }
        });
        self.stack.pop();
        result.map(|()| true)
    }

    /// Serializes an array (or tuple).
    fn array(&mut self, rt: &mut Rt, out: &mut String, value: Value, inner: &str, indent: &str) -> PyResult<()> {
        let items = Gc::<List>::downcast(value);
        let tuple = Gc::<Tuple>::downcast(value);
        let len = items.map_or_else(|| tuple::len(tuple.expect("caller checked tuple")), list::len);
        out.push('[');
        for index in 0..len {
            if index > 0 {
                out.push(',');
            }
            if !self.gap.is_empty() {
                out.push('\n');
                out.push_str(inner);
            }
            let key = new_str(rt, &index.to_string())?;
            // Length is fixed, but an earlier replacer or toJSON can alter the next property.
            let item = match items {
                Some(list) => lookup_array_index(rt, list, index)?.unwrap_or(Value::UNDEFINED),
                None => tuple::item(tuple.expect("caller checked tuple"), index),
            };
            if !self.value(rt, out, value, key, item, inner)? {
                out.push_str("null");
            }
        }
        if len > 0 && !self.gap.is_empty() {
            out.push('\n');
            out.push_str(indent);
        }
        out.push(']');
        Ok(())
    }

    /// Serializes an object's own enumerable properties.
    fn object(&mut self, rt: &mut Rt, out: &mut String, value: Value, inner: &str, indent: &str) -> PyResult<()> {
        let keys = match self.allow {
            Some(allow) => allow,
            None => own_keys(rt, value)?,
        };
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, keys.value(rt));
            self.object_keys(rt, out, value, inner, indent, keys)
        })
    }

    fn object_keys(&mut self, rt: &mut Rt, out: &mut String, value: Value, inner: &str, indent: &str, keys: Gc<List>) -> PyResult<()> {
        out.push('{');
        let mut wrote = false;
        for index in 0..list::len(keys) {
            let key = list::item_at(keys, index).unwrap_or(Value::UNDEFINED);
            let item = get_prop(rt, value, key)?;
            let mut piece = String::new();
            if !self.gap.is_empty() {
                piece.push('\n');
                piece.push_str(inner);
            }
            let key_text = js_to_string(rt, key)?;
            quote_into(&mut piece, &utf16_units(Gc::<Str>::exact(key_text).expect("ToString returns a string")));
            piece.push(':');
            if !self.gap.is_empty() {
                piece.push(' ');
            }
            if self.value(rt, &mut piece, value, key, item, inner)? {
                if wrote {
                    out.push(',');
                }
                out.push_str(&piece);
                wrote = true;
            }
        }
        if wrote && !self.gap.is_empty() {
            out.push('\n');
            out.push_str(indent);
        }
        out.push('}');
        Ok(())
    }
}

/// Keeps the first occurrence of each replacer key, in input order.
fn replacer_keys(rt: &mut Rt, items: Gc<List>) -> PyResult<Gc<List>> {
    let count = list::len(items);
    abi::rooted(rt, 2, |rt, roots| {
        let allow = list::with_capacity(rt, count)?;
        roots.set(0, allow.value(rt));
        let seen = dict::with_capacity(rt, count)?;
        roots.set(1, seen.value(rt));
        for index in 0..count {
            let Some(value) = lookup_array_index(rt, items, index)? else { continue };
            if value.is_str() || value.is_int() || value.is_bigint() || value.is_float() {
                let key = js_to_string(rt, value)?;
                let first = int_value(index as i64);
                if dict::setdefault(rt, seen, key, first)? == first {
                    list::append(rt, allow, key)?;
                }
            }
        }
        Ok(allow)
    })
}

/// `JSON.stringify(value, replacer?, space?)`.
fn stringify(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    abi::rooted(rt, 2, |rt, roots| {
        let replacer_arg = arg(args, 1);
        let (replacer, allow) = if is_callable(rt, replacer_arg) && Gc::<Dict>::downcast(replacer_arg).is_none() {
            (replacer_arg, None)
        } else if let Some(items) = Gc::<List>::downcast(replacer_arg) {
            let allow = replacer_keys(rt, items)?;
            roots.set(1, allow.value(rt));
            (Value::UNDEFINED, Some(allow))
        } else {
            (Value::UNDEFINED, None)
        };
        let space = arg(args, 2);
        let gap = if space.is_int() || space.is_float() {
            let n = js_to_number(rt, space)?.clamp(0.0, 10.0);
            " ".repeat(n as usize)
        } else if space.is_str() {
            to_text(rt, space)?.chars().take(10).collect()
        } else {
            String::new()
        };
        let mut writer = Writer { stack: Vec::new(), gap, replacer, allow };
        let holder = dict::new(rt)?;
        roots.set(0, holder);
        let empty = new_str(rt, "")?;
        let value = arg(args, 0);
        dict::setitem(rt, Gc::<Dict>::exact(holder).expect("fresh dict"), empty, value)?;
        let mut out = String::new();
        if writer.value(rt, &mut out, holder, empty, value, "")? {
            return new_str(rt, &out);
        }
        Ok(Value::UNDEFINED)
    })
}

// ---------------------------------------------------------------------------------------
// parse.
// ---------------------------------------------------------------------------------------

/// A recursive-descent JSON parser over code points.
struct Parser {
    /// The text.
    chars: Vec<char>,
    /// The cursor.
    at: usize,
}

impl Parser {
    /// Skips JSON whitespace.
    fn skip_space(&mut self) {
        while self.at < self.chars.len() && matches!(self.chars[self.at], ' ' | '\t' | '\n' | '\r') {
            self.at += 1;
        }
    }

    /// A `SyntaxError` at the cursor.
    fn error(&self, rt: &mut Rt) -> objects::Raised {
        match self.chars.get(self.at) {
            Some(c) => syntax_error(rt, format_args!("Unexpected token '{c}', in JSON at position {}", self.at)),
            None => syntax_error(rt, "Unexpected end of JSON input"),
        }
    }

    /// Consumes `literal` or fails.
    fn expect(&mut self, rt: &mut Rt, literal: &str) -> PyResult<()> {
        for c in literal.chars() {
            if self.chars.get(self.at) != Some(&c) {
                return Err(self.error(rt));
            }
            self.at += 1;
        }
        Ok(())
    }

    /// Parses one value.
    fn value(&mut self, rt: &mut Rt, depth: usize) -> PyResult<Value> {
        if depth > 512 {
            return Err(syntax_error(rt, "JSON nesting too deep"));
        }
        self.skip_space();
        match self.chars.get(self.at) {
            Some('{') => self.object(rt, depth),
            Some('[') => self.array(rt, depth),
            Some('"') => self.string(rt),
            Some('t') => self.expect(rt, "true").map(|()| Value::TRUE),
            Some('f') => self.expect(rt, "false").map(|()| Value::FALSE),
            Some('n') => self.expect(rt, "null").map(|()| Value::NONE),
            Some(c) if *c == '-' || c.is_ascii_digit() => self.number(rt),
            _ => Err(self.error(rt)),
        }
    }

    /// Parses a number.
    fn number(&mut self, rt: &mut Rt) -> PyResult<Value> {
        let start = self.at;
        let digits = |p: &mut Self| {
            let begin = p.at;
            while p.at < p.chars.len() && p.chars[p.at].is_ascii_digit() {
                p.at += 1;
            }
            p.at - begin
        };
        if self.chars.get(self.at) == Some(&'-') {
            self.at += 1;
        }
        let int_start = self.at;
        let int_digits = digits(self);
        if int_digits == 0 || (int_digits > 1 && self.chars[int_start] == '0') {
            return Err(self.error(rt));
        }
        let mut integral = true;
        if self.chars.get(self.at) == Some(&'.') {
            self.at += 1;
            integral = false;
            if digits(self) == 0 {
                return Err(self.error(rt));
            }
        }
        if matches!(self.chars.get(self.at), Some('e' | 'E')) {
            self.at += 1;
            integral = false;
            if matches!(self.chars.get(self.at), Some('+' | '-')) {
                self.at += 1;
            }
            if digits(self) == 0 {
                return Err(self.error(rt));
            }
        }
        let text: String = self.chars[start..self.at].iter().collect();
        let f = text.parse::<f64>().unwrap_or(f64::NAN);
        Ok(if integral { number_value(f) } else { Value::from_f64(f) })
    }

    /// Parses four hex digits.
    fn hex4(&mut self, rt: &mut Rt) -> PyResult<u32> {
        let mut value = 0;
        for _ in 0..4 {
            let Some(d) = self.chars.get(self.at).and_then(|c| c.to_digit(16)) else {
                return Err(self.error(rt));
            };
            value = value * 16 + d;
            self.at += 1;
        }
        Ok(value)
    }

    /// Parses a string literal.
    fn string(&mut self, rt: &mut Rt) -> PyResult<Value> {
        self.at += 1;
        let mut points: Vec<u32> = Vec::new();
        loop {
            let Some(&c) = self.chars.get(self.at) else {
                return Err(syntax_error(rt, "Unterminated string in JSON"));
            };
            self.at += 1;
            match c {
                '"' => break,
                '\\' => {
                    let Some(&escape) = self.chars.get(self.at) else { return Err(self.error(rt)) };
                    self.at += 1;
                    let point = match escape {
                        '"' => 0x22,
                        '\\' => 0x5C,
                        '/' => 0x2F,
                        'b' => 0x08,
                        'f' => 0x0C,
                        'n' => 0x0A,
                        'r' => 0x0D,
                        't' => 0x09,
                        'u' => {
                            let unit = self.hex4(rt)?;
                            if (0xD800..0xDC00).contains(&unit)
                                && self.chars.get(self.at) == Some(&'\\')
                                && self.chars.get(self.at + 1) == Some(&'u')
                            {
                                let save = self.at;
                                self.at += 2;
                                let low = self.hex4(rt)?;
                                if (0xDC00..0xE000).contains(&low) {
                                    0x1_0000 + ((unit - 0xD800) << 10) + (low - 0xDC00)
                                } else {
                                    self.at = save;
                                    unit
                                }
                            } else {
                                unit
                            }
                        }
                        _ => {
                            self.at -= 1;
                            return Err(self.error(rt));
                        }
                    };
                    points.push(point);
                }
                c if u32::from(c) < 0x20 => {
                    self.at -= 1;
                    return Err(self.error(rt));
                }
                c => points.push(u32::from(c)),
            }
        }
        objects::string::from_code_points(rt, &points)
    }

    /// Parses an array.
    fn array(&mut self, rt: &mut Rt, depth: usize) -> PyResult<Value> {
        self.at += 1;
        let out = list::with_capacity(rt, 0)?;
        self.skip_space();
        if self.chars.get(self.at) == Some(&']') {
            self.at += 1;
            return Ok(out.value(rt));
        }
        loop {
            let item = self.value(rt, depth + 1)?;
            list::append(rt, out, item)?;
            self.skip_space();
            match self.chars.get(self.at) {
                Some(',') => self.at += 1,
                Some(']') => {
                    self.at += 1;
                    return Ok(out.value(rt));
                }
                _ => return Err(self.error(rt)),
            }
        }
    }

    /// Parses an object.
    fn object(&mut self, rt: &mut Rt, depth: usize) -> PyResult<Value> {
        self.at += 1;
        let out = dict::new(rt)?;
        let target = Gc::<Dict>::exact(out).expect("fresh dict");
        self.skip_space();
        if self.chars.get(self.at) == Some(&'}') {
            self.at += 1;
            return Ok(out);
        }
        loop {
            self.skip_space();
            if self.chars.get(self.at) != Some(&'"') {
                return Err(self.error(rt));
            }
            let key = self.string(rt)?;
            self.skip_space();
            self.expect(rt, ":")?;
            let item = self.value(rt, depth + 1)?;
            dict::setitem(rt, target, key, item)?;
            self.skip_space();
            match self.chars.get(self.at) {
                Some(',') => self.at += 1,
                Some('}') => {
                    self.at += 1;
                    return Ok(out);
                }
                _ => return Err(self.error(rt)),
            }
        }
    }
}

/// Applies a `reviver` bottom-up (`InternalizeJSONProperty`).
fn revive(rt: &mut Rt, reviver: Value, holder: Value, key: Value) -> PyResult<Value> {
    let value = super::ops_helpers::get_elem(rt, holder, key)?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, value);
        roots.set(1, holder);
        revive_value(rt, reviver, holder, key, value)
    })
}

fn revive_value(rt: &mut Rt, reviver: Value, holder: Value, key: Value, value: Value) -> PyResult<Value> {
    if let Some(items) = Gc::<List>::exact(value) {
        for index in 0..list::len(items) {
            let at = int_value(i64::try_from(index).unwrap_or(0));
            let revived = revive(rt, reviver, value, at)?;
            if revived.is_undefined() {
                list::delete_js_index(rt, items, index)?;
            } else {
                set_index(rt, items, index, revived)?;
            }
        }
    } else if let Some(storage) = Gc::<Dict>::downcast(value) {
        let keys = own_keys(rt, value)?;
        abi::rooted(rt, 1, |rt, roots| -> PyResult<()> {
            roots.set(0, keys.value(rt));
            for index in 0..list::len(keys) {
                let child = list::item_at(keys, index).unwrap_or(Value::UNDEFINED);
                let revived = revive(rt, reviver, value, child)?;
                if revived.is_undefined() {
                    if dict::contains(rt, storage, child)? {
                        dict::delitem(rt, storage, child)?;
                    }
                } else {
                    dict::setitem(rt, storage, child, revived)?;
                }
            }
            Ok(())
        })?;
    }
    let key = js_to_string(rt, key)?;
    super::call_this(rt, reviver, holder, &[key, value])
}

/// `JSON.parse(text, reviver?)`.
fn parse(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = to_text(rt, arg(args, 0))?;
    let mut parser = Parser { chars: text.chars().collect(), at: 0 };
    let value = parser.value(rt, 0)?;
    parser.skip_space();
    if parser.at < parser.chars.len() {
        return Err(parser.error(rt));
    }
    let reviver = arg(args, 1);
    if !is_callable(rt, reviver) {
        return Ok(value);
    }
    let holder = dict::new(rt)?;
    let empty = new_str(rt, "")?;
    dict::setitem(rt, Gc::<Dict>::exact(holder).expect("fresh dict"), empty, value)?;
    revive(rt, reviver, holder, empty)
}
