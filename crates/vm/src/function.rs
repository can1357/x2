//! The `function` family (PLAN.md §2.4 `Function`): a Python function, always tagged
//! `Kind::Func` (function cannot be subclassed, V2).
//!
//! The first three words are what calls and returns read on every Python call: `kbase` (F4
//! loads it from the caller's function on `RETURN`), `entry` (the first word of the code's
//! execution copy, `ENTER`) and the code. `fast_arity` is the positional count the
//! exact-arity call path accepts (F7), or [`NO_FAST_ARITY`]; `receiver_arity` the count it
//! accepts when the call supplies a receiver first. `version` changes whenever
//! something a call-site cache may depend on changes (`__code__`, `__defaults__`,
//! `__kwdefaults__`); 0 means "never cache".
//!
//! Instances carry one trailing field, `__dict__` (field 0, created on first use by the
//! generic attribute code), for function attributes.
//!
//! `__name__`, `__qualname__`, `__doc__`, `__annotate__`, `__annotations__` and
//! `__type_params__` keep their defaults for most functions, so they live out of line
//! ([`FunctionField::is_extra`]) and a function fills a 128-byte slot: until one of them is
//! stored with another value, the names are the shown code's and the others `None`,
//! `UNBOUND` and `()`. The first such store allocates a private table holding all six.
//!
//! # Python-visible attributes (for the builtins engineers)
//!
//! | Attribute | Access | Notes |
//! |---|---|---|
//! | `__code__` | [`Function::code`] / [`set_code`] | must be a code object whose free-variable count equals `len(__closure__ or ())`: `ValueError: f() requires a code object with N free vars, not M` |
//! | `__globals__`, `__builtins__` | [`FunctionField::Globals`], [`FunctionField::Builtins`] | read-only |
//! | `__closure__` | [`FunctionField::Closure`] | read-only; tuple of cells or `None` |
//! | `__defaults__` | [`FunctionField::Defaults`] | `None` or a tuple (`TypeError: __defaults__ must be set to a tuple object`); deleting sets `None` |
//! | `__kwdefaults__` | [`FunctionField::KwDefaults`] | `None` or a dict (`TypeError: __kwdefaults__ must be set to a dict object`) |
//! | `__name__`, `__qualname__` | [`FunctionField::Name`], [`FunctionField::QualName`] | str only (`TypeError: __name__ must be set to a string object`) |
//! | `__doc__`, `__module__` | [`FunctionField::Doc`], [`FunctionField::Module`] | any object |
//! | `__annotate__` | [`FunctionField::Annotate`] | `None` or callable (`TypeError: __annotate__ must be callable or None`) |
//! | `__annotations__` | [`FunctionField::Annotations`] | `UNBOUND` until first read; then computed as `__annotate__(1)` (a dict) or `{}` and cached; settable to a dict or `None` |
//! | `__type_params__` | [`FunctionField::TypeParams`] | tuple, default `()` |
//! | `__dict__` | trailing field 0 | install `objects::typeops::GENERIC_DICT` in the method table (cannot be deleted) |
//! | `__get__` | | binds to a `method` object; `None` instance returns the function |
//! | `__call__` | | `objects::call::call` |
//! | `__repr__` | | `<function QUALNAME at 0x…>` |

use core::cell::Cell;
use core::hint::cold_path;

use abi::{GcHeader, Ins, ObjKind, Value};
use compiler::CodeFlags;
use gc::Tracer;
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Gc, HeapObject, InstanceLayout, Name, PyResult, Rt, ValueCell};

use crate::code::{self, Code};
use crate::scratch::rooted;
use crate::state::VmThread;

/// [`Function::fast_arity`] of functions every call must bind with the full binder.
pub const NO_FAST_ARITY: u16 = u16::MAX;

/// The index of the `__dict__` field among a function's trailing fields.
pub const DICT_FIELD: u16 = 0;

/// The `Value` members of a function, for [`Function::field`] and [`set_field`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FunctionField {
    /// `__globals__`: a dict or a dict subclass.
    Globals,
    /// `__builtins__`: the dict builtins are looked up in.
    Builtins,
    /// `__defaults__`: a tuple or `None`.
    Defaults,
    /// `__kwdefaults__`: a dict or `None`.
    KwDefaults,
    /// `__closure__`: a tuple of cells or `None`.
    Closure,
    /// `__name__`.
    Name,
    /// `__qualname__`.
    QualName,
    /// `__doc__`.
    Doc,
    /// `__module__`.
    Module,
    /// `__annotate__`: a callable or `None`.
    Annotate,
    /// `__annotations__`: `UNBOUND` until computed.
    Annotations,
    /// `__type_params__`: a tuple.
    TypeParams,
}

impl FunctionField {
    /// Whether this member lives out of line ([`EXTRA_FIELDS`]): storing one that differs
    /// from its default allocates the function's table, so [`set_field`] and
    /// [`init_input`] can fail where [`init_field`] cannot.
    #[must_use]
    pub const fn is_extra(self) -> bool {
        extra_index(self).is_some()
    }
}

/// The position of `field` in a function's out-of-line table.
const fn extra_index(field: FunctionField) -> Option<usize> {
    match field {
        FunctionField::Name => Some(0),
        FunctionField::QualName => Some(1),
        FunctionField::Doc => Some(2),
        FunctionField::Annotate => Some(3),
        FunctionField::Annotations => Some(4),
        FunctionField::TypeParams => Some(5),
        _ => None,
    }
}

/// A change a function watcher is told about (CPython's `PyFunction_WatchEvent`, same values).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum FunctionEvent {
    /// The function was created.
    Create = 0,
    /// The function is about to be freed.
    Destroy = 1,
    /// `__code__` is about to change.
    ModifyCode = 2,
    /// `__defaults__` is about to change.
    ModifyDefaults = 3,
    /// `__kwdefaults__` is about to change.
    ModifyKwDefaults = 4,
    /// `__qualname__` is about to change.
    ModifyQualname = 5,
}

/// The function-watcher dispatcher (`event, function, new value` or `UNBOUND` for none).
///
/// Installed by the C API with [`VmThread::set_function_watch_hook`] while a watcher is
/// registered. It never leaves an exception pending and keeps one that was.
pub type FunctionWatchHook = fn(&mut VmThread, FunctionEvent, Gc<Function>, Value);

/// Reports `event` to the installed function watchers (one load and a branch without any).
#[inline(always)]
pub fn notify(vm: &mut VmThread, event: FunctionEvent, function: Gc<Function>, new_value: Value) {
    if let Some(hook) = vm.function_watch_hook() {
        cold_path();
        hook(vm, event, function, new_value);
    }
}

/// A Python function; see the module docs.
#[repr(C)]
pub struct Function {
    header: GcHeader,
    kbase: Cell<*const Value>,
    entry: Cell<*const Ins>,
    code: Cell<Option<Gc<Code>>>,
    version: Cell<u32>,
    fast_arity: Cell<u16>,
    positional_arity: Cell<u16>,
    receiver_arity: Cell<u16>,
    globals: ValueCell,
    builtins: ValueCell,
    defaults: ValueCell,
    kwdefaults: ValueCell,
    closure: ValueCell,
    module: ValueCell,
    /// The members few functions change from their defaults ([`FunctionField::is_extra`]): a
    /// private table of [`EXTRA_FIELDS`] once one is stored, `None` while each has its
    /// default ([`Function::extra_default`]).
    extra: ValueCell,
    shown_code: Cell<Option<Gc<Code>>>,
}

// A function with its `__dict__` field fills a 128-byte slot.
const _: () = assert!(objects::layout::fields_offset(size_of::<Function>()) + size_of::<Value>() <= 128);

/// The members a function keeps out of line, in their table order.
const EXTRA_FIELDS: [FunctionField; 6] = [
    FunctionField::Name,
    FunctionField::QualName,
    FunctionField::Doc,
    FunctionField::Annotate,
    FunctionField::Annotations,
    FunctionField::TypeParams,
];

// SAFETY: `#[repr(C)]` with the header first; all-zero is valid (null pointers, no code,
// `0.0` values); `trace` reports the code and every value member; fixed size.
unsafe impl HeapObject for Function {
    const KIND: ObjKind = ObjKind::Function;

    fn trace(&self, tracer: &mut Tracer) {
        if let Some(code) = self.code.get() {
            tracer.object(code.as_ptr());
        }
        if let Some(code) = self.shown_code.get() {
            tracer.object(code.as_ptr());
        }
        for field in self.cells() {
            tracer.value(field.get());
        }
    }
}

impl Function {
    /// Byte offset of the `KBASE` word in a function object, for machine code that reloads
    /// `KBASE` from a frame's function (the baseline tier's transfers).
    pub const KBASE_OFFSET: usize = core::mem::offset_of!(Self, kbase);
    /// Byte offset of the entry word (the execution copy's `ENTER`), for machine code.
    pub const ENTRY_OFFSET: usize = core::mem::offset_of!(Self, entry);
    /// Byte offset of the `u16` fast arity ([`NO_FAST_ARITY`]: none), for machine code.
    pub const FAST_ARITY_OFFSET: usize = core::mem::offset_of!(Self, fast_arity);
    /// Byte offset of the `u16` receiver arity ([`NO_FAST_ARITY`]: none), for machine code.
    pub const RECEIVER_ARITY_OFFSET: usize = core::mem::offset_of!(Self, receiver_arity);
    /// Byte offset of the code pointer (`Option<Gc<Code>>`, a plain pointer), for machine code.
    pub const CODE_OFFSET: usize = core::mem::offset_of!(Self, code);
    /// Byte offset of the globals value, for machine code.
    pub const GLOBALS_OFFSET: usize = core::mem::offset_of!(Self, globals);
    /// Byte offset of the builtins value, for machine code.
    pub const BUILTINS_OFFSET: usize = core::mem::offset_of!(Self, builtins);
    /// Byte offset of the `u32` version, for the JIT's field table.
    pub const VERSION_OFFSET: usize = core::mem::offset_of!(Self, version);
    /// Byte offset of the defaults value, for the JIT's field table.
    pub const DEFAULTS_OFFSET: usize = core::mem::offset_of!(Self, defaults);
    /// Byte offset of the keyword defaults value, for the JIT's field table.
    pub const KWDEFAULTS_OFFSET: usize = core::mem::offset_of!(Self, kwdefaults);
    /// Byte offset of the closure value, for the JIT's field table.
    pub const CLOSURE_OFFSET: usize = core::mem::offset_of!(Self, closure);
    /// Byte offset of the `__module__` value, for machine code that makes functions ([`image`]).
    pub const MODULE_OFFSET: usize = core::mem::offset_of!(Self, module);

    /// `KBASE` of frames running this function.
    #[inline(always)]
    pub const fn kbase(&self) -> *const Value {
        self.kbase.get()
    }

    /// The first instruction of the execution copy, or null until this function is linked.
    #[inline(always)]
    pub const fn entry(&self) -> *const Ins {
        self.entry.get()
    }

    /// `__code__`.
    #[inline(always)]
    pub const fn code(&self) -> Gc<Code> {
        self.code.get().expect("a function always has code")
    }

    /// `__code__` as Python sees it: the code a C vectorcall trampoline stands in for
    /// ([`redirect`]), otherwise [`Self::code`].
    #[inline]
    pub fn shown_code(&self) -> Gc<Code> {
        self.shown_code.get().unwrap_or_else(|| self.code())
    }

    /// The trampoline running in place of `__code__` since [`redirect`], if any.
    #[inline]
    pub fn trampoline(&self) -> Option<Gc<Code>> {
        self.shown_code.get().map(|_| self.code())
    }

    /// The cache guard tag; 0 means "never cache".
    #[inline(always)]
    pub const fn version(&self) -> u32 {
        self.version.get()
    }

    /// The positional count a linked function accepts on the exact-arity path from a plain
    /// bytecode call, or [`NO_FAST_ARITY`] (always for `CodeFlags::JS_THIS` code, whose
    /// plain call binds `this` through the binder).
    #[inline(always)]
    pub const fn fast_arity(&self) -> u16 {
        self.fast_arity.get()
    }

    /// The count, receiver included, a linked function accepts on the exact-arity path from a
    /// call that supplies a receiver first (a method window, a bound `method`, a type's
    /// `__call__`), or [`NO_FAST_ARITY`]. It equals [`Self::fast_arity`] except for
    /// `JavaScript` code whose slot 0 is `this` (`CodeFlags::JS_THIS`): the receiver is its
    /// `this`, while a plain call binds `undefined` there.
    #[inline(always)]
    pub const fn receiver_arity(&self) -> u16 {
        self.receiver_arity.get()
    }

    /// Parameter window for a linked, simple JS `o[k](...)` / `o.#m(...)`.
    /// Skip the staged target, and also skip the receiver if the function ignores
    /// it. Rest, arguments objects and resumables take the JS binder.
    pub fn reference_window(&self) -> Option<(usize, usize)> {
        let params = self.receiver_arity();
        if params == NO_FAST_ARITY || !self.code().has_flags(CodeFlags::JS) { return None; }
        let receiver = self.code().has_flags(CodeFlags::JS_THIS) || self.code().has_flags(CodeFlags::METHOD);
        Some((if receiver { 1 } else { 2 }, usize::from(params)))
    }

    /// The exact positional signature of a call from Python code or a native, even before a
    /// continuation has linked the function: a class member's (`METHOD | JS_THIS`) counts the
    /// receiver Python passes first, a `JS_THIS` function has none.
    #[inline]
    pub const fn positional_arity(&self) -> u16 {
        self.positional_arity.get()
    }

    /// `__globals__`.
    #[inline(always)]
    pub const fn globals(&self) -> Value {
        self.globals.get()
    }

    /// `__builtins__`.
    #[inline(always)]
    pub const fn builtins(&self) -> Value {
        self.builtins.get()
    }

    /// `__defaults__`.
    #[inline]
    pub const fn defaults(&self) -> Value {
        self.defaults.get()
    }

    /// `__kwdefaults__`.
    #[inline]
    pub const fn kwdefaults(&self) -> Value {
        self.kwdefaults.get()
    }

    /// `__closure__`.
    #[inline(always)]
    pub const fn closure(&self) -> Value {
        self.closure.get()
    }

    /// Any value member. An unset `__type_params__` reads as `UNBOUND`, which stands for the
    /// runtime's empty tuple ([`field_value`] gives that).
    pub fn field(&self, field: FunctionField) -> Value {
        match extra_index(field) {
            None => self.inline_cell(field).get(),
            Some(index) => match self.extra_table() {
                Some(table) => tuple::item(table, index),
                None => self.extra_default(field),
            },
        }
    }

    /// The out-of-line table, once a member in it was stored.
    #[inline]
    fn extra_table(&self) -> Option<Gc<Tuple>> {
        Gc::<Tuple>::exact(self.extra.get())
    }

    /// An out-of-line member's value while the function has no table: the name and
    /// qualified name of the code Python sees (a change of `__code__` stores the old ones
    /// first, [`set_code`]), no docstring (a function made with one stores it, [`new`]), no
    /// `__annotate__`, `__annotations__` not computed, and `__type_params__` `UNBOUND` for
    /// the empty tuple.
    fn extra_default(&self, field: FunctionField) -> Value {
        match field {
            FunctionField::Name => self.shown_code().name(),
            FunctionField::QualName => self.shown_code().qualname(),
            FunctionField::Doc | FunctionField::Annotate => Value::NONE,
            _ => Value::UNBOUND,
        }
    }

    /// The storage of an inline value member.
    const fn inline_cell(&self, field: FunctionField) -> &ValueCell {
        match field {
            FunctionField::Globals => &self.globals,
            FunctionField::Builtins => &self.builtins,
            FunctionField::Defaults => &self.defaults,
            FunctionField::KwDefaults => &self.kwdefaults,
            FunctionField::Closure => &self.closure,
            FunctionField::Module => &self.module,
            _ => panic!("an out-of-line member has no inline cell"),
        }
    }

    /// Every value member, for tracing.
    const fn cells(&self) -> [&ValueCell; 7] {
        [
            &self.globals,
            &self.builtins,
            &self.defaults,
            &self.kwdefaults,
            &self.closure,
            &self.module,
            &self.extra,
        ]
    }

    /// Points the call fields at `code` (no allocation, no barrier needed for raw words).
    fn link_code(&self, code: Gc<Code>) {
        let receiver = receiver_arity(&code);
        let this = code.has_flags(CodeFlags::JS_THIS);
        let arity = if this { NO_FAST_ARITY } else { receiver };
        // A class member takes the receiver first from Python code and natives.
        let positional = if this && !code.has_flags(CodeFlags::METHOD) { NO_FAST_ARITY } else { receiver };
        self.positional_arity.set(positional);
        if code.is_prepared() {
            self.kbase.set(code.kbase());
            self.entry.set(code.words());
            self.fast_arity.set(arity);
            self.receiver_arity.set(receiver);
        } else {
            self.kbase.set(core::ptr::null());
            self.entry.set(core::ptr::null());
            self.fast_arity.set(NO_FAST_ARITY);
            self.receiver_arity.set(NO_FAST_ARITY);
        }
        self.code.set(Some(code));
    }
}

/// Links a deferred function's call fields before binding arguments or entering a frame.
#[inline]
pub fn prepare(vm: &mut VmThread, function: Gc<Function>) -> PyResult<()> {
    if function.entry().is_null() {
        prepare_cold(vm, function)?;
    }
    Ok(())
}

#[cold]
fn prepare_cold(vm: &mut VmThread, function: Gc<Function>) -> PyResult<()> {
    rooted(vm, 1, |vm, roots| {
        roots.set(0, function.value(&vm.rt));
        loop {
            let code = function.code();
            code::prepare(vm, code)?;
            if function.code() == code {
                function.link_code(code);
                return Ok(());
            }
        }
    })
}

/// The exact-arity count for `code` (F7) of a call that supplies a receiver first: plain
/// positional parameters only, no generator.
///
/// [`Function::link_code`] takes it as the fast and positional arities too, except for
/// `JavaScript` code whose slot 0 is `this` (`CodeFlags::JS_THIS`): a plain call of that
/// code goes through the binder, which supplies `undefined` as `this` (`call::bind`). A
/// class member (`METHOD` too) keeps the positional arity: Python code passes its receiver
/// first.
fn receiver_arity(code: &Code) -> u16 {
    const BLOCKING: u32 = CodeFlags::GENERATOR.bits()
        | CodeFlags::COROUTINE.bits()
        | CodeFlags::ASYNC_GENERATOR.bits()
        | CodeFlags::JS_ARGUMENTS.bits()
        | CodeFlags::VARARGS.bits()
        | CodeFlags::VARKEYWORDS.bits();
    let simple = code.flags() & BLOCKING == 0 && code.kwonly() == 0 && code.param_base() == 0;
    match u16::try_from(code.argcount()) {
        Ok(arity) if simple && arity != NO_FAST_ARITY => arity,
        _ => NO_FAST_ARITY,
    }
}

/// Registers the `Function` family and the `function` type's layout (one `__dict__` field).
pub fn init(rt: &mut Rt) {
    rt.register_kind::<Function>();
    rt.set_builtin_layout(
        BuiltinType::Function,
        InstanceLayout {
            kind: Some(ObjKind::Function),
            fields: 1,
            dict_field: DICT_FIELD,
            basic_size: size_of::<Function>() as u32,
        },
    );
}

/// Creates a function.
///
/// A new function for `code` with `globals` (a dict or a dict subclass) and `builtins`, as
/// `MAKE_FUNCTION` and the module runner create it: name, qualname and `__doc__` from the
/// code, `__module__` from `globals['__name__']` (read from the dict's storage), no
/// defaults, no closure, no annotations, `__type_params__ = ()`. `MAKE_FUNCTION` then stores its optional inputs with
/// [`set_field`].
pub fn new(
    vm: &mut VmThread,
    code: Gc<Code>,
    globals: Value,
    builtins: Value,
) -> PyResult<Gc<Function>> {
    // Most code has no docstring: `None` without the call.
    let doc = if code.docstring_index() == code::NO_DOCSTRING {
        Value::NONE
    } else {
        code::function_doc(vm, code)?
    };
    let version = vm.new_function_version();
    let function = rooted(vm, 2, |vm, roots| {
        let rt = &mut vm.rt;
        roots.set(0, code.value(rt));
        roots.set(1, doc);
        let ty = rt.ty(BuiltinType::Function);
        // SAFETY: every member is written below, before anything allocates or traces it;
        // `function` has its `__dict__` field alone and no finalizer (`init`).
        unsafe { rt.alloc_uninit_fields::<Function, 1>(ty, size_of::<Function>()) }
    })?;
    // Nothing in `fill` allocates, so the half-built function is never traced in between.
    fill(vm, function, (code, globals, builtins), version);
    if !doc.is_none() {
        init_input(&mut vm.rt, function, FunctionField::Doc, doc)?;
    }
    notify(vm, FunctionEvent::Create, function, Value::UNBOUND);
    Ok(function)
}

/// [`new`] for callers that must not collect (the interpreter's fast handler variants, trace
/// helpers): `None`, having made nothing visible, unless the heap grants the object without
/// collecting, `code` has no docstring and no function watcher would run.
#[inline]
pub fn try_new(vm: &mut VmThread, code: Gc<Code>, globals: Value, builtins: Value) -> Option<Gc<Function>> {
    if code.docstring_index() != code::NO_DOCSTRING || vm.function_watch_hook().is_some() {
        return None;
    }
    let rt = &mut vm.rt;
    let ty = rt.ty(BuiltinType::Function);
    debug_assert!(objects::instance::trailing_fields(ty.layout()) == 1);
    // The content, then the `__dict__` field (`init`).
    let fields = objects::layout::fields_offset(size_of::<Function>());
    let header = rt
        .heap_mut()
        .try_alloc_granted(ObjKind::Function, ty.as_ptr().cast(), fields + size_of::<Value>())?;
    // SAFETY: a fresh, zeroed object with room for the field.
    unsafe { header.byte_add(fields).cast::<Value>().write(Value::UNBOUND) };
    // SAFETY: freshly allocated with family `Function`.
    let function = unsafe { Gc::<Function>::from_header(header) };
    let version = vm.new_function_version();
    fill(vm, function, (code, globals, builtins), version);
    Some(function)
}

/// The words of a function [`try_new`] makes for `code` with `globals` and `builtins`, from
/// the end of its GC header through its `__dict__` field, for machine code that builds one
/// in place (the JIT's inline `NEWFUNC`). Its version (at [`Function::VERSION_OFFSET`]) is
/// 0 and its `__module__` and `__closure__` are `None`: the caller stores the counter's next
/// version, `globals['__name__']` as [`try_new`] reads it and the closure. `None` where
/// [`try_new`] always declines (`code` has a docstring).
pub fn image(code: Gc<Code>, globals: Value, builtins: Value) -> Option<Vec<u64>> {
    const HEADER: usize = size_of::<GcHeader>();
    const { assert!(size_of::<Function>().is_multiple_of(8) && HEADER.is_multiple_of(8)) };
    if code.docstring_index() != code::NO_DOCSTRING {
        return None;
    }
    let mut slot = core::mem::MaybeUninit::<Function>::zeroed();
    let function = slot.as_mut_ptr();
    // SAFETY: all-zero is a valid `Function` (its `HeapObject` contract), written member by
    // member without dropping anything; the padding stays zero.
    let words = unsafe {
        (*function).link_code(code);
        for (field, value) in [
            (&raw mut (*function).globals, globals),
            (&raw mut (*function).builtins, builtins),
            (&raw mut (*function).defaults, Value::NONE),
            (&raw mut (*function).kwdefaults, Value::NONE),
            (&raw mut (*function).closure, Value::NONE),
            (&raw mut (*function).module, Value::NONE),
            (&raw mut (*function).extra, Value::NONE),
        ] {
            field.write(ValueCell::new(value));
        }
        core::mem::transmute::<_, [u64; size_of::<Function>() / 8]>(slot)
    };
    // The members, then the `__dict__` field (`init`) after any padding.
    let fields = objects::layout::fields_offset(size_of::<Function>());
    let mut image = words[HEADER / 8..].to_vec();
    image.resize((fields - HEADER) / 8, 0);
    image.push(Value::UNBOUND.to_bits());
    Some(image)
}

/// Writes every member of the fresh `function` [`new`] or [`try_new`] allocated. Allocates
/// nothing, so the half-built function is never traced in between.
#[inline(always)]
fn fill(
    vm: &mut VmThread,
    function: Gc<Function>,
    (code, globals, builtins): (Gc<Code>, Value, Value),
    version: u32,
) {
    function.link_code(code);
    function.version.set(version);
    function.shown_code.set(None);
    let module_key = Gc::<Str>::exact(vm.rt.name(Name::DunderName));
    // CPython reads `__name__` with `PyDict_GetItem`: a dict subclass's storage, no
    // `__getitem__`.
    let table = Gc::<Dict>::downcast(globals).or_else(|| dict::frozen_storage(globals));
    let module = match (table, module_key) {
        (Some(globals), Some(key)) => module_name(vm, globals, key),
        _ => Value::NONE,
    };
    let rt = &mut vm.rt;
    // Each member named directly (a loop over `(field, value)` pairs dispatched every store
    // through `cell`'s match); the immediates need no barrier.
    function.globals.set(rt, function, globals);
    function.builtins.set(rt, function, builtins);
    function.defaults.set_immediate(Value::NONE);
    function.kwdefaults.set_immediate(Value::NONE);
    function.closure.set_immediate(Value::NONE);
    function.module.set(rt, function, module);
    function.extra.set_immediate(Value::NONE);
}

/// `globals['__name__']`, the module of a function [`new`] makes. The entry index is cached
/// under the dict's keys version ([`Interpreter::function_module`], which pins it), so
/// closures made over and over in one module need no probe.
#[inline(always)]
fn module_name(vm: &mut VmThread, globals: Gc<Dict>, key: Gc<Str>) -> Value {
    let (cached, index) = vm.interpreter().function_module.get();
    if cached != 0 && cached == globals.keys_version.get() {
        // SAFETY: `index` came from `str_entry_index` on the dict whose nonzero keys
        // version still matches.
        return unsafe { dict::value_at(globals, index) };
    }
    let Some(index) = dict::str_entry_index(globals, key) else { return Value::NONE };
    let version = dict::keys_version(&mut vm.rt, globals);
    vm.interpreter().function_module.set((version, index));
    // SAFETY: a fresh index of this unchanged dict.
    unsafe { dict::value_at(globals, index) }
}

/// [`Function::field`], with an unset `__type_params__` as the runtime's empty tuple.
pub fn field_value(rt: &Rt, function: Gc<Function>, field: FunctionField) -> Value {
    let value = function.field(field);
    if field == FunctionField::TypeParams && value.is_unbound() {
        rt.shared().consts.empty_tuple
    } else {
        value
    }
}

/// Stores a value member behind the barrier; `__defaults__`, `__kwdefaults__` and
/// `__closure__` also give the function a new version.
///
/// # Errors
/// Allocation failure, when an out-of-line member ([`FunctionField::is_extra`]) is the
/// function's first to change.
pub fn set_field(vm: &mut VmThread, function: Gc<Function>, field: FunctionField, value: Value) -> PyResult<()> {
    if matches!(
        field,
        FunctionField::Defaults | FunctionField::KwDefaults | FunctionField::Closure
    ) {
        function.version.set(vm.new_function_version());
        vm.rt.jit_dep_changed(function.header_ptr());
    }
    init_input(&mut vm.rt, function, field, value)
}

/// Stores an inline value member ([`FunctionField::is_extra`] false) of a function [`new`]
/// just made, before anything used it: `MAKE_FUNCTION`'s defaults and closure. No new
/// version and no dependency notice, which [`set_field`] gives a function code may already
/// have specialised on (CPython's `SET_FUNCTION_ATTRIBUTE` stores the field directly too).
/// Never allocates.
pub fn init_field(rt: &Rt, function: Gc<Function>, field: FunctionField, value: Value) {
    function.inline_cell(field).set(rt, function, value);
}

/// [`init_field`] for any member: an out-of-line one (`__annotate__`, `__type_params__`)
/// allocates the function's table on its first store.
///
/// # Errors
/// Allocation failure.
pub fn init_input(rt: &mut Rt, function: Gc<Function>, field: FunctionField, value: Value) -> PyResult<()> {
    let Some(index) = extra_index(field) else {
        init_field(rt, function, field, value);
        return Ok(());
    };
    if let Some(table) = function.extra_table() {
        tuple::set_private_item(rt, table, index, value);
        return Ok(());
    }
    let current = field_value(rt, function, field);
    // JS strings have no identity: a JS method named after its key, as its code is, keeps
    // the default. Python's `__name__` keeps the very object stored.
    let same_text = || {
        function.code().has_flags(CodeFlags::JS)
            && match (Gc::<Str>::exact(current), Gc::<Str>::exact(value)) {
                (Some(current), Some(value)) => objects::string::eq(current, value),
                _ => false,
            }
    };
    if current == value || same_text() {
        // Its default already: no table.
        return Ok(());
    }
    rooted(rt, 2, |rt, roots| {
        roots.set(0, function.value(rt));
        roots.set(1, value);
        let table = materialize_extra(rt, function)?;
        tuple::set_private_item(rt, table, index, roots[1]);
        Ok(())
    })
}

/// Gives `function` (rooted by the caller) its out-of-line table, holding each member's
/// current default.
fn materialize_extra(rt: &mut Rt, function: Gc<Function>) -> PyResult<Gc<Tuple>> {
    let table = tuple::new_private_table(rt, EXTRA_FIELDS.len())?;
    for (index, field) in EXTRA_FIELDS.into_iter().enumerate() {
        tuple::set_private_item(rt, table, index, field_value(rt, function, field));
    }
    function.extra.set(rt, function, table.value(rt));
    Ok(table)
}

/// `__code__ = code`: relinks the call fields and gives the function a new version.
///
/// The caller has checked the free-variable count. A redirected function keeps
/// running its trampoline and shows `code`.
pub fn set_code(vm: &mut VmThread, function: Gc<Function>, code: Gc<Code>) -> PyResult<()> {
    rooted(vm, 2, |vm, roots| {
        roots.set(0, function.value(&vm.rt));
        roots.set(1, code.value(&vm.rt));
        // A running or suspended frame can still refer to this function's entry pointers.
        code::prepare(vm, code)?;
        // The name and qualified name stay the old code's: store them before they would follow.
        if function.extra_table().is_none() && function.shown_code() != code {
            materialize_extra(&mut vm.rt, function)?;
        }
        notify(vm, FunctionEvent::ModifyCode, function, roots[1]);
        install_code(vm, function, code);
        Ok(())
    })
}

fn install_code(vm: &mut VmThread, function: Gc<Function>, code: Gc<Code>) {
    vm.rt.barrier(function);
    if function.shown_code.get().is_some() {
        function.shown_code.set(Some(code));
    } else {
        function.link_code(code);
    }
    function.version.set(vm.new_function_version());
    vm.rt.jit_dep_changed(function.header_ptr());
}

/// Makes calls of `function` run `trampoline` (`PyFunction_SetVectorcall`, ADR 0059) while
/// `__code__` keeps showing its code; `None` restores the shown code.
pub fn redirect(vm: &mut VmThread, function: Gc<Function>, trampoline: Option<Gc<Code>>) {
    vm.rt.barrier(function);
    let shown = function.shown_code();
    if let Some(trampoline) = trampoline {
        function.shown_code.set(Some(shown));
        function.link_code(trampoline);
    } else {
        function.shown_code.set(None);
        function.link_code(shown);
    }
    function.version.set(vm.new_function_version());
    vm.rt.jit_dep_changed(function.header_ptr());
}

/// The function a frame header's `func` word holds, without a tag check.
///
/// # Safety
/// `func` is the `func` word of a live frame (always an exact function).
#[inline(always)]
pub const unsafe fn frame_function<'a>(func: Value) -> &'a Function {
    // SAFETY: frames hold exact functions (caller contract), which stay alive while the
    // frame does.
    unsafe { &*func.as_ptr::<Function>() }
}
