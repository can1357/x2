//! `util.format`, `util.formatWithOptions` and `util.inspect` of plain data, as natives
//! (ADR 0200).
//!
//! `format(...args)` and `formatWithOptions(inspectOptions, ...args)` are those of
//! `node:util`: they format natively while every value they inspect is plain data and the
//! options are ones [`inspect::Options`] implements (see [`inspect`]), and otherwise call
//! `internal:util/inspect`'s `formatWithOptionsInternal`, which handles every case.
//! `inspectPlain(value, opts, defaults, custom)` is `inspect(value, opts)` the same way, with
//! `defaults` `inspect.defaultOptions` and `custom` `inspect.custom`; it returns `undefined`
//! when `inspect` must run its TypeScript formatter.

mod inspect;

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt};

use self::inspect::{Inspector, Options, Step, Stop, ascii_of, push_number, settle, text_of};
use super::{Key, call_export, export_functions};
use crate::js_runtime::ops_helpers::{js_truthy, number_text};
use crate::js_runtime::{new_str, state_rt, vm_of};
use crate::registry::StateKey;
use crate::state::VmThread;

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("format", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: format }),
    MethodDef::method("formatWithOptions", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: format_with_options })
        .with_js_length(1),
    MethodDef::method("inspectPlain", NativeFn::Positional { min: 4, max: 4, f: inspect_plain }),
];

static NUMERIC_SEPARATOR: Key = Key::name("numericSeparator");
static TO_STRING: Key = Key::name("toString");
static CUSTOM: Key = Key::registered("nodejs.util.inspect.custom");

/// The module holding the TypeScript formatter.
const INSPECT: &str = "internal:util/inspect";

/// Fills `internal:node/util`.
pub(super) fn export(vm: &mut VmThread, module: Value) -> PyResult<()> {
    export_functions(&mut vm.rt, module, FUNCTIONS)
}

/// Appends Bun's uncolored `console.log` text of a plain object or dense array to `out`
/// (`CONSOLE_DEPTH = 2`). Returns `false` (leaving `out` unchanged) for anything the TS
/// formatter must handle (getters, symbols, cycles, custom inspect, non-plain prototypes,
/// non-ASCII strings, index-keyed objects).
///
/// # Errors
/// Allocation failures or runtime errors during prototype inspection.
pub(in crate::js_runtime) fn format_bun_plain(rt: &mut Rt, out: &mut String, value: Value) -> PyResult<bool> {
    let custom = CUSTOM.get(rt)?;
    let saved = out.len();
    match settle(inspect::format_bun_plain(rt, out, value, custom))? {
        Some(()) => Ok(true),
        None => {
            out.truncate(saved);
            Ok(false)
        }
    }
}

/// `inspectPlain(value, opts, defaults, custom)`: `inspect(value, opts)` (not its legacy
/// form), or `undefined` when `internal:util/inspect` must format `value`.
fn inspect_plain(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (value, opts, defaults, custom) = (args[0], args[1], args[2], args[3]);
    let step = Options::read(rt, defaults, opts).and_then(|options| {
        let mut out = String::with_capacity(64);
        Inspector::new(rt, options, custom).push(rt, &mut out, value)?;
        Ok(out)
    });
    match settle(step)? {
        Some(text) => text_value(rt, &text),
        None => Ok(Value::UNDEFINED),
    }
}

/// A new string of `text`.
fn text_value(rt: &mut Rt, text: &str) -> PyResult<Value> {
    if text.is_ascii() { string::from_latin1(rt, text.as_bytes()) } else { new_str(rt, text) }
}

/// `inspect.defaultOptions`, read from `internal:util/inspect` once.
fn default_options(rt: &mut Rt) -> PyResult<Value> {
    static DEFAULTS: StateKey = StateKey::new("js.node.util.inspectDefaultOptions");
    let cached = state_rt(rt, &DEFAULTS);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let vm = vm_of(rt);
    let defaults = super::export_of(vm, INSPECT, "inspectDefaultOptions")?;
    vm.set_state(&DEFAULTS, defaults);
    Ok(defaults)
}

/// `util.format(...args)`.
fn format(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    format_with(rt, Value::UNDEFINED, args)
}

/// `util.formatWithOptions(inspectOptions, ...args)`.
fn format_with_options(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let options = args.first().copied().unwrap_or(Value::UNDEFINED);
    format_with(rt, options, args.get(1..).unwrap_or_default())
}

/// Node's `formatWithOptionsInternal(options, args)`: natively, else through the
/// TypeScript formatter.
fn format_with(rt: &mut Rt, options: Value, args: &[Value]) -> PyResult<Value> {
    if let [only] = *args
        && Gc::<Str>::exact(only).is_some()
    {
        return Ok(only);
    }
    let defaults = default_options(rt)?;
    let custom = CUSTOM.get(rt)?;
    let mut formatter = Formatter { options, defaults, custom, parsed: None, inspector: None, plain_numbers: false };
    if let Some(text) = settle(formatter.format(rt, args))? {
        return text_value(rt, &text);
    }
    let items = list::from_slice(rt, args)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, items);
        call_export(rt, INSPECT, "formatWithOptionsInternal", &[options, roots[0]])
    })
}

/// The own data property `key` of `options`, `undefined` for a primitive or a missing key.
fn own_option(rt: &mut Rt, options: Value, key: &'static Key) -> Step<Value> {
    if options.is_undefined() || options.is_none() || options.is_bool() || options.is_int() || options.is_float() || options.is_str() {
        return Ok(Value::UNDEFINED);
    }
    let key = key.get(rt)?;
    let map = Gc::<Dict>::exact(options).filter(|&map| dict::metadata(map).is_none()).ok_or(Stop::Fallback)?;
    let found = dict::lookup_fast(rt, map, key).ok_or(Stop::Fallback)?;
    match found {
        Some(value) if rt.is_lazy_import(value) => Err(Stop::Fallback),
        Some(value) => Ok(value),
        None => Ok(Value::UNDEFINED),
    }
}

/// One `formatWithOptions` call: its options, read when a directive first needs them.
struct Formatter {
    options: Value,
    defaults: Value,
    custom: Value,
    parsed: Option<Options>,
    inspector: Option<Inspector>,
    /// Whether `numericSeparator` was found off.
    plain_numbers: bool,
}

impl Formatter {
    /// Falls back unless numbers format without separators
    /// (`inspectOptions?.numericSeparator ?? inspect.defaultOptions.numericSeparator`).
    fn plain_numbers(&mut self, rt: &mut Rt) -> Step<()> {
        if self.plain_numbers {
            return Ok(());
        }
        let mut separator = own_option(rt, self.options, &NUMERIC_SEPARATOR)?;
        if separator.is_undefined() || separator.is_none() {
            separator = own_option(rt, self.defaults, &NUMERIC_SEPARATOR)?;
        }
        if js_truthy(separator) {
            return Err(Stop::Fallback);
        }
        self.plain_numbers = true;
        Ok(())
    }

    /// Appends `inspect(value, options)`; `shallow` is `%s`'s `{ ...options, compact: 3,
    /// colors: false, depth: 0 }`.
    fn inspect(&mut self, rt: &mut Rt, out: &mut String, value: Value, shallow: bool) -> Step<()> {
        let base = match self.parsed {
            Some(options) => options,
            None => *self.parsed.insert(Options::read(rt, self.defaults, self.options)?),
        };
        let options = if shallow { Options { depth: 0.0, compact: Some(3.0), ..base } } else { base };
        let custom = self.custom;
        let inspector = self.inspector.get_or_insert_with(|| Inspector::new(rt, options, custom));
        inspector.reset(options, custom);
        inspector.push(rt, out, value)
    }

    /// Node's `formatWithOptionsInternal(inspectOptions, args)`.
    fn format(&mut self, rt: &mut Rt, args: &[Value]) -> Step<String> {
        let mut out = String::new();
        let mut next = 0;
        let mut join = "";
        if let Some(&first) = args.first()
            && let Some(format) = Gc::<Str>::exact(first)
        {
            let owned;
            let format = match ascii_of(&format) {
                Some(format) => format,
                None => {
                    owned = text_of(format)?;
                    owned.as_str()
                }
            };
            out.reserve(format.len() + 16);
            let mut last = 0;
            let mut chars = format.char_indices();
            while let Some((at, ch)) = chars.next() {
                if ch != '%' {
                    continue;
                }
                let Some((spec_at, spec)) = chars.next() else { break };
                let after = spec_at + spec.len_utf8();
                if next + 1 == args.len() {
                    if spec == '%' {
                        out.push_str(&format[last..at + 1]);
                        last = after;
                    }
                    continue;
                }
                match spec {
                    's' | 'j' | 'd' | 'O' | 'o' | 'i' | 'f' => {
                        next += 1;
                        out.push_str(&format[last..at]);
                        self.directive(rt, &mut out, spec, args[next])?;
                    }
                    'c' => {
                        next += 1;
                        out.push_str(&format[last..at]);
                    }
                    '%' => {
                        out.push_str(&format[last..at + 1]);
                        last = after;
                        continue;
                    }
                    _ => continue,
                }
                last = after;
            }
            if last != 0 {
                next += 1;
                join = " ";
                out.push_str(&format[last..]);
            }
        }
        for &value in &args[next..] {
            out.push_str(join);
            if let Some(text) = Gc::<Str>::exact(value) {
                push_text(&mut out, text)?;
            } else {
                self.inspect(rt, &mut out, value, false)?;
            }
            join = " ";
        }
        Ok(out)
    }

    /// Appends the text of the directive `%<spec>` for `value`.
    fn directive(&mut self, rt: &mut Rt, out: &mut String, spec: char, value: Value) -> Step<()> {
        let primitive = is_primitive(value);
        match spec {
            's' => {
                if let Some(text) = Gc::<Str>::exact(value) {
                    push_text(out, text)?;
                } else if let Some(number) = number_of_number(value) {
                    self.plain_numbers(rt)?;
                    push_number(out, number);
                } else if primitive {
                    push_string(out, value);
                } else if Gc::<List>::exact(value).is_some() || self.lacks_own_to_string(rt, value)? {
                    // A plain object or array with the builtin `toString` is inspected.
                    self.inspect(rt, out, value, true)?;
                } else {
                    return Err(Stop::Fallback);
                }
            }
            'j' if primitive && !value.is_str() => push_json(out, value),
            'd' if primitive && !value.is_str() => {
                self.plain_numbers(rt)?;
                push_number(out, number_of(value));
            }
            'i' if primitive && !value.is_str() => {
                self.plain_numbers(rt)?;
                push_parse_int(out, value);
            }
            'f' if primitive && !value.is_str() => {
                self.plain_numbers(rt)?;
                push_parse_float(out, value);
            }
            'O' => self.inspect(rt, out, value, false)?,
            // `%o` shows hidden properties, which only objects have.
            'o' if primitive || value.is_str() => self.inspect(rt, out, value, false)?,
            _ => return Err(Stop::Fallback),
        }
        Ok(())
    }

    /// Whether `value` is a plain object without an own `toString`.
    fn lacks_own_to_string(&self, rt: &mut Rt, value: Value) -> Step<bool> {
        let Some(map) = Gc::<Dict>::exact(value) else { return Ok(false) };
        let key = TO_STRING.get(rt)?;
        Ok(dict::lookup_fast(rt, map, key).ok_or(Stop::Fallback)?.is_none())
    }
}

/// Appends the text of a string.
fn push_text(out: &mut String, text: Gc<Str>) -> Step<()> {
    match ascii_of(&text) {
        Some(text) => out.push_str(text),
        None => out.push_str(&text_of(text)?),
    }
    Ok(())
}

/// Whether `value` is a number, boolean, `null` or `undefined`.
fn is_primitive(value: Value) -> bool {
    value.is_int() || value.is_float() || value.is_bool() || value.is_none() || value.is_undefined()
}

/// The value of a JS number.
fn number_of_number(value: Value) -> Option<f64> {
    if value.is_int() {
        Some(value.as_int() as f64)
    } else if value.is_float() {
        Some(value.as_f64())
    } else {
        None
    }
}

/// `Number(value)` of an [`is_primitive`] value.
fn number_of(value: Value) -> f64 {
    number_of_number(value).unwrap_or(if value.is_bool() {
        f64::from(u8::from(value.as_bool()))
    } else if value.is_none() {
        0.0
    } else {
        f64::NAN
    })
}

/// `String(value)` of an [`is_primitive`] value.
fn push_string(out: &mut String, value: Value) {
    if value.is_bool() {
        out.push_str(if value.as_bool() { "true" } else { "false" });
    } else if value.is_none() {
        out.push_str("null");
    } else if value.is_undefined() {
        out.push_str("undefined");
    } else {
        out.push_str(number_text(number_of(value), &mut [0; 64]));
    }
}

/// Appends `Number.parseInt(value)` formatted as a number: the integer prefix of
/// `String(value)`, `NaN` without one (`-0` for a negative zero prefix).
fn push_parse_int(out: &mut String, value: Value) {
    let Some(number) = number_of_number(value) else {
        out.push_str("NaN");
        return;
    };
    let mut storage = [0; 64];
    let text = number_text(number, &mut storage);
    let (negative, rest) = text.strip_prefix('-').map_or((false, text), |rest| (true, rest));
    let digits = &rest[..rest.bytes().take_while(u8::is_ascii_digit).count()];
    if digits.is_empty() {
        out.push_str("NaN");
        return;
    }
    if negative {
        out.push('-');
    }
    if digits.bytes().all(|digit| digit == b'0') {
        out.push('0');
    } else {
        out.push_str(digits);
    }
}

/// Appends `Number.parseFloat(value)` formatted as a number.
fn push_parse_float(out: &mut String, value: Value) {
    match number_of_number(value) {
        // `String(-0)` is `"0"`, which parses to `0`.
        Some(number) => push_number(out, if number == 0.0 { 0.0 } else { number }),
        None => out.push_str("NaN"),
    }
}

/// Appends `JSON.stringify(value)` of an [`is_primitive`] value (`undefined` reads
/// `undefined`).
fn push_json(out: &mut String, value: Value) {
    match number_of_number(value) {
        Some(number) if number.is_finite() => out.push_str(number_text(number, &mut [0; 64])),
        Some(_) => out.push_str("null"),
        None => push_string(out, value),
    }
}
