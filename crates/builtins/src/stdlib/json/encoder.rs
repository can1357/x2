//! `_json.Encoder` (`make_encoder`): `CPython`'s one-shot JSON encoder, writing every
//! fragment into one output buffer.

use abi::Value;
use objects::descr::{self, MemberAccess};
use objects::native::{self, NativeObject};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, TypeFlags, call,
    container, dict, float, int, intern, list, number, repr, slots, string, tuple,
};
use vm::VmThread;

use super::{
    Bound, FastEscape, Output, add_note, fast_escape, missing, qualified_type_name, quote_into,
};

const MARKERS: usize = 0;
const DEFAULT: usize = 1;
const ENCODER: usize = 2;
const INDENT: usize = 3;
const KEY_SEPARATOR: usize = 4;
const ITEM_SEPARATOR: usize = 5;
const SORT_KEYS: usize = 6;
const SKIPKEYS: usize = 7;
const ALLOW_NAN: usize = 8;
/// The constructor parameters, which are also the field order.
const PARAMETERS: [&str; 9] = [
    "markers",
    "default",
    "encoder",
    "indent",
    "key_separator",
    "item_separator",
    "sort_keys",
    "skipkeys",
    "allow_nan",
];
/// `allow_nan` is stored but, as in `CPython`, not exposed as a member.
const MEMBERS: usize = 8;
const RECURSION: &str = " while encoding a JSON object";

/// Identifies `_json.Encoder` instances; the configuration lives in the instance fields.
struct EncoderObject;

// SAFETY: a unit payload: no GC references, owned resources or destructor.
unsafe impl NativeObject for EncoderObject {}

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("encoder instance").get(index)
}

/// How far [`LazyMarkers::contains`] scans the stack before consulting the hash set.
const SHALLOW_MARKERS: usize = 64;

/// The containers being encoded while the markers dict is still private to this call: it
/// was empty when the call started, and no Python code has run since. The dict is filled
/// with exactly these entries ([`Encode::expose`]) before anything could look at it, so it
/// is never observed in another state than `CPython`'s; until then cycle checks need no
/// ident ints and no dict.
#[derive(Default)]
struct LazyMarkers {
    /// The entered containers, outermost first (the dict's insertion order). Each is
    /// also an argument of the native frame encoding it, which keeps it alive.
    stack: Vec<Value>,
    /// The identities of the entries past [`SHALLOW_MARKERS`], for deep nesting.
    deep: std::collections::HashSet<u128>,
}

impl LazyMarkers {
    /// Is the container `object` (a heap object, so its value is its identity) entered?
    #[expect(
        clippy::manual_contains,
        reason = "`contains` calls `SliceContains` out of line; nesting is a few levels deep"
    )]
    fn contains(&self, object: Value) -> bool {
        let shallow = &self.stack[..self.stack.len().min(SHALLOW_MARKERS)];
        shallow.iter().any(|&entered| entered == object)
            || (self.stack.len() > SHALLOW_MARKERS && self.deep.contains(&object.id()))
    }

    fn push(&mut self, object: Value) {
        if self.stack.len() >= SHALLOW_MARKERS {
            self.deep.insert(object.id());
        }
        self.stack.push(object);
    }

    fn pop(&mut self) {
        let object = self.stack.pop().expect("an entered container");
        if self.stack.len() >= SHALLOW_MARKERS {
            self.deep.remove(&object.id());
        }
    }
}

/// What [`Encode::enter`] recorded for a container.
#[derive(Clone, Copy)]
enum Marker {
    /// No markers (`check_circular=False`).
    None,
    /// Pushed on the [`LazyMarkers`]; in the dict instead if it was exposed since.
    Lazy,
    /// Stored in the markers dict under this ident.
    Ident(Value),
}

/// A separator, with its bytes at hand when it is one or two ASCII characters (the usual
/// `", "`, `": "`, `","` and `":"`).
#[derive(Clone, Copy)]
struct Separator {
    text: Gc<string::Str>,
    short: Option<(u8, Option<u8>)>,
}

impl Separator {
    fn new(text: Gc<string::Str>) -> Self {
        let short = match string::narrow_units(&text) {
            Some(&[first]) if first.is_ascii() => Some((first, None)),
            Some(&[first, second]) if first.is_ascii() && second.is_ascii() => {
                Some((first, Some(second)))
            }
            _ => None,
        };
        Self { text, short }
    }

    #[inline(always)]
    fn write(self, out: &mut Output) {
        match self.short {
            Some((first, second)) => {
                out.byte(first);
                if let Some(second) = second {
                    out.byte(second);
                }
            }
            None => out.text(self.text),
        }
    }
}

/// One encoder call's configuration and output.
struct Encode {
    numbers: objects::json::NumberSpellings,
    markers: Option<Gc<dict::Dict>>,
    /// Set while `markers` is private to this call (see [`LazyMarkers`]).
    lazy: Option<LazyMarkers>,
    default: Value,
    encoder: Value,
    fast: Option<FastEscape>,
    indent: Value,
    key_separator: Separator,
    item_separator: Separator,
    sort_keys: bool,
    skipkeys: bool,
    allow_nan: bool,
    /// `'\n' + indent * (initial + k)` for each nesting depth `k` reached so far.
    newline_indents: Vec<Output>,
    out: Output,
}

impl Encode {
    /// `update_indent_cache`: ensures the newline indent of `level` exists.
    fn ensure_indent(&mut self, rt: &mut Rt, level: usize) -> PyResult<()> {
        while self.newline_indents.len() <= level {
            let Some(indent) = Gc::<string::Str>::downcast(self.indent) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "can only concatenate str (not \"{}\") to str",
                        rt.type_name(self.indent)
                    ),
                ));
            };
            let mut next = self.newline_indents.last().expect("level zero").clone();
            next.text(indent);
            self.newline_indents.push(next);
        }
        Ok(())
    }

    const fn indented(&self) -> bool {
        !self.indent.is_none()
    }

    fn write_newline_indent(&mut self, level: usize) {
        let Self {
            newline_indents,
            out,
            ..
        } = self;
        out.append(&newline_indents[level]);
    }

    /// Writes the separator between items at `level` (with its newline indent when indented).
    #[inline(always)]
    fn write_item_separator(&mut self, level: usize) {
        self.item_separator.write(&mut self.out);
        if self.indented() {
            self.write_newline_indent(level);
        }
    }

    /// `encoder_encode_string`, appended directly.
    fn write_string(&mut self, rt: &mut Rt, text: Value) -> PyResult<()> {
        if let (Some(mode), Some(text)) = (self.fast, Gc::<string::Str>::downcast(text)) {
            quote_into(text, mode, &mut self.out);
        } else {
            self.expose(rt)?;
            let encoded = rt.call(self.encoder, &[text])?;
            let Some(encoded) = Gc::<string::Str>::downcast(encoded) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "encoder() must return a string, not {}",
                        rt.type_name(encoded)
                    ),
                ));
            };
            self.out.text(encoded);
        }
        Ok(())
    }

    fn nonfinite(&mut self, rt: &mut Rt, value: Value, number: f64) -> PyResult<&'static str> {
        if !self.allow_nan {
            // A float subclass's repr runs Python.
            self.expose(rt)?;
            let shown = repr::repr(rt, value)?;
            let shown = Gc::<string::Str>::downcast(shown).expect("repr is a str");
            return Err(rt.raise(
                Exc::ValueError,
                format!(
                    "Out of range float values are not JSON compliant: {}",
                    *shown
                ),
            ));
        }
        Ok(if number > 0.0 {
            "Infinity"
        } else if number < 0.0 {
            "-Infinity"
        } else {
            "NaN"
        })
    }

    /// `int.__repr__` of any int instance.
    fn write_int(&mut self, rt: &mut Rt, value: Value) -> PyResult<()> {
        if value.is_int() {
            let mut buffer = [0_u8; 20];
            self.out
                .ascii(objects::json::format_i64(value.as_int(), &mut buffer));
            return Ok(());
        }
        let exact = int::to_exact(rt, value)?;
        let text = int::repr(rt, exact)?;
        self.out
            .text(Gc::<string::Str>::downcast(text).expect("int repr"));
        Ok(())
    }

    /// Adds the identity of `object` to the markers, failing on a cycle.
    fn enter(&mut self, rt: &mut Rt, object: Value) -> PyResult<Marker> {
        let Some(markers) = self.markers else {
            return Ok(Marker::None);
        };
        if let Some(lazy) = &mut self.lazy {
            if lazy.contains(object) {
                return Err(rt.raise(Exc::ValueError, "Circular reference detected"));
            }
            lazy.push(object);
            return Ok(Marker::Lazy);
        }
        let ident = int::from_i128(rt, object.id() as i128)?;
        if dict::contains(rt, markers, ident)? {
            return Err(rt.raise(Exc::ValueError, "Circular reference detected"));
        }
        dict::setitem(rt, markers, ident, object)?;
        Ok(Marker::Ident(ident))
    }

    /// Removes the marker [`Self::enter`] recorded for `object`.
    fn leave(&mut self, rt: &mut Rt, object: Value, marker: Marker) -> PyResult<()> {
        let Some(markers) = self.markers else {
            return Ok(());
        };
        let ident = match marker {
            Marker::None => return Ok(()),
            Marker::Lazy => {
                if let Some(lazy) = &mut self.lazy {
                    lazy.pop();
                    return Ok(());
                }
                int::from_i128(rt, object.id() as i128)?
            }
            Marker::Ident(ident) => ident,
        };
        dict::delitem(rt, markers, ident)
    }

    /// Stores the lazily kept markers in the markers dict, as `CPython` holds them now, and
    /// keeps them there from now on: called before anything that may run Python code.
    fn expose(&mut self, rt: &mut Rt) -> PyResult<()> {
        let (Some(markers), Some(lazy)) = (self.markers, self.lazy.take()) else {
            return Ok(());
        };
        for object in lazy.stack {
            let ident = int::from_i128(rt, object.id() as i128)?;
            dict::setitem(rt, markers, ident, object)?;
        }
        Ok(())
    }

    /// [`add_note`] for a failure inside a container: the note may run Python, which must
    /// find the markers `CPython` leaves behind (the containers still entered).
    fn note(&mut self, rt: &mut Rt, note: impl FnOnce(&mut Rt) -> PyResult<String>) -> Raised {
        if self.lazy.is_some() {
            let exception = rt.take_exception();
            if let Err(raised) = self.expose(rt) {
                return raised;
            }
            let _ = rt.raise_value(exception);
        }
        add_note(rt, note)
    }

    fn write_float(&mut self, number: f64) {
        if !self.numbers.enabled() {
            float::with_repr(number, |s| self.out.ascii(s.as_bytes()));
            return;
        }
        let spelling = self.numbers.get(number, |n, dst| float::with_repr(n, |text| {
            dst[..text.len()].copy_from_slice(text.as_bytes());
            text.len()
        }));
        self.out.ascii(spelling);
    }

    /// `encoder_listencode_obj`.
    fn object(&mut self, rt: &mut Rt, value: Value, level: usize) -> PyResult<()> {
        // The two commonest scalars are immediates, which no other test below can match.
        if value.is_float() {
            let number = value.as_f64();
            if number.is_finite() {
                self.write_float(number);
                return Ok(());
            }
        } else if value.is_int() {
            let mut buffer = [0_u8; 20];
            self.out
                .ascii(objects::json::format_i64(value.as_int(), &mut buffer));
            return Ok(());
        }
        if value.is_none() {
            self.out.ascii(b"null");
        } else if value == Value::TRUE {
            self.out.ascii(b"true");
        } else if value == Value::FALSE {
            self.out.ascii(b"false");
        } else if Gc::<string::Str>::downcast(value).is_some() {
            self.write_string(rt, value)?;
        } else if Gc::<list::List>::downcast(value).is_some()
            || Gc::<tuple::Tuple>::downcast(value).is_some()
        {
            // No list, tuple or dict is an int or a float, so the containers go first.
            rt.check_native_stack(RECURSION)?;
            self.sequence(rt, value, level)?;
        } else if let Some(mapping) = dict::storage(value) {
            rt.check_native_stack(RECURSION)?;
            self.mapping(rt, value, mapping, level)?;
        } else if is_int(rt, value) {
            self.write_int(rt, value)?;
        } else if let Some(number) = float::value(rt, value) {
            if number.is_finite() {
                self.write_float(number);
            } else {
                let text = self.nonfinite(rt, value, number)?;
                self.out.ascii(text.as_bytes());
            }
        } else {
            let marker = self.enter(rt, value)?;
            self.expose(rt)?;
            let replacement = rt.call(self.default, &[value])?;
            rt.check_native_stack(RECURSION)?;
            if self.object(rt, replacement, level).is_err() {
                return Err(self.note(rt, |rt| {
                    Ok(format!(
                        "when serializing {} object",
                        qualified_type_name(rt, value)?
                    ))
                }));
            }
            self.leave(rt, value, marker)?;
        }
        Ok(())
    }

    /// `encoder_listencode_list` for a list or tuple (subclasses included, items read
    /// directly as `PySequence_Fast` does).
    fn sequence(&mut self, rt: &mut Rt, value: Value, mut level: usize) -> PyResult<()> {
        let items = Gc::<list::List>::downcast(value);
        let fixed = Gc::<tuple::Tuple>::downcast(value);
        let length = || items.map_or_else(|| tuple::len(fixed.expect("tuple")), list::len);
        if length() == 0 {
            self.out.ascii(b"[]");
            return Ok(());
        }
        let marker = self.enter(rt, value)?;
        self.out.byte(b'[');
        if self.indented() {
            level += 1;
            self.ensure_indent(rt, level)?;
            self.write_newline_indent(level);
        }
        let mut index = 0;
        while index < length() {
            // A run of immediates runs no Python code, so their storage is read in place.
            let run = match items {
                // SAFETY: nothing below runs Python code or allocates on the heap, so the
                // list's storage stays as it is while the slice is read.
                Some(items) => self.immediates(unsafe { list::items_slice(&items) }, index, level),
                None => self.immediates(tuple::as_slice(&fixed.expect("tuple")), index, level),
            };
            if run != index {
                index = run;
                continue;
            }
            // A list may shrink while its items run Python code; the loop re-reads its size.
            let item = match items {
                Some(items) => match list::item_at(items, index) {
                    Some(item) => item,
                    None => break,
                },
                None => tuple::item(fixed.expect("tuple"), index),
            };
            if index != 0 {
                self.write_item_separator(level);
            }
            if self.object(rt, item, level).is_err() {
                return Err(self.note(rt, |rt| {
                    Ok(format!(
                        "when serializing {} item {index}",
                        qualified_type_name(rt, value)?
                    ))
                }));
            }
            index += 1;
        }
        self.leave(rt, value, marker)?;
        if self.indented() {
            level -= 1;
            self.write_newline_indent(level);
        }
        self.out.byte(b']');
        Ok(())
    }

    /// Writes the items of `items` from `index` on, each after its separator, while they are
    /// immediates whose encoding runs no Python code: finite floats, ints, `None` and the
    /// bools. Returns the index of the first other item, or the length.
    #[inline]
    fn immediates(&mut self, items: &[Value], mut index: usize, level: usize) -> usize {
        if !self.indented()
            && let Some(separator) = self.item_separator.short
            && let Output::Utf8(out) = &mut self.out
        {
            let (pair, len) = match separator {
                (first, Some(second)) => ([first, second], 2),
                (first, None) => ([first, 0], 1),
            };
            let nested = self.markers.is_none() || self.lazy.is_some();
            return immediates_into(out, &mut self.numbers, &pair[..len], items, index, nested, 0);
        }
        while let Some(&item) = items.get(index) {
            let literal: &[u8] = if item.is_none() {
                b"null"
            } else if item == Value::TRUE {
                b"true"
            } else if item == Value::FALSE {
                b"false"
            } else {
                b""
            };
            let finite_float = item.is_float() && item.as_f64().is_finite();
            if literal.is_empty() && !finite_float && !item.is_int() {
                break;
            }
            if index != 0 {
                self.write_item_separator(level);
            }
            if finite_float {
                self.write_float(item.as_f64());
            } else if item.is_int() {
                let mut buffer = [0_u8; 20];
                self.out
                    .ascii(objects::json::format_i64(item.as_int(), &mut buffer));
            } else {
                self.out.ascii(literal);
            }
            index += 1;
        }
        index
    }

    /// `encoder_listencode_dict`.
    fn mapping(
        &mut self,
        rt: &mut Rt,
        value: Value,
        mapping: Gc<dict::Dict>,
        mut level: usize,
    ) -> PyResult<()> {
        if dict::len(mapping) == 0 {
            self.out.ascii(b"{}");
            return Ok(());
        }
        let marker = self.enter(rt, value)?;
        self.out.byte(b'{');
        if self.indented() {
            level += 1;
            self.ensure_indent(rt, level)?;
        }
        let mut first = true;
        if self.sort_keys || !is_exact_mapping(rt, value) {
            // `items()` of a subclass and the comparisons of the sort may run Python.
            self.expose(rt)?;
            let items = mapping_items(rt, value, mapping)?;
            let items_list = Gc::<list::List>::downcast(items).expect("items list");
            if self.sort_keys {
                list::sort(rt, items_list, Value::NONE, false)?;
            }
            let mut index = 0;
            while let Some(item) = list::item_at(items_list, index) {
                let pair = Gc::<tuple::Tuple>::downcast(item).filter(|pair| tuple::len(*pair) == 2);
                let Some(pair) = pair else {
                    return Err(rt.raise(Exc::ValueError, "items must return 2-tuples"));
                };
                let key = tuple::item(pair, 0);
                let item_value = tuple::item(pair, 1);
                self.key_value(rt, &mut first, value, key, item_value, level)?;
                index += 1;
            }
        } else {
            let mut cursor = 0;
            while let Some((key, item_value)) = dict::next_item(mapping, &mut cursor) {
                self.key_value(rt, &mut first, value, key, item_value, level)?;
            }
        }
        self.leave(rt, value, marker)?;
        if self.indented() && !first {
            level -= 1;
            self.write_newline_indent(level);
        }
        self.out.byte(b'}');
        Ok(())
    }

    /// `encoder_encode_key_value`.
    fn key_value(
        &mut self,
        rt: &mut Rt,
        first: &mut bool,
        mapping: Value,
        key: Value,
        value: Value,
        level: usize,
    ) -> PyResult<()> {
        let key_text = if Gc::<string::Str>::downcast(key).is_some() {
            key
        } else if let Some(number) = float::value(rt, key) {
            if number.is_finite() {
                float::with_repr(number, |s| string::from_str(rt, s))?
            } else {
                let text = self.nonfinite(rt, key, number)?;
                string::from_str(rt, text)?
            }
        } else if key == Value::TRUE {
            intern::intern_static(rt, "true")?
        } else if key == Value::FALSE {
            intern::intern_static(rt, "false")?
        } else if key.is_none() {
            intern::intern_static(rt, "null")?
        } else if is_int(rt, key) {
            let exact = int::to_exact(rt, key)?;
            int::repr(rt, exact)?
        } else if self.skipkeys {
            return Ok(());
        } else {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "keys must be str, int, float, bool or None, not {}",
                    rt.type_name(key)
                ),
            ));
        };
        if *first {
            *first = false;
            if self.indented() {
                self.write_newline_indent(level);
            }
        } else {
            self.write_item_separator(level);
        }
        self.write_string(rt, key_text)?;
        self.key_separator.write(&mut self.out);
        if self.object(rt, value, level).is_err() {
            return Err(self.note(rt, |rt| {
                let shown = repr::repr(rt, key)?;
                let shown = Gc::<string::Str>::downcast(shown).expect("repr is a str");
                Ok(format!(
                    "when serializing {} item {}",
                    qualified_type_name(rt, mapping)?,
                    *shown
                ))
            }));
        }
        Ok(())
    }
}

/// How deep [`immediates_into`] encodes lists and tuples of immediates in line.
const NESTED_IMMEDIATES: usize = 4;

/// [`Encode::immediates`] into UTF-8 output without indentation, with a one- or
/// two-byte item `separator`: one capacity check per item. With `nested`, an exact list or
/// tuple (up to [`NESTED_IMMEDIATES`] deep) whose items are all such immediates is written in
/// line too: it cannot hold a container already being encoded, and while no Python code has
/// run (the markers are lazy or absent) its marker would be gone before anything could see
/// it.
fn immediates_into(
    out: &mut objects::json::Text,
    numbers: &mut objects::json::NumberSpellings,
    separator: &[u8],
    items: &[Value],
    mut index: usize,
    nested: bool,
    depth: usize,
) -> usize {
    while let Some(&item) = items.get(index) {
        let mut buffer = [0_u8; 20];
        let spelling: &[u8] = if item.is_float() {
            let number = item.as_f64();
            if !number.is_finite() {
                break;
            }
            if numbers.enabled() {
                numbers.get(number, |n, dst| {
                    float::with_repr(n, |text| {
                        dst[..text.len()].copy_from_slice(text.as_bytes());
                        text.len()
                    })
                })
            } else {
                // A document of distinct floats: formatted where it is written.
                if index != 0 {
                    out.ascii(separator);
                }
                float::with_repr(number, |text| out.ascii(text.as_bytes()));
                index += 1;
                continue;
            }
        } else if item.is_int() {
            objects::json::format_i64(item.as_int(), &mut buffer)
        } else if item.is_none() {
            b"null"
        } else if item == Value::TRUE {
            b"true"
        } else if item == Value::FALSE {
            b"false"
        } else if nested && depth < NESTED_IMMEDIATES {
            let (list_items, tuple_items) = (Gc::<list::List>::exact(item), Gc::<tuple::Tuple>::exact(item));
            let inner = match (&list_items, &tuple_items) {
                // SAFETY: nothing below runs Python code or allocates on the heap.
                (Some(inner), _) => unsafe { list::items_slice(inner) },
                (None, Some(inner)) => tuple::as_slice(inner),
                (None, None) => break,
            };
            let mark = out.len();
            if index != 0 {
                out.ascii(separator);
            }
            out.byte(b'[');
            if immediates_into(out, numbers, separator, inner, 0, true, depth + 1) != inner.len() {
                // An item that needs the general path: the whole container takes it.
                out.truncate(mark);
                break;
            }
            out.byte(b']');
            index += 1;
            continue;
        } else {
            break;
        };
        out.reserve(2 + spelling.len());
        // SAFETY: room for the separator and the spelling was reserved just above.
        unsafe {
            if index != 0 {
                out.ascii_reserved(separator);
            }
            out.ascii_reserved(spelling);
        }
        index += 1;
    }
    index
}

fn is_int(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool() || value.is_bigint() || rt.has_type_flags(value, TypeFlags::INT_SUBCLASS)
}

/// `PyAnyDict_CheckExact`: an exact `dict` or `frozendict`, whose items are read directly.
fn is_exact_mapping(rt: &Rt, value: Value) -> bool {
    Gc::<dict::Dict>::exact(value).is_some() || rt.is_exact(value, BuiltinType::FrozenDict)
}

/// `PyMapping_Items`: a fresh list of the items of an exact dict or frozendict, else
/// `list(m.items())`.
fn mapping_items(rt: &mut Rt, value: Value, mapping: Gc<dict::Dict>) -> PyResult<Value> {
    if is_exact_mapping(rt, value) {
        let result = list::from_slice(rt, &[])?;
        let items = Gc::<list::List>::downcast(result).expect("new list");
        let mut cursor = 0;
        while let Some((key, item)) = dict::next_item(mapping, &mut cursor) {
            let pair = tuple::from_slice(rt, &[key, item])?;
            list::append(rt, items, pair)?;
        }
        return Ok(result);
    }
    let name = intern::intern_static(rt, "items")?;
    let method = objects::attribute::getattr(rt, value, name)?;
    let output = call::call(rt, method, &[], Value::NONE)?;
    if Gc::<list::List>::exact(output).is_some() {
        // `method_output_as_list` returns an exact list itself, not a copy.
        return Ok(output);
    }
    let iterator = match container::iter(rt, output) {
        Ok(iterator) => iterator,
        Err(_) if rt.catch(Exc::TypeError) => {
            let owner = qualified_type_name(rt, value)?;
            let got = qualified_type_name(rt, output)?;
            return Err(rt.raise(
                Exc::TypeError,
                format!("{owner}.items() must return an iterable, not {got}"),
            ));
        }
        Err(raised) => return Err(raised),
    };
    let result = list::from_slice(rt, &[])?;
    list::extend(
        rt,
        Gc::<list::List>::downcast(result).expect("new list"),
        iterator,
    )?;
    Ok(result)
}

/// Converts a `p` (predicate) argument.
fn predicate(rt: &mut Rt, value: Value) -> PyResult<Value> {
    Ok(Value::from_bool(number::truthy(rt, value)?))
}

fn encoder_new(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    const NAME: &str = "make_encoder";
    let bound = Bound::new(rt, NAME, PARAMETERS, args, kwnames)?;
    let mut values = bound.values;
    for (index, parameter) in PARAMETERS.into_iter().enumerate() {
        let value = values[index];
        if value.is_missing() {
            return Err(missing(rt, NAME, parameter, index));
        }
        match index {
            KEY_SEPARATOR | ITEM_SEPARATOR if Gc::<string::Str>::downcast(value).is_none() => {
                let shown = if value.is_none() {
                    "None".to_owned()
                } else {
                    rt.type_name(value).to_string()
                };
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("{NAME}() argument {} must be str, not {shown}", index + 1),
                ));
            }
            SORT_KEYS | SKIPKEYS | ALLOW_NAN => values[index] = predicate(rt, value)?,
            _ => {}
        }
    }
    bound.finish(rt, NAME)?;
    let markers = values[MARKERS];
    if !markers.is_none() && Gc::<dict::Dict>::downcast(markers).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{NAME}() argument 1 must be dict or None, not {}",
                rt.type_name(markers)
            ),
        ));
    }
    let class = Gc::<Type>::downcast(class).expect("__new__ class");
    let encoder = native::alloc(rt, class, EncoderObject)?;
    for (index, &value) in values.iter().enumerate() {
        rt.fields(encoder)
            .expect("encoder instance")
            .set(rt, index, value);
    }
    Ok(encoder)
}

fn encoder_call(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    const NAME: &str = "_iterencode";
    let bound = Bound::new(rt, NAME, ["obj", "_current_indent_level"], args, kwnames)?;
    let [object, level] = bound.values;
    if object.is_missing() {
        return Err(missing(rt, NAME, "obj", 0));
    }
    if level.is_missing() {
        return Err(missing(rt, NAME, "_current_indent_level", 1));
    }
    let initial = number::index_isize(rt, level, Some(Exc::OverflowError))?;
    bound.finish(rt, NAME)?;
    let indent = field(rt, this, INDENT);
    let mut newline_indents = Vec::new();
    if !indent.is_none() {
        let mut newline = Output::new(1);
        newline.byte(b'\n');
        if initial != 0 {
            // `PySequence_Repeat(indent, initial)` (empty for a negative count).
            let Some(text) = Gc::<string::Str>::downcast(indent) else {
                return Err(repeat_error(rt, indent));
            };
            for _ in 0..initial {
                newline.text(text);
            }
        }
        newline_indents.push(newline);
    }
    let separator = |rt: &Rt, index: usize| {
        Separator::new(Gc::<string::Str>::downcast(field(rt, this, index)).expect("str"))
    };
    let markers = Gc::<dict::Dict>::downcast(field(rt, this, MARKERS));
    let mut encode = Encode {
        numbers: objects::json::NumberSpellings::default(),
        markers,
        lazy: markers
            .is_some_and(|markers| dict::len(markers) == 0)
            .then(LazyMarkers::default),
        default: field(rt, this, DEFAULT),
        encoder: field(rt, this, ENCODER),
        fast: fast_escape(field(rt, this, ENCODER)),
        indent,
        key_separator: separator(rt, KEY_SEPARATOR),
        item_separator: separator(rt, ITEM_SEPARATOR),
        sort_keys: field(rt, this, SORT_KEYS) == Value::TRUE,
        skipkeys: field(rt, this, SKIPKEYS) == Value::TRUE,
        allow_nan: field(rt, this, ALLOW_NAN) == Value::TRUE,
        newline_indents,
        out: Output::new(0),
    };
    if encode.object(rt, object, 0).is_err() {
        // `CPython` leaves the containers still entered in the markers.
        if encode.lazy.is_some() {
            let exception = rt.take_exception();
            encode.expose(rt)?;
            return Err(rt.raise_value(exception));
        }
        return Err(rt.raised());
    }
    let text = encode.out.finish(rt)?;
    tuple::from_slice(rt, &[text])
}

fn repeat_error(rt: &mut Rt, indent: Value) -> Raised {
    rt.raise(
        Exc::TypeError,
        format!("'{}' object can't be repeated", rt.type_name(indent)),
    )
}

static ENCODER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(encoder_new)),
    MethodDef::method("__call__", NativeFn::Keywords(encoder_call))
        .with_doc("Call self as a function."),
];

/// Creates the `_json.Encoder` type, published as `make_encoder`.
pub(super) fn install(vm: &mut VmThread) -> PyResult<Value> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "Encoder",
            module: "_json",
            doc: Some(
                "Encoder(markers, default, encoder, indent, key_separator, item_separator, sort_keys, skipkeys, allow_nan)",
            ),
            layout: native::layout(PARAMETERS.len() as u16),
            flags: TypeFlags::NONE,
            methods: ENCODER_METHODS,
        },
        &[],
    )?;
    let namespace = Gc::<dict::Dict>::downcast(ty.dict.get()).expect("type dict");
    for (index, member_name) in PARAMETERS.into_iter().enumerate().take(MEMBERS) {
        let name = intern::intern_static(&mut vm.rt, member_name)?;
        let member = descr::new_native_member(
            &mut vm.rt,
            ty,
            name,
            index as u16,
            MemberAccess::ReadOnly,
            name,
        )?;
        dict::setitem(&mut vm.rt, namespace, name, member)?;
    }
    slots::type_modified(&mut vm.rt, ty, slots::Change::Attribute)?;
    Ok(ty.value(&vm.rt))
}
