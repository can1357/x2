//! The native `unicodedata` module over the `unicode` crate's generated tables.
//!
//! Module functions and `unicodedata.UCD` methods share one method table, as in
//! `CPython`: the receiver is the module for the current database and the
//! `ucd_3_2_0` instance for the Unicode 3.2.0 view. The `_ucnhash_CAPI` capsule is
//! not exported: it only carries C function pointers for `CPython`'s own C code, and
//! x2 resolves `\N{...}` escapes and `namereplace` through the `unicode` crate.
//!
//! The 3.15 additions (`block`, the grapheme properties, `isxidstart`,
//! `isxidcontinue` and `iter_graphemes`) are module functions only: `ucd_3_2_0`
//! does not have them. `iter_graphemes` returns a `GraphemeBreakIterator` of
//! `Segment` objects; neither type is a module attribute.

use abi::Value;
use objects::descr::{self, MemberAccess};
use objects::native::{self, NativeObject};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, buffer, bytes, dict, intern, slots,
    string,
};
use unicode::normalization::{self, Form, QuickCheck, Version};
use unicode::ucd_3_2_0;
use vm::{TypeKey, VmThread};

use super::clinic;

/// `CPython`'s `NAME_MAXLEN`: longer `lookup` arguments raise `KeyError('name too long')`.
const NAME_MAXLEN: usize = 256;

/// The payload of the `ucd_3_2_0` instance; the only `UCD` instance that exists.
struct OldDatabase;

// SAFETY: the payload is a unit struct with no GC references, owned resources or destructor.
unsafe impl NativeObject for OldDatabase {}

/// The database a function answers from, chosen by its receiver.
fn version(this: Value) -> Version {
    if native::get::<OldDatabase>(&this).is_some() {
        Version::Unicode3_2_0
    } else {
        Version::Current
    }
}

/// Converts clinic's `int(accept={str})` argument: exactly one code point.
///
/// `position` is `None` for single-argument functions, whose messages omit it.
fn character(rt: &mut Rt, function: &str, position: Option<usize>, value: Value) -> PyResult<u32> {
    let argument = position.map_or_else(|| "argument".to_owned(), |n| format!("argument {n}"));
    if let Some(text) = Gc::<string::Str>::downcast(value) {
        if string::len(text) == 1 {
            return Ok(string::code_point_at(text, 0));
        }
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}(): {argument} must be a unicode character, not a string of length {}",
                string::len(text)
            ),
        ));
    }
    let type_name = if value.is_none() {
        "None".to_owned()
    } else {
        rt.type_name(value).to_string()
    };
    Err(rt.raise(
        Exc::TypeError,
        format!("{function}() {argument} must be a unicode character, not {type_name}"),
    ))
}

/// Converts clinic's `unicode` argument.
fn text_argument(
    rt: &mut Rt,
    function: &str,
    position: usize,
    value: Value,
) -> PyResult<Gc<string::Str>> {
    if let Some(text) = Gc::<string::Str>::downcast(value) {
        return Ok(text);
    }
    let type_name = if value.is_none() {
        "None".to_owned()
    } else {
        rt.type_name(value).to_string()
    };
    Err(rt.raise(
        Exc::TypeError,
        format!("{function}() argument {position} must be str, not {type_name}"),
    ))
}

fn small_int(value: u8) -> Value {
    Value::int(i64::from(value)).expect("small int")
}

fn category(rt: &mut Rt, this: Value, chr: Value) -> PyResult<Value> {
    let cp = character(rt, "category", None, chr)?;
    let category = match version(this) {
        Version::Current => unicode::category(cp),
        Version::Unicode3_2_0 => ucd_3_2_0::category(cp),
    };
    intern::intern_static(rt, category.as_str())
}

fn bidirectional(rt: &mut Rt, this: Value, chr: Value) -> PyResult<Value> {
    let cp = character(rt, "bidirectional", None, chr)?;
    let class = match version(this) {
        Version::Current => unicode::bidirectional(cp),
        Version::Unicode3_2_0 => ucd_3_2_0::bidirectional(cp),
    };
    intern::intern_static(rt, class)
}

fn combining(rt: &mut Rt, this: Value, chr: Value) -> PyResult<Value> {
    let cp = character(rt, "combining", None, chr)?;
    Ok(small_int(match version(this) {
        Version::Current => unicode::combining(cp),
        Version::Unicode3_2_0 => ucd_3_2_0::combining(cp),
    }))
}

fn mirrored(rt: &mut Rt, this: Value, chr: Value) -> PyResult<Value> {
    let cp = character(rt, "mirrored", None, chr)?;
    let mirrored = match version(this) {
        Version::Current => unicode::mirrored(cp),
        Version::Unicode3_2_0 => ucd_3_2_0::mirrored(cp),
    };
    Ok(small_int(u8::from(mirrored)))
}

fn east_asian_width(rt: &mut Rt, this: Value, chr: Value) -> PyResult<Value> {
    let cp = character(rt, "east_asian_width", None, chr)?;
    let width = match version(this) {
        Version::Current => unicode::east_asian_width(cp),
        Version::Unicode3_2_0 => ucd_3_2_0::east_asian_width(cp),
    };
    intern::intern_static(rt, width)
}

fn decomposition(rt: &mut Rt, this: Value, chr: Value) -> PyResult<Value> {
    let cp = character(rt, "decomposition", None, chr)?;
    let text = match version(this) {
        Version::Current => unicode::decomposition(cp),
        Version::Unicode3_2_0 => ucd_3_2_0::decomposition(cp),
    };
    string::from_str(rt, text)
}

/// The value, or `default`, or `ValueError(message)` when neither exists.
fn or_default(
    rt: &mut Rt,
    value: Option<Value>,
    args: &[Value],
    message: &'static str,
) -> PyResult<Value> {
    match (value, args.get(1)) {
        (Some(value), _) => Ok(value),
        (None, Some(&default)) => Ok(default),
        (None, None) => Err(rt.raise(Exc::ValueError, message)),
    }
}

fn decimal(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let cp = character(rt, "decimal", Some(1), args[0])?;
    let value = match version(this) {
        Version::Current => unicode::decimal(cp),
        Version::Unicode3_2_0 => ucd_3_2_0::decimal(cp),
    };
    or_default(rt, value.map(small_int), args, "not a decimal")
}

fn digit(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let cp = character(rt, "digit", Some(1), args[0])?;
    let value = match version(this) {
        Version::Current => unicode::digit(cp),
        Version::Unicode3_2_0 => ucd_3_2_0::digit(cp),
    };
    or_default(rt, value.map(small_int), args, "not a digit")
}

fn numeric(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let cp = character(rt, "numeric", Some(1), args[0])?;
    let value = match version(this) {
        Version::Current => unicode::numeric(cp).map(unicode::Rational::to_f64),
        Version::Unicode3_2_0 => ucd_3_2_0::numeric(cp),
    };
    or_default(
        rt,
        value.map(Value::from_f64),
        args,
        "not a numeric character",
    )
}

fn name(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let cp = character(rt, "name", Some(1), args[0])?;
    let name = match version(this) {
        Version::Current => unicode::name(cp),
        Version::Unicode3_2_0 => ucd_3_2_0::name(cp),
    };
    let value = match name {
        Some(name) => Some(string::from_str(rt, name.as_str())?),
        None => None,
    };
    or_default(rt, value, args, "no such name")
}

/// The UTF-8 bytes of clinic's `str(accept={str, robuffer}, zeroes=True)` argument.
fn name_bytes(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    if let Some(text) = Gc::<string::Str>::downcast(value) {
        return string::encode(rt, text, Value::MISSING, Value::MISSING);
    }
    if let Some(data) = Gc::<bytes::Bytes>::downcast(value) {
        return Ok(bytes::as_bytes(&data).to_vec());
    }
    // Any other buffer exporter is rejected; non-exporters raise the buffer protocol's error.
    drop(buffer::get(rt, value, buffer::BufferFlags::SIMPLE)?);
    Err(rt.raise(
        Exc::TypeError,
        format!(
            "lookup() argument must be read-only bytes-like object, not {}",
            rt.type_name(value)
        ),
    ))
}

fn lookup(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let data = name_bytes(rt, name)?;
    if data.len() > NAME_MAXLEN {
        return Err(rt.raise(Exc::KeyError, "name too long"));
    }
    let legacy = version(this) == Version::Unicode3_2_0;
    if let Ok(text) = core::str::from_utf8(&data) {
        let found = if legacy {
            unicode::lookup_canonical(text)
        } else {
            unicode::lookup(text)
        };
        if let Some(cp) = found {
            return string::from_code_points(rt, &[cp]);
        }
        // Unicode 3.2.0 has no named sequences.
        if !legacy && let Some(sequence) = unicode::named_sequence(text) {
            return string::from_code_points(rt, sequence);
        }
    }
    // `%s` formatting stops at the first NUL and decodes with replacement.
    let end = data
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(data.len());
    let shown = String::from_utf8_lossy(&data[..end]);
    let message = format!("undefined character name '{shown}'");
    let message = string::from_str(rt, &message)?;
    Err(rt.raise(Exc::KeyError, message))
}

/// The two `(form, unistr)` arguments of `normalize` and `is_normalized`.
fn form_arguments(
    rt: &mut Rt,
    function: &str,
    args: &[Value],
) -> PyResult<(Option<Form>, Gc<string::Str>)> {
    let form = text_argument(rt, function, 1, args[0])?;
    let input = text_argument(rt, function, 2, args[1])?;
    let form = string::is_ascii(form)
        .then(|| form.to_string())
        .and_then(|name| Form::from_name(&name));
    Ok((form, input))
}

fn invalid_form(rt: &mut Rt) -> objects::Raised {
    rt.raise(Exc::ValueError, "invalid normalization form")
}

fn normalize(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (form, input) = form_arguments(rt, "normalize", args)?;
    let exact = rt.is_exact(args[1], objects::BuiltinType::Str);
    let points: Vec<u32> = string::code_points(input).collect();
    let unchanged = |rt: &mut Rt| {
        // `PyUnicode_FromObject`: the input itself when exact, else an exact copy.
        if exact {
            Ok(args[1])
        } else {
            string::from_code_points(rt, &points)
        }
    };
    if points.is_empty() {
        // CPython special-cases empty input before validating the form.
        return unchanged(rt);
    }
    let Some(form) = form else {
        return Err(invalid_form(rt));
    };
    let version = version(this);
    if version == Version::Current
        && normalization::quick_check(form, &points, true) == QuickCheck::Yes
    {
        return unchanged(rt);
    }
    let mut output = Vec::with_capacity(points.len());
    normalization::normalize(form, version, &points, &mut output);
    string::from_code_points(rt, &output)
}

fn is_normalized(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (form, input) = form_arguments(rt, "is_normalized", args)?;
    if string::len(input) == 0 {
        return Ok(Value::TRUE);
    }
    let Some(form) = form else {
        return Err(invalid_form(rt));
    };
    let points: Vec<u32> = string::code_points(input).collect();
    let version = version(this);
    let answer = match version {
        Version::Current => normalization::quick_check(form, &points, false),
        // CPython disables the quick check for the 3.2.0 view.
        Version::Unicode3_2_0 => QuickCheck::Maybe,
    };
    let normalized = match answer {
        QuickCheck::Yes => true,
        QuickCheck::No => false,
        QuickCheck::Maybe => {
            let mut output = Vec::with_capacity(points.len());
            normalization::normalize(form, version, &points, &mut output);
            output == points
        }
    };
    Ok(Value::from_bool(normalized))
}

const fn with_default(f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> NativeFn {
    NativeFn::Positional { min: 1, max: 2, f }
}

const fn two(f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> NativeFn {
    NativeFn::Positional { min: 2, max: 2, f }
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("decimal", with_default(decimal))
        .with_doc("decimal($self, chr, default=<unrepresentable>, /)\n--\n\nConverts a Unicode character into its equivalent decimal value.\n\nReturns the decimal value assigned to the character chr as integer.\nIf no such value is defined, default is returned, or, if not given,\nValueError is raised."),
    MethodDef::method("digit", with_default(digit))
        .with_doc("digit($self, chr, default=<unrepresentable>, /)\n--\n\nConverts a Unicode character into its equivalent digit value.\n\nReturns the digit value assigned to the character chr as integer.\nIf no such value is defined, default is returned, or, if not given,\nValueError is raised."),
    MethodDef::method("numeric", with_default(numeric))
        .with_doc("numeric($self, chr, default=<unrepresentable>, /)\n--\n\nConverts a Unicode character into its equivalent numeric value.\n\nReturns the numeric value assigned to the character chr as float.\nIf no such value is defined, default is returned, or, if not given,\nValueError is raised."),
    MethodDef::method("category", NativeFn::OneArg(category))
        .with_doc("category($self, chr, /)\n--\n\nReturns the general category assigned to the character chr as string."),
    MethodDef::method("bidirectional", NativeFn::OneArg(bidirectional))
        .with_doc("bidirectional($self, chr, /)\n--\n\nReturns the bidirectional class assigned to the character chr as string.\n\nIf no such value is defined, an empty string is returned."),
    MethodDef::method("combining", NativeFn::OneArg(combining))
        .with_doc("combining($self, chr, /)\n--\n\nReturns the canonical combining class assigned to the character chr as integer.\n\nReturns 0 if no combining class is defined."),
    MethodDef::method("mirrored", NativeFn::OneArg(mirrored))
        .with_doc("mirrored($self, chr, /)\n--\n\nReturns the mirrored property assigned to the character chr as integer.\n\nReturns 1 if the character has been identified as a \"mirrored\"\ncharacter in bidirectional text, 0 otherwise."),
    MethodDef::method("east_asian_width", NativeFn::OneArg(east_asian_width))
        .with_doc("east_asian_width($self, chr, /)\n--\n\nReturns the east asian width assigned to the character chr as string."),
    MethodDef::method("decomposition", NativeFn::OneArg(decomposition))
        .with_doc("decomposition($self, chr, /)\n--\n\nReturns the character decomposition mapping assigned to the character chr as string.\n\nAn empty string is returned in case no such mapping is defined."),
    MethodDef::method("name", with_default(name))
        .with_doc("name($self, chr, default=<unrepresentable>, /)\n--\n\nReturns the name assigned to the character chr as a string.\n\nIf no name is defined, default is returned, or, if not given,\nValueError is raised."),
    MethodDef::method("lookup", NativeFn::OneArg(lookup))
        .with_doc("lookup($self, name, /)\n--\n\nLook up character by name.\n\nIf a character with the given name is found, return the\ncorresponding character.  If not found, KeyError is raised."),
    MethodDef::method("is_normalized", two(is_normalized))
        .with_doc("is_normalized($self, form, unistr, /)\n--\n\nReturn whether the Unicode string unistr is in the normal form 'form'.\n\nValid values for form are 'NFC', 'NFKC', 'NFD', and 'NFKD'."),
    MethodDef::method("normalize", two(normalize))
        .with_doc("normalize($self, form, unistr, /)\n--\n\nReturn the normal form 'form' for the Unicode string unistr.\n\nValid values for form are 'NFC', 'NFKC', 'NFD', and 'NFKD'."),
];

/// Identity of `unicodedata.GraphemeBreakIterator`.
static GRAPHEME_ITERATOR: TypeKey = TypeKey::new("unicodedata.GraphemeBreakIterator");
/// Identity of `unicodedata.Segment`.
static SEGMENT: TypeKey = TypeKey::new("unicodedata.Segment");

/// The payload of a `GraphemeBreakIterator`: fields are the text, the next start and the end.
struct GraphemeIterator;

// SAFETY: the payload is a unit struct with no GC references, owned resources or destructor.
unsafe impl NativeObject for GraphemeIterator {}

/// The payload of a `Segment`: fields are `start`, `end` and the segmented text.
struct Segment;

// SAFETY: the payload is a unit struct with no GC references, owned resources or destructor.
unsafe impl NativeObject for Segment {}

const ITERATOR_TEXT: usize = 0;
const ITERATOR_POSITION: usize = 1;
const ITERATOR_END: usize = 2;
const SEGMENT_START: usize = 0;
const SEGMENT_END: usize = 1;
const SEGMENT_TEXT: usize = 2;

fn block(rt: &mut Rt, _: Value, chr: Value) -> PyResult<Value> {
    let cp = character(rt, "block", None, chr)?;
    intern::intern_static(rt, unicode::block(cp))
}

fn grapheme_cluster_break(rt: &mut Rt, _: Value, chr: Value) -> PyResult<Value> {
    let cp = character(rt, "grapheme_cluster_break", None, chr)?;
    intern::intern_static(rt, unicode::grapheme_cluster_break(cp).as_str())
}

fn indic_conjunct_break(rt: &mut Rt, _: Value, chr: Value) -> PyResult<Value> {
    let cp = character(rt, "indic_conjunct_break", None, chr)?;
    intern::intern_static(rt, unicode::indic_conjunct_break(cp).as_str())
}

fn extended_pictographic(rt: &mut Rt, _: Value, chr: Value) -> PyResult<Value> {
    let cp = character(rt, "extended_pictographic", None, chr)?;
    Ok(Value::from_bool(unicode::extended_pictographic(cp)))
}

fn isxidstart(rt: &mut Rt, _: Value, chr: Value) -> PyResult<Value> {
    let cp = character(rt, "isxidstart", None, chr)?;
    Ok(Value::from_bool(unicode::is_xid_start(cp)))
}

fn isxidcontinue(rt: &mut Rt, _: Value, chr: Value) -> PyResult<Value> {
    let cp = character(rt, "isxidcontinue", None, chr)?;
    Ok(Value::from_bool(unicode::is_xid_continue(cp)))
}

/// `CPython`'s `ADJUST_INDICES`: negative indices count from the end, then clamp.
fn adjust(index: isize, len: usize) -> usize {
    if index < 0 {
        index.saturating_add_unsigned(len).max(0) as usize
    } else {
        (index as usize).min(len)
    }
}

fn small_index(rt: &mut Rt, index: usize) -> PyResult<Value> {
    objects::int::from_i64(rt, index as i64)
}

fn index_field(rt: &Rt, this: Value, field: usize) -> usize {
    let value = rt.fields(this).expect("native fields").get(field);
    objects::int::to_i64(value).expect("stored index") as usize
}

fn iter_graphemes(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = text_argument(rt, "iter_graphemes", 1, args[0])?;
    let start = clinic::ssize(rt, args.get(1).copied().unwrap_or(Value::MISSING), 0)?;
    let end = clinic::ssize(
        rt,
        args.get(2).copied().unwrap_or(Value::MISSING),
        isize::MAX,
    )?;
    let len = string::len(text);
    let (start, end) = (adjust(start, len), adjust(end, len));
    // SAFETY: native functions are only entered with the runtime of a VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm
        .registered_type(&GRAPHEME_ITERATOR)
        .expect("unicodedata initialized");
    let iterator = native::alloc(&mut vm.rt, ty, GraphemeIterator)?;
    let start = small_index(&mut vm.rt, start)?;
    let end = small_index(&mut vm.rt, end)?;
    let fields = vm.rt.fields(iterator).expect("iterator fields");
    fields.set(&vm.rt, ITERATOR_TEXT, text.value(&vm.rt));
    fields.set(&vm.rt, ITERATOR_POSITION, start);
    fields.set(&vm.rt, ITERATOR_END, end);
    Ok(iterator)
}

const fn iterator_self(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

fn iterator_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let start = index_field(rt, this, ITERATOR_POSITION);
    let end = index_field(rt, this, ITERATOR_END);
    if start >= end {
        return Err(rt.raise(Exc::StopIteration, objects::ErrArg::Empty));
    }
    let text_value = rt.fields(this).expect("iterator fields").get(ITERATOR_TEXT);
    let text = Gc::<string::Str>::downcast(text_value).expect("iterator text");
    let boundary = unicode::grapheme::next_boundary(|i| string::code_point_at(text, i), start, end);
    let start_value = small_index(rt, start)?;
    let end_value = small_index(rt, boundary)?;
    rt.fields(this)
        .expect("iterator fields")
        .set(rt, ITERATOR_POSITION, end_value);
    // SAFETY: native functions are only entered with the runtime of a VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm
        .registered_type(&SEGMENT)
        .expect("unicodedata initialized");
    let segment = native::alloc(&mut vm.rt, ty, Segment)?;
    let fields = vm.rt.fields(segment).expect("segment fields");
    fields.set(&vm.rt, SEGMENT_START, start_value);
    fields.set(&vm.rt, SEGMENT_END, end_value);
    fields.set(&vm.rt, SEGMENT_TEXT, text_value);
    Ok(segment)
}

fn segment_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let start = index_field(rt, this, SEGMENT_START);
    let end = index_field(rt, this, SEGMENT_END);
    string::from_str(rt, &format!("<Segment {start}:{end}>"))
}

fn segment_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let start = index_field(rt, this, SEGMENT_START);
    let end = index_field(rt, this, SEGMENT_END);
    let text = rt.fields(this).expect("segment fields").get(SEGMENT_TEXT);
    let text = Gc::<string::Str>::downcast(text).expect("segment text");
    string::substring(rt, text, start, end)
}

static ITERATOR_METHODS: &[MethodDef] = &[
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(iterator_next)),
];

static SEGMENT_METHODS: &[MethodDef] = &[
    MethodDef::method("__repr__", NativeFn::NoArgs(segment_repr)),
    MethodDef::method("__str__", NativeFn::NoArgs(segment_str)),
];

static MODULE_FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("block", NativeFn::OneArg(block))
        .with_doc("block($module, chr, /)\n--\n\nReturn block assigned to the character chr."),
    MethodDef::method("extended_pictographic", NativeFn::OneArg(extended_pictographic))
        .with_doc("extended_pictographic($module, chr, /)\n--\n\nReturns the Extended_Pictographic property assigned to the character, as boolean."),
    MethodDef::method("grapheme_cluster_break", NativeFn::OneArg(grapheme_cluster_break))
        .with_doc("grapheme_cluster_break($module, chr, /)\n--\n\nReturns the Grapheme_Cluster_Break property assigned to the character."),
    MethodDef::method("indic_conjunct_break", NativeFn::OneArg(indic_conjunct_break))
        .with_doc("indic_conjunct_break($module, chr, /)\n--\n\nReturns the Indic_Conjunct_Break property assigned to the character."),
    MethodDef::method("isxidcontinue", NativeFn::OneArg(isxidcontinue))
        .with_doc("isxidcontinue($module, chr, /)\n--\n\nReturn True if the character has the XID_Continue property, else False."),
    MethodDef::method("isxidstart", NativeFn::OneArg(isxidstart))
        .with_doc("isxidstart($module, chr, /)\n--\n\nReturn True if the character has the XID_Start property, else False."),
    MethodDef::method("iter_graphemes", NativeFn::Positional { min: 1, max: 3, f: iter_graphemes })
        .with_doc("iter_graphemes($module, unistr, start=0, end=sys.maxsize, /)\n--\n\nReturns an iterator to iterate over grapheme clusters.\n\nIt uses extended grapheme cluster rules from TR29."),
];

/// Creates a non-instantiable `unicodedata` type with read-only native members.
fn private_type(
    vm: &mut VmThread,
    name: &'static str,
    fields: u16,
    methods: &'static [MethodDef],
    members: &[(&'static str, u16)],
) -> PyResult<Gc<objects::Type>> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name,
            module: "unicodedata",
            doc: None,
            layout: native::layout(fields),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods,
        },
        &[],
    )?;
    let namespace = Gc::<dict::Dict>::downcast(ty.dict.get()).expect("type dict");
    for &(member, index) in members {
        let member_name = intern::intern_static(&mut vm.rt, member)?;
        let descriptor = descr::new_native_member(
            &mut vm.rt,
            ty,
            member_name,
            index,
            MemberAccess::ReadOnly,
            Value::NONE,
        )?;
        dict::setitem(&mut vm.rt, namespace, member_name, descriptor)?;
    }
    if !members.is_empty() {
        slots::type_modified(&mut vm.rt, ty, slots::Change::Attribute)?;
    }
    Ok(ty)
}

/// Creates `unicodedata`, its `UCD` type and the `ucd_3_2_0` database view.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "unicodedata")?;
    let doc = string::from_str(
        &mut vm.rt,
        "This module provides access to the Unicode Character Database which\ndefines character properties for all Unicode characters. The data in\nthis database is based on the UnicodeData.txt file version\n17.0.0 which is publicly available from ftp://ftp.unicode.org/.\n\nThe module uses the same names and symbols as defined by the\nUnicodeData File Format 17.0.0.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    let ucd = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "UCD",
            module: "unicodedata",
            doc: None,
            layout: native::layout(1),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: METHODS,
        },
        &[],
    )?;
    let member_name = intern::intern_static(&mut vm.rt, "unidata_version")?;
    let member = descr::new_native_member(
        &mut vm.rt,
        ucd,
        member_name,
        0,
        MemberAccess::ReadOnly,
        Value::NONE,
    )?;
    let namespace = Gc::<dict::Dict>::downcast(ucd.dict.get()).expect("type dict");
    dict::setitem(&mut vm.rt, namespace, member_name, member)?;
    slots::type_modified(&mut vm.rt, ucd, slots::Change::Attribute)?;
    crate::module::add(vm, module, "UCD", ucd.value(&vm.rt))?;
    let old = native::alloc(&mut vm.rt, ucd, OldDatabase)?;
    let old_version = string::from_str(&mut vm.rt, ucd_3_2_0::UNICODE_VERSION)?;
    vm.rt
        .fields(old)
        .expect("UCD instance")
        .set(&vm.rt, 0, old_version);
    crate::module::add(vm, module, "ucd_3_2_0", old)?;
    let current_version = string::from_str(&mut vm.rt, unicode::UNICODE_VERSION)?;
    crate::module::add(vm, module, "unidata_version", current_version)?;
    for definition in METHODS.iter().chain(MODULE_FUNCTIONS) {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    let iterator = private_type(vm, "GraphemeBreakIterator", 3, ITERATOR_METHODS, &[])?;
    vm.register_type(&GRAPHEME_ITERATOR, iterator);
    let segment = private_type(
        vm,
        "Segment",
        3,
        SEGMENT_METHODS,
        &[("start", SEGMENT_START as u16), ("end", SEGMENT_END as u16)],
    )?;
    vm.register_type(&SEGMENT, segment);
    Ok(module)
}
