//! The `function` family: a Python function, always tagged
//! `Kind::Func` (function cannot be subclassed, V2).
//!
//! A function holds what varies per function: its code, `__globals__`, `__builtins__`,
//! `__closure__` and `KBASE`, the word calls and returns read (F4 loads it from the
//! caller's function on `RETURN`). What else a call needs is the code's and sits in the K
//! block header just before `KBASE`: the entry word (the first word of the code's
//! execution copy, `ENTER`) and the exact arities (`fast_arity`: the positional count the
//! exact-arity call path accepts (F7), or [`NO_FAST_ARITY`]; `receiver_arity`: the count it
//! accepts when the call supplies a receiver first). A function made before its code is
//! prepared is unlinked: its `KBASE` is `code::unlinked_kbase`, whose header has no exact
//! arity and no entry word, until its first call links it ([`prepare`]). `version` changes
//! whenever something a call-site cache may depend on changes (`__code__`,
//! `__defaults__`, `__kwdefaults__`); 0 means "never cache". It is the header's `aux` word.
//!
//! A function has one of two layouts, chosen when it is made and never changed
//! ([`is_compact`]). Both start with the code, `__globals__`, `__builtins__`,
//! `__closure__` and `KBASE`, followed by the `__dict__` field: all a compact function
//! has, 64 bytes. A full function goes on with a tail: `__defaults__`,
//! `__kwdefaults__`, `__module__`, the out-of-line table and the code shown while a
//! trampoline runs, 104 bytes in a 112-byte slot. The slot's size class in the header tells
//! them apart.
//! Functions of `JavaScript` code are compact, as closures there are made by the thousand
//! and leave every tail member at its default; all others are full. A compact function
//! reads each tail member as its default until one is stored, which allocates a private
//! table for all of them, found through a weak identity map of the runtime
//! ([`init_input`]) and flagged in the header's tag, so storing any member works on either
//! layout. Machine code loads no tail member.
//!
//! Instances carry one trailing field, `__dict__` (field 0, created on first use by the
//! generic attribute code), for function attributes.
//!
//! `__name__`, `__qualname__`, `__doc__`, `__annotate__`, `__annotations__` and
//! `__type_params__` keep their defaults for most functions, so they live out of line
//! ([`FunctionField::is_extra`]): until one of them is stored with another value, the names
//! are the shown code's and the others `None`, `UNBOUND` and `()`. The first such store
//! allocates a private table holding all six (a compact function's one table).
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
//! | `__doc__`, `__module__` | [`FunctionField::Doc`], [`FunctionField::Module`] | any object; a compact function's `__module__` is `globals['__name__']` when read, until one is stored |
//! | `__annotate__` | [`FunctionField::Annotate`] | `None` or callable (`TypeError: __annotate__ must be callable or None`) |
//! | `__annotations__` | [`FunctionField::Annotations`] | `UNBOUND` until first read; then computed as `__annotate__(1)` (a dict) or `{}` and cached; settable to a dict or `None` |
//! | `__type_params__` | [`FunctionField::TypeParams`] | tuple, default `()` |
//! | `__dict__` | trailing field 0 | install `objects::typeops::GENERIC_DICT` in the method table (cannot be deleted) |
//! | `__get__` | | binds to a `method` object; `None` instance returns the function |
//! | `__call__` | | `objects::call::call` |
//! | `__repr__` | | `<function QUALNAME at 0x…>` |

use core::cell::Cell;
use core::hint::cold_path;
use core::ptr;

use abi::{GcHeader, Ins, Kind, ObjKind, Value};
use compiler::CodeFlags;
use gc::Tracer;
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, HeapObject, InstanceLayout, Name, PyResult, Rt, Type, ValueCell,
};

use crate::code::{self, Code};
use crate::js_runtime::weak_collections;
use crate::scratch::rooted;
use crate::state::VmThread;

/// [`Function::fast_arity`] of functions every call must bind with the full binder.
pub use crate::code::NO_FAST_ARITY;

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
    /// Whether this member lives out of line in every function ([`EXTRA_FIELDS`]): storing
    /// one that differs from its default allocates the function's table, so [`set_field`]
    /// and [`init_input`] can fail where [`init_field`] cannot.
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
///
/// These members are the whole of a compact function and the start of a full one, whose
/// [`Tail`] follows the `__dict__` field. The version is the header's `aux` word, which no
/// other code uses for a function.
#[repr(C)]
pub struct Function {
    header: GcHeader,
    code: Cell<Option<Gc<Code>>>,
    globals: ValueCell,
    builtins: ValueCell,
    closure: ValueCell,
    /// `KBASE` of frames running this function: its code's once linked, else
    /// [`code::unlinked_kbase`]. The header before it holds the entry word and the arities.
    kbase: Cell<*const Value>,
}

/// The header's layout class ([`GcHeader::layout`]) of a compact function: a function in
/// any other class is a full one, with a [`Tail`]. Fixed at allocation.
const COMPACT_CLASS: u16 = match gc::SizeClass::for_size(COMPACT_SIZE) {
    Some(class) => class.layout(),
    None => panic!("a compact function is a small object"),
};
const _: () = match gc::SizeClass::for_size(FULL_SIZE) {
    Some(class) => assert!(class.layout() != COMPACT_CLASS && class.layout() < 256),
    None => panic!("a full function is a small object"),
};
/// The header tag ([`GcHeader::tag`]) of a compact function that stored a tail member: its
/// table is in the runtime's weak side table ([`outline`]).
const OUTLINED: u8 = 1;

/// The members of a full function after its `__dict__` field: what a compact function has no
/// words for, because code made for it (`JavaScript`) leaves each at its default.
#[repr(C)]
struct Tail {
    /// The members few functions change from their defaults ([`FunctionField::is_extra`]): a
    /// private table of [`EXTRA_FIELDS`] once one is stored, `None` while each has its
    /// default ([`Function::extra_default`]).
    extra: ValueCell,
    defaults: ValueCell,
    kwdefaults: ValueCell,
    module: ValueCell,
    shown_code: Cell<Option<Gc<Code>>>,
}

/// A tail member the binder or Python reads by itself; its discriminant is its index in a
/// compact function's table.
#[derive(Clone, Copy)]
enum TailMember {
    Defaults = 0,
    KwDefaults = 1,
    Module = 2,
}

/// Index of the shown code (`None`: not redirected) in a compact function's table.
const OUTLINED_SHOWN: usize = 3;
/// Index of the first of [`EXTRA_FIELDS`] in a compact function's table.
const OUTLINED_EXTRA: usize = 4;

impl TailMember {
    const fn of(field: FunctionField) -> Option<Self> {
        match field {
            FunctionField::Defaults => Some(Self::Defaults),
            FunctionField::KwDefaults => Some(Self::KwDefaults),
            FunctionField::Module => Some(Self::Module),
            _ => None,
        }
    }

    /// What a compact function without a table reads: no defaults, and `UNBOUND` for the
    /// module its globals name ([`field_value`]).
    const fn unset(self) -> Value {
        match self {
            Self::Defaults | Self::KwDefaults => Value::NONE,
            Self::Module => Value::UNBOUND,
        }
    }
}

impl Tail {
    const fn cell(&self, member: TailMember) -> &ValueCell {
        match member {
            TailMember::Defaults => &self.defaults,
            TailMember::KwDefaults => &self.kwdefaults,
            TailMember::Module => &self.module,
        }
    }
}

/// Byte offset of the `__dict__` field, the type's one trailing field ([`init`]).
const DICT_OFFSET: usize = objects::layout::fields_offset(size_of::<Function>());
/// Byte offset of a full function's [`Tail`].
const TAIL_OFFSET: usize = DICT_OFFSET + size_of::<Value>();
/// Allocation size of a compact function.
const COMPACT_SIZE: usize = TAIL_OFFSET;
/// Allocation size of a full function.
const FULL_SIZE: usize = TAIL_OFFSET + size_of::<Tail>();

// A compact function fills a 64-byte slot, a full one takes a 112-byte slot (104 used).
const _: () = assert!(COMPACT_SIZE == 64 && FULL_SIZE == 104);

/// The members a function keeps out of line, in their table order.
const EXTRA_FIELDS: [FunctionField; 6] = [
    FunctionField::Name,
    FunctionField::QualName,
    FunctionField::Doc,
    FunctionField::Annotate,
    FunctionField::Annotations,
    FunctionField::TypeParams,
];

// SAFETY: `#[repr(C)]` with the header first; all-zero is a valid compact function (null
// pointers, no code, `0.0` values); `trace` reports the code and every value member, the
// tail's when the function has one; the content before the fields has a fixed size.
unsafe impl HeapObject for Function {
    const KIND: ObjKind = ObjKind::Function;

    fn trace(&self, tracer: &mut Tracer) {
        if let Some(code) = self.code.get() {
            tracer.object(code.as_ptr());
        }
        for field in [&self.globals, &self.builtins, &self.closure] {
            tracer.value(field.get());
        }
        if let Some(tail) = self.tail() {
            if let Some(code) = tail.shown_code.get() {
                tracer.object(code.as_ptr());
            }
            for field in [&tail.extra, &tail.defaults, &tail.kwdefaults, &tail.module] {
                tracer.value(field.get());
            }
        }
    }

    fn tail_size(&self) -> usize {
        if self.tail().is_some() { size_of::<Tail>() } else { 0 }
    }
}

impl Function {
    /// Byte offset of the `KBASE` word, for machine code: a call reads the callee's (and the
    /// entry word and arities behind it), a return the caller's.
    pub const KBASE_OFFSET: usize = core::mem::offset_of!(Self, kbase);
    /// Byte offset of the code pointer (`Option<Gc<Code>>`, a plain pointer), for machine code.
    pub const CODE_OFFSET: usize = core::mem::offset_of!(Self, code);
    /// Byte offset of the globals value, for machine code.
    pub const GLOBALS_OFFSET: usize = core::mem::offset_of!(Self, globals);
    /// Byte offset of the builtins value, for machine code.
    pub const BUILTINS_OFFSET: usize = core::mem::offset_of!(Self, builtins);
    /// Byte offset of the `u32` version (the header's `aux` word), for machine code.
    pub const VERSION_OFFSET: usize = GcHeader::AUX_OFFSET;
    /// Byte offset of the closure value, for the JIT's field table.
    pub const CLOSURE_OFFSET: usize = core::mem::offset_of!(Self, closure);
    /// Byte offset of the defaults value of a full function ([`is_compact`]: it has none),
    /// for the JIT's field table.
    pub const DEFAULTS_OFFSET: usize = TAIL_OFFSET + core::mem::offset_of!(Tail, defaults);
    /// Byte offset of the keyword defaults value of a full function, for the JIT's field table.
    pub const KWDEFAULTS_OFFSET: usize = TAIL_OFFSET + core::mem::offset_of!(Tail, kwdefaults);
    /// Byte offset of the `__module__` value of a full function, for machine code that makes
    /// one ([`image`]).
    pub const MODULE_OFFSET: usize = TAIL_OFFSET + core::mem::offset_of!(Tail, module);

    /// `KBASE` of frames running this function.
    #[inline(always)]
    pub const fn kbase(&self) -> *const Value {
        self.kbase.get()
    }

    /// The first instruction of the execution copy, or null until this function is linked.
    #[inline(always)]
    pub const fn entry(&self) -> *const Ins {
        self.k().entry
    }

    /// `__code__`.
    #[inline(always)]
    pub const fn code(&self) -> Gc<Code> {
        self.code.get().expect("a function always has code")
    }

    /// The K block header behind this function's `KBASE`: its code's once linked, the
    /// unlinked one before.
    #[inline(always)]
    const fn k(&self) -> &code::KBlockHeader {
        // SAFETY: `kbase` is a linked code's `KBASE`, whose block lives as long as the code
        // this function holds, or `code::unlinked_kbase`.
        unsafe { code::kblock_header(self.kbase.get()) }
    }

    /// `__code__` as Python sees it: the code a C vectorcall trampoline stands in for
    /// ([`redirect`]), otherwise [`Self::code`].
    #[inline]
    pub fn shown_code(&self) -> Gc<Code> {
        self.shown().unwrap_or_else(|| self.code())
    }

    /// The trampoline running in place of `__code__` since [`redirect`], if any.
    #[inline]
    pub fn trampoline(&self) -> Option<Gc<Code>> {
        self.shown().map(|_| self.code())
    }

    /// The code [`redirect`] keeps showing, while a trampoline runs.
    #[inline]
    fn shown(&self) -> Option<Gc<Code>> {
        match self.tail() {
            Some(tail) => tail.shown_code.get(),
            None => Gc::<Code>::downcast(tuple::item(self.outlined()?, OUTLINED_SHOWN)),
        }
    }

    /// The cache guard tag; 0 means "never cache".
    #[inline(always)]
    pub const fn version(&self) -> u32 {
        self.header.aux()
    }

    /// The positional count a linked function accepts on the exact-arity path from a plain
    /// bytecode call, or [`NO_FAST_ARITY`] (always for `CodeFlags::JS_THIS` code, whose
    /// plain call binds `this` through the binder).
    #[inline(always)]
    pub const fn fast_arity(&self) -> u16 {
        self.k().fast_arity
    }

    /// The count, receiver included, a linked function accepts on the exact-arity path from a
    /// call that supplies a receiver first (a method window, a bound `method`, a type's
    /// `__call__`), or [`NO_FAST_ARITY`]. It equals [`Self::fast_arity`] except for
    /// `JavaScript` code whose slot 0 is `this` (`CodeFlags::JS_THIS`): the receiver is its
    /// `this`, while a plain call binds `undefined` there.
    #[inline(always)]
    pub const fn receiver_arity(&self) -> u16 {
        self.k().receiver_arity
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
    pub fn positional_arity(&self) -> u16 {
        // A linked function without `this` in slot 0: its fast arity.
        let fast = self.fast_arity();
        if fast != NO_FAST_ARITY {
            return fast;
        }
        self.code().positional_arity()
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
    pub fn defaults(&self) -> Value {
        self.tail_value(TailMember::Defaults)
    }

    /// `__kwdefaults__`.
    #[inline]
    pub fn kwdefaults(&self) -> Value {
        self.tail_value(TailMember::KwDefaults)
    }

    /// `__closure__`.
    #[inline(always)]
    pub const fn closure(&self) -> Value {
        self.closure.get()
    }

    /// Any value member. `UNBOUND` stands for the runtime's empty tuple as an unset
    /// `__type_params__` and for `globals['__name__']` as the `__module__` nothing stored in
    /// a compact function ([`field_value`] gives both).
    pub fn field(&self, field: FunctionField) -> Value {
        if let Some(member) = TailMember::of(field) {
            return self.tail_value(member);
        }
        let Some(index) = extra_index(field) else { return self.inline_cell(field).get() };
        match self.extra_table() {
            Some((table, base)) => tuple::item(table, base + index),
            None => self.extra_default(field),
        }
    }

    /// The tail of a full function.
    #[inline(always)]
    fn tail(&self) -> Option<&Tail> {
        if self.header.layout() & 0xFF == COMPACT_CLASS {
            return None;
        }
        // SAFETY: a full function was allocated with `FULL_SIZE` bytes, its tail written
        // with the rest ([`fill`], [`image`]).
        Some(unsafe { &*ptr::from_ref(self).byte_add(TAIL_OFFSET).cast::<Tail>() })
    }

    /// A compact function's table, once it stored a tail member: the [`TailMember`]s, the
    /// shown code and the [`EXTRA_FIELDS`].
    #[inline]
    fn outlined(&self) -> Option<Gc<Tuple>> {
        if self.header.tag() & OUTLINED == 0 {
            return None;
        }
        cold_path();
        // SAFETY: a function's type is the runtime's live `function` type, never replaced.
        let tables = unsafe { &*self.header.ty().cast::<Type>() }.native_data.get();
        let table = weak_collections::trusted_get(tables, self.boxed()).and_then(Gc::<Tuple>::exact);
        Some(table.expect("an outlined function has its table"))
    }

    /// This function as a value: its type has the dedicated tag.
    #[inline(always)]
    fn boxed(&self) -> Value {
        Value::heap(Kind::Func, ptr::from_ref(self).cast_mut())
    }

    #[inline(always)]
    fn tail_value(&self, member: TailMember) -> Value {
        match self.tail() {
            Some(tail) => tail.cell(member).get(),
            None => match self.outlined() {
                Some(table) => tuple::item(table, member as usize),
                None => member.unset(),
            },
        }
    }

    /// The table of the out-of-line members, once one was stored, and the index of the
    /// first: a full function's own table, or a compact function's one table.
    #[inline]
    fn extra_table(&self) -> Option<(Gc<Tuple>, usize)> {
        match self.tail() {
            Some(tail) => Gc::<Tuple>::exact(tail.extra.get()).map(|table| (table, 0)),
            None => self.outlined().map(|table| (table, OUTLINED_EXTRA)),
        }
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

    /// The storage of a member every function keeps inline.
    const fn inline_cell(&self, field: FunctionField) -> &ValueCell {
        match field {
            FunctionField::Globals => &self.globals,
            FunctionField::Builtins => &self.builtins,
            FunctionField::Closure => &self.closure,
            _ => panic!("only globals, builtins and the closure are inline in every function"),
        }
    }

    /// Points `kbase` at this function's code again, in a heap restored from an image
    /// (ADR 0213), where the code got a new load block.
    pub(crate) fn image_link(&self) {
        if let Some(code) = self.code.get()
            && code.is_prepared()
            && !code.kbase().is_null()
        {
            self.kbase.set(code.kbase());
        } else {
            self.kbase.set(code::unlinked_kbase());
        }
    }

    /// Points `kbase` at [`code::unlinked_kbase`] for an unlinked function in a restored heap.
    pub(crate) fn image_unlink(&self) {
        self.kbase.set(code::unlinked_kbase());
    }

    /// Runs `code` from the next call on, linked when it is prepared: `KBASE` is the code's,
    /// with its entry word and arities in the header before it. No allocation; the caller
    /// runs the barrier on a function something can reach.
    fn link_code(&self, code: Gc<Code>) {
        let kbase = code.kbase();
        let linked = code.is_prepared() && !kbase.is_null();
        self.kbase.set(if linked { kbase } else { code::unlinked_kbase() });
        self.code.set(Some(code));
    }
}

/// Whether a function made for `code` is compact: `JavaScript` code, whose functions take no
/// defaults, annotations or type parameters when made and seldom gain a tail member later.
/// The layout is fixed when the function is made, whatever its `__code__` becomes.
#[inline(always)]
pub fn is_compact(code: &Code) -> bool {
    code.has_flags(CodeFlags::JS)
}

/// Stores the cache guard tag.
#[inline(always)]
fn set_version(function: Gc<Function>, version: u32) {
    // SAFETY: a live function; nothing else reads or writes the `aux` word of one.
    unsafe { (*function.header_ptr().as_ptr()).set_aux(version) };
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

/// Registers the `Function` family and the `function` type's layout (one `__dict__` field,
/// after the members every function has).
pub fn init(rt: &mut Rt) {
    rt.register_kind::<Function>();
    // `kbase` points into the code's load block or `code::unlinked_kbase`: heap images leave
    // it zero and link or unlink the function again (`code::image`).
    rt.admit_image_kind(
        ObjKind::Function,
        core::mem::offset_of!(Function, kbase)
            ..core::mem::offset_of!(Function, kbase) + size_of::<*const Value>(),
    );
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
/// [`init_input`]. Compact for `JavaScript` code ([`is_compact`]).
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
        alloc(rt, ty, if is_compact(&code) { COMPACT_SIZE } else { FULL_SIZE })
    })?;
    // Nothing in `fill` allocates, so the half-built function is never traced in between.
    fill(vm, function, (code, globals, builtins), version);
    if !doc.is_none() {
        init_input(&mut vm.rt, function, FunctionField::Doc, doc)?;
    }
    notify(vm, FunctionEvent::Create, function, Value::UNBOUND);
    Ok(function)
}

/// Allocates a function of `size` bytes ([`COMPACT_SIZE`] or [`FULL_SIZE`]) in the heap's
/// function space, with its `__dict__` field unset and nothing else written: the caller's
/// [`fill`] writes every member, the layout first, before anything allocates or traces it.
/// `function` has that field alone and no finalizer (`init`).
#[inline(always)]
fn alloc(rt: &mut Rt, ty: Gc<Type>, size: usize) -> PyResult<Gc<Function>> {
    debug_assert!(objects::instance::trailing_fields(ty.layout()) == 1);
    // SAFETY: the caller writes the content before the next allocation (above); the field
    // is written here.
    let Ok(header) = (unsafe { rt.heap_mut().alloc_function_uninit(ty.as_ptr().cast(), size) }) else {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    };
    // SAFETY: a fresh object with room for the field.
    unsafe { header.byte_add(DICT_OFFSET).cast::<Value>().write(Value::UNBOUND) };
    // SAFETY: freshly allocated with family `Function`.
    Ok(unsafe { Gc::<Function>::from_header(header) })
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
    // The members, the `__dict__` field (`init`), then a full function's tail.
    let size = if is_compact(&code) { COMPACT_SIZE } else { FULL_SIZE };
    let header = rt.heap_mut().try_alloc_function_granted(ty.as_ptr().cast(), size)?;
    // SAFETY: a fresh, zeroed object with room for the field.
    unsafe { header.byte_add(DICT_OFFSET).cast::<Value>().write(Value::UNBOUND) };
    // SAFETY: freshly allocated with family `Function`.
    let function = unsafe { Gc::<Function>::from_header(header) };
    let version = vm.new_function_version();
    fill(vm, function, (code, globals, builtins), version);
    Some(function)
}

/// The words of a function [`try_new`] makes for `code` with `globals` and `builtins`, from
/// the end of its GC header to its end (through its `__dict__` field when [`is_compact`],
/// through its tail otherwise), for machine code that builds one in place (the JIT's inline
/// `NEWFUNC`). Its closure is `None`, and so is the `__module__` of a full function: the
/// caller stores the counter's next version in the header ([`Function::VERSION_OFFSET`]),
/// the closure and, in a full function, `globals['__name__']` as [`try_new`] reads it.
/// `None` where [`try_new`] always declines (`code` has a docstring).
pub fn image(code: Gc<Code>, globals: Value, builtins: Value) -> Option<Vec<u64>> {
    const HEADER: usize = size_of::<GcHeader>();
    const WORDS: usize = size_of::<Function>() / 8;
    const {
        assert!(size_of::<Function>().is_multiple_of(8) && HEADER.is_multiple_of(8));
        assert!(DICT_OFFSET == size_of::<Function>() && size_of::<Tail>() == 5 * 8);
        assert!(core::mem::offset_of!(Tail, shown_code) == 4 * 8);
    };
    if code.docstring_index() != code::NO_DOCSTRING {
        return None;
    }
    let compact = is_compact(&code);
    let mut slot = core::mem::MaybeUninit::<Function>::zeroed();
    let function = slot.as_mut_ptr();
    // SAFETY: all-zero is a valid `Function` (its `HeapObject` contract), written member by
    // member without dropping anything; the padding stays zero.
    let words = unsafe {
        (*function).link_code(code);
        for (field, value) in [
            (&raw mut (*function).globals, globals),
            (&raw mut (*function).builtins, builtins),
            (&raw mut (*function).closure, Value::NONE),
        ] {
            field.write(ValueCell::new(value));
        }
        core::mem::transmute::<_, [u64; WORDS]>(slot)
    };
    let mut image = words[HEADER / 8..].to_vec();
    // The `__dict__` field (`init`).
    image.push(Value::UNBOUND.to_bits());
    if !compact {
        // The tail: no table, defaults, keyword defaults or module, and no shown code.
        image.extend([Value::NONE.to_bits(); 4]);
        image.push(0);
    }
    Some(image)
}

/// Writes every member of the fresh `function` [`new`] or [`try_new`] allocated for `code`.
/// Allocates nothing, so the half-built function is never traced in between.
#[inline(always)]
fn fill(
    vm: &mut VmThread,
    function: Gc<Function>,
    (code, globals, builtins): (Gc<Code>, Value, Value),
    version: u32,
) {
    function.link_code(code);
    set_version(function, version);
    if !is_compact(&code) {
        let module_key = Gc::<Str>::exact(vm.rt.name(Name::DunderName));
        // CPython reads `__name__` with `PyDict_GetItem`: a dict subclass's storage, no
        // `__getitem__`.
        let table = Gc::<Dict>::downcast(globals).or_else(|| dict::frozen_storage(globals));
        let module = match (table, module_key) {
            (Some(globals), Some(key)) => module_name(vm, globals, key),
            _ => Value::NONE,
        };
        let tail = function.tail().expect("a full function");
        tail.extra.set_immediate(Value::NONE);
        tail.defaults.set_immediate(Value::NONE);
        tail.kwdefaults.set_immediate(Value::NONE);
        tail.module.set(&vm.rt, function, module);
        tail.shown_code.set(None);
    }
    let rt = &mut vm.rt;
    // Each member named directly; the immediate needs no barrier.
    function.globals.set(rt, function, globals);
    function.builtins.set(rt, function, builtins);
    function.closure.set_immediate(Value::NONE);
}

/// `globals['__name__']`, the module of a full function [`new`] makes. The entry index is
/// cached under the dict's keys version ([`Interpreter::function_module`], which pins it), so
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

/// [`Function::field`], with an unset `__type_params__` as the runtime's empty tuple and
/// the `__module__` nothing stored in a compact function as its `globals['__name__']` now.
pub fn field_value(rt: &Rt, function: Gc<Function>, field: FunctionField) -> Value {
    let value = function.field(field);
    if !value.is_unbound() {
        return value;
    }
    match field {
        FunctionField::TypeParams => rt.shared().consts.empty_tuple,
        FunctionField::Module => {
            let globals = function.globals();
            let table = Gc::<Dict>::downcast(globals).or_else(|| dict::frozen_storage(globals));
            match (table, Gc::<Str>::exact(rt.name(Name::DunderName))) {
                (Some(table), Some(key)) => dict::get_str(table, key).unwrap_or(Value::NONE),
                _ => Value::NONE,
            }
        }
        _ => value,
    }
}

/// Stores a value member behind the barrier; `__defaults__`, `__kwdefaults__` and
/// `__closure__` also give the function a new version.
///
/// # Errors
/// Allocation failure, when the member is the first a function has no word for: an
/// out-of-line one ([`FunctionField::is_extra`]), or any but the globals, builtins and
/// closure of a compact function.
pub fn set_field(vm: &mut VmThread, function: Gc<Function>, field: FunctionField, value: Value) -> PyResult<()> {
    if matches!(
        field,
        FunctionField::Defaults | FunctionField::KwDefaults | FunctionField::Closure
    ) {
        set_version(function, vm.new_function_version());
        vm.rt.jit_dep_changed(function.header_ptr());
    }
    init_input(&mut vm.rt, function, field, value)
}

/// Stores a member every function keeps inline (globals, builtins, closure) of a function
/// [`new`] just made, before anything used it: `MAKE_FUNCTION`'s closure. No new version
/// and no dependency notice, which [`set_field`] gives a function code may already have
/// specialised on (CPython's `SET_FUNCTION_ATTRIBUTE` stores the field directly too).
/// Never allocates.
pub fn init_field(rt: &Rt, function: Gc<Function>, field: FunctionField, value: Value) {
    function.inline_cell(field).set(rt, function, value);
}

/// [`init_field`] for any member: `MAKE_FUNCTION`'s optional inputs. An out-of-line one
/// (`__annotate__`, `__type_params__`) allocates the function's table on its first store,
/// and so does any tail member of a compact function.
///
/// # Errors
/// Allocation failure.
pub fn init_input(rt: &mut Rt, function: Gc<Function>, field: FunctionField, value: Value) -> PyResult<()> {
    if let Some(member) = TailMember::of(field) {
        if let Some(tail) = function.tail() {
            tail.cell(member).set(rt, function, value);
            return Ok(());
        }
        return set_outlined(rt, function, member as usize, value, member.unset());
    }
    let Some(index) = extra_index(field) else {
        init_field(rt, function, field, value);
        return Ok(());
    };
    if let Some((table, base)) = function.extra_table() {
        tuple::set_private_item(rt, table, base + index, value);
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
        let (table, base) = materialize_extra(rt, function)?;
        tuple::set_private_item(rt, table, base + index, roots[1]);
        Ok(())
    })
}

/// Gives `function` (rooted by the caller) the table of its out-of-line members, each at
/// its current default: a full function's own, a compact function's one table.
fn materialize_extra(rt: &mut Rt, function: Gc<Function>) -> PyResult<(Gc<Tuple>, usize)> {
    let Some(tail) = function.tail() else {
        return Ok((outline(rt, function)?, OUTLINED_EXTRA));
    };
    let table = tuple::new_private_table(rt, EXTRA_FIELDS.len())?;
    for (index, field) in EXTRA_FIELDS.into_iter().enumerate() {
        tuple::set_private_item(rt, table, index, field_value(rt, function, field));
    }
    tail.extra.set(rt, function, table.value(rt));
    Ok((table, 0))
}

/// Stores `value` at `index` of the compact `function`'s table, which its first store that
/// differs from `unset` allocates.
///
/// # Errors
/// Allocation failure.
fn set_outlined(rt: &mut Rt, function: Gc<Function>, index: usize, value: Value, unset: Value) -> PyResult<()> {
    let table = match function.outlined() {
        Some(table) => table,
        None if value == unset => return Ok(()),
        None => rooted(rt, 2, |rt, roots| {
            roots.set(0, function.value(rt));
            roots.set(1, value);
            outline(rt, function)
        })?,
    };
    tuple::set_private_item(rt, table, index, value);
    Ok(())
}

/// Gives the compact `function` (rooted by the caller) a table for the members it has no
/// words for, each as the function reads it now: the [`TailMember`]s unset, no shown code,
/// the [`EXTRA_FIELDS`] at their defaults.
///
/// The table lives in a weak identity map kept in the `function` type's native data, so the
/// function needs no word for it, keeps it alive and takes it along when it dies.
#[cold]
fn outline(rt: &mut Rt, function: Gc<Function>) -> PyResult<Gc<Tuple>> {
    debug_assert!(function.tail().is_none() && function.outlined().is_none());
    rooted(rt, 1, |rt, roots| {
        let table = tuple::new_private_table(rt, OUTLINED_EXTRA + EXTRA_FIELDS.len())?;
        for member in [TailMember::Defaults, TailMember::KwDefaults, TailMember::Module] {
            tuple::set_private_item(rt, table, member as usize, member.unset());
        }
        tuple::set_private_item(rt, table, OUTLINED_SHOWN, Value::NONE);
        for (index, field) in EXTRA_FIELDS.into_iter().enumerate() {
            tuple::set_private_item(rt, table, OUTLINED_EXTRA + index, field_value(rt, function, field));
        }
        roots.set(0, table.value(rt));
        let ty = rt.ty(BuiltinType::Function);
        let mut tables = ty.native_data.get();
        if tables.is_unbound() {
            tables = weak_collections::new_map(rt)?;
            ty.native_data.set(rt, ty, tables);
        }
        weak_collections::put(rt, tables, function.boxed(), roots[0])?;
        // SAFETY: a live function; nothing else uses a function's header tag.
        unsafe { (*function.header_ptr().as_ptr()).set_tag(OUTLINED) };
        Ok(table)
    })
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
    if function.shown().is_none() {
        function.link_code(code);
    } else if let Some(tail) = function.tail() {
        tail.shown_code.set(Some(code));
    } else {
        let table = function.outlined().expect("a redirected compact function has its table");
        tuple::set_private_item(&vm.rt, table, OUTLINED_SHOWN, code.value(&vm.rt));
    }
    set_version(function, vm.new_function_version());
    vm.rt.jit_dep_changed(function.header_ptr());
}

/// Makes calls of `function` run `trampoline` (`PyFunction_SetVectorcall`, ADR 0059) while
/// `__code__` keeps showing its code; `None` restores the shown code.
///
/// # Errors
/// Allocation failure, when a compact function is redirected for the first time; nothing
/// changed then.
pub fn redirect(vm: &mut VmThread, function: Gc<Function>, trampoline: Option<Gc<Code>>) -> PyResult<()> {
    let shown = function.shown_code();
    let (show, run) = match trampoline {
        Some(trampoline) => (Some(shown), trampoline),
        None => (None, shown),
    };
    if function.tail().is_none() {
        rooted(vm, 2, |vm, roots| {
            roots.set(0, shown.value(&vm.rt));
            roots.set(1, run.value(&vm.rt));
            let value = if show.is_some() { roots[0] } else { Value::NONE };
            set_outlined(&mut vm.rt, function, OUTLINED_SHOWN, value, Value::NONE)
        })?;
    }
    vm.rt.barrier(function);
    if let Some(tail) = function.tail() {
        tail.shown_code.set(show);
    }
    function.link_code(run);
    set_version(function, vm.new_function_version());
    vm.rt.jit_dep_changed(function.header_ptr());
    Ok(())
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
