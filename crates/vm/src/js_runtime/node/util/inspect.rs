//! `util.inspect` of plain data, as a native (ADR 0200).
//!
//! [`Inspector`] makes the text `internal:util/inspect`'s `inspect(value, opts)` makes for a
//! value built from strings, numbers, booleans, `null`, `undefined`, plain objects (exact
//! dicts whose prototype is `Object.prototype`, with string-keyed data properties only) and
//! arrays (exact, dense lists without named properties). The options must leave colors,
//! `sorted`, `showHidden`, `numericSeparator`, `stylize` and `compact: true` off. Anything
//! else stops it with [`Stop::Fallback`] and the TypeScript formatter, which handles every
//! case, runs instead: symbols, bigints, other objects, a circular reference, a lone
//! surrogate, a custom inspector or `Symbol.toStringTag` anywhere on `Object.prototype`'s or
//! `Array.prototype`'s chain, a string over `maxStringLength`, an array whose grouping would
//! measure wide text, and output past Node's 128 MiB budget.

use core::fmt::Write as _;

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, PyResult, Raised, Rt};

use crate::js_runtime::ops_helpers::{js_truthy, number_text};
use crate::js_runtime::{
    JS_ARRAY_PROTO_KEY, JS_OBJECT_PROTO_KEY, builtins_dict, globals, properties, proxy, state_rt,
    symbols, type_rt, vm_of,
};

/// Why a native step ends without text.
pub(super) enum Stop {
    /// The TypeScript formatter must format the value.
    Fallback,
    /// A runtime operation raised.
    Raised(Raised),
}

impl From<Raised> for Stop {
    fn from(raised: Raised) -> Self {
        Self::Raised(raised)
    }
}

/// A native formatting step.
pub(super) type Step<T> = Result<T, Stop>;

/// The result of `step` for a native: `None` when the TypeScript formatter must run.
pub(super) fn settle<T>(step: Step<T>) -> PyResult<Option<T>> {
    match step {
        Ok(done) => Ok(Some(done)),
        Err(Stop::Fallback) => Ok(None),
        Err(Stop::Raised(raised)) => Err(raised),
    }
}

/// Node's output budget: past it, `formatRaw` stops descending.
const BUDGET: usize = 1 << 27;

/// `inspect`'s options the native formatter implements.
#[derive(Clone, Copy)]
pub(super) struct Options {
    /// `customInspect`: whether a custom inspector would be called.
    pub(super) custom: bool,
    /// `depth`; `null` and `undefined` read infinite.
    pub(super) depth: f64,
    /// `maxArrayLength`, integral or infinite.
    pub(super) max_array: f64,
    /// `maxStringLength`, integral or infinite.
    pub(super) max_string: f64,
    /// `breakLength`.
    pub(super) break_length: f64,
    /// `compact` when it is a number of at least 1 (integral or infinite); `None` when every
    /// entry goes on its own line (`false`, smaller numbers, other values).
    pub(super) compact: Option<f64>,
}

/// The option names [`Options::read`] knows, in `Raw`'s order.
const NAMES: [&[u8]; 12] = [
    b"showHidden",
    b"depth",
    b"colors",
    b"customInspect",
    b"maxArrayLength",
    b"maxStringLength",
    b"breakLength",
    b"compact",
    b"sorted",
    b"getters",
    b"numericSeparator",
    b"stylize",
];

impl Options {
    /// The options `inspect(value, opts)` formats with: `defaults` (`inspect.defaultOptions`)
    /// overridden by `opts`'s own keys. A non-object `opts` is ignored, as `inspect` ignores
    /// it.
    ///
    /// # Errors
    /// [`Stop::Fallback`] for options the native formatter does not implement, for `opts` or
    /// `defaults` other than plain objects of data properties.
    pub(super) fn read(rt: &Rt, defaults: Value, opts: Value) -> Step<Self> {
        let mut raw = [Value::UNDEFINED; NAMES.len()];
        collect(rt, defaults, &mut raw)?;
        if !(opts.is_undefined() || opts.is_none() || opts.is_bool() || opts.is_int() || opts.is_float() || opts.is_str()) {
            collect(rt, opts, &mut raw)?;
        }
        let [show_hidden, depth, colors, custom, max_array, max_string, break_length, compact, sorted, _getters, separator, stylize] =
            raw;
        if [show_hidden, colors, sorted, separator].into_iter().any(js_truthy) || !stylize.is_undefined() {
            return Err(Stop::Fallback);
        }
        Ok(Self {
            custom: js_truthy(custom),
            depth: if depth.is_undefined() || depth.is_none() {
                f64::INFINITY
            } else {
                // `recurseTimes > NaN` never holds.
                number(depth).map(|depth| if depth.is_nan() { f64::INFINITY } else { depth }).ok_or(Stop::Fallback)?
            },
            max_array: length_option(max_array)?,
            max_string: length_option(max_string)?,
            break_length: number(break_length).filter(|length| !length.is_nan()).ok_or(Stop::Fallback)?,
            compact: if compact.is_bool() && compact.as_bool() {
                return Err(Stop::Fallback);
            } else {
                match number(compact) {
                    Some(compact) if compact >= 1.0 => {
                        if compact.fract() != 0.0 && compact.is_finite() {
                            return Err(Stop::Fallback);
                        }
                        Some(compact)
                    }
                    _ => None,
                }
            },
        })
    }
}

/// Records the [`NAMES`] among `options`' keys into `raw`.
fn collect(rt: &Rt, options: Value, raw: &mut [Value; NAMES.len()]) -> Step<()> {
    let map = Gc::<Dict>::exact(options)
        .filter(|&map| dict::metadata(map).is_none() && options != state_rt(rt, &JS_OBJECT_PROTO_KEY))
        .ok_or(Stop::Fallback)?;
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(map, &mut cursor) {
        let Some(key) = Gc::<Str>::exact(key) else {
            // A symbol key is no option.
            if symbols::is_symbol_value(key) {
                continue;
            }
            return Err(Stop::Fallback);
        };
        let Some(at) = string::narrow_units(&key).and_then(|name| NAMES.iter().position(|known| *known == name)) else {
            continue;
        };
        if rt.is_lazy_import(value) {
            return Err(Stop::Fallback);
        }
        raw[at] = value;
    }
    Ok(())
}

/// A JS number's value.
fn number(value: Value) -> Option<f64> {
    if value.is_int() {
        Some(value.as_int() as f64)
    } else if value.is_float() {
        Some(value.as_f64())
    } else {
        None
    }
}

/// `maxArrayLength` or `maxStringLength`: `null` is infinite; other values must be integral or
/// infinite numbers.
fn length_option(value: Value) -> Step<f64> {
    if value.is_none() {
        return Ok(f64::INFINITY);
    }
    number(value).filter(|length| length.fract() == 0.0 || length.is_infinite()).ok_or(Stop::Fallback)
}

/// `formatNumber(stylizeNoColor, number, false)`: `-0` keeps its sign.
pub(super) fn push_number(out: &mut String, number: f64) {
    if number == 0.0 && number.is_sign_negative() {
        out.push_str("-0");
    } else if number.fract() == 0.0 && number.abs() < 1e15 {
        // An integer this small prints all its digits, as `Number#toString` does.
        let mut digits = [0u8; 20];
        let mut at = digits.len();
        let mut rest = number.abs() as u64;
        loop {
            at -= 1;
            digits[at] = b'0' + (rest % 10) as u8;
            rest /= 10;
            if rest == 0 {
                break;
            }
        }
        if number < 0.0 {
            out.push('-');
        }
        // SAFETY: ASCII digits are UTF-8.
        out.push_str(unsafe { core::str::from_utf8_unchecked(&digits[at..]) });
    } else {
        out.push_str(number_text(number, &mut [0; 64]));
    }
}

/// The text of a string; [`Stop::Fallback`] for a lone surrogate, which Rust text cannot hold.
pub(super) fn text_of(text: Gc<Str>) -> Step<String> {
    if let Some(ascii) = ascii_of(&text) {
        return Ok(ascii.to_owned());
    }
    string::code_points(text).map(char::from_u32).collect::<Option<String>>().ok_or(Stop::Fallback)
}

/// The text of an ASCII string, borrowed.
pub(super) fn ascii_of(text: &Gc<Str>) -> Option<&str> {
    if !string::is_ascii(*text) {
        return None;
    }
    // SAFETY: ASCII bytes are UTF-8.
    string::narrow_units(text).map(|units| unsafe { core::str::from_utf8_unchecked(units) })
}

/// `text.length` in JS: its UTF-16 code units.
fn units(text: &str) -> usize {
    if text.is_ascii() { text.len() } else { text.chars().map(char::len_utf16).sum() }
}

/// `strEscape(text)`: `text` quoted and escaped as `util.inspect` shows a string.
pub(super) fn push_quoted(out: &mut String, text: &str) {
    let quote = if !text.contains('\'') {
        '\''
    } else if !text.contains('"') {
        '"'
    } else if !text.contains('`') && !text.contains("${") {
        '`'
    } else {
        '\''
    };
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\'' if quote == '\'' => out.push_str("\\'"),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '\0'..='\u{1f}' | '\u{7f}'..='\u{9f}' => {
                let _ = write!(out, "\\x{:02X}", u32::from(ch));
            }
            _ => out.push(ch),
        }
    }
    out.push(quote);
}

/// Appends `count` spaces.
fn push_spaces(out: &mut String, count: usize) {
    out.extend(core::iter::repeat_n(' ', count));
}

/// Whether `key` shows bare (`keyStrRegExp`).
fn is_identifier(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes.next().is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Appends `text` padded with spaces to `width` code units, before it (`padStart`) or after it.
fn push_padded(out: &mut String, text: &str, width: usize, before: bool) {
    let fill = width.saturating_sub(text.len());
    if before {
        out.extend(core::iter::repeat_n(' ', fill));
        out.push_str(text);
    } else {
        out.push_str(text);
        out.extend(core::iter::repeat_n(' ', fill));
    }
}

/// One `inspect` call's formatting context (Node's `ctx`) over [`Options`].
///
/// Entries are written straight into the output; a container records where each of its
/// entries starts ([`Inspector::marks`]) and, once they are all written, lays them out
/// between its braces ([`Inspector::layout`]) through one scratch copy.
pub(super) struct Inspector {
    options: Options,
    /// `Symbol.for("nodejs.util.inspect.custom")` while custom inspectors are on, else
    /// `undefined`.
    custom: Value,
    /// `Symbol.toStringTag`, or unbound before `Symbol` exists.
    tag: Value,
    /// Whether `Object.prototype`'s chain was found free of both symbols.
    object_clear: Option<bool>,
    /// Whether `Array.prototype`'s chain was found free of both symbols.
    array_clear: Option<bool>,
    /// The objects being formatted, outermost first.
    seen: Vec<Value>,
    /// The output offsets where the entries of the containers being formatted start,
    /// innermost container last.
    marks: Vec<usize>,
    /// The entries of the container being laid out, back to back.
    entries: String,
    indentation: usize,
    current_depth: usize,
    produced: usize,
}

impl Inspector {
    /// A context for `options`; `custom` is `inspect.custom` (`undefined` without `Symbol`).
    pub(super) fn new(rt: &Rt, options: Options, custom: Value) -> Self {
        let mut inspector = Self {
            options,
            custom: Value::UNDEFINED,
            tag: symbols::to_string_tag(rt),
            object_clear: None,
            array_clear: None,
            seen: Vec::new(),
            marks: Vec::new(),
            entries: String::new(),
            indentation: 0,
            current_depth: 0,
            produced: 0,
        };
        inspector.reset(options, custom);
        inspector
    }

    /// Starts another `inspect` call with `options`, keeping what the prototype chains were
    /// found to hold (no user code runs in between).
    pub(super) fn reset(&mut self, options: Options, custom: Value) {
        self.options = options;
        let custom = if options.custom && symbols::is_symbol_value(custom) { custom } else { Value::UNDEFINED };
        if custom != self.custom {
            self.custom = custom;
            self.object_clear = None;
            self.array_clear = None;
        }
        self.seen.clear();
        self.marks.clear();
        self.indentation = 0;
        self.current_depth = 0;
        self.produced = 0;
    }

    /// Appends `inspect(value, options)` (`formatValue(ctx, value, 0)`).
    ///
    /// # Errors
    /// [`Stop::Fallback`] for what the native formatter does not implement (see the module).
    pub(super) fn push(&mut self, rt: &mut Rt, out: &mut String, value: Value) -> Step<()> {
        self.value(rt, out, value, 0)
    }

    fn array_of(value: Value) -> Option<Gc<List>> {
        Gc::<List>::exact(value).filter(|&items| list::js_properties(items).is_none() && !list::has_holes(items))
    }

    fn object_of(rt: &Rt, value: Value) -> Option<Gc<Dict>> {
        let map = Gc::<Dict>::exact(value)?;
        (dict::metadata(map).is_none()
            && value != state_rt(rt, &JS_OBJECT_PROTO_KEY)
            && properties::own_string_storage(rt, value).is_some())
        .then_some(map)
    }

    /// `formatValue(ctx, value, recurseTimes)`.
    fn value(&mut self, rt: &mut Rt, out: &mut String, value: Value, recurse: usize) -> Step<()> {
        if let Some(text) = Gc::<Str>::exact(value) {
            self.string(out, text)
        } else if let Some(number) = number(value) {
            push_number(out, number);
            Ok(())
        } else if value.is_bool() {
            out.push_str(if value.as_bool() { "true" } else { "false" });
            Ok(())
        } else if value.is_none() {
            out.push_str("null");
            Ok(())
        } else if value.is_undefined() {
            out.push_str("undefined");
            Ok(())
        } else if let Some(items) = Self::array_of(value) {
            self.check_chain(rt, true)?;
            self.array(rt, out, value, items, recurse)
        } else if let Some(map) = Self::object_of(rt, value) {
            self.check_chain(rt, false)?;
            self.object(rt, out, value, map, recurse)
        } else {
            Err(Stop::Fallback)
        }
    }

    /// Falls back unless `Array.prototype`'s chain (`array`) or `Object.prototype`'s holds
    /// neither a custom inspector nor `Symbol.toStringTag`, which `value[key]` would find.
    fn check_chain(&mut self, rt: &mut Rt, array: bool) -> Step<()> {
        let known = if array { self.array_clear } else { self.object_clear };
        let clear = match known {
            Some(clear) => clear,
            None => {
                let clear = self.chain_clear(rt, array)?;
                *(if array { &mut self.array_clear } else { &mut self.object_clear }) = Some(clear);
                clear
            }
        };
        if clear { Ok(()) } else { Err(Stop::Fallback) }
    }

    fn chain_clear(&self, rt: &mut Rt, array: bool) -> Step<bool> {
        let mut proto = state_rt(rt, if array { &JS_ARRAY_PROTO_KEY } else { &JS_OBJECT_PROTO_KEY });
        // A prototype chain is acyclic; the bound only guards the walk.
        for _ in 0..64 {
            if proto.is_none() {
                return Ok(true);
            }
            if proxy::is_proxy(rt, proto) {
                return Ok(false);
            }
            for key in [self.custom, self.tag] {
                if !key.is_undefined() && !key.is_unbound() && properties::reflect_own(rt, proto, key)?.is_some() {
                    return Ok(false);
                }
            }
            proto = properties::object_prototype(rt, proto)?;
        }
        Ok(false)
    }

    /// `formatPrimitive` of a string.
    fn string(&self, out: &mut String, text: Gc<Str>) -> Step<()> {
        let length = string::utf16_len(text);
        if length as f64 > self.options.max_string {
            return Err(Stop::Fallback);
        }
        let owned;
        let text = match ascii_of(&text) {
            Some(text) => text,
            None => {
                owned = text_of(text)?;
                owned.as_str()
            }
        };
        if length > 16 && length as f64 > self.options.break_length - self.indentation as f64 - 4.0 {
            for (index, line) in text.split_inclusive('\n').enumerate() {
                if index != 0 {
                    out.push_str(" +\n");
                    push_spaces(out, self.indentation + 2);
                }
                push_quoted(out, line);
            }
        } else {
            push_quoted(out, text);
        }
        Ok(())
    }

    /// `formatRaw` of a plain array.
    fn array(&mut self, rt: &mut Rt, out: &mut String, value: Value, items: Gc<List>, recurse: usize) -> Step<()> {
        let length = list::len(items);
        if length == 0 {
            out.push_str("[]");
            return Ok(());
        }
        if recurse as f64 > self.options.depth {
            out.push_str("[Array]");
            return Ok(());
        }
        if self.seen.contains(&value) {
            return Err(Stop::Fallback);
        }
        let recurse = recurse + 1;
        self.seen.push(value);
        self.current_depth = recurse;
        let (begin, first) = (out.len(), self.marks.len());
        let shown = self.options.max_array.max(0.0).min(length as f64) as usize;
        self.indentation += 2;
        for index in 0..shown {
            self.marks.push(out.len());
            let item = list::item_at(items, index).ok_or(Stop::Fallback)?;
            self.value(rt, out, item, recurse)?;
        }
        self.indentation -= 2;
        if length > shown {
            self.marks.push(out.len());
            let remaining = length - shown;
            let _ = write!(out, "... {remaining} more item{}", if remaining > 1 { "s" } else { "" });
        }
        self.seen.pop();
        self.layout(out, begin, first, ("[", "]"), Some(items), recurse)
    }

    /// `formatRaw` of a plain object: its keys in JS order (array indices ascending, then
    /// the others in insertion order).
    fn object(&mut self, rt: &mut Rt, out: &mut String, value: Value, map: Gc<Dict>, recurse: usize) -> Step<()> {
        let count = dict::len(map);
        if count == 0 {
            out.push_str("{}");
            return Ok(());
        }
        if recurse as f64 > self.options.depth {
            out.push_str("[Object]");
            return Ok(());
        }
        if self.seen.contains(&value) {
            return Err(Stop::Fallback);
        }
        let recurse = recurse + 1;
        self.seen.push(value);
        self.current_depth = recurse;
        let (begin, first) = (out.len(), self.marks.len());
        if dict::ordered_literal_keys(map).is_some() || !has_index_key(map) {
            let mut cursor = 0;
            while let Some((key, item)) = dict::next_item(map, &mut cursor) {
                self.property(rt, out, key, item, recurse)?;
            }
        } else {
            let mut entries = Vec::with_capacity(count);
            let mut cursor = 0;
            while let Some(entry) = dict::next_item(map, &mut cursor) {
                entries.push(entry);
            }
            // A stable sort keeps the other keys in insertion order.
            entries.sort_by_key(|&(key, _)| {
                Gc::<Str>::exact(key).and_then(string::js_array_index).map_or((1, 0), |index| (0, index))
            });
            for (key, item) in entries {
                self.property(rt, out, key, item, recurse)?;
            }
        }
        self.seen.pop();
        self.layout(out, begin, first, ("{", "}"), None, recurse)
    }

    /// `formatProperty(ctx, value, recurseTimes, key, kObjectType)`: `key: value`.
    fn property(&mut self, rt: &mut Rt, out: &mut String, key: Value, item: Value, recurse: usize) -> Step<()> {
        let key = Gc::<Str>::exact(key).ok_or(Stop::Fallback)?;
        if rt.is_lazy_import(item) {
            return Err(Stop::Fallback);
        }
        self.marks.push(out.len());
        let owned;
        let name = match ascii_of(&key) {
            Some(name) => name,
            None => {
                owned = text_of(key)?;
                owned.as_str()
            }
        };
        if name == "__proto__" {
            out.push_str("['__proto__']");
        } else if is_identifier(name) {
            out.push_str(name);
        } else {
            push_quoted(out, name);
        }
        out.push_str(": ");
        self.indentation += 2;
        let shown = self.value(rt, out, item, recurse);
        self.indentation -= 2;
        shown
    }

    /// `reduceToSingleString(ctx, output, "", braces, extrasType, recurseTimes, value)` for a
    /// `compact` other than `true`, over the entries written since `begin` (their starts
    /// are `marks[first..]`); `items` is the array an array's entries come from. Then charges
    /// the result to Node's output budget.
    fn layout(
        &mut self,
        out: &mut String,
        begin: usize,
        first: usize,
        (open, close): (&str, &str),
        items: Option<Gc<List>>,
        recurse: usize,
    ) -> Step<()> {
        let mut entries = core::mem::take(&mut self.entries);
        entries.clear();
        entries.push_str(&out[begin..]);
        out.truncate(begin);
        for start in &mut self.marks[first..] {
            *start -= begin;
        }
        let starts = &self.marks[first..];
        let bounds = |index: usize| starts[index]..starts.get(index + 1).copied().unwrap_or(entries.len());
        let count = starts.len();
        let mut grouped = None;
        let mut single = false;
        if let Some(compact) = self.options.compact {
            if let Some(items) = items
                && count > 6
            {
                grouped = self.group(&entries, starts, items, compact)?;
            }
            if grouped.is_none() && (self.current_depth.saturating_sub(recurse) as f64) < compact {
                let start = count + self.indentation + open.len() + 10;
                single = self.below_break(&entries, starts, start) && !entries.contains('\n');
            }
        }
        if single {
            out.push_str(open);
            out.push(' ');
            for index in 0..count {
                if index != 0 {
                    out.push_str(", ");
                }
                out.push_str(&entries[bounds(index)]);
            }
            out.push(' ');
            out.push_str(close);
        } else {
            out.push_str(open);
            let indentation = self.indentation;
            let line = |out: &mut String, text: &str, last: bool| {
                out.push('\n');
                push_spaces(out, indentation + 2);
                out.push_str(text);
                if !last {
                    out.push(',');
                }
            };
            match &grouped {
                Some(rows) => {
                    for (index, row) in rows.iter().enumerate() {
                        line(out, row, index + 1 == rows.len());
                    }
                }
                None => {
                    for index in 0..count {
                        line(out, &entries[bounds(index)], index + 1 == count);
                    }
                }
            }
            out.push('\n');
            push_spaces(out, self.indentation);
            out.push_str(close);
        }
        self.marks.truncate(first);
        self.entries = entries;
        self.produced += out.len() - begin;
        if self.produced > BUDGET { Err(Stop::Fallback) } else { Ok(()) }
    }

    /// `isBelowBreakLength(ctx, output, start, "")` of the entries starting at `starts`.
    fn below_break(&self, entries: &str, starts: &[usize], start: usize) -> bool {
        let limit = self.options.break_length;
        let count = starts.len();
        if (count + start + count) as f64 > limit {
            return false;
        }
        // The separators count one each, the entries their code units.
        (count + start + units(entries)) as f64 <= limit
    }

    /// `groupArrayElements(ctx, output, value)` over ASCII entries, whose display width is
    /// their printable characters: the rows, or `None` when the entries stay as they are.
    fn group(&self, entries: &str, starts: &[usize], items: Gc<List>, compact: f64) -> Step<Option<Vec<String>>> {
        let separator_space = 2;
        let output = |index: usize| &entries[starts[index]..starts.get(index + 1).copied().unwrap_or(entries.len())];
        let count = starts.len();
        let truncated = self.options.max_array < count as f64;
        let output_length = if truncated { count - 1 } else { count };
        let mut widths = Vec::with_capacity(output_length);
        let (mut total, mut max) = (0, 0);
        for index in 0..output_length {
            let entry = output(index);
            if !entry.is_ascii() {
                return Err(Stop::Fallback);
            }
            let width = entry.bytes().filter(|byte| (0x20..0x7f).contains(byte)).count();
            widths.push(width);
            total += width + separator_space;
            max = max.max(width);
        }
        let actual_max = max + separator_space;
        let (actual, indentation, limit) = (actual_max as f64, self.indentation as f64, self.options.break_length);
        if !(actual * 3.0 + indentation < limit && (total as f64 / actual > 5.0 || max <= 6)) {
            return Ok(None);
        }
        let average_bias = (actual - total as f64 / count as f64).sqrt();
        let biased_max = (actual - 3.0 - average_bias).max(1.0);
        let columns = ((2.5 * biased_max * output_length as f64).sqrt() / biased_max + 0.5)
            .floor()
            .min(((limit - indentation) / actual).floor())
            .min(compact * 4.0)
            .min(15.0);
        if columns <= 1.0 {
            return Ok(None);
        }
        let columns = columns as usize;
        let line_widths: Vec<usize> = (0..columns)
            .map(|column| widths.iter().skip(column).step_by(columns).copied().max().unwrap_or(0) + separator_space)
            .collect();
        let pad_start = (0..count).all(|index| list::item_at(items, index).and_then(number).is_some());
        let mut rows = Vec::with_capacity(output_length.div_ceil(columns) + 1);
        let mut cell = String::new();
        for start in (0..output_length).step_by(columns) {
            let end = (start + columns).min(output_length);
            let mut row = String::new();
            for index in start..end - 1 {
                let width = line_widths[index - start] + output(index).len() - widths[index];
                cell.clear();
                cell.push_str(output(index));
                cell.push_str(", ");
                push_padded(&mut row, &cell, width, pad_start);
            }
            let last = end - 1;
            if pad_start {
                let width = line_widths[last - start] + output(last).len() - widths[last] - separator_space;
                push_padded(&mut row, output(last), width, true);
            } else {
                row.push_str(output(last));
            }
            rows.push(row);
        }
        if truncated {
            rows.push(output(output_length).to_owned());
        }
        Ok(Some(rows))
    }
}

/// Whether `map` has a key that is an array index, which JS orders first.
fn has_index_key(map: Gc<Dict>) -> bool {
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(map, &mut cursor) {
        if Gc::<Str>::exact(key).and_then(string::js_array_index).is_some() {
            return true;
        }
    }
    false
}

/// Bun's `console.log` depth limit (`CONSOLE_DEPTH`).
const BUN_CONSOLE_DEPTH: usize = 2;
/// Output cap for the native Bun plain-data path (falls back to TS above this).
const BUN_BUDGET: usize = 1 << 20;

/// Formats a plain object or dense array as Bun's uncolored `console.log` does
/// (`internal:bun/inspect`'s `ConsoleFormatter` with `colors: false, depth: 2`).
pub(super) fn format_bun_plain(rt: &mut Rt, out: &mut String, value: Value, custom: Value) -> Step<()> {
    let globals_obj = builtins_dict(vm_of(rt))?;
    let mut fmt = BunFormatter {
        custom: if symbols::is_symbol_value(custom) { custom } else { Value::UNDEFINED },
        tag: symbols::to_string_tag(rt),
        globals: globals_obj,
        object_clear: None,
        array_clear: None,
        seen: Vec::new(),
        indent: 0,
        depth: 0,
        estimated_line_len: 0,
    };
    fmt.value(rt, out, value, false)
}

struct BunFormatter {
    custom: Value,
    tag: Value,
    globals: Value,
    object_clear: Option<bool>,
    array_clear: Option<bool>,
    seen: Vec<Value>,
    indent: usize,
    depth: usize,
    estimated_line_len: usize,
}

impl BunFormatter {
    fn reset_line(&mut self) {
        self.estimated_line_len = self.indent * 2;
    }

    fn good_time_for_newline(&mut self) -> bool {
        if self.estimated_line_len > 80 {
            self.reset_line();
            true
        } else {
            false
        }
    }

    fn check_chain(&mut self, rt: &mut Rt, array: bool) -> Step<()> {
        let known = if array { self.array_clear } else { self.object_clear };
        let clear = match known {
            Some(clear) => clear,
            None => {
                let clear = self.chain_clear(rt, array)?;
                *(if array { &mut self.array_clear } else { &mut self.object_clear }) = Some(clear);
                clear
            }
        };
        if clear { Ok(()) } else { Err(Stop::Fallback) }
    }

    fn chain_clear(&self, rt: &mut Rt, array: bool) -> Step<bool> {
        static CONSTRUCTOR: super::super::Key = super::super::Key::name("constructor");
        let obj_proto = state_rt(rt, &JS_OBJECT_PROTO_KEY);
        if !array {
            let Some(proto_map) = Gc::<Dict>::exact(obj_proto) else {
                return Ok(false);
            };
            let Some(obj_ctor) = type_rt(rt, &globals::JS_OBJECT_CTOR) else {
                return Ok(false);
            };
            let ctor_key = CONSTRUCTOR.get(rt)?;
            match properties::own(rt, proto_map, ctor_key)? {
                Some(prop) if !prop.accessor() && prop.value() == obj_ctor.value(rt) => {}
                _ => return Ok(false),
            }
        }
        let mut proto = if array { state_rt(rt, &JS_ARRAY_PROTO_KEY) } else { obj_proto };
        for _ in 0..64 {
            if proto.is_none() {
                return Ok(true);
            }
            if proxy::is_proxy(rt, proto) {
                return Ok(false);
            }
            for key in [self.custom, self.tag] {
                if !key.is_undefined() && !key.is_unbound() && properties::reflect_own(rt, proto, key)?.is_some() {
                    return Ok(false);
                }
            }
            proto = properties::object_prototype(rt, proto)?;
        }
        Ok(false)
    }

    fn value(&mut self, rt: &mut Rt, out: &mut String, value: Value, quote_strings: bool) -> Step<()> {
        if out.len() > BUN_BUDGET {
            return Err(Stop::Fallback);
        }
        if let Some(text) = Gc::<Str>::exact(value) {
            let s = ascii_of(&text).ok_or(Stop::Fallback)?;
            self.estimated_line_len += s.len();
            if quote_strings {
                if s.is_empty() {
                    out.push_str("\"\"");
                } else {
                    push_bun_quoted(out, s)?;
                }
            } else {
                out.push_str(s);
            }
            Ok(())
        } else if let Some(n) = number(value) {
            let start = out.len();
            push_number(out, n);
            self.estimated_line_len += out.len() - start;
            Ok(())
        } else if value.is_bool() {
            let s = if value.as_bool() { "true" } else { "false" };
            self.estimated_line_len += s.len();
            out.push_str(s);
            Ok(())
        } else if value.is_none() {
            self.estimated_line_len += 4;
            out.push_str("null");
            Ok(())
        } else if value.is_undefined() {
            self.estimated_line_len += 9;
            out.push_str("undefined");
            Ok(())
        } else if let Some(items) = Inspector::array_of(value) {
            self.check_chain(rt, true)?;
            self.array(rt, out, value, items)
        } else if value != self.globals
            && let Some(map) = Inspector::object_of(rt, value)
        {
            self.check_chain(rt, false)?;
            self.object(rt, out, value, map)
        } else {
            Err(Stop::Fallback)
        }
    }

    fn array(&mut self, rt: &mut Rt, out: &mut String, value: Value, items: Gc<List>) -> Step<()> {
        let len = list::len(items);
        if len != 0 && self.depth > BUN_CONSOLE_DEPTH {
            self.estimated_line_len += 11;
            out.push_str("[Array ...]");
            return Ok(());
        }
        if len == 0 {
            out.push_str("[]");
            self.estimated_line_len += 2;
            return Ok(());
        }
        if len > 100 || self.seen.contains(&value) {
            return Err(Stop::Fallback);
        }
        self.seen.push(value);
        let mut was_good_time = len > 10;
        self.indent += 1;
        self.depth += 1;
        let result = (|| -> Step<()> {
            let first = list::item_at(items, 0).ok_or(Stop::Fallback)?;
            let first_prim = is_bun_primitive(first);
            was_good_time = was_good_time || !first_prim || self.good_time_for_newline();
            if was_good_time {
                self.reset_line();
                out.push_str("[\n");
                push_spaces(out, self.indent * 2);
                self.estimated_line_len += 1;
            } else {
                out.push_str("[ ");
                self.estimated_line_len += 2;
            }
            self.value(rt, out, first, true)?;
            for index in 1..len {
                out.push(',');
                self.estimated_line_len += 1;
                if self.good_time_for_newline() {
                    out.push('\n');
                    was_good_time = true;
                    push_spaces(out, self.indent * 2);
                } else {
                    out.push(' ');
                    self.estimated_line_len += 1;
                }
                let element = list::item_at(items, index).ok_or(Stop::Fallback)?;
                self.value(rt, out, element, true)?;
            }
            Ok(())
        })();
        self.seen.pop();
        self.indent -= 1;
        self.depth -= 1;
        result?;
        if was_good_time || self.good_time_for_newline() {
            self.reset_line();
            out.push('\n');
            push_spaces(out, self.indent * 2);
            out.push(']');
            self.reset_line();
            self.estimated_line_len += 1;
        } else {
            out.push_str(" ]");
            self.estimated_line_len += 2;
        }
        Ok(())
    }

    fn object(&mut self, rt: &mut Rt, out: &mut String, value: Value, map: Gc<Dict>) -> Step<()> {
        let _ = self.good_time_for_newline();
        if self.depth > BUN_CONSOLE_DEPTH {
            if self.good_time_for_newline() {
                out.push('\n');
                push_spaces(out, self.indent * 2);
                self.reset_line();
            }
            out.push_str("[Object ...]");
            return Ok(());
        }
        if dict::len(map) == 0 {
            out.push_str("{}");
            return Ok(());
        }
        if self.seen.contains(&value) {
            return Err(Stop::Fallback);
        }
        self.seen.push(value);
        self.estimated_line_len = self.indent * 2 + 1;
        self.indent += 1;
        self.depth += 1;
        out.push_str("{\n");
        push_spaces(out, self.indent * 2);
        let result = (|| -> Step<()> {
            let mut cursor = 0;
            let mut index = 0usize;
            while let Some((key, item)) = dict::next_item(map, &mut cursor) {
                let key = Gc::<Str>::exact(key).ok_or(Stop::Fallback)?;
                if string::js_array_index(key).is_some() || rt.is_lazy_import(item) {
                    return Err(Stop::Fallback);
                }
                let name = ascii_of(&key).ok_or(Stop::Fallback)?;
                if name == "$$typeof" || name == "constructor" {
                    return Err(Stop::Fallback);
                }
                if index > 0 {
                    out.push_str(",\n");
                    push_spaces(out, self.indent * 2);
                    self.reset_line();
                }
                index += 1;
                if is_bun_ascii_ident(name) {
                    self.estimated_line_len += name.len() + 1;
                    out.push_str(name);
                    out.push_str(": ");
                } else {
                    self.estimated_line_len += name.len() + 2;
                    push_bun_quoted(out, name)?;
                    out.push_str(": ");
                }
                self.value(rt, out, item, true)?;
            }
            Ok(())
        })();
        self.seen.pop();
        self.depth -= 1;
        self.indent -= 1;
        result?;
        out.push_str(",\n");
        push_spaces(out, self.indent * 2);
        out.push('}');
        self.estimated_line_len += 2;
        Ok(())
    }
}

fn is_bun_primitive(value: Value) -> bool {
    value.is_int() || value.is_float() || value.is_bool() || value.is_none() || value.is_undefined() || value.is_str()
}

fn is_bun_ascii_ident(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'$' || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'$' || b == b'_')
}

fn push_bun_quoted(out: &mut String, text: &str) -> Step<()> {
    out.push('"');
    for byte in text.bytes() {
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x08 => out.push_str("\\b"),
            0x0c => out.push_str("\\f"),
            0x00..=0x1f => return Err(Stop::Fallback),
            _ => out.push(byte as char),
        }
    }
    out.push('"');
    Ok(())
}
