//! `_json.Encoder` (`make_encoder`): `CPython`'s one-shot JSON encoder, writing every
//! fragment into one code-point buffer.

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
    Bound, FastEscape, add_note, escape_ascii_into, escape_into, fast_escape, missing,
    qualified_type_name,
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

fn push_ascii(out: &mut Vec<u32>, text: &str) {
    out.extend(text.bytes().map(u32::from));
}

fn push_str(out: &mut Vec<u32>, text: Gc<string::Str>) {
    out.extend(string::code_points(text));
}

/// One encoder call's configuration and output.
struct Encode {
    markers: Option<Gc<dict::Dict>>,
    default: Value,
    encoder: Value,
    fast: Option<FastEscape>,
    indent: Value,
    key_separator: Vec<u32>,
    item_separator: Vec<u32>,
    sort_keys: bool,
    skipkeys: bool,
    allow_nan: bool,
    /// `'\n' + indent * (initial + k)` for each nesting depth `k` reached so far.
    newline_indents: Vec<Vec<u32>>,
    out: Vec<u32>,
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
            push_str(&mut next, indent);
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
        out.extend_from_slice(&newline_indents[level]);
    }

    /// Writes the separator between items at `level` (with its newline indent when indented).
    fn write_item_separator(&mut self, level: usize) {
        self.out.extend_from_slice(&self.item_separator);
        if self.indented() {
            self.write_newline_indent(level);
        }
    }

    /// `encoder_encode_string`, appended directly.
    fn write_string(&mut self, rt: &mut Rt, text: Value) -> PyResult<()> {
        match (self.fast, Gc::<string::Str>::downcast(text)) {
            (Some(FastEscape::Ascii), Some(text)) => escape_ascii_into(text, &mut self.out),
            (Some(FastEscape::Unicode), Some(text)) => escape_into(text, &mut self.out),
            _ => {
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
                push_str(&mut self.out, encoded);
            }
        }
        Ok(())
    }

    /// `encoder_encode_float` as text.
    fn float_text(&self, rt: &mut Rt, value: Value) -> PyResult<String> {
        let number = float::value_of(rt, value);
        if number.is_finite() {
            return Ok(float::repr_text(number));
        }
        if !self.allow_nan {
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
        }
        .to_owned())
    }

    /// `int.__repr__` of any int instance.
    fn write_int(&mut self, rt: &mut Rt, value: Value) -> PyResult<()> {
        if value.is_int() {
            let mut buffer = [0_u8; 20];
            push_ascii(&mut self.out, format_i64(value.as_int(), &mut buffer));
            return Ok(());
        }
        let exact = int::to_exact(rt, value)?;
        let text = int::repr(rt, exact)?;
        push_str(
            &mut self.out,
            Gc::<string::Str>::downcast(text).expect("int repr"),
        );
        Ok(())
    }

    /// Adds the identity of `object` to the markers, failing on a cycle.
    fn enter(&self, rt: &mut Rt, object: Value) -> PyResult<Option<Value>> {
        let Some(markers) = self.markers else {
            return Ok(None);
        };
        let ident = int::from_i128(rt, object.id() as i128)?;
        if dict::contains(rt, markers, ident)? {
            return Err(rt.raise(Exc::ValueError, "Circular reference detected"));
        }
        dict::setitem(rt, markers, ident, object)?;
        Ok(Some(ident))
    }

    fn leave(&self, rt: &mut Rt, ident: Option<Value>) -> PyResult<()> {
        match (self.markers, ident) {
            (Some(markers), Some(ident)) => dict::delitem(rt, markers, ident),
            _ => Ok(()),
        }
    }

    /// `encoder_listencode_obj`.
    fn object(&mut self, rt: &mut Rt, value: Value, level: usize) -> PyResult<()> {
        if value.is_none() {
            push_ascii(&mut self.out, "null");
        } else if value == Value::TRUE {
            push_ascii(&mut self.out, "true");
        } else if value == Value::FALSE {
            push_ascii(&mut self.out, "false");
        } else if Gc::<string::Str>::downcast(value).is_some() {
            self.write_string(rt, value)?;
        } else if is_int(rt, value) {
            self.write_int(rt, value)?;
        } else if float::value(rt, value).is_some() {
            let text = self.float_text(rt, value)?;
            push_ascii(&mut self.out, &text);
        } else if Gc::<list::List>::downcast(value).is_some()
            || Gc::<tuple::Tuple>::downcast(value).is_some()
        {
            rt.check_native_stack(RECURSION)?;
            self.sequence(rt, value, level)?;
        } else if let Some(mapping) = dict::storage(value) {
            rt.check_native_stack(RECURSION)?;
            self.mapping(rt, value, mapping, level)?;
        } else {
            let ident = self.enter(rt, value)?;
            let replacement = rt.call(self.default, &[value])?;
            rt.check_native_stack(RECURSION)?;
            if self.object(rt, replacement, level).is_err() {
                return Err(add_note(rt, |rt| {
                    Ok(format!(
                        "when serializing {} object",
                        qualified_type_name(rt, value)?
                    ))
                }));
            }
            self.leave(rt, ident)?;
        }
        Ok(())
    }

    /// `encoder_listencode_list` for a list or tuple (subclasses included, items read
    /// directly as `PySequence_Fast` does).
    fn sequence(&mut self, rt: &mut Rt, value: Value, mut level: usize) -> PyResult<()> {
        let length = |value: Value| {
            Gc::<list::List>::downcast(value).map_or_else(
                || tuple::len(Gc::<tuple::Tuple>::downcast(value).expect("tuple")),
                list::len,
            )
        };
        if length(value) == 0 {
            push_ascii(&mut self.out, "[]");
            return Ok(());
        }
        let ident = self.enter(rt, value)?;
        self.out.push(u32::from(b'['));
        if self.indented() {
            level += 1;
            self.ensure_indent(rt, level)?;
            self.write_newline_indent(level);
        }
        let mut index = 0;
        while index < length(value) {
            // A list may shrink while its items run Python code; the loop re-reads its size.
            let item = match Gc::<list::List>::downcast(value) {
                Some(items) => match list::item_at(items, index) {
                    Some(item) => item,
                    None => break,
                },
                None => tuple::item(Gc::<tuple::Tuple>::downcast(value).expect("tuple"), index),
            };
            if index != 0 {
                self.write_item_separator(level);
            }
            if self.object(rt, item, level).is_err() {
                return Err(add_note(rt, |rt| {
                    Ok(format!(
                        "when serializing {} item {index}",
                        qualified_type_name(rt, value)?
                    ))
                }));
            }
            index += 1;
        }
        self.leave(rt, ident)?;
        if self.indented() {
            level -= 1;
            self.write_newline_indent(level);
        }
        self.out.push(u32::from(b']'));
        Ok(())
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
            push_ascii(&mut self.out, "{}");
            return Ok(());
        }
        let ident = self.enter(rt, value)?;
        self.out.push(u32::from(b'{'));
        if self.indented() {
            level += 1;
            self.ensure_indent(rt, level)?;
        }
        let mut first = true;
        if self.sort_keys || !is_exact_mapping(rt, value) {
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
        self.leave(rt, ident)?;
        if self.indented() && !first {
            level -= 1;
            self.write_newline_indent(level);
        }
        self.out.push(u32::from(b'}'));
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
        } else if float::value(rt, key).is_some() {
            let text = self.float_text(rt, key)?;
            string::from_str(rt, &text)?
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
        let Self {
            key_separator, out, ..
        } = self;
        out.extend_from_slice(key_separator);
        if self.object(rt, value, level).is_err() {
            return Err(add_note(rt, |rt| {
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

fn is_int(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool() || value.is_bigint() || rt.has_type_flags(value, TypeFlags::INT_SUBCLASS)
}

/// The decimal text of `value`, written at the end of `buffer`.
fn format_i64(value: i64, buffer: &mut [u8; 20]) -> &str {
    let mut at = buffer.len();
    let mut magnitude = value.unsigned_abs();
    loop {
        at -= 1;
        buffer[at] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if value < 0 {
        at -= 1;
        buffer[at] = b'-';
    }
    core::str::from_utf8(&buffer[at..]).expect("ASCII digits")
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
    let mut newline = vec![u32::from(b'\n')];
    if !indent.is_none() && initial != 0 {
        // `PySequence_Repeat(indent, initial)` (empty for a negative count) after the newline.
        let Some(text) = Gc::<string::Str>::downcast(indent) else {
            return Err(repeat_error(rt, indent));
        };
        for _ in 0..initial {
            push_str(&mut newline, text);
        }
    }
    let separator = |rt: &Rt, index: usize| {
        string::code_points(Gc::<string::Str>::downcast(field(rt, this, index)).expect("str"))
            .collect::<Vec<u32>>()
    };
    let mut encode = Encode {
        markers: Gc::<dict::Dict>::downcast(field(rt, this, MARKERS)),
        default: field(rt, this, DEFAULT),
        encoder: field(rt, this, ENCODER),
        fast: fast_escape(field(rt, this, ENCODER)),
        indent,
        key_separator: separator(rt, KEY_SEPARATOR),
        item_separator: separator(rt, ITEM_SEPARATOR),
        sort_keys: field(rt, this, SORT_KEYS) == Value::TRUE,
        skipkeys: field(rt, this, SKIPKEYS) == Value::TRUE,
        allow_nan: field(rt, this, ALLOW_NAN) == Value::TRUE,
        newline_indents: vec![newline],
        out: Vec::new(),
    };
    encode.object(rt, object, 0)?;
    let text = string::from_code_points(rt, &encode.out)?;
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
