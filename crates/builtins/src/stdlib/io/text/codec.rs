use super::*;

/// Private bootstrap-safe adapter around the objects crate's fixed codecs.
pub static CODEC: TypeKey = TypeKey::new("_io._TextCodec");

struct Codec {
    encoding: Value,
    errors: Value,
    buffered: RefCell<Vec<u8>>,
}

// SAFETY: both Python edges are traced and the byte buffer owns only Rust bytes.
unsafe impl native::NativeObject for Codec {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.encoding);
        tracer.value(self.errors);
    }
    fn external_bytes(&self) -> usize {
        self.buffered.borrow().capacity()
    }
}

fn state(this: &Value) -> &Codec {
    native::get(this).expect("builtin text codec")
}

/// An encoding whose text the wrapper encodes inline instead of calling the encoder.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Native {
    /// Every write calls the encoder.
    None,
    /// UTF-8; a surrogate goes through the encoder.
    Utf8,
    /// Latin-1; text above U+00FF goes through the encoder.
    Latin1,
    /// ASCII; non-ASCII text goes through the encoder.
    Ascii,
}

/// Only the private immutable adapter is safe to bypass, never a registry encoder.
pub(super) fn native_encoding(rt: &mut Rt, encoder: Value) -> Native {
    if encoder.is_none() || rt.type_of(encoder) != ty(rt, &CODEC) {
        return Native::None;
    }
    let Some(codec) = native::get::<Codec>(&encoder) else {
        return Native::None;
    };
    match Gc::<string::Str>::downcast(codec.encoding)
        .as_ref()
        .and_then(string::narrow_units)
    {
        Some(b"utf-8") => Native::Utf8,
        Some(b"latin-1") => Native::Latin1,
        Some(b"ascii") => Native::Ascii,
        _ => Native::None,
    }
}

pub(super) fn create(
    rt: &mut Rt,
    encoding: Value,
    errors: Value,
    decoding: bool,
) -> PyResult<Value> {
    let name = Gc::<string::Str>::downcast(encoding)
        .expect("encoding validated")
        .to_string();
    let normalized: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let fixed = match normalized.as_str() {
        "utf8" | "utf" | "u8" | "utf8ucs2" | "utf8ucs4" | "cp65001" => Some("utf-8"),
        "ascii" | "646" | "usascii" | "us" | "ansix341968" | "ansix341986" | "cp367"
        | "csascii" | "ibm367" | "iso646us" | "iso646irv1991" | "isoir6" => Some("ascii"),
        "latin1" | "latin" | "l1" | "8859" | "cp819" | "csisolatin1" | "ibm819" | "iso8859"
        | "iso88591" | "iso885911987" | "isoir100" => Some("latin-1"),
        "cp1252" | "1252" | "windows1252" => Some("cp1252"),
        "utf16le" | "unicodelittleunmarked" => Some("utf-16-le"),
        "utf16be" | "unicodebigunmarked" => Some("utf-16-be"),
        "utf32le" => Some("utf-32-le"),
        "utf32be" => Some("utf-32-be"),
        "unicodeescape" => Some("unicode_escape"),
        "rawunicodeescape" => Some("raw_unicode_escape"),
        _ => None,
    };
    if let Some(name) = fixed {
        let encoding = string::from_str(rt, name)?;
        let class = ty(rt, &CODEC);
        return native::alloc(
            rt,
            class,
            Codec {
                encoding,
                errors,
                buffered: RefCell::new(Vec::new()),
            },
        );
    }
    let module = rt.import_module("codecs")?;
    let info = call_method(rt, module, "lookup", &[encoding])?;
    if let Some(is_text) = optional_attr(rt, info, "_is_text_encoding")?
        && !number::truthy(rt, is_text)?
    {
        return Err(rt.raise(
            Exc::LookupError,
            format!(
                "'{name}' is not a text encoding; use codecs.open() to handle arbitrary codecs"
            ),
        ));
    }
    let factory = getattr(
        rt,
        info,
        if decoding {
            "incrementaldecoder"
        } else {
            "incrementalencoder"
        },
    )?;
    call::call(rt, factory, &[errors], Value::NONE)
}

fn decode(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [input, final_] = bind(rt, "decode", args, names, ["input", "final"], 1, 2)?;
    let final_ = number::truthy(rt, default(final_, Value::FALSE))?;
    let prefix = state(&this).buffered.borrow().clone();
    let encoding = state(&this).encoding;
    let errors = state(&this).errors;
    let mode = if final_ {
        bytes::DecodeMode::Final
    } else {
        bytes::DecodeMode::Incremental
    };
    let (result, tail) = buffer::with_bytes_rt(rt, input, |rt, incoming| {
        if prefix.is_empty() {
            let (result, consumed) =
                bytes::decode_builtin_stateful(rt, incoming, encoding, errors, mode)?;
            Ok((result, incoming[consumed..].to_vec()))
        } else {
            let mut data = prefix;
            data.extend_from_slice(incoming);
            let (result, consumed) =
                bytes::decode_builtin_stateful(rt, &data, encoding, errors, mode)?;
            Ok((result, data[consumed..].to_vec()))
        }
    })?;
    *state(&this).buffered.borrow_mut() = tail;
    Ok(result)
}

fn encode(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [input, _final] = bind(rt, "encode", args, names, ["input", "final"], 1, 2)?;
    let input = text(rt, input, "input")?;
    let encoding = state(&this).encoding;
    let errors = state(&this).errors;
    string::encode_builtin(rt, input, encoding, errors)
}

fn getstate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let data = state(&this).buffered.borrow().clone();
    let data = bytes::from_bytes(rt, &data)?;
    tuple::from_slice(rt, &[data, Value::int(0).expect("zero")])
}

fn setstate(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    // Encoders receive an integer state; stateless encoders have no state to restore.
    if rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        return Ok(Value::NONE);
    }
    let (data, _flags) = tuple_state(rt, value)?;
    let data = buffer::to_vec(rt, data)?;
    *state(&this).buffered.borrow_mut() = data;
    Ok(Value::NONE)
}

fn reset(_: &mut Rt, this: Value) -> PyResult<Value> {
    state(&this).buffered.borrow_mut().clear();
    Ok(Value::NONE)
}

/// Methods of the incremental codec objects used by the text layer.
static CODEC_METHODS: [MethodDef; 5] = [
    MethodDef::method("decode", io_keywords!(Codec, decode)),
    MethodDef::method("encode", io_keywords!(Codec, encode)),
    MethodDef::method("getstate", io_noargs!(Codec, getstate)),
    MethodDef::method("setstate", io_onearg!(Codec, setstate)),
    MethodDef::method("reset", io_noargs!(Codec, reset)),
];

pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    if vm.registered_type(&CODEC).is_some() {
        return Ok(());
    }
    let class = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "_TextCodec",
            module: "_io",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods: &CODEC_METHODS,
        },
        &[],
    )?;
    vm.register_type(&CODEC, class);
    Ok(())
}
