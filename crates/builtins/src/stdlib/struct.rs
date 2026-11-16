//! Native `_struct`: compiled, aligned binary layouts and buffer-based packing.
//!
//! Native type identities and the format cache are per interpreter and survive module
//! reimport, unlike CPython's separate state/types for each multi-phase module instance.

use abi::Value;
use objects::dict::{self, Dict};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, TypeFlags,
    attribute, buffer, bytes, call, instance, int, intern, native, number, repr, string, tuple,
};
use vm::{StateKey, TypeKey, VmThread};

mod codec;
mod format;

/// Registry identity of the public compiled Struct type.
pub static STRUCT_TYPE: TypeKey = TypeKey::new("_struct.Struct");
/// Registry identity of the unpack iterator.
pub static UNPACK_ITERATOR_TYPE: TypeKey = TypeKey::new("_struct.unpack_iterator");
/// Registry identity of the public struct.error exception class.
pub static ERROR_TYPE: TypeKey = TypeKey::new("struct.error");
/// Registry identity of immutable, construction-private compiled layout payloads.
pub static COMPILED_TYPE: TypeKey = TypeKey::new("_struct._Format");
/// Interpreter-local, bounded module-function format cache.
pub static CACHE: StateKey = StateKey::new("_struct.cache");

// SAFETY: compiled layouts own only byte buffers and numeric metadata, with no GC edges.
unsafe impl native::NativeObject for format::Compiled {
    fn external_bytes(&self) -> usize {
        self.text.capacity() + self.fields.capacity() * size_of::<format::Field>()
    }
}

const fn vm(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: all installed native entry points run on a VmThread runtime.
    unsafe { VmThread::from_rt(rt) }
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    vm(rt).registered_type(key).expect("_struct initialized")
}

fn error(rt: &mut Rt, message: impl Into<ErrArg>) -> Raised {
    let class = registered(rt, &ERROR_TYPE);
    rt.raise_class(class, message)
}

fn field(rt: &Rt, object: Value, index: usize) -> Value {
    rt.fields(object).expect("_struct fixed fields").get(index)
}

fn store(rt: &Rt, object: Value, index: usize, value: Value) {
    rt.fields(object)
        .expect("_struct fixed fields")
        .set(rt, index, value);
}

fn compiled(rt: &mut Rt, object: Value) -> PyResult<Value> {
    let value = field(rt, object, 0);
    if value.is_none() || value.is_unbound() {
        return Err(rt.raise(Exc::RuntimeError, "Struct object is not initialized"));
    }
    Ok(value)
}

fn layout(value: &Value) -> &format::Compiled {
    native::get(value).expect("compiled layout payload")
}

fn new_layout(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let compiled = format::compile(rt, value)?;
    let ty = registered(rt, &COMPILED_TYPE);
    native::alloc(rt, ty, compiled)
}

fn bind<const N: usize>(
    rt: &mut Rt,
    name: &str,
    parameters: [&str; N],
    required: usize,
    positional_only: usize,
    args: &[Value],
    keywords: Value,
) -> PyResult<[Value; N]> {
    let names = Gc::<tuple::Tuple>::downcast(keywords);
    let keyword_count = names.map_or(0, tuple::len);
    let positional = args.len() - keyword_count;
    if positional < positional_only {
        return Err(rt.raise(Exc::TypeError, format!("{name}() takes at least {positional_only} positional argument{} ({positional} given)", if positional_only == 1 { "" } else { "s" })));
    }
    if positional > N || args.len() > N {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes at most {N} argument{} ({} given)",
                if N == 1 { "" } else { "s" },
                args.len()
            ),
        ));
    }
    let mut result = [Value::MISSING; N];
    result[..positional].copy_from_slice(&args[..positional]);
    let mut unknown = None;
    if let Some(names) = names {
        for index in 0..keyword_count {
            let key = tuple::item(names, index);
            let text = Gc::<string::Str>::downcast(key)
                .expect("keyword name")
                .to_string();
            if let Some(parameter) = parameters
                .iter()
                .position(|&parameter| parameter == text)
                .filter(|&index| index >= positional_only)
            {
                if result[parameter] != Value::MISSING {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format!(
                            "argument for {name}() given by name ('{text}') and position ({})",
                            parameter + 1
                        ),
                    ));
                }
                result[parameter] = args[positional + index];
            } else if unknown.is_none() {
                unknown = Some(key);
            }
        }
    }
    for index in 0..required {
        if result[index] == Value::MISSING {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() missing required argument '{}' (pos {})",
                    parameters[index],
                    index + 1
                ),
            ));
        }
    }
    if let Some(key) = unknown {
        let text = Gc::<string::Str>::downcast(key).expect("keyword name");
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() got an unexpected keyword argument '{}'", *text),
        ));
    }
    Ok(result)
}

fn struct_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(class).expect("Struct.__new__ class");
    let result = instance::new(rt, ty)?;
    store(rt, result, 0, Value::NONE);
    Ok(result)
}

fn struct_init(rt: &mut Rt, this: Value, args: &[Value], keywords: Value) -> PyResult<Value> {
    let args = bind(rt, "Struct", ["format"], 1, 0, args, keywords)?;
    let value = new_layout(rt, args[0])?;
    store(rt, this, 0, value);
    Ok(Value::NONE)
}

fn cache(rt: &mut Rt) -> PyResult<Gc<Dict>> {
    let value = vm(rt).state(&CACHE);
    if let Some(cache) = Gc::<Dict>::downcast(value) {
        return Ok(cache);
    }
    let value = dict::new(rt)?;
    vm(rt).set_state(&CACHE, value);
    Ok(Gc::<Dict>::downcast(value).expect("dict cache"))
}

fn cached(rt: &mut Rt, format: Value) -> PyResult<Value> {
    let cache = cache(rt)?;
    if let Some(value) = dict::lookup(rt, cache, format)? {
        return Ok(value);
    }
    let value = new_layout(rt, format)?;
    let ty = registered(rt, &STRUCT_TYPE);
    let result = instance::new(rt, ty)?;
    store(rt, result, 0, value);
    if dict::len(cache) >= 100 {
        dict::clear(rt, cache);
    }
    dict::setitem(rt, cache, format, result)?;
    Ok(result)
}

fn clearcache(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let cache = cache(rt)?;
    dict::clear(rt, cache);
    Ok(Value::NONE)
}

fn struct_format(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = compiled(rt, this)?;
    let text = std::str::from_utf8(&layout(&value).text).expect("valid formats are ASCII");
    string::from_str(rt, text)
}

fn struct_size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = field(rt, this, 0);
    int::from_i64(
        rt,
        if value.is_none() || value.is_unbound() {
            -1
        } else {
            layout(&value).size as i64
        },
    )
}

fn struct_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let format = struct_format(rt, this)?;
    let format = repr::repr(rt, format)?;
    let format = Gc::<string::Str>::downcast(format).expect("format repr");
    let name = rt.type_of(this).qualname.get();
    let name = Gc::<string::Str>::downcast(name)
        .expect("Struct class name")
        .to_string();
    let name = name.rsplit('.').next().expect("class name suffix");
    string::from_str(rt, &format!("{name}({})", *format))
}

fn struct_sizeof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = compiled(rt, this)?;
    // CPython's public allocation accounting: PyStructObject plus a sentinel formatcode.
    let instance = rt.type_of(this).layout();
    let extra = usize::from(instance.fields).saturating_sub(1 + usize::from(instance.has_dict()));
    let size = 56 + 8 * extra + 32 * (layout(&value).fields.len() + 1);
    int::from_i64(rt, size as i64)
}

fn struct_pack(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let value = compiled(rt, this)?;
    let format = layout(&value);
    if args.len() != format.count {
        return Err(error(
            rt,
            format!(
                "pack expected {} items for packing (got {})",
                format.count,
                args.len()
            ),
        ));
    }
    let mut output = Vec::new();
    output
        .try_reserve_exact(format.size)
        .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    output.resize(format.size, 0);
    codec::pack(rt, format, args, &mut codec::Target::Bytes(&mut output))?;
    bytes::from_bytes(rt, &output)
}

#[derive(Clone, Copy)]
enum Access {
    ReadOnly,
    Writable,
}

#[derive(Clone, Copy)]
enum Operation {
    Pack,
    Unpack,
}

// Acquire a private memoryview to keep an export pinned across conversion callbacks.
fn pin(rt: &mut Rt, value: Value, access: Access) -> PyResult<(Value, usize)> {
    let writable = matches!(access, Access::Writable);
    let flags = if writable {
        buffer::BufferFlags::WRITABLE
    } else {
        buffer::BufferFlags::SIMPLE
    };
    if !writable && rt.has_type_flags(value, TypeFlags::BYTES_SUBCLASS) {
        return Ok((value, bytes::len(value).expect("immutable bytes")));
    }
    let view = match buffer::memoryview_with_flags(rt, value, flags) {
        Ok(view) => view,
        Err(_) if writable => {
            rt.clear_exception();
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument must be read-write bytes-like object, not {}",
                    rt.type_name(value)
                ),
            ));
        }
        Err(error) => return Err(error),
    };
    let length = buffer::get(rt, view, flags).map(|guard| guard.nbytes());
    match length {
        Ok(length) => Ok((view, length)),
        Err(error) => finish(rt, view, Err(error)),
    }
}

fn release(rt: &mut Rt, view: Value) -> PyResult<Value> {
    if rt.has_type_flags(view, TypeFlags::BYTES_SUBCLASS) {
        return Ok(Value::NONE);
    }
    let name = intern::intern_static(rt, "release")?;
    let method = attribute::getattr(rt, view, name)?;
    call::call(rt, method, &[], Value::NONE)
}

fn finish<T>(rt: &mut Rt, view: Value, result: PyResult<T>) -> PyResult<T> {
    if result.is_err() {
        let exception = rt.take_exception();
        let _ = release(rt, view);
        return Err(rt.raise_value(exception));
    }
    release(rt, view)?;
    result
}

fn offset(rt: &mut Rt, value: Value, operation: Operation) -> PyResult<isize> {
    let packing = matches!(operation, Operation::Pack);
    let index = number::index(rt, value)?;
    int::to_i64(index)
        .and_then(|value| isize::try_from(value).ok())
        .ok_or_else(|| {
            if packing {
                rt.raise(
                    Exc::IndexError,
                    format!(
                        "cannot fit '{}' into an index-sized integer",
                        rt.type_name(value)
                    ),
                )
            } else {
                rt.raise(
                    Exc::OverflowError,
                    "Python int too large to convert to C ssize_t",
                )
            }
        })
}

fn bounds(
    rt: &mut Rt,
    size: usize,
    length: usize,
    offset: isize,
    operation: Operation,
) -> PyResult<usize> {
    let packing = matches!(operation, Operation::Pack);
    let mut position = offset as i128;
    if position < 0 {
        if position + size as i128 > 0 {
            return Err(error(
                rt,
                if packing {
                    format!("no space to pack {size} bytes at offset {offset}")
                } else {
                    format!("not enough data to unpack {size} bytes at offset {offset}")
                },
            ));
        }
        if position + (length as i128) < 0 {
            return Err(error(
                rt,
                format!("offset {offset} out of range for {length}-byte buffer"),
            ));
        }
        position += length as i128;
    }
    if length as i128 - position < size as i128 {
        let (function, verb) = if packing {
            ("pack_into", "packing")
        } else {
            ("unpack_from", "unpacking")
        };
        return Err(error(
            rt,
            format!(
                "{function} requires a buffer of at least {} bytes for {verb} {size} bytes at offset {position} (actual buffer size is {length})",
                position + size as i128
            ),
        ));
    }
    Ok(position as usize)
}

fn struct_pack_into(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let value = compiled(rt, this)?;
    let format = layout(&value);
    if args.len() != format.count + 2 {
        return Err(error(
            rt,
            match args.len() {
                0 => "pack_into expected buffer argument".to_owned(),
                1 => "pack_into expected offset argument".to_owned(),
                n => format!(
                    "pack_into expected {} items for packing (got {})",
                    format.count,
                    n - 2
                ),
            },
        ));
    }
    let (view, length) = pin(rt, args[0], Access::Writable)?;
    let result = (|| {
        let offset = offset(rt, args[1], Operation::Pack)?;
        // Offset conversion may reinitialize the Struct before packing starts.
        // CPython ignores surplus values after a shrinking reinitialization; growing
        // past the argument span would instead read beyond the native argument array.
        let current = compiled(rt, this)?;
        let format = layout(&current);
        if args.len() < format.count + 2 {
            return Err(error(
                rt,
                format!(
                    "pack_into expected {} items for packing (got {})",
                    format.count,
                    args.len() - 2
                ),
            ));
        }
        let offset = bounds(rt, format.size, length, offset, Operation::Pack)?;
        {
            let mut output = buffer::get(rt, view, buffer::BufferFlags::WRITABLE)?;
            output.as_mut_slice().expect("writable pinned view")[offset..offset + format.size]
                .fill(0);
        }
        codec::pack(
            rt,
            format,
            &args[2..],
            &mut codec::Target::Buffer(view, offset),
        )?;
        Ok(Value::NONE)
    })();
    finish(rt, view, result)
}

fn record(rt: &mut Rt, format: &format::Compiled, view: Value, position: usize) -> PyResult<Value> {
    if rt.has_type_flags(view, TypeFlags::BYTES_SUBCLASS) {
        return buffer::with_bytes_rt(rt, view, |rt, data| {
            codec::unpack(rt, format, &data[position..position + format.size])
        });
    }
    // Mutable backing storage must not remain borrowed across tuple/int allocations.
    // Snapshot only this record, not the entire buffer on every iterator step.
    let mut local = [0_u8; 256];
    let mut heap = Vec::new();
    let output = if format.size <= local.len() {
        &mut local[..format.size]
    } else {
        heap.try_reserve_exact(format.size)
            .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        heap.resize(format.size, 0);
        &mut heap[..]
    };
    buffer::with_bytes(rt, view, |data| {
        output.copy_from_slice(&data[position..position + format.size]);
    })?;
    codec::unpack(rt, format, output)
}

fn struct_unpack(rt: &mut Rt, this: Value, source: Value) -> PyResult<Value> {
    let (view, length) = pin(rt, source, Access::ReadOnly)?;
    let result = (|| {
        let value = compiled(rt, this)?;
        let format = layout(&value);
        if length != format.size {
            return Err(error(
                rt,
                format!("unpack requires a buffer of {} bytes", format.size),
            ));
        }
        record(rt, format, view, 0)
    })();
    finish(rt, view, result)
}

fn unpack_from(rt: &mut Rt, this: Value, source: Value, position: Value) -> PyResult<Value> {
    let (view, length) = pin(rt, source, Access::ReadOnly)?;
    let result = (|| {
        let position = if position == Value::MISSING {
            0
        } else {
            offset(rt, position, Operation::Unpack)?
        };
        let value = compiled(rt, this)?;
        let format = layout(&value);
        let position = bounds(rt, format.size, length, position, Operation::Unpack)?;
        record(rt, format, view, position)
    })();
    finish(rt, view, result)
}

fn struct_unpack_from(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    keywords: Value,
) -> PyResult<Value> {
    let args = bind(
        rt,
        "unpack_from",
        ["buffer", "offset"],
        1,
        0,
        args,
        keywords,
    )?;
    unpack_from(rt, this, args[0], args[1])
}

fn struct_iter_unpack(rt: &mut Rt, this: Value, source: Value) -> PyResult<Value> {
    let value = compiled(rt, this)?;
    let size = layout(&value).size;
    if size == 0 {
        return Err(error(
            rt,
            "cannot iteratively unpack with a struct of length 0",
        ));
    }
    let (view, length) = pin(rt, source, Access::ReadOnly)?;
    if length % size != 0 {
        let result: PyResult<Value> = Err(error(
            rt,
            format!("iterative unpacking requires a buffer of a multiple of {size} bytes"),
        ));
        return finish(rt, view, result);
    }
    let result = (|| {
        let length = int::from_i64(rt, length as i64)?;
        let ty = registered(rt, &UNPACK_ITERATOR_TYPE);
        let result = instance::new(rt, ty)?;
        store(rt, result, 0, this);
        store(rt, result, 1, view);
        store(rt, result, 2, Value::int(0).expect("zero"));
        store(rt, result, 3, length);
        Ok(result)
    })();
    match result {
        Ok(result) => Ok(result),
        Err(error) => finish(rt, view, Err(error)),
    }
}

fn iterator_new(rt: &mut Rt, _: Value, _: &[Value], _: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        "cannot create '_struct.unpack_iterator' instances",
    ))
}

const fn iterator_self(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

fn iterator_hint(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let structure = field(rt, this, 0);
    if structure.is_none() {
        return int::from_i64(rt, 0);
    }
    let value = compiled(rt, structure)?;
    let size = layout(&value).size;
    let position = int::to_i64(field(rt, this, 2)).expect("iterator position");
    let length = int::to_i64(field(rt, this, 3)).expect("iterator length");
    int::from_i64(
        rt,
        if size == 0 {
            0
        } else {
            (length - position) / size as i64
        },
    )
}

fn iterator_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let structure = field(rt, this, 0);
    if structure.is_none() {
        return Err(rt.raise(Exc::StopIteration, ErrArg::Empty));
    }
    let view = field(rt, this, 1);
    let position = int::to_i64(field(rt, this, 2)).expect("iterator position") as usize;
    let length = int::to_i64(field(rt, this, 3)).expect("iterator length") as usize;
    if position >= length {
        store(rt, this, 0, Value::NONE);
        store(rt, this, 1, Value::NONE);
        release(rt, view)?;
        return Err(rt.raise(Exc::StopIteration, ErrArg::Empty));
    }
    let value = compiled(rt, structure)?;
    let format = layout(&value);
    // Reinitializing a Struct is permitted; never let a changed layout read beyond
    // the pinned span, as unchecked release builds of CPython can do.
    bounds(
        rt,
        format.size,
        length,
        position as isize,
        Operation::Unpack,
    )?;
    let result = record(rt, format, view, position);
    let position = int::from_i64(rt, (position + format.size) as i64)?;
    store(rt, this, 2, position);
    result
}

fn module_pack(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some((&format, args)) = args.split_first() else {
        return Err(rt.raise(Exc::TypeError, "missing format argument"));
    };
    let structure = cached(rt, format)?;
    struct_pack(rt, structure, args)
}

fn module_pack_into(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some((&format, args)) = args.split_first() else {
        return Err(rt.raise(Exc::TypeError, "missing format argument"));
    };
    let structure = cached(rt, format)?;
    struct_pack_into(rt, structure, args)
}

fn module_unpack(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let structure = cached(rt, args[0])?;
    struct_unpack(rt, structure, args[1])
}

fn module_iter_unpack(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let structure = cached(rt, args[0])?;
    struct_iter_unpack(rt, structure, args[1])
}

fn module_unpack_from(rt: &mut Rt, _: Value, args: &[Value], keywords: Value) -> PyResult<Value> {
    let args = bind(
        rt,
        "unpack_from",
        ["", "buffer", "offset"],
        2,
        1,
        args,
        keywords,
    )?;
    let structure = cached(rt, args[0])?;
    unpack_from(rt, structure, args[1], args[2])
}

fn calcsize(rt: &mut Rt, _: Value, format: Value) -> PyResult<Value> {
    let structure = cached(rt, format)?;
    struct_size(rt, structure)
}

const fn documented(mut definition: MethodDef, doc: &'static str) -> MethodDef {
    definition.doc = Some(doc);
    definition
}

const MODULE_DOC: &str = "Functions to convert between Python values and C structs.
Python bytes objects are used to hold the data representing the C struct.
The format string (explained below) describes the layout of data
in the C struct.

The optional first format char indicates byte order, size and alignment:
  @: native order, size & alignment (default)
  =: native order, std. size & alignment
  <: little-endian, std. size & alignment
  >: big-endian, std. size & alignment
  !: same as >

The remaining characters indicate types of args and must match exactly;
these can be preceded by a decimal repeat count:
  x: pad byte (no data); c: char; b: signed byte; B: unsigned byte;
  ?: _Bool; h: short; H: unsigned short; i: int; I: unsigned int;
  l: long; L: unsigned long; q: long long; Q: unsigned long long;
  f: float; d: double; e: half-float;
  F: float complex; D: double complex.
Special cases (preceding decimal count indicates length):
  s: byte string (array of char); p: Pascal string (with count byte).
Special cases (only available in native format):
  n: ssize_t; N: size_t;
  P: an integer type that is wide enough to hold a pointer.
Whitespace between formats is ignored.

The variable struct.error is an exception raised on errors.
";

static STRUCT_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(struct_new)),
    MethodDef::method("__init__", NativeFn::Keywords(struct_init)),
    documented(
        MethodDef::getter("format", struct_format),
        "struct format string",
    ),
    documented(
        MethodDef::getter("size", struct_size),
        "struct size in bytes",
    ),
    MethodDef::method("__repr__", NativeFn::NoArgs(struct_repr)),
    documented(
        MethodDef::method("__sizeof__", NativeFn::NoArgs(struct_sizeof)),
        "S.__sizeof__() -> size of S in memory, in bytes",
    ),
    documented(
        MethodDef::method(
            "pack",
            NativeFn::Positional {
                min: 0,
                max: NativeFn::VARARGS,
                f: struct_pack,
            },
        ),
        "S.pack(v1, v2, ...) -> bytes\n\nReturn a bytes object containing values packed according to S.format.",
    ),
    documented(
        MethodDef::method(
            "pack_into",
            NativeFn::Positional {
                min: 0,
                max: NativeFn::VARARGS,
                f: struct_pack_into,
            },
        ),
        "S.pack_into(buffer, offset, v1, v2, ...)\n\nPack values into the writable buffer starting at offset.",
    ),
    documented(
        MethodDef::method("unpack", NativeFn::OneArg(struct_unpack)),
        "Return a tuple containing values unpacked according to Struct.format. The buffer's size must be Struct.size.",
    ),
    documented(
        MethodDef::method("unpack_from", NativeFn::Keywords(struct_unpack_from)),
        "Return a tuple unpacked from buffer starting at offset, which defaults to zero.",
    ),
    documented(
        MethodDef::method("iter_unpack", NativeFn::OneArg(struct_iter_unpack)),
        "Return an iterator yielding tuples from a buffer whose length is a multiple of Struct.size.",
    ),
];
static ITERATOR_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(iterator_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(iterator_next)),
    MethodDef::method("__length_hint__", NativeFn::NoArgs(iterator_hint)),
];
static FUNCTIONS: &[MethodDef] = &[
    documented(
        MethodDef::method(
            "pack",
            NativeFn::Positional {
                min: 0,
                max: NativeFn::VARARGS,
                f: module_pack,
            },
        ),
        "pack(format, v1, v2, ...) -> bytes\n\nReturn values packed according to the format string.",
    ),
    documented(
        MethodDef::method(
            "pack_into",
            NativeFn::Positional {
                min: 0,
                max: NativeFn::VARARGS,
                f: module_pack_into,
            },
        ),
        "pack_into(format, buffer, offset, v1, v2, ...)\n\nPack values into the writable buffer starting at offset.",
    ),
    documented(
        MethodDef::method(
            "unpack",
            NativeFn::Positional {
                min: 2,
                max: 2,
                f: module_unpack,
            },
        ),
        "Return a tuple containing values unpacked according to the format string. The buffer's size must be calcsize(format).",
    ),
    documented(
        MethodDef::method("unpack_from", NativeFn::Keywords(module_unpack_from)),
        "Return a tuple unpacked from buffer starting at offset, which defaults to zero.",
    ),
    documented(
        MethodDef::method(
            "iter_unpack",
            NativeFn::Positional {
                min: 2,
                max: 2,
                f: module_iter_unpack,
            },
        ),
        "Return an iterator yielding tuples from a buffer whose length is a multiple of calcsize(format).",
    ),
    documented(
        MethodDef::method("calcsize", NativeFn::OneArg(calcsize)),
        "Return size in bytes of the struct described by the format string.",
    ),
    documented(
        MethodDef::method("_clearcache", NativeFn::NoArgs(clearcache)),
        "Clear the internal cache.",
    ),
];

/// Creates `_struct` lazily, with canonical types and cache rooted per interpreter.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    if vm.registered_type(&ERROR_TYPE).is_none() {
        // PyErr_NewException creates a mutable heap class, not an immutable static type.
        let exception = vm.rt.ty(BuiltinType::Exception).value(&vm.rt);
        let bases = tuple::from_slice(&mut vm.rt, &[exception])?;
        let namespace = dict::new(&mut vm.rt)?;
        let dictionary = Gc::<Dict>::downcast(namespace).expect("exception namespace");
        let key = intern::intern_static(&mut vm.rt, "__module__")?;
        let module = intern::intern_static(&mut vm.rt, "struct")?;
        dict::setitem(&mut vm.rt, dictionary, key, module)?;
        let name = intern::intern_static(&mut vm.rt, "error")?;
        let metaclass = vm.rt.ty(BuiltinType::Type).value(&vm.rt);
        let error = call::call(
            &mut vm.rt,
            metaclass,
            &[name, bases, namespace],
            Value::NONE,
        )?;
        vm.register_type(
            &ERROR_TYPE,
            Gc::<Type>::downcast(error).expect("exception class"),
        );
    }
    if vm.registered_type(&COMPILED_TYPE).is_none() {
        let compiled = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name: "_Format",
                module: "_struct",
                doc: None,
                layout: native::layout(0),
                flags: TypeFlags::NONE,
                methods: &[],
            },
            &[],
        )?;
        vm.register_type(&COMPILED_TYPE, compiled);
    }
    if vm.registered_type(&STRUCT_TYPE).is_none() {
        let structure = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name: "Struct",
                module: "_struct",
                doc: Some("Struct(format) --> compiled struct object"),
                layout: instance::layout(1),
                flags: TypeFlags::BASE_TYPE.union(TypeFlags::SUPPORTS_WEAKREF),
                methods: STRUCT_METHODS,
            },
            &[],
        )?;
        vm.register_type(&STRUCT_TYPE, structure);
    }
    if vm.registered_type(&UNPACK_ITERATOR_TYPE).is_none() {
        let iterator = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name: "unpack_iterator",
                module: "_struct",
                doc: None,
                layout: instance::layout(4),
                flags: TypeFlags::NONE,
                methods: ITERATOR_METHODS,
            },
            &[],
        )?;
        vm.register_type(&UNPACK_ITERATOR_TYPE, iterator);
    }
    let module = crate::module::new(vm, "_struct")?;
    for (name, key) in [("Struct", &STRUCT_TYPE), ("error", &ERROR_TYPE)] {
        let ty = vm.registered_type(key).expect("_struct type");
        crate::module::add(vm, module, name, ty.value(&vm.rt))?;
    }
    for function in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, function)?;
    }
    let doc = string::from_str(&mut vm.rt, MODULE_DOC)?;
    crate::module::add(vm, module, "__doc__", doc)?;
    Ok(module)
}
