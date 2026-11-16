//! Character-map codecs and the compact encoding-map protocol.

use abi::Value;
use objects::codec_registry::{CodecFamily, Direction};
use objects::dict::Dict;
use objects::string::Str;
use objects::typeops::StaticTypeSpec;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, bytes, container, dict, instance, int,
    intern, number, string, typeops,
};
use vm::{TypeKey, VmThread};

use super::{buffer, errors, get_attr, pair, parameter, text, unicode_error};
use crate::module;

/// Registry identity of the table returned by `_codecs.charmap_build`.
pub static ENCODING_MAP_TYPE: TypeKey = TypeKey::new("EncodingMap");

pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    if vm.registered_type(&ENCODING_MAP_TYPE).is_none() {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name: "EncodingMap",
                module: "builtins",
                doc: None,
                layout: instance::layout(2),
                flags: TypeFlags::NONE,
                methods: MAP_METHODS,
            },
            &[],
        )?;
        vm.register_type(&ENCODING_MAP_TYPE, ty);
    }
    for def in METHODS {
        module::native(&mut vm.rt, module, def)?;
    }
    Ok(())
}
fn map_new(rt: &mut Rt, _: Value, _: &[Value], _: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::TypeError, "cannot create 'EncodingMap' instances"))
}
fn map_size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(rt.fields(this).expect("encoding map").get(1))
}
fn build(rt: &mut Rt, _: Value, source: Value) -> PyResult<Value> {
    let Some(source) = Gc::<Str>::downcast(source).filter(|s| string::len(*s) != 0) else {
        return Err(rt.raise(Exc::TypeError, "bad argument type for built-in operation"));
    };
    let count = string::len(source).min(256);
    let mut compact = string::code_point_at(source, 0) == 0;
    let mut level1 = [false; 32];
    let mut level2 = [false; 512];
    for i in 1..count {
        let cp = string::code_point_at(source, i);
        if cp == 0 || cp > 0xffff {
            compact = false;
            break;
        }
        if cp != 0xfffe {
            level1[(cp >> 11) as usize] = true;
            level2[(cp >> 7) as usize] = true;
        }
    }
    let count2 = level1.iter().filter(|b| **b).count();
    let count3 = level2.iter().filter(|b| **b).count();
    compact &= count3 < 255;
    let output = dict::new(rt)?;
    let mapping = Gc::<Dict>::downcast(output).expect("new dict");
    for i in 0..count {
        let cp = string::code_point_at(source, i);
        if compact && cp == 0xfffe {
            continue;
        }
        let key = int::from_i64(rt, i64::from(cp))?;
        let value = int::from_i64(rt, i as i64)?;
        dict::setitem(rt, mapping, key, value)?;
    }
    if !compact {
        return Ok(output);
    }
    // SAFETY: native callbacks always receive their interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm
        .registered_type(&ENCODING_MAP_TYPE)
        .expect("charmap installed");
    let value = instance::new(&mut vm.rt, ty)?;
    let fields = vm.rt.fields(value).expect("encoding map fields");
    fields.set(&vm.rt, 0, output);
    let size = int::from_i64(&mut vm.rt, (63 + 16 * count2 + 128 * count3) as i64)?;
    fields.set(&vm.rt, 1, size);
    Ok(value)
}
fn lookup(rt: &mut Rt, mapping: Value, cp: u32) -> PyResult<Option<Value>> {
    // SAFETY: native callbacks always receive their interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let mapping = if vm.is_registered_exact(mapping, &ENCODING_MAP_TYPE) {
        vm.rt.fields(mapping).expect("encoding map fields").get(0)
    } else {
        mapping
    };
    let key = int::from_i64(&mut vm.rt, i64::from(cp))?;
    match container::getitem(&mut vm.rt, mapping, key) {
        Ok(value) if value.is_none() => Ok(None),
        Ok(value) => Ok(Some(value)),
        Err(_) if vm.rt.catch(Exc::LookupError) => Ok(None),
        Err(raised) => Err(raised),
    }
}
enum Encoded {
    Byte(u8),
    Bytes(Gc<bytes::Bytes>),
}
impl Encoded {
    fn data(&self) -> &[u8] {
        match self {
            Self::Byte(b) => core::slice::from_ref(b),
            Self::Bytes(value) => bytes::as_bytes(value),
        }
    }
}
fn encode_lookup(rt: &mut Rt, mapping: Value, cp: u32) -> PyResult<Option<Encoded>> {
    let Some(value) = lookup(rt, mapping, cp)? else {
        return Ok(None);
    };
    if rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        let value = number::index(rt, value)?;
        let Some(value) = int::to_i64(value).and_then(|n| u8::try_from(n).ok()) else {
            return Err(rt.raise(Exc::TypeError, "character mapping must be in range(256)"));
        };
        return Ok(Some(Encoded::Byte(value)));
    }
    if let Some(value) = Gc::<bytes::Bytes>::downcast(value) {
        return Ok(Some(Encoded::Bytes(value)));
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "character mapping must return integer, bytes or None, not {}",
            rt.type_name(value)
        ),
    ))
}
fn append(rt: &mut Rt, output: &mut Vec<u8>, data: &[u8]) -> PyResult<()> {
    output
        .try_reserve(data.len())
        .map_err(|_| rt.raise(Exc::MemoryError, ""))?;
    output.extend_from_slice(data);
    Ok(())
}
fn encode(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let mut input = args[0];
    let mut source = text(rt, input, "charmap_encode", 1)?;
    let errors = parameter(
        rt,
        args.get(1).copied().unwrap_or(Value::MISSING),
        "charmap_encode",
        2,
    )?;
    let policy = Gc::<Str>::downcast(errors)
        .expect("validated errors")
        .to_string();
    let mapping = args.get(2).copied().unwrap_or(Value::NONE);
    if mapping.is_none() {
        let latin1 = intern::intern_static(rt, "latin-1")?;
        let data = string::encode_builtin(rt, source, latin1, errors)?;
        return pair(rt, data, string::len(source));
    }
    let mut output = Vec::new();
    let mut position = 0;
    while position < string::len(source) {
        let cp = string::code_point_at(source, position);
        if let Some(data) = encode_lookup(rt, mapping, cp)? {
            append(rt, &mut output, data.data())?;
            position += 1;
            continue;
        }
        let mut end = position + 1;
        while end < string::len(source)
            && encode_lookup(rt, mapping, string::code_point_at(source, end))?.is_none()
        {
            end += 1;
        }
        let exception = unicode_error(
            rt,
            Exc::UnicodeEncodeError,
            "charmap",
            input,
            position,
            end,
            "character maps to <undefined>",
        )?;
        let (replacement, next) = errors::invoke_codec(
            rt,
            CodecFamily::Charmap,
            Direction::Encode,
            &policy,
            exception,
        )?;
        if let Some(data) = Gc::<bytes::Bytes>::downcast(replacement) {
            append(rt, &mut output, bytes::as_bytes(&data))?;
        } else {
            let replacement =
                Gc::<Str>::downcast(replacement).expect("error handler validated replacement");
            for cp in string::code_points(replacement) {
                let Some(data) = encode_lookup(rt, mapping, cp)? else {
                    return Err(rt.raise_value(exception));
                };
                append(rt, &mut output, data.data())?;
            }
        }
        input = get_attr(rt, exception, "object")?;
        source = Gc::<Str>::downcast(input)
            .ok_or_else(|| rt.raise(Exc::TypeError, "object attribute must be str"))?;
        position = next;
    }
    let output = bytes::from_bytes(rt, &output)?;
    pair(rt, output, string::len(source))
}
enum Decoded {
    Point(u32),
    Text(Gc<Str>),
}
impl Decoded {
    fn append(self, output: &mut Vec<u32>) {
        match self {
            Self::Point(cp) => output.push(cp),
            Self::Text(value) => output.extend(string::code_points(value)),
        }
    }
}
fn decode_lookup(rt: &mut Rt, mapping: Value, b: u8) -> PyResult<Option<Decoded>> {
    if let Some(table) = Gc::<Str>::downcast(mapping) {
        if usize::from(b) >= string::len(table) {
            return Ok(None);
        }
        let cp = string::code_point_at(table, usize::from(b));
        return Ok((cp != 0xfffe).then_some(Decoded::Point(cp)));
    }
    let Some(value) = lookup(rt, mapping, u32::from(b))? else {
        return Ok(None);
    };
    if rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        let value = number::index(rt, value)?;
        let Some(cp) = int::to_i64(value)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|cp| *cp <= 0x10ffff)
        else {
            return Err(rt.raise(
                Exc::TypeError,
                "character mapping must be in range(0x110000)",
            ));
        };
        return Ok((cp != 0xfffe).then_some(Decoded::Point(cp)));
    }
    if let Some(value) = Gc::<Str>::downcast(value) {
        if string::len(value) == 1 && string::code_point_at(value, 0) == 0xfffe {
            return Ok(None);
        }
        return Ok(Some(Decoded::Text(value)));
    }
    Err(rt.raise(
        Exc::TypeError,
        "character mapping must return integer, None or str",
    ))
}
fn decode(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let mut data = buffer(rt, args[0])?;
    let mut input = bytes::from_bytes(rt, &data)?;
    let errors = parameter(
        rt,
        args.get(1).copied().unwrap_or(Value::MISSING),
        "charmap_decode",
        2,
    )?;
    let policy = Gc::<Str>::downcast(errors)
        .expect("validated errors")
        .to_string();
    let mapping = args.get(2).copied().unwrap_or(Value::NONE);
    if mapping.is_none() {
        let latin1 = intern::intern_static(rt, "latin-1")?;
        let output = bytes::decode_builtin(rt, &data, latin1, errors)?;
        return pair(rt, output, data.len());
    }
    let mut output = Vec::new();
    let mut position = 0;
    while position < data.len() {
        if let Some(points) = decode_lookup(rt, mapping, data[position])? {
            let count = match &points {
                Decoded::Point(_) => 1,
                Decoded::Text(v) => string::len(*v),
            };
            output
                .try_reserve(count)
                .map_err(|_| rt.raise(Exc::MemoryError, ""))?;
            points.append(&mut output);
            position += 1;
        } else {
            let exception = unicode_error(
                rt,
                Exc::UnicodeDecodeError,
                "charmap",
                input,
                position,
                position + 1,
                "character maps to <undefined>",
            )?;
            let (replacement, next) = errors::invoke_codec(
                rt,
                CodecFamily::Charmap,
                Direction::Decode,
                &policy,
                exception,
            )?;
            let replacement =
                Gc::<Str>::downcast(replacement).expect("validated decoding replacement");
            output.extend(string::code_points(replacement));
            input = get_attr(rt, exception, "object")?;
            data = buffer(rt, input)?;
            position = next;
        }
    }
    let output = string::from_code_points(rt, &output)?;
    pair(rt, output, data.len())
}
static MAP_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(map_new)),
    MethodDef::method("size", NativeFn::NoArgs(map_size)),
];
static METHODS: &[MethodDef] = &[
    MethodDef::method("charmap_build", NativeFn::OneArg(build)),
    MethodDef::method(
        "charmap_encode",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: encode,
        },
    ),
    MethodDef::method(
        "charmap_decode",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: decode,
        },
    ),
];
