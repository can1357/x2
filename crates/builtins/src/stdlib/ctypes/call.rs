//! Foreign calls (`callproc.c`): argument conversion (`ConvParam`), the libffi call, result
//! conversion (`GetResult`), the argument wrapper `CArgObject` (what `byref()` and
//! `from_param` return), and the `CFuncPtr` class with its parameter flags and `errcheck`
//! protocol (`_ctypes.c`).

use core::cell::Cell;
use core::ffi::c_void;
use core::ptr::{self, NonNull};

use abi::{GcHeader, Value, rooted};
use objects::layout::object_of;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, bytes, call as pycall, float, int,
    native, string, tuple,
};
use vm::VmThread;

use super::ffi::{self, FfiCif, FfiType};
use super::fields::{self, Accessor, FieldDesc, Kind};
use super::stginfo::{self, Param};
use super::{
    ARGUMENT_ERROR, ARRAY, ARRAY_TYPE, CARG, FUNCFLAG_CDECL, FUNCFLAG_PYTHONAPI,
    FUNCFLAG_USE_ERRNO, FUNCPTR, FUNCPTR_TYPE, MAX_ARGCOUNT, POINTER, POINTER_TYPE, cdata,
    registered,
};

/// Bytes of a converted argument value (CPython's `union result`).
const VALUE_WORDS: usize = 4;

/// A converted argument: its libffi type, value bytes and the object keeping it valid.
#[derive(Clone, Copy)]
pub struct ParamValue {
    /// The libffi type.
    pub ffi: *mut FfiType,
    /// The type code (`"P"`, `"i"`, `"V"`, …).
    pub tag: &'static str,
    /// The value (a pointer to the data for structures, tag `"V"`).
    pub value: [u64; VALUE_WORDS],
    /// The object to keep alive during the call (`UNBOUND` for none).
    pub obj: Value,
    /// Size of the structure for tag `"V"`.
    pub size: isize,
}

impl ParamValue {
    /// A pointer argument `pointer` keeping `obj` alive.
    pub fn pointer(pointer: *mut u8, obj: Value) -> Self {
        let mut value = [0; VALUE_WORDS];
        value[0] = pointer.addr() as u64;
        Self {
            ffi: ffi::ptr_of(&ffi::ffi_type_pointer),
            tag: "P",
            value,
            obj,
            size: 0,
        }
    }
}

/// `CArgObject`: a converted argument as a Python object.
pub struct CArg {
    owner: Cell<Option<NonNull<GcHeader>>>,
    /// The converted argument.
    pub param: Cell<ParamValue>,
    /// The kept object (`_obj`), `UNBOUND` for none.
    pub obj: Cell<Value>,
}

// SAFETY: the only Python reference is the traced `obj` cell (the `obj` copy inside `param`
// is the same value); destruction frees nothing.
unsafe impl native::NativeObject for CArg {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.obj.get());
    }
}

/// The `CArgObject` behind `value`.
pub fn carg(value: &Value) -> Option<&CArg> {
    native::get::<CArg>(value)
}

/// A new `CArgObject` for `param`.
pub fn new_carg(rt: &mut Rt, param: ParamValue) -> PyResult<Value> {
    let ty = registered(rt, &CARG);
    let object = native::alloc(
        rt,
        ty,
        CArg {
            owner: Cell::new(None),
            param: Cell::new(param),
            obj: Cell::new(Value::UNBOUND),
        },
    )?;
    let argument = carg(&object).expect("fresh CArg");
    argument.owner.set(object_of(object));
    if let Some(owner) = argument.owner.get() {
        rt.barrier_object(owner);
    }
    argument.obj.set(param.obj);
    Ok(object)
}

/// A `CArgObject` holding `value` converted with the simple type `desc`.
pub fn new_carg_from_value(
    rt: &mut Rt,
    desc: &'static FieldDesc,
    value: Value,
    size: isize,
) -> PyResult<Value> {
    let mut buffer = [0_u64; VALUE_WORDS];
    // SAFETY: the buffer holds 32 bytes, enough for every simple type.
    let keep = unsafe {
        fields::set(
            rt,
            Accessor::native(desc),
            buffer.as_mut_ptr().cast(),
            value,
            size,
        )
    }?;
    new_carg(
        rt,
        ParamValue {
            ffi: (desc.ffi)(),
            tag: desc.code,
            value: buffer,
            obj: keep,
            size: 0,
        },
    )
}

/// `byref(value)` for `from_param` (`_byref`).
pub fn byref_value(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let Some(data) = cdata::get(&value) else {
        return Err(rt.raise(Exc::TypeError, "expected CData instance"));
    };
    let pointer = data.ptr.get();
    new_carg(rt, ParamValue::pointer(pointer, value))
}

fn is_literal_char(byte: u8) -> bool {
    byte < 128 && unicode::isprintable(u32::from(byte)) && byte != b'\\' && byte != b'\''
}

fn carg_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let param = carg(&this).expect("CArg").param.get();
    let tag = param.tag;
    let bytes_of = param.value[0].to_ne_bytes();
    let text = match tag {
        "b" | "B" => format!("<cparam '{tag}' ({})>", bytes_of[0] as i8),
        "h" | "H" => format!(
            "<cparam '{tag}' ({})>",
            i16::from_ne_bytes([bytes_of[0], bytes_of[1]])
        ),
        "i" | "I" => format!(
            "<cparam '{tag}' ({})>",
            i32::from_ne_bytes([bytes_of[0], bytes_of[1], bytes_of[2], bytes_of[3]])
        ),
        "l" | "L" | "q" | "Q" => format!("<cparam '{tag}' ({})>", param.value[0] as i64),
        "d" | "f" => {
            let number = if tag == "f" {
                f64::from(f32::from_ne_bytes([
                    bytes_of[0],
                    bytes_of[1],
                    bytes_of[2],
                    bytes_of[3],
                ]))
            } else {
                f64::from_bits(param.value[0])
            };
            format!("<cparam '{tag}' ({})>", float::repr_text(number))
        }
        "c" => {
            let byte = bytes_of[0];
            if is_literal_char(byte) {
                format!("<cparam '{tag}' ('{}')>", char::from(byte))
            } else {
                format!("<cparam '{tag}' ('\\x{byte:02x}')>")
            }
        }
        "z" | "Z" | "P" => format!("<cparam '{tag}' ({:#x})>", param.value[0]),
        _ => format!("<cparam '{tag}' at {:#x}>", this.addr()),
    };
    string::from_str(rt, &text)
}

fn carg_obj(_: &mut Rt, this: Value) -> PyResult<Value> {
    let obj = carg(&this).expect("CArg").obj.get();
    Ok(if obj.is_unbound() { Value::NONE } else { obj })
}

static CARG_METHODS: &[MethodDef] = &[
    MethodDef::method("__repr__", NativeFn::NoArgs(carg_repr)).with_doc("Return repr(self)."),
    MethodDef::getter("_obj", carg_obj)
        .as_member()
        .with_doc("the wrapped object"),
];

// ---------------------------------------------------------------------------------------
// paramfunc and ConvParam

/// The call argument an instance converts to (the class's `paramfunc`); `None` for
/// classes without one.
fn param_of(rt: &mut Rt, object: Value) -> PyResult<Option<ParamValue>> {
    let Some(info) = stginfo::from_object(rt, object) else {
        return Ok(None);
    };
    let data = cdata::get(&object).expect("instances of ctypes classes are CData");
    let pointer = data.ptr.get();
    let param = match info.param.get() {
        Param::None => return Ok(None),
        Param::Simple => {
            let code = super::text(info.proto.get());
            let desc = fields::known(&code);
            let mut value = [0_u64; VALUE_WORDS];
            let count = (data.size.get().max(0) as usize).min(VALUE_WORDS * 8);
            // SAFETY: the object's memory spans `size` bytes; the buffer holds 32.
            unsafe { ptr::copy_nonoverlapping(pointer, value.as_mut_ptr().cast::<u8>(), count) };
            ParamValue {
                ffi: (desc.ffi)(),
                tag: desc.code,
                value,
                obj: object,
                size: 0,
            }
        }
        Param::StructUnion => {
            let size = data.size.get();
            let (data_pointer, keep) = if size as usize > size_of::<usize>() {
                let length = size as usize;
                // SAFETY: the object's memory spans `size` bytes.
                let copied = unsafe { super::memory::copy_block(rt, pointer, length) };
                let (block, copy) = copied?;
                (copy, block)
            } else {
                (pointer, object)
            };
            let mut param = ParamValue::pointer(data_pointer, keep);
            param.tag = "V";
            param.ffi = info.ffi();
            param.size = size;
            param
        }
        Param::Pointer | Param::FuncPtr => {
            // SAFETY: pointer-like objects hold a pointer at the start of their memory.
            let target = unsafe { fields::read_pointer(pointer) };
            ParamValue::pointer(target, object)
        }
        Param::Array => ParamValue::pointer(pointer, object),
    };
    Ok(Some(param))
}

/// A converted argument in the call's argument array (`struct argument`).
#[derive(Clone, Copy)]
struct Argument {
    ffi: *mut FfiType,
    value: [u64; VALUE_WORDS],
}

/// Converts one argument (`ConvParam`); the returned value is what must stay alive.
fn conv_param(rt: &mut Rt, object: Value, index: usize) -> PyResult<(Argument, Value)> {
    if let Some(param) = param_of(rt, object)? {
        let keep = new_carg(rt, param)?;
        return Ok((
            Argument {
                ffi: param.ffi,
                value: param.value,
            },
            keep,
        ));
    }
    if let Some(argument) = carg(&object) {
        let param = argument.param.get();
        return Ok((
            Argument {
                ffi: param.ffi,
                value: param.value,
            },
            object,
        ));
    }
    let mut value = [0_u64; VALUE_WORDS];
    if object.is_none() {
        return Ok((
            Argument {
                ffi: ffi::ptr_of(&ffi::ffi_type_pointer),
                value,
            },
            Value::UNBOUND,
        ));
    }
    if fields::is_int(rt, object) {
        let low = if object.is_int_or_bool() {
            object.as_int() as u64
        } else if let Some(small) = int::to_i64(object) {
            small as u64
        } else if !int::is_negative(object) && int::with_big(object, |big| big.bits() <= 64) {
            fields::int_mask(object)
        } else {
            return Err(rt.raise(Exc::OverflowError, "int too long to convert"));
        };
        value[0] = u64::from(low as u32);
        return Ok((
            Argument {
                ffi: ffi::ptr_of(&ffi::ffi_type_sint32),
                value,
            },
            Value::UNBOUND,
        ));
    }
    if let Some(data) = Gc::<bytes::Bytes>::downcast(object) {
        value[0] = bytes::data_ptr(data).addr() as u64;
        return Ok((
            Argument {
                ffi: ffi::ptr_of(&ffi::ffi_type_pointer),
                value,
            },
            object,
        ));
    }
    if let Some(text) = Gc::<string::Str>::downcast(object) {
        let mut units = fields::str_units(text);
        units.push(0);
        let (block, buffer) = super::memory::new_block(rt, units.len() * 4)?;
        // SAFETY: the block holds `units.len()` units.
        unsafe { fields::write_wide(buffer, &units) };
        value[0] = buffer.addr() as u64;
        return Ok((
            Argument {
                ffi: ffi::ptr_of(&ffi::ffi_type_pointer),
                value,
            },
            block,
        ));
    }
    if let Some(parameter) = super::getattr_opt(rt, object, "_as_parameter_")? {
        rt.check_native_stack(" while processing _as_parameter_")?;
        return conv_param(rt, parameter, index);
    }
    Err(rt.raise(
        Exc::TypeError,
        format!("Don't know how to convert parameter {index}"),
    ))
}

/// The libffi type of a result type (`_ctypes_get_ffi_type`): `int` for no type or a
/// non-ctypes callable.
fn result_ffi(restype: Value) -> *mut FfiType {
    if restype.is_unbound() {
        return ffi::ptr_of(&ffi::ffi_type_sint32);
    }
    stginfo::from_type(restype)
        .map_or_else(|| ffi::ptr_of(&ffi::ffi_type_sint32), stginfo::StgInfo::ffi)
}

/// Prepares the interface and calls `function` (`_call_function_pointer`). A call with more
/// arguments than `argtypes` is variadic (`ffi_prep_cif_var`, required on Apple arm64).
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors CPython's _call_function_pointer"
)]
fn call_function_pointer(
    rt: &mut Rt,
    flags: i32,
    function: *const c_void,
    avalues: &mut [*mut c_void],
    atypes: &mut [*mut FfiType],
    restype: *mut FfiType,
    result: *mut c_void,
    argtype_count: usize,
) -> PyResult<()> {
    let mut cif = FfiCif::new();
    let count = atypes.len() as u32;
    let variadic = argtype_count != 0 && atypes.len() > argtype_count;
    let status = if variadic {
        // SAFETY: the types describe `count` arguments, `argtype_count` of them fixed.
        unsafe {
            ffi::ffi_prep_cif_var(
                &raw mut cif,
                ffi::DEFAULT_ABI,
                argtype_count as u32,
                count,
                restype,
                atypes.as_mut_ptr(),
            )
        }
    } else {
        // SAFETY: the types describe `count` arguments.
        unsafe {
            ffi::ffi_prep_cif(
                &raw mut cif,
                ffi::DEFAULT_ABI,
                count,
                restype,
                atypes.as_mut_ptr(),
            )
        }
    };
    if status != ffi::OK {
        let message = if variadic {
            "ffi_prep_cif_var failed"
        } else {
            "ffi_prep_cif failed"
        };
        return Err(rt.raise(Exc::RuntimeError, message));
    }
    let call = ForeignCall {
        cif: &raw mut cif,
        function,
        result,
        avalues: avalues.as_mut_ptr(),
        use_errno: flags & FUNCFLAG_USE_ERRNO != 0,
    };
    let scope = capi::is_bound(rt).then(|| capi::CallScope::enter(rt));
    super::with_current(rt, |raw| {
        if flags & FUNCFLAG_PYTHONAPI != 0 {
            // SAFETY: as `ForeignCall::run`'s contract, below.
            unsafe { call.run() };
        } else {
            // CPython releases the GIL around every foreign call but those of `PyDLL`
            // functions; a callback into Python takes it back (`callback::closure_entry`).
            // `_x2.interrupt` ends a system call the function blocks in (ADR 0209).
            // SAFETY: `raw` is the runtime `with_current` was given, borrowed by nobody else
            // while the body runs.
            let rt = unsafe { &mut *raw };
            // SAFETY: the interface describes `function`'s signature as the caller declared
            // it; every argument pointer refers to Rust-owned storage or to objects the
            // caller's frame keeps alive (objects never move), and `result` holds the result
            // type. Nothing in the call touches the interpreter.
            crate::stdlib::release::interruptible(rt, move || unsafe { call.run() });
        }
    });
    drop(scope);
    if flags & FUNCFLAG_PYTHONAPI != 0 && rt.is_pending() {
        return Err(rt.raised());
    }
    Ok(())
}

/// One prepared libffi call: what `ffi_call` needs, sent to the code that runs it with the GIL
/// released.
struct ForeignCall {
    cif: *mut FfiCif,
    function: *const c_void,
    result: *mut c_void,
    avalues: *mut *mut c_void,
    use_errno: bool,
}

// SAFETY: the pointers refer to storage the calling frame owns or keeps alive until the call
// returns; the call runs on the thread that prepared it.
unsafe impl Send for ForeignCall {}

impl ForeignCall {
    /// Calls the function, exchanging `errno` with ctypes' private copy around it when asked.
    ///
    /// # Safety
    /// `cif` describes `function`'s signature; every argument pointer refers to live storage
    /// of its type and `result` holds the result type.
    unsafe fn run(self) {
        if self.use_errno {
            super::swap_errno();
        }
        // SAFETY: caller contract.
        unsafe { ffi::ffi_call(self.cif, self.function, self.result, self.avalues) };
        if self.use_errno {
            super::swap_errno();
        }
    }
}

/// Converts the C result to Python (`GetResult`).
fn get_result(rt: &mut Rt, restype: Value, result: *mut u8, checker: Value) -> PyResult<Value> {
    // SAFETY: the result buffer holds at least an `ffi_arg`.
    let as_int = || unsafe { result.cast::<i32>().read_unaligned() };
    if restype.is_unbound() {
        return Ok(Value::int(i64::from(as_int())).expect("small"));
    }
    if restype.is_none() {
        return Ok(Value::NONE);
    }
    let Some(info) = stginfo::from_type(restype) else {
        let number = Value::int(i64::from(as_int())).expect("small");
        return pycall::call(rt, restype, &[number], Value::NONE);
    };
    let value = match info.accessor.get() {
        Some(accessor) if !stginfo::simple_instance(rt, restype) => {
            if accessor.kind == Kind::Object {
                // SAFETY: the result is a pointer.
                let pointer = unsafe { fields::read_pointer(result) };
                super::object_steal(rt, pointer.cast())?
            } else {
                // SAFETY: the buffer holds a value of the result type.
                unsafe { fields::get(rt, accessor, result, info.size.get()) }?
            }
        }
        _ => cdata::from_base_obj(rt, restype, None, 0, result)?,
    };
    if checker.is_unbound() || checker.is_none() {
        return Ok(value);
    }
    pycall::call(rt, checker, &[value], Value::NONE)
}

/// Whether libffi on this target takes this argument through a copy (`IS_PASS_BY_REF`).
#[cfg(target_arch = "aarch64")]
const fn pass_by_ref(size: usize) -> bool {
    size > 8 || !size.is_power_of_two()
}

/// Whether libffi on this target takes this argument through a copy (`IS_PASS_BY_REF`).
#[cfg(not(target_arch = "aarch64"))]
const fn pass_by_ref(_: usize) -> bool {
    false
}

/// Calls `function` with the tuple `arguments` (`_ctypes_callproc`). `converters` is a tuple
/// of `from_param` methods (or `UNBOUND`); `restype` and `checker` are `UNBOUND` for none.
pub fn callproc(
    rt: &mut Rt,
    function: *const c_void,
    arguments: Value,
    flags: i32,
    converters: Value,
    restype: Value,
    checker: Value,
) -> PyResult<Value> {
    let address = super::from_pointer(rt, function)?;
    super::audit(rt, "ctypes.call_function", &[address, arguments])?;
    if flags & FUNCFLAG_PYTHONAPI != 0 {
        // Functions of the Python C API need it bound before they run.
        super::ensure_capi(rt)?;
    }
    let arguments = Gc::<tuple::Tuple>::downcast(arguments).expect("argument tuple");
    let count = tuple::len(arguments);
    if count > MAX_ARGCOUNT {
        let error = registered(rt, &ARGUMENT_ERROR);
        return Err(rt.raise_class(
            error,
            format!("too many arguments ({count}), maximum is {MAX_ARGCOUNT}"),
        ));
    }
    let converters = Gc::<tuple::Tuple>::downcast(converters);
    let argtype_count = converters.map_or(0, tuple::len);
    rooted(rt, count, |rt, keeps| {
        let mut converted: Vec<Argument> = Vec::with_capacity(count);
        for (index, slot) in keeps.cells().iter().enumerate() {
            let argument = tuple::item(arguments, index);
            let result = match converters.filter(|_| index < argtype_count) {
                Some(converters) => {
                    let converter = tuple::item(converters, index);
                    pycall::call(rt, converter, &[argument], Value::NONE).and_then(|value| {
                        slot.set(value);
                        conv_param(rt, value, index + 1)
                    })
                }
                None => conv_param(rt, argument, index + 1),
            };
            let Ok((converted_argument, keep)) = result else {
                let error = registered(rt, &ARGUMENT_ERROR);
                return Err(super::extend_error(
                    rt,
                    error,
                    &format!("argument {}: ", index + 1),
                ));
            };
            if !keep.is_unbound() {
                slot.set(keep);
            }
            converted.push(converted_argument);
        }
        let rtype = if restype.is_none() {
            ffi::ptr_of(&ffi::ffi_type_void)
        } else {
            result_ffi(restype)
        };
        // SAFETY: plain read of a live libffi type description.
        let result_size = unsafe { (*rtype).size }.max(8);
        let mut result = vec![0_u128; result_size.div_ceil(16)];
        let mut copies: Vec<Vec<u128>> = Vec::new();
        let mut atypes: Vec<*mut FfiType> = converted.iter().map(|argument| argument.ffi).collect();
        let mut avalues: Vec<*mut c_void> = Vec::with_capacity(count);
        for argument in &mut converted {
            // SAFETY: plain read of a live libffi type description.
            let description = unsafe { *argument.ffi };
            let is_struct = description.kind == ffi::TYPE_STRUCT;
            let source: *mut u8 = if is_struct {
                fields::address(argument.value[0])
            } else {
                argument.value.as_mut_ptr().cast()
            };
            if pass_by_ref(description.size) {
                let mut copy = vec![0_u128; description.size.div_ceil(16).max(1)];
                // SAFETY: the source holds `size` bytes (the structure, or the value buffer).
                unsafe {
                    ptr::copy_nonoverlapping(
                        source,
                        copy.as_mut_ptr().cast::<u8>(),
                        description.size,
                    );
                }
                avalues.push(copy.as_mut_ptr().cast());
                copies.push(copy);
            } else {
                avalues.push(source.cast());
            }
        }
        call_function_pointer(
            rt,
            flags,
            function,
            &mut avalues,
            &mut atypes,
            rtype,
            result.as_mut_ptr().cast(),
            argtype_count,
        )?;
        drop(copies);
        get_result(rt, restype, result.as_mut_ptr().cast(), checker)
    })
}

// ---------------------------------------------------------------------------------------
// c_char_p / c_wchar_p / c_void_p .from_param

fn pointed_accessor(rt: &Rt, value: Value) -> Option<Accessor> {
    let info = stginfo::from_object(rt, value)?;
    stginfo::from_type(info.proto.get())?.accessor.get()
}

fn carg_object_accessor(rt: &Rt, value: Value) -> Option<Accessor> {
    let object = carg(&value)?.obj.get();
    if object.is_unbound() {
        return None;
    }
    stginfo::from_object(rt, object)?.accessor.get()
}

fn string_from_param(
    rt: &mut Rt,
    this: Value,
    value: Value,
    code: &'static str,
    item: &'static str,
    accepts: fn(&Rt, Value) -> bool,
    class_name: &'static str,
) -> PyResult<Value> {
    if value.is_none() {
        return Ok(Value::NONE);
    }
    if accepts(rt, value) {
        return new_carg_from_value(rt, fields::known(code), value, 0);
    }
    if typeops::isinstance(rt, value, this)? {
        return Ok(value);
    }
    if (super::instance_of(rt, value, &ARRAY) || super::instance_of(rt, value, &POINTER))
        && pointed_accessor(rt, value).is_some_and(|accessor| accessor.is_native(item))
    {
        return Ok(value);
    }
    if carg(&value).is_some()
        && carg_object_accessor(rt, value).is_some_and(|accessor| accessor.is_native(item))
    {
        return Ok(value);
    }
    if let Some(parameter) = super::getattr_opt(rt, value, "_as_parameter_")? {
        rt.check_native_stack(" while processing _as_parameter_")?;
        return string_from_param(rt, this, parameter, code, item, accepts, class_name);
    }
    let shown: String = rt.type_name(value).to_string().chars().take(200).collect();
    Err(rt.raise(
        Exc::TypeError,
        format!("'{shown}' object cannot be interpreted as ctypes.{class_name}"),
    ))
}

fn is_bytes(_: &Rt, value: Value) -> bool {
    Gc::<bytes::Bytes>::downcast(value).is_some()
}

fn is_str(_: &Rt, value: Value) -> bool {
    Gc::<string::Str>::downcast(value).is_some()
}

fn c_char_p_from_param(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    string_from_param(rt, this, value, "z", "c", is_bytes, "c_char_p")
}

fn c_wchar_p_from_param(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    string_from_param(rt, this, value, "Z", "u", is_str, "c_wchar_p")
}

fn c_void_p_from_param(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    if value.is_none() {
        return Ok(Value::NONE);
    }
    if fields::is_int(rt, value) {
        return new_carg_from_value(rt, fields::known("P"), value, size_of::<usize>() as isize);
    }
    if is_bytes(rt, value) {
        return new_carg_from_value(rt, fields::known("z"), value, 0);
    }
    if is_str(rt, value) {
        return new_carg_from_value(rt, fields::known("Z"), value, 0);
    }
    if typeops::isinstance(rt, value, this)? {
        return Ok(value);
    }
    if super::instance_of(rt, value, &ARRAY) || super::instance_of(rt, value, &POINTER) {
        return Ok(value);
    }
    if let Some(argument) = carg(&value)
        && argument.param.get().tag == "P"
    {
        return Ok(value);
    }
    if super::instance_of(rt, value, &FUNCPTR) {
        let data = cdata::get(&value).expect("CData");
        // SAFETY: function pointer objects hold the function address.
        let target = unsafe { fields::read_pointer(data.ptr.get()) };
        return new_carg(rt, ParamValue::pointer(target, value));
    }
    if let Some(data) = cdata::get(&value)
        && let Some(info) = stginfo::from_object(rt, value)
        && Gc::<string::Str>::downcast(info.proto.get()).is_some()
        && matches!(
            super::text(info.proto.get()).chars().next(),
            Some('z' | 'Z')
        )
    {
        // SAFETY: `c_char_p`/`c_wchar_p` objects hold a pointer.
        let target = unsafe { fields::read_pointer(data.ptr.get()) };
        let mut param = ParamValue::pointer(target, value);
        param.tag = "Z";
        return new_carg(rt, param);
    }
    if let Some(parameter) = super::getattr_opt(rt, value, "_as_parameter_")? {
        rt.check_native_stack(" while processing _as_parameter_")?;
        return c_void_p_from_param(rt, this, parameter);
    }
    let shown: String = rt.type_name(value).to_string().chars().take(200).collect();
    Err(rt.raise(
        Exc::TypeError,
        format!("'{shown}' object cannot be interpreted as ctypes.c_void_p"),
    ))
}

const FROM_PARAM_DOC: &str = "from_param($type, value, /)\n--\n\n";

/// `c_char_p.from_param`, installed on `c_char_p` by `PyCSimpleType.__init__`.
pub static C_CHAR_P_FROM_PARAM: MethodDef =
    MethodDef::class_method("from_param", NativeFn::OneArg(c_char_p_from_param))
        .with_doc(FROM_PARAM_DOC);
/// `c_wchar_p.from_param`.
pub static C_WCHAR_P_FROM_PARAM: MethodDef =
    MethodDef::class_method("from_param", NativeFn::OneArg(c_wchar_p_from_param))
        .with_doc(FROM_PARAM_DOC);
/// `c_void_p.from_param`.
pub static C_VOID_P_FROM_PARAM: MethodDef =
    MethodDef::class_method("from_param", NativeFn::OneArg(c_void_p_from_param))
        .with_doc(FROM_PARAM_DOC);

// ---------------------------------------------------------------------------------------
// CFuncPtr

const PARAMFLAG_FIN: u64 = 0x1;
const PARAMFLAG_FOUT: u64 = 0x2;
const PARAMFLAG_FLCID: u64 = 0x4;

/// The value of a function's own setting, or the class's (`UNBOUND` for neither).
const fn own_or_class(own: Value, class: Value) -> Value {
    if own.is_unbound() { class } else { own }
}

/// `_check_outarg_type`.
fn check_outarg_type(rt: &mut Rt, argument: Value, index: usize) -> PyResult<()> {
    if super::type_instance_of(rt, argument, &POINTER_TYPE)
        || super::type_instance_of(rt, argument, &ARRAY_TYPE)
    {
        return Ok(());
    }
    if let Some(info) = stginfo::from_type(argument)
        && Gc::<string::Str>::downcast(info.proto.get()).is_some()
        && super::text(info.proto.get())
            .chars()
            .next()
            .is_some_and(|code| "PzZ".contains(code))
    {
        return Ok(());
    }
    let shown = match Gc::<Type>::downcast(argument) {
        Some(ty) => ty.display_name().to_string(),
        None => rt.type_name(argument).to_string(),
    };
    Err(rt.raise(
        Exc::TypeError,
        format!("'out' parameter {index} must be a pointer type, not {shown}"),
    ))
}

/// `_validate_paramflags`; `paramflags` and `argtypes` are `UNBOUND` for none.
fn validate_paramflags(
    rt: &mut Rt,
    class: Value,
    paramflags: Value,
    argtypes: Value,
) -> PyResult<()> {
    let Some(info) = stginfo::from_type(class) else {
        return Err(rt.raise(Exc::TypeError, "abstract class"));
    };
    let argtypes = own_or_class(argtypes, info.argtypes.get());
    if paramflags.is_unbound() || argtypes.is_unbound() || argtypes.is_none() {
        return Ok(());
    }
    let Some(flags) = Gc::<tuple::Tuple>::downcast(paramflags) else {
        return Err(rt.raise(Exc::TypeError, "paramflags must be a tuple or None"));
    };
    let types = stginfo::sequence_fast(rt, argtypes, "argtypes must be a sequence")?;
    if tuple::len(flags) != tuple::len(types) {
        return Err(rt.raise(
            Exc::ValueError,
            "paramflags must have the same length as argtypes",
        ));
    }
    for index in 0..tuple::len(flags) {
        let item = tuple::item(flags, index);
        let valid = Gc::<tuple::Tuple>::downcast(item).filter(|item| {
            let length = tuple::len(*item);
            (1..=3).contains(&length)
                && fields::is_int(rt, tuple::item(*item, 0))
                && (length < 2
                    || tuple::item(*item, 1).is_none()
                    || is_str(rt, tuple::item(*item, 1)))
        });
        let Some(item) = valid else {
            return Err(rt.raise(
                Exc::TypeError,
                "paramflags must be a sequence of (int [,string [,value]]) tuples",
            ));
        };
        let flag = fields::int_mask(tuple::item(item, 0));
        match flag & (PARAMFLAG_FIN | PARAMFLAG_FOUT | PARAMFLAG_FLCID) {
            0 | PARAMFLAG_FIN | 0x5 | 0x3 => {}
            PARAMFLAG_FOUT => check_outarg_type(rt, tuple::item(types, index), index + 1)?,
            _ => {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("paramflag value {} not supported", flag as i32),
                ));
            }
        }
    }
    Ok(())
}

/// `function name must be string, bytes object or integer` (`_get_name`).
fn function_name(rt: &mut Rt, value: Value) -> PyResult<String> {
    if let Some(data) = Gc::<bytes::Bytes>::downcast(value) {
        return Ok(String::from_utf8_lossy(bytes::as_bytes(&data)).into_owned());
    }
    if let Some(text) = Gc::<string::Str>::downcast(value) {
        return Ok(text.to_string());
    }
    Err(rt.raise(
        Exc::TypeError,
        "function name must be string, bytes object or integer",
    ))
}

/// `CFuncPtr((name, dll), paramflags=None)` (`PyCFuncPtr_FromDll`).
fn from_dll(rt: &mut Rt, class: Value, args: &[Value]) -> PyResult<Value> {
    if args.len() > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("function takes at most 2 arguments ({} given)", args.len()),
        ));
    }
    let paramflags = args
        .get(1)
        .copied()
        .filter(|flags| !flags.is_none())
        .unwrap_or(Value::UNBOUND);
    let spec = stginfo::sequence_fast(rt, args[0], "illegal func_spec argument")?;
    if tuple::len(spec) != 2 {
        return Err(rt.raise(Exc::TypeError, "illegal func_spec argument"));
    }
    let name = function_name(rt, tuple::item(spec, 0))?;
    let dll = tuple::item(spec, 1);
    rooted(rt, 3, |rt, values| {
        values.set(0, spec.value(rt));
        values.set(1, string::from_str(rt, &name)?);
        super::audit(rt, "ctypes.dlsym", &[dll, values[1]])?;
        let handle = super::getattr(rt, dll, "_handle")?;
        if !fields::is_int(rt, handle) {
            return Err(rt.raise(
                Exc::TypeError,
                "the _handle attribute of the second argument must be an integer",
            ));
        }
        let Ok(handle) = super::as_pointer(rt, handle) else {
            rt.clear_exception();
            return Err(rt.raise(
                Exc::ValueError,
                "could not convert the _handle attribute to a pointer",
            ));
        };
        let symbol = std::ffi::CString::new(name.clone()).unwrap_or_default();
        // SAFETY: clears the previous error; no preconditions.
        unsafe { libc::dlerror() };
        // SAFETY: a handle from `dlopen` (as C trusts) and a NUL-terminated name.
        let address = unsafe { libc::dlsym(handle.cast(), symbol.as_ptr()) };
        if address.is_null() {
            // SAFETY: no preconditions; the result is null or a C string.
            let message = unsafe { libc::dlerror() };
            if !message.is_null() {
                // SAFETY: non-null `dlerror` results are NUL-terminated strings.
                let data = unsafe { core::ffi::CStr::from_ptr(message) }
                    .to_bytes()
                    .to_vec();
                let errors = super::name(rt, "surrogateescape")?;
                let text = bytes::decode(rt, &data, Value::MISSING, errors)?;
                return Err(rt.raise(Exc::AttributeError, objects::ErrArg::Value(text)));
            }
            return Err(rt.raise(Exc::AttributeError, format!("function '{name}' not found")));
        }
        validate_paramflags(rt, class, paramflags, Value::UNBOUND)?;
        values.set(2, cdata::generic_new(rt, class)?);
        let function = values[2];
        let data = cdata::get(&function).expect("CData");
        data.store(rt, &data.func.paramflags, paramflags);
        // SAFETY: function pointer objects hold the function address.
        unsafe { fields::write_pointer(data.ptr.get(), address.cast()) };
        cdata::keep_ref(rt, function, 0, dll)?;
        data.store(rt, &data.func.callable, function);
        Ok(function)
    })
}

fn funcptr_new(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let positional = args.len() - Gc::<tuple::Tuple>::downcast(kwnames).map_or(0, tuple::len);
    let args = &args[..positional];
    if args.is_empty() {
        return cdata::generic_new(rt, class);
    }
    if Gc::<tuple::Tuple>::downcast(args[0]).is_some() {
        return from_dll(rt, class, args);
    }
    if args.len() == 1 && fields::is_int(rt, args[0]) {
        let address = super::as_pointer(rt, args[0])?;
        let function = cdata::generic_new(rt, class)?;
        let data = cdata::get(&function).expect("CData");
        // SAFETY: function pointer objects hold the function address.
        unsafe { fields::write_pointer(data.ptr.get(), address) };
        return Ok(function);
    }
    if args.len() != 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("function takes exactly 1 argument ({} given)", args.len()),
        ));
    }
    let callable = args[0];
    if !super::is_callable(rt, callable) {
        return Err(rt.raise(
            Exc::TypeError,
            "argument must be callable or integer function address",
        ));
    }
    let Some(info) = stginfo::from_type(class).filter(|info| !info.argtypes.get().is_unbound())
    else {
        return Err(rt.raise(
            Exc::TypeError,
            "cannot construct instance of this class: no argtypes",
        ));
    };
    let argtypes = stginfo::sequence_fast(rt, info.argtypes.get(), "argtypes must be a sequence")?;
    rooted(rt, 2, |rt, values| {
        let argtypes = argtypes.value(rt);
        let thunk =
            super::callback::alloc(rt, callable, argtypes, info.restype.get(), info.flags.get())?;
        values.set(0, thunk);
        values.set(1, cdata::generic_new(rt, class)?);
        let function = values[1];
        let data = cdata::get(&function).expect("CData");
        data.store(rt, &data.func.callable, callable);
        data.store(rt, &data.func.thunk, thunk);
        let code = super::callback::code_address(thunk);
        // SAFETY: function pointer objects hold the function address.
        unsafe { fields::write_pointer(data.ptr.get(), code) };
        cdata::keep_ref(rt, function, 0, thunk)?;
        Ok(function)
    })
}

/// Fetches an argument for an `in` parameter (`_get_arg`).
fn get_arg(
    rt: &mut Rt,
    position: &mut usize,
    name: Value,
    default: Value,
    positional: &[Value],
    keywords: Option<(Gc<tuple::Tuple>, &[Value])>,
) -> PyResult<Value> {
    if *position < positional.len() {
        let value = positional[*position];
        *position += 1;
        return Ok(value);
    }
    if let Some((names, values)) = keywords
        && !name.is_unbound()
        && !name.is_none()
    {
        let wanted = super::text(name);
        for (&keyword, &value) in tuple::as_slice(&names).iter().zip(values) {
            if super::text(keyword) == wanted {
                *position += 1;
                return Ok(value);
            }
        }
    }
    if !default.is_unbound() {
        return Ok(default);
    }
    if !name.is_unbound() && !name.is_none() {
        let shown = super::text(name);
        return Err(rt.raise(
            Exc::TypeError,
            format!("required argument '{shown}' missing"),
        ));
    }
    Err(rt.raise(Exc::TypeError, "not enough arguments"))
}

/// The argument tuple for the call and the masks of results (`_build_callargs`).
struct CallArgs {
    arguments: Value,
    outmask: u64,
    inoutmask: u64,
    results: usize,
}

fn build_callargs(
    rt: &mut Rt,
    function: Value,
    argtypes: Value,
    positional: &[Value],
    keywords: Option<(Gc<tuple::Tuple>, &[Value])>,
) -> PyResult<CallArgs> {
    let paramflags = cdata::get(&function).expect("CData").func.paramflags.get();
    let types = if argtypes.is_unbound() || argtypes.is_none() {
        None
    } else {
        Some(stginfo::sequence_fast(
            rt,
            argtypes,
            "argtypes must be a sequence",
        )?)
    };
    let flags = Gc::<tuple::Tuple>::downcast(paramflags);
    let (Some(types), Some(flags)) = (types.filter(|types| tuple::len(*types) != 0), flags) else {
        return Ok(CallArgs {
            arguments: tuple::from_slice(rt, positional)?,
            outmask: 0,
            inoutmask: 0,
            results: 0,
        });
    };
    let count = tuple::len(types);
    let mut outmask = 0;
    let mut inoutmask = 0;
    let mut results = 0;
    let mut consumed = 0;
    let arguments = rooted(rt, count + 1, |rt, values| {
        let (mut slots, mut rest) = values.split_at_mut(count);
        rest.set(0, types.value(rt));
        for (index, slot) in slots.cells().iter().enumerate() {
            let item = Gc::<tuple::Tuple>::downcast(tuple::item(flags, index))
                .expect("validated paramflags");
            let size = tuple::len(item);
            let flag = fields::int_mask(tuple::item(item, 0));
            let name = if size > 1 {
                tuple::item(item, 1)
            } else {
                Value::UNBOUND
            };
            let default = if size > 2 {
                tuple::item(item, 2)
            } else {
                Value::UNBOUND
            };
            let bit = 1_u64 << index;
            match flag & (PARAMFLAG_FIN | PARAMFLAG_FOUT | PARAMFLAG_FLCID) {
                0x5 => {
                    slot.set(if default.is_unbound() {
                        Value::int(0).expect("small")
                    } else {
                        default
                    });
                }
                0x3 | 0 | PARAMFLAG_FIN => {
                    if flag & 0x3 == 0x3 {
                        inoutmask |= bit;
                        results += 1;
                    }
                    slot.set(get_arg(
                        rt,
                        &mut consumed,
                        name,
                        default,
                        positional,
                        keywords,
                    )?);
                }
                PARAMFLAG_FOUT => {
                    if !default.is_unbound() {
                        slot.set(default);
                        outmask |= bit;
                        results += 1;
                        continue;
                    }
                    let argument_type = tuple::item(types, index);
                    let Some(info) = stginfo::from_type(argument_type) else {
                        return Err(rt.raise(Exc::RuntimeError, "NULL stginfo unexpected"));
                    };
                    if Gc::<string::Str>::downcast(info.proto.get()).is_some() {
                        let shown = Gc::<Type>::downcast(argument_type)
                            .expect("type")
                            .display_name()
                            .to_string();
                        return Err(rt.raise(
                            Exc::TypeError,
                            format!("{shown} 'out' parameter must be passed as default value"),
                        ));
                    }
                    let constructor = if super::type_instance_of(rt, argument_type, &ARRAY_TYPE) {
                        argument_type
                    } else {
                        info.proto.get()
                    };
                    slot.set(pycall::call(rt, constructor, &[], Value::NONE)?);
                    outmask |= bit;
                    results += 1;
                }
                _ => {
                    return Err(rt.raise(
                        Exc::ValueError,
                        format!("paramflag {} not yet implemented", flag as u32),
                    ));
                }
            }
        }
        let actual = positional.len() + keywords.map_or(0, |(names, _)| tuple::len(names));
        if actual != consumed {
            return Err(rt.raise(
                Exc::TypeError,
                format!("call takes exactly {consumed} arguments ({actual} given)"),
            ));
        }
        tuple::from_slice(rt, &slots)
    })?;
    Ok(CallArgs {
        arguments,
        outmask,
        inoutmask,
        results,
    })
}

/// The return value of a call with output parameters (`_build_result`).
fn build_result(rt: &mut Rt, result: Value, call: &CallArgs) -> PyResult<Value> {
    if call.results == 0 {
        return Ok(result);
    }
    let arguments = Gc::<tuple::Tuple>::downcast(call.arguments).expect("callargs tuple");
    rooted(rt, call.results, |rt, values| {
        let mut index = 0;
        for position in 0..tuple::len(arguments).min(64) {
            let bit = 1_u64 << position;
            let value = if call.inoutmask & bit != 0 {
                tuple::item(arguments, position)
            } else if call.outmask & bit != 0 {
                let argument = tuple::item(arguments, position);
                let method = super::getattr(rt, argument, "__ctypes_from_outparam__")?;
                pycall::call(rt, method, &[], Value::NONE)?
            } else {
                continue;
            };
            if call.results == 1 {
                return Ok(value);
            }
            values.set(index, value);
            index += 1;
            if index == call.results {
                break;
            }
        }
        tuple::from_slice(rt, values)
    })
}

const fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

fn funcptr_call(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let info = stginfo::from_object(rt, this).expect("function pointer info");
    let data = cdata::get(&this).expect("CData");
    let func = &data.func;
    let restype = own_or_class(func.restype.get(), info.restype.get());
    let converters = own_or_class(func.converters.get(), info.converters.get());
    let checker = own_or_class(func.checker.get(), info.checker.get());
    let argtypes = own_or_class(func.argtypes.get(), info.argtypes.get());
    let errcheck = func.errcheck.get();
    // SAFETY: function pointer objects hold the function address.
    let function = unsafe { fields::read_pointer(data.ptr.get()) };
    let names = Gc::<tuple::Tuple>::downcast(kwnames).filter(|names| tuple::len(*names) != 0);
    let keyword_count = names.map_or(0, tuple::len);
    let positional = &args[..args.len() - keyword_count];
    let keywords = names.map(|names| (names, &args[args.len() - keyword_count..]));
    let call = build_callargs(rt, this, argtypes, positional, keywords)?;
    rooted(rt, 2, |rt, values| {
        values.set(0, call.arguments);
        let arguments = Gc::<tuple::Tuple>::downcast(call.arguments).expect("tuple");
        if let Some(converters) = Gc::<tuple::Tuple>::downcast(converters) {
            let required = tuple::len(converters);
            let actual = tuple::len(arguments);
            if info.flags.get() & FUNCFLAG_CDECL == FUNCFLAG_CDECL {
                if required > actual {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format!(
                            "this function takes at least {required} argument{} ({actual} given)",
                            plural(required)
                        ),
                    ));
                }
            } else if required != actual {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "this function takes {required} argument{} ({actual} given)",
                        plural(required)
                    ),
                ));
            }
        }
        let result = callproc(
            rt,
            function.cast(),
            call.arguments,
            info.flags.get(),
            converters,
            restype,
            checker,
        )?;
        values.set(1, result);
        if !errcheck.is_unbound() {
            let checked = pycall::call(
                rt,
                errcheck,
                &[values[1], this, call.arguments],
                Value::NONE,
            )?;
            if checked != call.arguments {
                return Ok(checked);
            }
        }
        build_result(rt, values[1], &call)
    })
}

fn funcptr_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = rt.type_of(this).display_name().to_string();
    string::from_str(rt, &format!("<{name} object at {:#x}>", this.addr()))
}

fn funcptr_bool(_: &mut Rt, this: Value) -> PyResult<Value> {
    let data = cdata::get(&this).expect("CData");
    // SAFETY: function pointer objects hold the function address.
    let target = unsafe { fields::read_pointer(data.ptr.get()) };
    Ok(Value::from_bool(!target.is_null()))
}

fn errcheck_get(_: &mut Rt, this: Value) -> PyResult<Value> {
    let value = cdata::get(&this).expect("CData").func.errcheck.get();
    Ok(if value.is_unbound() {
        Value::NONE
    } else {
        value
    })
}

fn errcheck_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    if let Some(value) = value
        && !super::is_callable(rt, value)
    {
        return Err(rt.raise(Exc::TypeError, "the errcheck attribute must be callable"));
    }
    let data = cdata::get(&this).expect("CData");
    data.store(rt, &data.func.errcheck, value.unwrap_or(Value::UNBOUND));
    Ok(())
}

fn restype_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let own = cdata::get(&this).expect("CData").func.restype.get();
    if !own.is_unbound() {
        return Ok(own);
    }
    let info = stginfo::from_object(rt, this).expect("function pointer info");
    let restype = info.restype.get();
    Ok(if restype.is_unbound() {
        Value::NONE
    } else {
        restype
    })
}

fn restype_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let data = cdata::get(&this).expect("CData");
    let Some(value) = value else {
        data.store(rt, &data.func.restype, Value::UNBOUND);
        data.store(rt, &data.func.checker, Value::UNBOUND);
        return Ok(());
    };
    if !value.is_none() && stginfo::from_type(value).is_none() && !super::is_callable(rt, value) {
        return Err(rt.raise(
            Exc::TypeError,
            "restype must be a type, a callable, or None",
        ));
    }
    let checker = super::getattr_opt(rt, value, "_check_retval_")?.unwrap_or(Value::UNBOUND);
    data.store(rt, &data.func.checker, checker);
    data.store(rt, &data.func.restype, value);
    Ok(())
}

fn argtypes_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let own = cdata::get(&this).expect("CData").func.argtypes.get();
    if !own.is_unbound() {
        return Ok(own);
    }
    let info = stginfo::from_object(rt, this).expect("function pointer info");
    let argtypes = info.argtypes.get();
    Ok(if argtypes.is_unbound() {
        Value::NONE
    } else {
        argtypes
    })
}

fn argtypes_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let data = cdata::get(&this).expect("CData");
    match value.filter(|value| !value.is_none()) {
        None => {
            data.store(rt, &data.func.argtypes, Value::UNBOUND);
            data.store(rt, &data.func.converters, Value::UNBOUND);
        }
        Some(value) => {
            let converters = stginfo::converters_from_argtypes(rt, value)?;
            let class = rt.type_of(this).value(rt);
            validate_paramflags(rt, class, data.func.paramflags.get(), value)?;
            data.store(rt, &data.func.converters, converters);
            data.store(rt, &data.func.argtypes, value);
        }
    }
    Ok(())
}

static FUNCPTR_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(funcptr_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__call__", NativeFn::Keywords(funcptr_call))
        .with_doc("Call self as a function."),
    MethodDef::method("__repr__", NativeFn::NoArgs(funcptr_repr)).with_doc("Return repr(self)."),
    MethodDef::method("__bool__", NativeFn::NoArgs(funcptr_bool))
        .with_doc("True if self else False"),
    MethodDef::getset("errcheck", errcheck_get, errcheck_set)
        .with_doc("a function to check for errors"),
    MethodDef::getset("restype", restype_get, restype_set).with_doc("specify the result type"),
    MethodDef::getset("argtypes", argtypes_get, argtypes_set)
        .with_doc("specify the argument types"),
];

/// Creates `CArgObject` and `CFuncPtr`.
pub fn init_types(vm: &mut VmThread) -> PyResult<()> {
    let carg_type = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "CArgObject",
            module: "_ctypes",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: CARG_METHODS,
        },
        &[],
    )?;
    vm.register_type(&CARG, carg_type);
    let funcptr = cdata::new_class(
        vm,
        "CFuncPtr",
        "Function Pointer",
        &FUNCPTR_TYPE,
        FUNCPTR_METHODS,
    )?;
    vm.register_type(&FUNCPTR, funcptr);
    Ok(())
}
