//! Native functions and descriptors.
//!
//! - [`NativeFunction`] (family `NativeFunction`) is one `&'static MethodDef` with the type
//!   that owns it and, for `builtin_function_or_method`, the bound `__self__`. Its Python
//!   type says what it is: `builtin_function_or_method`, `method_descriptor`,
//!   `classmethod_descriptor`, `wrapper_descriptor` or `getset_descriptor`.
//! - [`BoundMethod`] (family `BoundMethod`) is a callable bound to a receiver: `method` (a
//!   Python function and its instance) and `method-wrapper` (a slot wrapper and its
//!   instance).
//! - `member_descriptor`, `classmethod`, `staticmethod`, `property` and `super` are
//!   `Instance`-family types implemented in the submodules.
//!
//! [`call_native`] is the calling convention of the `MethodDef` forms (contract §5.4): it
//! checks the receiver of an unbound descriptor call and the arity, with CPython's messages,
//! before the body runs.

mod bound;
mod member;
mod native;
mod property;
mod super_type;
mod wrappers;

use core::cell::Cell;
use core::fmt;
use core::hint::cold_path;
use core::ptr;

use abi::{GcHeader, ObjKind, Value};
use gc::Tracer;

use crate::error::{Exc, PyResult, Raised};
use crate::instance::{self, Instance};
use crate::layout::{Gc, HeapObject, ValueCell};
use crate::mro;
use crate::names::{Name, Slot};
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::Str;
use crate::typeobj::{InstanceLayout, MethodDef, MethodKind, NativeFn, Type, TypeFlags};
use crate::typeops::{self, Text, keyword_count};
use crate::{attribute, int, string};

pub use bound::new_bound_method;
pub use member::{MemberAccess, member_field, new_member, new_native_member, new_tuple_member};
pub use property::{PROPERTY_GETTER_FIELD, cached_getter, cached_setter};
pub use super_type::super_lookup;

/// A native function or descriptor: a static [`MethodDef`], its owner type and, for bound
/// builtin functions, the receiver.
#[repr(C)]
pub struct NativeFunction {
    header: GcHeader,
    def: Cell<Option<&'static MethodDef>>,
    owner: Cell<Option<Gc<Type>>>,
    bound: ValueCell,
    /// `__module__` as assigned (CPython's writable `m_module` member): `UNBOUND` until
    /// assigned (the default comes from the bound module), `MISSING` once deleted.
    module: ValueCell,
    /// The JavaScript own properties (`name`, `length` and expandos) once JS code read their
    /// descriptors or stored one: a JS property dict, else `undefined`. Python's attribute
    /// protocol never sees it.
    js_properties: ValueCell,
}

// SAFETY: `#[repr(C)]` with the header first; all-zero is valid (`None` cells, a `0.0`
// value); `trace` reports the owner and the bound value; `size` is `size_of::<Self>()`, the
// size every allocation uses.
unsafe impl HeapObject for NativeFunction {
    const KIND: ObjKind = ObjKind::NativeFunction;

    fn trace(&self, tracer: &mut Tracer) {
        if let Some(owner) = self.owner.get() {
            tracer.object(owner.as_ptr());
        }
        tracer.value(self.bound.get());
        tracer.value(self.module.get());
        tracer.value(self.js_properties.get());
    }
}

impl NativeFunction {
    /// Byte offset of the definition word (`Option<&'static MethodDef>`, a plain address)
    /// from the object's start: compiled code that calls a definition's typed entry
    /// (ADR 0184) compares it with the definition it was compiled for, since the word may be
    /// replaced (a closed `bun:ffi` library's symbols).
    pub const DEF_OFFSET: usize = core::mem::offset_of!(Self, def);

    /// Byte offset of the JS own-property table; `undefined` before first materialization.
    pub const JS_PROPERTIES_OFFSET: usize = core::mem::offset_of!(Self, js_properties);

    /// The definition; every constructed native function has one.
    pub const fn def(&self) -> &'static MethodDef {
        self.def
            .get()
            .expect("native functions are constructed with a definition")
    }

    /// The type whose namespace defines it (the receiver type of a descriptor); `None` for
    /// free functions.
    #[inline]
    pub const fn owner(&self) -> Option<Gc<Type>> {
        self.owner.get()
    }

    /// `__self__` of a builtin function or method: the receiver, the class of a class
    /// method or `__new__`, a module, or `None`.
    #[inline]
    pub const fn bound(&self) -> Value {
        self.bound.get()
    }
}

/// A callable bound to a receiver: `method` and `method-wrapper`.
#[repr(C)]
pub struct BoundMethod {
    header: GcHeader,
    function: ValueCell,
    receiver: ValueCell,
}

// SAFETY: `#[repr(C)]` with the header first; all-zero is valid (two `0.0` values); `trace`
// reports both values; `size` is `size_of::<Self>()`.
unsafe impl HeapObject for BoundMethod {
    const KIND: ObjKind = ObjKind::BoundMethod;

    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.function.get());
        tracer.value(self.receiver.get());
    }
}

impl BoundMethod {
    /// Byte offset of the function word (`__func__`), for compiled code.
    pub const FUNCTION_OFFSET: usize = core::mem::offset_of!(Self, function);
    /// Byte offset of the receiver word (`__self__`), for compiled code.
    pub const RECEIVER_OFFSET: usize = core::mem::offset_of!(Self, receiver);

    /// `__func__`: the function (or slot wrapper) called with the receiver prepended.
    pub const fn function(&self) -> Value {
        self.function.get()
    }

    /// `__self__`: the receiver.
    pub const fn receiver(&self) -> Value {
        self.receiver.get()
    }
}

/// Registers the families and records the layouts and namespaces of the descriptor types
/// (§5.3).
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<NativeFunction>();
    rt.register_kind::<BoundMethod>();
    let native = InstanceLayout {
        basic_size: size_of::<NativeFunction>() as u32,
        ..InstanceLayout::family(ObjKind::NativeFunction)
    };
    for builtin in [
        BuiltinType::BuiltinFunction,
        BuiltinType::MethodDescriptor,
        BuiltinType::ClassMethodDescriptor,
        BuiltinType::WrapperDescriptor,
        BuiltinType::GetSetDescriptor,
    ] {
        rt.set_builtin_layout(builtin, native);
    }
    let bound = InstanceLayout {
        basic_size: size_of::<BoundMethod>() as u32,
        ..InstanceLayout::family(ObjKind::BoundMethod)
    };
    rt.set_builtin_layout(BuiltinType::Method, bound);
    rt.set_builtin_layout(BuiltinType::MethodWrapper, bound);
    rt.set_builtin_layout(
        BuiltinType::MemberDescriptor,
        instance::layout(member::FIELDS),
    );
    let wrapper_layout = InstanceLayout {
        dict_field: wrappers::DICT_FIELD,
        ..instance::layout(wrappers::FIELDS)
    };
    rt.set_builtin_layout(BuiltinType::StaticMethod, wrapper_layout);
    rt.set_builtin_layout(BuiltinType::ClassMethod, wrapper_layout);
    rt.set_builtin_layout(BuiltinType::Property, instance::layout(property::FIELDS));
    rt.set_builtin_layout(BuiltinType::Super, instance::layout(super_type::FIELDS));

    rt.set_builtin_methods(
        BuiltinType::BuiltinFunction,
        native::BUILTIN_FUNCTION_METHODS,
    );
    rt.set_builtin_methods(
        BuiltinType::MethodDescriptor,
        native::METHOD_DESCRIPTOR_METHODS,
    );
    rt.set_builtin_methods(
        BuiltinType::ClassMethodDescriptor,
        native::CLASS_METHOD_DESCRIPTOR_METHODS,
    );
    rt.set_builtin_methods(
        BuiltinType::WrapperDescriptor,
        native::WRAPPER_DESCRIPTOR_METHODS,
    );
    rt.set_builtin_methods(
        BuiltinType::GetSetDescriptor,
        native::GETSET_DESCRIPTOR_METHODS,
    );
    rt.set_builtin_methods(BuiltinType::MethodWrapper, bound::METHOD_WRAPPER_METHODS);
    rt.set_builtin_methods(BuiltinType::Method, bound::METHOD_METHODS);
    rt.set_builtin_methods(BuiltinType::MemberDescriptor, member::MEMBER_METHODS);
    rt.set_builtin_methods(BuiltinType::StaticMethod, wrappers::STATIC_METHOD_METHODS);
    rt.set_builtin_methods(BuiltinType::ClassMethod, wrappers::CLASS_METHOD_METHODS);
    rt.set_builtin_methods(BuiltinType::Property, property::PROPERTY_METHODS);
    rt.set_builtin_methods(BuiltinType::Super, super_type::SUPER_METHODS);
    Ok(())
}

/// Allocates a native function of Python type `kind`.
fn alloc_native(
    rt: &mut Rt,
    kind: BuiltinType,
    def: &'static MethodDef,
    owner: Option<Gc<Type>>,
    bound: Value,
) -> PyResult<Value> {
    let class = rt.ty(kind);
    // SAFETY: `def`, `owner` and `bound`, the whole content, are written right below, before
    // anything can allocate; until then only this local refers to the object.
    let function =
        unsafe { rt.alloc_uninit::<NativeFunction>(class, size_of::<NativeFunction>())? };
    function.def.set(Some(def));
    function.owner.set(owner);
    rt.barrier(function);
    function.bound.set(rt, function, bound);
    function.module.set(rt, function, Value::UNBOUND);
    function.js_properties.set(rt, function, Value::UNDEFINED);
    Ok(function.value(rt))
}

/// The JavaScript own-property dict of a native function (see `NativeFunction`), when JS
/// code gave it one; `None` for other values.
pub fn native_js_properties(function: Value) -> Option<Value> {
    let function = Gc::<NativeFunction>::downcast(function)?;
    let properties = function.js_properties.get();
    (!properties.is_undefined()).then_some(properties)
}

/// Publishes the JavaScript own-property dict of a native function.
///
/// # Panics
/// If `function` is not a native function.
pub fn set_native_js_properties(rt: &Rt, function: Value, properties: Value) {
    let function = Gc::<NativeFunction>::downcast(function).expect("a native function");
    function.js_properties.set(rt, function, properties);
}

/// Replaces the definition a native function calls. Compiled code guards the definition
/// word, so later calls (compiled ones included) run `def`. The old definition stays valid:
/// definitions are `'static`.
///
/// # Panics
/// If `function` is not a native function.
pub fn set_native_def(function: Value, def: &'static MethodDef) {
    let function = Gc::<NativeFunction>::downcast(function).expect("a native function");
    function.def.set(Some(def));
}

/// Sets the `__module__` of a `builtin_function_or_method` (CPython's `m_module`, as
/// `PyCFunction_NewEx` takes it); `None` reads back as `None`.
///
/// # Panics
/// If `function` is not a native function.
pub fn set_native_module(rt: &Rt, function: Value, module: Value) {
    let function = Gc::<NativeFunction>::downcast(function).expect("a native function");
    function.module.set(rt, function, module);
}

/// A `builtin_function_or_method` calling `def`'s body with `self_` as its receiver (no
/// receiver check). For `builtins`, tests and key functions.
pub fn new_native_function(rt: &mut Rt, def: &'static MethodDef, self_: Value) -> PyResult<Value> {
    alloc_native(rt, BuiltinType::BuiltinFunction, def, None, self_)
}

/// The native function of a member of a Python class built from Rust, before the class
/// exists.
///
/// [`MethodDef::any_receiver`] marks the member's definition. An instance method becomes a
/// `method_descriptor`, a static method a `builtin_function_or_method` without a receiver.
/// `object` stands for the owner until [`set_method_owner`] names the class that came out of
/// the class's construction.
///
/// # Panics
/// If `def` is not such a method or static method.
pub fn new_open_method(rt: &mut Rt, def: &'static MethodDef) -> PyResult<Value> {
    assert!(def.any_receiver, "a member of an open class");
    let object = rt.ty(BuiltinType::Object);
    match def.kind {
        MethodKind::Method(_) => alloc_native(rt, BuiltinType::MethodDescriptor, def, Some(object), Value::UNBOUND),
        MethodKind::StaticMethod(_) => alloc_native(rt, BuiltinType::BuiltinFunction, def, Some(object), Value::NONE),
        _ => panic!("an open method or static method"),
    }
}

/// A `staticmethod` (`class == false`) or `classmethod` around `function`, a function
/// [`new_open_method`] made.
///
/// Its `__module__` and `__qualname__` are given: the class's `__module__` and `Class.name`
/// (the owner is not known while the namespace is filled, and the wrapper copies these when
/// it is made, as `staticmethod(f)` does).
///
/// # Errors
/// Allocation failures.
///
/// # Panics
/// If `function` is not a native function.
pub fn new_open_wrapper(rt: &mut Rt, function: Value, class: bool, module: Value, qualname: Value) -> PyResult<Value> {
    let def = Gc::<NativeFunction>::downcast(function).expect("a native function").def();
    let name = crate::intern::intern_static(rt, def.name)?;
    let doc = def_doc(rt, def, None, Value::NONE)?;
    let kind = if class { BuiltinType::ClassMethod } else { BuiltinType::StaticMethod };
    wrappers::new_wrapper(rt, kind, function, [module, name, qualname, doc])
}

/// Names `owner` as the class of a function made by [`new_open_method`].
///
/// That is its `__objclass__`, `__qualname__` and repr. `false`, with nothing changed, for
/// any other value, such as a namespace entry the metaclass replaced.
pub fn set_method_owner(rt: &Rt, function: Value, owner: Gc<Type>) -> bool {
    let Some(function) = Gc::<NativeFunction>::downcast(function) else { return false };
    let open = matches!(
        function.ty().builtin.get(),
        Some(BuiltinType::MethodDescriptor | BuiltinType::BuiltinFunction)
    ) && function.def.get().is_some_and(|def| def.any_receiver)
        && function.owner() == Some(rt.ty(BuiltinType::Object));
    if open {
        function.owner.set(Some(owner));
        rt.barrier(function);
    }
    open
}

/// The dunders CPython implements as slot wrappers (`wrapper_descriptor`); every other
/// method is a `method_descriptor`.
fn wrapper_name(name: &str) -> bool {
    matches!(name,
        "__getattribute__" | "__getattr__" | "__setattr__" | "__delattr__" | "__repr__"
        | "__hash__" | "__call__" | "__str__" | "__lt__" | "__le__"
        | "__eq__" | "__ne__" | "__gt__" | "__ge__" | "__iter__"
        | "__next__" | "__get__" | "__set__" | "__delete__" | "__init__"
        | "__del__" | "__await__" | "__aiter__" | "__anext__" | "__add__"
        | "__radd__" | "__sub__" | "__rsub__" | "__mul__" | "__rmul__"
        | "__mod__" | "__rmod__" | "__divmod__" | "__rdivmod__" | "__pow__"
        | "__rpow__" | "__neg__" | "__pos__" | "__abs__" | "__bool__"
        | "__invert__" | "__lshift__" | "__rlshift__" | "__rshift__" | "__rrshift__"
        | "__and__" | "__rand__" | "__xor__" | "__rxor__" | "__or__"
        | "__ror__" | "__int__" | "__float__" | "__iadd__" | "__isub__"
        | "__imul__" | "__imod__" | "__ipow__" | "__ilshift__" | "__irshift__"
        | "__iand__" | "__ixor__" | "__ior__" | "__floordiv__" | "__rfloordiv__"
        | "__truediv__" | "__rtruediv__" | "__ifloordiv__" | "__itruediv__" | "__index__"
        | "__matmul__" | "__rmatmul__" | "__imatmul__" | "__len__" | "__getitem__"
        | "__setitem__" | "__delitem__" | "__contains__" | "__buffer__" | "__release_buffer__"
    )
}

/// The trailing field of a `staticmethod` or `classmethod` instance that holds its callable.
///
/// It is `UNBOUND` before `__init__`, and a later `__init__` call replaces it. For compiled
/// code that guards the callable it relies on.
pub const WRAPPED_CALLABLE_FIELD: u32 = 0;

const _: () = assert!(wrappers::CALLABLE == WRAPPED_CALLABLE_FIELD as usize);

/// The callable inside a `staticmethod` or `classmethod` object, or a subclass instance.
///
/// `Value::NONE` before the wrapper's `__init__` ran; `None` when `value` is not such a
/// wrapper. Read-only, for recorders that lower method loads through these wrappers.
pub fn wrapped_callable(rt: &Rt, value: Value) -> Option<Value> {
    let ty = rt.type_of(value);
    let wrapper = [BuiltinType::StaticMethod, BuiltinType::ClassMethod]
        .into_iter()
        .any(|base| mro::is_subtype(ty, rt.ty(base)));
    wrapper.then(|| wrappers::callable_of(value))
}

/// Builds the value installed by a descriptor definition.
///
/// The value `def` installs in `owner`'s namespace: a method, class-method or slot-wrapper
/// descriptor, a `staticmethod` around a builtin function, the `__new__` builtin bound to
/// `owner`, a getset descriptor, or `None`.
pub fn from_method_def(rt: &mut Rt, owner: Gc<Type>, def: &'static MethodDef) -> PyResult<Value> {
    match def.kind {
        MethodKind::Method(_) => {
            let kind = if !def.method_descriptor && wrapper_name(def.name) {
                BuiltinType::WrapperDescriptor
            } else {
                BuiltinType::MethodDescriptor
            };
            alloc_native(rt, kind, def, Some(owner), Value::UNBOUND)
        }
        MethodKind::ClassMethod(_) => alloc_native(
            rt,
            BuiltinType::ClassMethodDescriptor,
            def,
            Some(owner),
            Value::UNBOUND,
        ),
        MethodKind::StaticMethod(_) => {
            let function = alloc_native(
                rt,
                BuiltinType::BuiltinFunction,
                def,
                Some(owner),
                Value::NONE,
            )?;
            let module = typeops::type_module(rt, owner)?.unwrap_or(Value::NONE);
            let name = string::from_str(rt, def.name)?;
            let qualname = match Gc::<Str>::downcast(owner.qualname.get()) {
                Some(owner_name) => string::from_str(rt, &format!("{}.{}", *owner_name, def.name))?,
                None => name,
            };
            let doc = def_doc(rt, def, Some(owner), Value::NONE)?;
            wrappers::new_static_method(rt, function, [module, name, qualname, doc])
        }
        MethodKind::New(_) => {
            let class = owner.value(rt);
            alloc_native(rt, BuiltinType::BuiltinFunction, def, Some(owner), class)
        }
        MethodKind::Getter(_) | MethodKind::GetSet(..) | MethodKind::ForeignGetSet(..) => {
            let accessor = alloc_native(
                rt,
                BuiltinType::GetSetDescriptor,
                def,
                Some(owner),
                Value::UNBOUND,
            )?;
            if !def.member {
                return Ok(accessor);
            }
            let name = string::from_str(rt, def.name)?;
            member::new_accessor_member(rt, owner, name, accessor)
        }
        MethodKind::NoneValue => Ok(Value::NONE),
    }
}

/// How a cached call site may call a native callable directly (objects-api §16.5): the
/// definition, plus what the receiver is.
#[derive(Clone, Copy, Debug)]
pub enum NativeEntry {
    /// A `builtin_function_or_method` (not a type's `__new__`): call `def` with `bound` as
    /// the receiver and the call's arguments.
    Bound {
        /// The definition.
        def: &'static MethodDef,
        /// The bound receiver (module, instance, class, or `None`).
        bound: Value,
    },
    /// A method descriptor or slot wrapper called with the receiver as its first argument:
    /// valid for receivers whose type derives from `owner`. A site records the exact type of
    /// the receiver it warmed up with ([`receiver_fits`]) and compares it exactly on a hit.
    Unbound {
        /// The definition.
        def: &'static MethodDef,
        /// The type the receiver must derive from.
        owner: Gc<Type>,
    },
}

/// The [`NativeEntry`] of `callable`, or `None` when it must keep the generic path (`__new__`
/// builtins, class-method descriptors, getset descriptors, anything not native). Pure.
#[inline]
pub fn native_entry(callable: Value) -> Option<NativeEntry> {
    let function = Gc::<NativeFunction>::downcast(callable)?;
    let def = function.def.get()?;
    match (function.ty().builtin.get()?, def.kind) {
        (
            BuiltinType::BuiltinFunction,
            MethodKind::Method(_) | MethodKind::ClassMethod(_) | MethodKind::StaticMethod(_),
        ) => Some(NativeEntry::Bound {
            def,
            bound: function.bound(),
        }),
        (BuiltinType::MethodDescriptor | BuiltinType::WrapperDescriptor, MethodKind::Method(_)) => {
            Some(NativeEntry::Unbound {
                def,
                owner: function.owner()?,
            })
        }
        _ => None,
    }
}

/// The definition and owner of the class-method descriptor `callable`, which a call site
/// calls with the class as its first argument ([`class_fits`]); `None` for anything else.
/// Pure.
#[inline]
pub fn class_method_entry(callable: Value) -> Option<(&'static MethodDef, Gc<Type>)> {
    let function = Gc::<NativeFunction>::downcast(callable)?;
    let def = function.def.get()?;
    match (function.ty().builtin.get()?, def.kind) {
        (BuiltinType::ClassMethodDescriptor, MethodKind::ClassMethod(_)) => Some((def, function.owner()?)),
        _ => None,
    }
}

/// True when `class` may be passed to a class-method descriptor of `owner` (what the
/// descriptor's receiver check accepts): a class deriving from it.
#[inline]
pub fn class_fits(class: Value, owner: Gc<Type>) -> bool {
    Gc::<Type>::downcast(class).is_some_and(|class| mro::is_subtype(class, owner))
}

/// True when a receiver of exact type `receiver_type` may be passed to an
/// [`NativeEntry::Unbound`] of `owner` (what the descriptor's receiver check would accept).
#[inline]
pub fn receiver_fits(receiver_type: Gc<Type>, owner: Gc<Type>) -> bool {
    mro::is_subtype(receiver_type, owner)
}

/// Whether [`call_def`] runs `def`'s body for `count` positional arguments (it does not
/// return `None` for that arity). Pure; for compiled code that fixes the arity of a call.
pub const fn def_takes(def: &MethodDef, count: usize) -> bool {
    let (MethodKind::Method(function)
    | MethodKind::ClassMethod(function)
    | MethodKind::StaticMethod(function)) = def.kind
    else {
        return false;
    };
    match function {
        NativeFn::NoArgs(_) | NativeFn::NoArgsWithFrameOrigin(_) => count == 0,
        NativeFn::OneArg(_) | NativeFn::OneArgWithFrameOrigin(_) => count == 1,
        NativeFn::JsNoArgs(_) | NativeFn::JsOneArg(_) | NativeFn::JsTwoArgs(_) => true,
        NativeFn::Positional { min, max, .. } | NativeFn::PositionalWithFrameOrigin { min, max, .. } => {
            count >= min as usize && (max == NativeFn::VARARGS || count <= max as usize)
        }
        NativeFn::Keywords(_) | NativeFn::Foreign(_) => true,
    }
}

/// Calls `def`'s body directly when the positional `args` fit its shape.
///
/// Calls `def`'s body directly with `self_` and the positional `args` when the arguments fit its
/// shape (one compare), with no receiver check, no keyword handling and no allocation;
/// `None` (nothing ran) when they do not fit, so the caller takes the generic path, which
/// raises CPython's arity error.
///
/// The caller guarantees the receiver check ([`NativeEntry`]).
#[inline]
pub fn call_def(
    rt: &mut Rt,
    def: &'static MethodDef,
    self_: Value,
    args: &[Value],
) -> Option<PyResult<Value>> {
    call_def_impl::<false>(rt, def, self_, args)
}

/// As [`call_def`] for an immediate native call from a published bytecode call window.
///
/// # Safety
/// This must be direct bytecode dispatch with the published call window precisely rooting
/// the callee, receiver and arguments. The caller guarantees the receiver check.
#[inline]
pub unsafe fn call_def_from_frame(
    rt: &mut Rt,
    def: &'static MethodDef,
    self_: Value,
    args: &[Value],
) -> Option<PyResult<Value>> {
    call_def_impl::<true>(rt, def, self_, args)
}

#[inline]
fn call_def_impl<const FROM_FRAME: bool>(
    rt: &mut Rt,
    def: &'static MethodDef,
    self_: Value,
    args: &[Value],
) -> Option<PyResult<Value>> {
    let (MethodKind::Method(function)
    | MethodKind::ClassMethod(function)
    | MethodKind::StaticMethod(function)) = def.kind
    else {
        return None;
    };
    Some(match function {
        NativeFn::NoArgs(f) if args.is_empty() => f(rt, self_),
        NativeFn::NoArgsWithFrameOrigin(f) if args.is_empty() => f(rt, self_, FROM_FRAME),
        NativeFn::OneArg(f) if args.len() == 1 => f(rt, self_, args[0]),
        NativeFn::OneArgWithFrameOrigin(f) if args.len() == 1 => f(rt, self_, args[0], FROM_FRAME),
        NativeFn::JsNoArgs(f) => f(rt, self_),
        NativeFn::JsOneArg(f) => f(rt, self_, js_arg(args, 0)),
        NativeFn::JsTwoArgs(f) => f(rt, self_, js_arg(args, 0), js_arg(args, 1)),
        NativeFn::Positional { min, max, f }
            if args.len() >= usize::from(min)
                && (max == NativeFn::VARARGS || args.len() <= usize::from(max)) =>
        {
            f(rt, self_, args)
        }
        NativeFn::PositionalWithFrameOrigin { min, max, f }
            if args.len() >= usize::from(min)
                && (max == NativeFn::VARARGS || args.len() <= usize::from(max)) =>
        {
            f(rt, self_, args, FROM_FRAME)
        }
        NativeFn::Keywords(f) => f(rt, self_, args, Value::NONE),
        NativeFn::Foreign(f) => f(rt, def, self_, args, Value::NONE),
        // An arity mismatch: the general path raises.
        _ => {
            cold_path();
            return None;
        }
    })
}

/// The owner of a builtin `classmethod_descriptor` (`bytes.fromhex`), for planning
/// `cls.name(…)` calls that pass the class unbound
/// ([`crate::attrs::ClassCall::ClassDescriptor`]); `None` for anything else.
pub fn class_method_owner(rt: &Rt, descriptor: Value) -> Option<Gc<Type>> {
    if !rt.is_exact(descriptor, BuiltinType::ClassMethodDescriptor) {
        return None;
    }
    Gc::<NativeFunction>::downcast(descriptor)?.owner()
}

/// The owner of a `getset_descriptor` with a getter, for planning cached reads of it
/// ([`crate::attrs::LoadPlan::NativeGetter`]); `None` for anything else.
pub fn getset_owner(descriptor: Value) -> Option<Gc<Type>> {
    let function = Gc::<NativeFunction>::downcast(descriptor)?;
    match function.def.get()?.kind {
        MethodKind::Getter(_) | MethodKind::GetSet(..) | MethodKind::ForeignGetSet(..) => {
            function.owner()
        }
        _ => None,
    }
}

/// The hit of a [`crate::attrs::LoadPlan::NativeGetter`]: the getter of `descriptor` (a
/// `getset_descriptor` [`getset_owner`] accepted) applied to `obj`, an instance of a subclass
/// of its owner, with no receiver check.
#[inline]
pub fn getset_get(rt: &mut Rt, descriptor: Value, obj: Value) -> PyResult<Value> {
    let Some(def) = native_def(descriptor) else {
        return Err(rt.raise(Exc::SystemError, "getset descriptor without a getter"));
    };
    match def.kind {
        MethodKind::Getter(get) | MethodKind::GetSet(get, _) => get(rt, obj),
        MethodKind::ForeignGetSet(get, _) => get(rt, def, obj),
        _ => Err(rt.raise(Exc::SystemError, "getset descriptor without a getter")),
    }
}

/// The [`MethodDef`] behind a native function or descriptor.
#[inline]
pub fn native_def(value: Value) -> Option<&'static MethodDef> {
    Gc::<NativeFunction>::downcast(value).and_then(|function| function.def.get())
}

/// Direct calls of C API method definitions from compiled traces, which the C API registers
/// once ([`set_foreign_direct`]; `docs/design/jit-c-calls.md` §2).
pub struct ForeignDirect {
    /// The site of a call of `callee` (a builtin function or method descriptor whose
    /// definition has a [`NativeFn::Foreign`] body) with `nargs` positional arguments (the
    /// receiver first for a descriptor) and no keywords: the address of a record that stays
    /// valid for the process's life, which [`ForeignDirect::call`] runs, or `None` when this
    /// call has no direct form. Its facts derive from the callee alone (its definition,
    /// calling convention and bound receiver), never from the arguments. Does not run Python.
    pub site: fn(&mut Rt, Value, usize) -> Option<usize>,
    /// Calls the definition of `site` for `callee` with `args`; the result, or the raised
    /// exception.
    ///
    /// # Safety
    /// `site` came from [`ForeignDirect::site`] for this `callee` and `args.len()`; a receiver
    /// passed to a method descriptor fits its owner ([`receiver_fits`]).
    pub call: unsafe fn(&mut Rt, usize, Value, &[Value]) -> PyResult<Value>,
}

/// The registered [`ForeignDirect`].
static FOREIGN_DIRECT: std::sync::OnceLock<&'static ForeignDirect> = std::sync::OnceLock::new();

/// Registers the C API's direct calls (the first registration stays).
pub fn set_foreign_direct(direct: &'static ForeignDirect) {
    // A second registration (a re-initialised C API) registers the same functions.
    let _ = FOREIGN_DIRECT.set(direct);
}

/// The registered [`ForeignDirect`], once the C API is initialised.
#[inline]
pub fn foreign_direct() -> Option<&'static ForeignDirect> {
    FOREIGN_DIRECT.get().copied()
}

/// How arity errors are worded: method-style (`list.append() takes exactly one argument`)
/// or slot-wrapper style (`expected 1 argument, got 0`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    /// Builtin functions and method descriptors.
    Method,
    /// Slot wrappers and method-wrappers.
    Wrapper,
}

/// What a native call is, for messages: the definition and where it lives.
struct Callee {
    def: &'static MethodDef,
    owner: Option<Gc<Type>>,
    bound: Value,
}

impl Callee {
    /// The callee of a native function object.
    fn of(function: Gc<NativeFunction>) -> Self {
        Self {
            def: function.def(),
            owner: function.owner(),
            bound: function.bound(),
        }
    }

    /// `qualname` as CPython's `_PyObject_FunctionStr` shows it: `type(self).name` (or
    /// `self.name` for a class) for a builtin bound to an object, as `meth_get__qualname__`
    /// does (`[].__format__` is `list.__format__` although `object` defines it), else
    /// `owner.name` for a descriptor, or the bare name.
    fn qualified(&self, rt: &Rt) -> String {
        let bound = self.bound;
        let receiver_class = if bound.is_none()
            || bound.is_unbound()
            || rt.type_of(bound).layout().kind == Some(ObjKind::Module)
        {
            None
        } else {
            Some(Gc::<Type>::downcast(bound).unwrap_or_else(|| rt.type_of(bound)))
        };
        let class = receiver_class.or(self.owner);
        match class {
            Some(class) => format!("{}.{}", Text(class.qualname.get()), self.def.name),
            None => self.def.name.to_owned(),
        }
    }

    /// The callee as CPython's `_PyObject_FunctionStr` names it in argument errors:
    /// `__qualname__`, prefixed with `__module__` for a function of a module other than
    /// `builtins` (`_heapq.heapify`, `math.sqrt`, but `len`); methods are type-qualified
    /// (`list.append`, `deque.append`) and carry no module.
    fn function_str(&self, rt: &mut Rt) -> PyResult<String> {
        let qualname = self.qualified(rt);
        let bound = self.bound;
        if self.owner.is_some()
            || bound.is_unbound()
            || rt.type_of(bound).layout().kind != Some(ObjKind::Module)
        {
            return Ok(qualname);
        }
        let key = rt.name(Name::DunderName);
        let module = attribute::getattr_opt(rt, bound, key)?;
        Ok(match module.and_then(Gc::<Str>::downcast) {
            Some(module) if module.to_string() != "builtins" => format!("{}.{qualname}", *module),
            _ => qualname,
        })
    }
}

/// The body of a callable `MethodKind`.
const fn body(kind: MethodKind) -> Option<NativeFn> {
    match kind {
        MethodKind::Method(f)
        | MethodKind::ClassMethod(f)
        | MethodKind::StaticMethod(f)
        | MethodKind::New(f) => Some(f),
        MethodKind::Getter(_)
        | MethodKind::GetSet(..)
        | MethodKind::ForeignGetSet(..)
        | MethodKind::NoneValue => None,
    }
}

/// `'X' object is not callable` for a native object that cannot be called (a getset
/// descriptor).
fn not_callable(rt: &mut Rt, function: Gc<NativeFunction>) -> Raised {
    rt.raise(
        Exc::TypeError,
        format_args!("'{}' object is not callable", function.ty().display_name()),
    )
}

/// Calls the type slot `method` (`__delitem__`, `__iadd__`, …) on `receiver` from a bytecode
/// slow path: a native method descriptor `receiver` fits gets the call-window certificate
/// ([`call_def_from_frame`]); anything else, and an arity mismatch, goes through
/// [`crate::call::call_method_value`].
///
/// # Safety
/// The caller is a published bytecode slow path whose frame precisely roots `receiver` and
/// every value of `args` (the instruction's operands), and holds nothing else.
pub unsafe fn call_slot_from_frame(
    rt: &mut Rt,
    method: Value,
    receiver: Value,
    args: &[Value],
) -> PyResult<Value> {
    if let Some(NativeEntry::Unbound { def, owner }) = native_entry(method)
        && receiver_fits(rt.type_of(receiver), owner)
        // SAFETY: caller contract; the receiver passed the descriptor's check above.
        && let Some(result) = unsafe { call_def_from_frame(rt, def, receiver, args) }
    {
        return result;
    }
    crate::call::call_method_value(rt, method, receiver, args, Value::NONE)
}

/// Calls a native function or descriptor: the receiver check of an unbound descriptor, the
/// `__new__` checks, the arity check, then the body.
pub fn call_native(
    rt: &mut Rt,
    function: Gc<NativeFunction>,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    call_native_impl::<false>(rt, function, args, kwnames)
}

/// As [`call_native`] for an immediate native call from a published bytecode call window.
///
/// # Safety
/// This must be direct bytecode dispatch with the published call site precisely rooting
/// the callee, arguments and keyword names.
pub unsafe fn call_native_from_frame(
    rt: &mut Rt,
    function: Gc<NativeFunction>,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    call_native_impl::<true>(rt, function, args, kwnames)
}

fn call_native_impl<const FROM_FRAME: bool>(
    rt: &mut Rt,
    function: Gc<NativeFunction>,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let callee = Callee::of(function);
    let Some(nf) = body(callee.def.kind) else {
        cold_path();
        return Err(not_callable(rt, function));
    };
    let positional = args.len() - keyword_count(kwnames);
    match function.ty().builtin.get() {
        Some(BuiltinType::BuiltinFunction) => {
            if matches!(callee.def.kind, MethodKind::New(_)) {
                return call_new(rt, &callee, nf, args, kwnames);
            }
            invoke::<FROM_FRAME>(rt, &callee, Style::Method, nf, callee.bound, args, kwnames)
        }
        Some(BuiltinType::MethodDescriptor) => {
            if positional == 0 && callee.def.any_receiver {
                // As a Python function: the body's binder reports the missing receiver,
                // or finds it among the keywords.
                return invoke::<FROM_FRAME>(rt, &callee, Style::Method, nf, Value::UNBOUND, args, kwnames);
            }
            if positional == 0 {
                let name = callee.qualified(rt);
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("unbound method {name}() needs an argument"),
                ));
            }
            check_receiver(rt, &callee, args[0])?;
            invoke::<FROM_FRAME>(rt, &callee, Style::Method, nf, args[0], &args[1..], kwnames)
        }
        Some(BuiltinType::WrapperDescriptor) => {
            let owner = callee.owner.expect("descriptors have an owner");
            if positional == 0 {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "descriptor '{}' of '{}' object needs an argument",
                        callee.def.name,
                        owner.display_name()
                    ),
                ));
            }
            if !mro::is_subtype(rt.type_of(args[0]), owner) {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "descriptor '{}' requires a '{}' object but received a '{}'",
                        callee.def.name,
                        owner.display_name(),
                        rt.type_name(args[0])
                    ),
                ));
            }
            invoke::<FROM_FRAME>(
                rt,
                &callee,
                Style::Wrapper,
                nf,
                args[0],
                &args[1..],
                kwnames,
            )
        }
        Some(BuiltinType::ClassMethodDescriptor) => {
            let owner = callee.owner.expect("descriptors have an owner");
            if positional == 0 {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "descriptor '{}' of '{}' object needs an argument",
                        callee.def.name,
                        owner.display_name()
                    ),
                ));
            }
            check_class_receiver(rt, &callee, args[0])?;
            invoke::<FROM_FRAME>(rt, &callee, Style::Method, nf, args[0], &args[1..], kwnames)
        }
        _ => {
            cold_path();
            Err(not_callable(rt, function))
        }
    }
}

/// `descriptor 'name' for 'Owner' objects doesn't apply to a 'X' object` unless `receiver`
/// is an instance of the descriptor's owner or the definition takes any receiver
/// ([`MethodDef::any_receiver`]).
fn check_receiver(rt: &mut Rt, callee: &Callee, receiver: Value) -> PyResult<()> {
    let owner = callee.owner.expect("descriptors have an owner");
    if callee.def.any_receiver || mro::is_subtype(rt.type_of(receiver), owner) {
        return Ok(());
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "descriptor '{}' for '{}' objects doesn't apply to a '{}' object",
            callee.def.name,
            owner.display_name(),
            rt.type_name(receiver)
        ),
    ))
}

/// The class a class-method descriptor is applied to must be a subclass of its owner.
fn check_class_receiver(rt: &mut Rt, callee: &Callee, class: Value) -> PyResult<()> {
    let owner = callee.owner.expect("descriptors have an owner");
    let Some(class_type) = Gc::<Type>::downcast(class) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "descriptor '{}' for type '{}' needs a type, not a '{}' as arg 2",
                callee.def.name,
                owner.display_name(),
                rt.type_name(class)
            ),
        ));
    };
    if mro::is_subtype(class_type, owner) {
        return Ok(());
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "descriptor '{}' requires a subtype of '{}' but received '{}'",
            callee.def.name,
            owner.display_name(),
            class_type.display_name()
        ),
    ))
}

/// A type's `__new__` called through its builtin (CPython's `tp_new_wrapper`): the first
/// argument is the class to instantiate, which must be a subtype of the owner whose nearest
/// static base uses this same `__new__`. For `object.__new__`, a static base whose `__new__`
/// is the C API's builtin bound to `object` (an inherited C `object_new`) runs that builtin,
/// and the class a static type's C constructor is building
/// ([`Rt::with_static_construction`]) skips the check.
fn call_new(
    rt: &mut Rt,
    callee: &Callee,
    nf: NativeFn,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let owner = callee.owner.expect("__new__ builtins have an owner");
    let positional = args.len() - keyword_count(kwnames);
    if positional == 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("{}.__new__(): not enough arguments", owner.display_name()),
        ));
    }
    let Some(subtype) = Gc::<Type>::downcast(args[0]) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{}.__new__(X): X is not a type object ({})",
                owner.display_name(),
                rt.type_name(args[0])
            ),
        ));
    };
    if !mro::is_subtype(subtype, owner) {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{}.__new__({}): {} is not a subtype of {}",
                owner.display_name(),
                subtype.display_name(),
                subtype.display_name(),
                owner.display_name()
            ),
        ));
    }
    if typeops::instantiation_disallowed(rt, subtype) {
        cold_path();
        return Err(typeops::cannot_create(rt, subtype));
    }
    let mut static_base = Some(subtype);
    while let Some(base) = static_base
        && native_new(base).is_none()
    {
        static_base = base.base.get();
    }
    if let Some(base) = static_base {
        if typeops::instantiation_disallowed(rt, base) {
            cold_path();
            return Err(typeops::cannot_create(rt, subtype));
        }
        if !native_new(base).is_some_and(|def| ptr::eq(def, callee.def)) {
            let object = rt.ty(BuiltinType::Object);
            if owner == object {
                // A C type inheriting `object`'s C `tp_new` holds the C API's `__new__` builtin
                // bound to `object` that runs it (instances are C blocks): CPython's
                // `object.__new__` is that same `object_new`, so it runs here.
                let inherited = base.slot(Slot::New).filter(|&new| {
                    Gc::<NativeFunction>::downcast(new).is_some_and(|f| f.owner() == Some(object))
                });
                if let Some(inherited) = inherited {
                    return crate::call::call(rt, inherited, args, kwnames);
                }
                // A static type's C `tp_new` running its Python-level `__new__` for `subtype`
                // (`Rt::with_static_construction`): this call is CPython's `tp_alloc`.
                if rt.in_static_construction(subtype) {
                    return invoke::<false>(
                        rt,
                        callee,
                        Style::Method,
                        nf,
                        args[0],
                        &args[1..],
                        kwnames,
                    );
                }
            }
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "{}.__new__({}) is not safe, use {}.__new__()",
                    owner.display_name(),
                    subtype.display_name(),
                    base.display_name()
                ),
            ));
        }
    }
    invoke::<false>(rt, callee, Style::Method, nf, args[0], &args[1..], kwnames)
}

/// The native `__new__` definition `ty`'s `__new__` slot holds, if it is one (rather than a
/// Python-level `__new__`).
fn native_new(ty: Gc<Type>) -> Option<&'static MethodDef> {
    ty.slot(Slot::New)
        .and_then(native_def)
        .filter(|def| matches!(def.kind, MethodKind::New(_)))
}

/// Checks keywords and arity for `nf` (contract §5.4), then runs it with `self_`.
fn invoke<const FROM_FRAME: bool>(
    rt: &mut Rt,
    callee: &Callee,
    style: Style,
    nf: NativeFn,
    self_: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    if let NativeFn::Keywords(f) = nf {
        return f(rt, self_, args, kwnames);
    }
    if let NativeFn::Foreign(f) = nf {
        return f(rt, callee.def, self_, args, kwnames);
    }
    let given = args.len();
    if keyword_count(kwnames) != 0 {
        return invoke_error(rt, callee, style, given, InvokeError::Keywords);
    }
    match nf {
        NativeFn::NoArgs(f) if given == 0 => f(rt, self_),
        NativeFn::NoArgsWithFrameOrigin(f) if given == 0 => f(rt, self_, FROM_FRAME),
        NativeFn::OneArg(f) if given == 1 => f(rt, self_, args[0]),
        NativeFn::OneArgWithFrameOrigin(f) if given == 1 => f(rt, self_, args[0], FROM_FRAME),
        NativeFn::JsNoArgs(f) => f(rt, self_),
        NativeFn::JsOneArg(f) => f(rt, self_, js_arg(args, 0)),
        NativeFn::JsTwoArgs(f) => f(rt, self_, js_arg(args, 0), js_arg(args, 1)),
        NativeFn::NoArgs(_) | NativeFn::NoArgsWithFrameOrigin(_) => {
            invoke_error(rt, callee, style, given, InvokeError::NoArgs)
        }
        NativeFn::OneArg(_) | NativeFn::OneArgWithFrameOrigin(_) => {
            invoke_error(rt, callee, style, given, InvokeError::OneArg)
        }
        NativeFn::Positional { min, max, f } => {
            let (min, max) = (usize::from(min), usize::from(max));
            if given < min || (max != usize::from(NativeFn::VARARGS) && given > max) {
                return invoke_error(
                    rt,
                    callee,
                    style,
                    given,
                    InvokeError::Positional { min, max },
                );
            }
            f(rt, self_, args)
        }
        NativeFn::PositionalWithFrameOrigin { min, max, f } => {
            let (min, max) = (usize::from(min), usize::from(max));
            if given < min || (max != usize::from(NativeFn::VARARGS) && given > max) {
                return invoke_error(
                    rt,
                    callee,
                    style,
                    given,
                    InvokeError::Positional { min, max },
                );
            }
            f(rt, self_, args, FROM_FRAME)
        }
        NativeFn::Keywords(_) | NativeFn::Foreign(_) => unreachable!("handled above"),
    }
}

#[inline(always)]
fn js_arg(args: &[Value], index: usize) -> Value {
    args.get(index).copied().unwrap_or(Value::UNDEFINED)
}

enum InvokeError {
    Keywords,
    NoArgs,
    OneArg,
    Positional { min: usize, max: usize },
}

/// Builds errors outside the dispatch frame: the successful call must not suspend a
/// frame with unwritten formatting slots that can hold stale conservative roots.
#[cold]
#[inline(never)]
fn invoke_error(
    rt: &mut Rt,
    callee: &Callee,
    style: Style,
    given: usize,
    error: InvokeError,
) -> PyResult<Value> {
    let message = match (error, style) {
        (InvokeError::Keywords, Style::Method) => {
            format!("{}() takes no keyword arguments", callee.function_str(rt)?)
        }
        (InvokeError::Keywords, Style::Wrapper) => {
            format!("wrapper {}() takes no keyword arguments", callee.def.name)
        }
        (InvokeError::NoArgs, Style::Method) => format!(
            "{}() takes no arguments ({given} given)",
            callee.function_str(rt)?
        ),
        (InvokeError::NoArgs, Style::Wrapper) => format!("expected 0 arguments, got {given}"),
        (InvokeError::OneArg, Style::Method) => format!(
            "{}() takes exactly one argument ({given} given)",
            callee.function_str(rt)?
        ),
        (InvokeError::OneArg, Style::Wrapper) => format!("expected 1 argument, got {given}"),
        (InvokeError::Positional { min, max }, Style::Wrapper)
            if matches!(callee.def.name, "__pow__" | "__rpow__" | "__ipow__") =>
        {
            // `wrap_ternaryfunc` (`__pow__`, `__rpow__`): no name, both counts.
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("expected {min} or {max} arguments, got {given}"),
            ));
        }
        (InvokeError::Positional { min, max }, _) => {
            return Err(arity_error(rt, callee.def.name, min, max, given));
        }
    };
    Err(rt.raise(Exc::TypeError, message))
}

/// `name expected [at least |at most ]N argument[s], got M` (`_PyArg_CheckPositional`).
fn arity_error(rt: &mut Rt, name: &str, min: usize, max: usize, given: usize) -> Raised {
    let (bound, count) = if given < min {
        ("at least ", min)
    } else {
        ("at most ", max)
    };
    let bound = if min == max { "" } else { bound };
    let plural = if count == 1 { "" } else { "s" };
    rt.raise(
        Exc::TypeError,
        format_args!("{name} expected {bound}{count} argument{plural}, got {given}"),
    )
}

/// The `(instance, owner)` of a Python-level `__get__(instance, owner=None)` call, with
/// `None` mapped to "absent" (CPython's `wrap_descr_get`).
fn get_arguments(rt: &mut Rt, args: &[Value]) -> PyResult<(Option<Value>, Option<Value>)> {
    let instance = args.first().copied().filter(|value| !value.is_none());
    let owner = args.get(1).copied().filter(|value| !value.is_none());
    if instance.is_none() && owner.is_none() {
        return Err(rt.raise(Exc::TypeError, "__get__(None, None) is invalid"));
    }
    Ok((instance, owner))
}

/// Runs a builtin descriptor’s `__get__` natively.
///
/// Runs the `__get__` of a builtin descriptor type natively, with `instance` absent for
/// access on the class (CPython's C-level `tp_descr_get`, which tells `None` the object
/// apart from no object). `None` when `descriptor`'s type is not one of them or overrides
/// `__get__`.
pub fn native_get(
    rt: &mut Rt,
    descriptor: Value,
    instance: Option<Value>,
    owner: Value,
) -> PyResult<Option<Value>> {
    let ty = rt.type_of(descriptor);
    let Some(builtin) = mro::base_chain(ty).find_map(|class| class.builtin.get()) else {
        return Ok(None);
    };
    if ty.slot(Slot::Get) != rt.ty(builtin).slot(Slot::Get) {
        return Ok(None);
    }
    let owner = Some(owner).filter(|owner| !owner.is_none());
    let get = match builtin {
        BuiltinType::MethodDescriptor => native::method_get_core,
        BuiltinType::ClassMethodDescriptor => native::class_method_get_core,
        BuiltinType::WrapperDescriptor => native::wrapper_get_core,
        BuiltinType::GetSetDescriptor => native::getset_get_core,
        BuiltinType::MemberDescriptor => member::member_get_core,
        BuiltinType::StaticMethod => wrappers::static_get_core,
        BuiltinType::ClassMethod => wrappers::class_get_core,
        BuiltinType::Property => property::property_get_core,
        BuiltinType::Super => super_type::super_get_core,
        BuiltinType::Method => bound::method_get_core,
        _ => return Ok(None),
    };
    if instance.is_none() && owner.is_none() {
        return Err(rt.raise(Exc::TypeError, "__get__(None, None) is invalid"));
    }
    get(rt, descriptor, instance, owner).map(Some)
}

/// `__doc__` of a definition that `owner` defines (or that is bound to `bound` when it has
/// no owner): its raw docstring ([`core_doc`]) without the signature header, or `None`.
///
/// An empty body after the signature header is `None`, as CPython's
/// `_PyType_GetDocFromInternalDoc` makes it (`resource.getrlimit.__doc__`).
fn def_doc(
    rt: &mut Rt,
    def: &'static MethodDef,
    owner: Option<Gc<Type>>,
    bound: Value,
) -> PyResult<Value> {
    let foreign = foreign_doc(rt, def);
    let raw = match foreign.as_deref() {
        Some(doc) => Some(doc),
        None => core_doc(rt, def, owner, bound)?.or(def.doc),
    };
    match raw.map(|doc| typeops::doc_without_signature(def.name, doc)) {
        Some(doc) if !doc.is_empty() => string::from_str(rt, doc),
        _ => Ok(Value::NONE),
    }
}

/// The docstring a C definition (nonzero `data`) currently has, through the C API's
/// [`crate::typeobj::ForeignDocFn`] hook (numpy's `add_docstring` writes it after the
/// descriptor exists); `None` means `def.doc` applies.
fn foreign_doc(rt: &Rt, def: &'static MethodDef) -> Option<String> {
    if def.data == 0 {
        return None;
    }
    rt.shared.get().foreign_doc_hook.and_then(|hook| hook(def))
}

/// `__text_signature__` of a definition (`owner` and `bound` as for [`def_doc`]): the
/// signature in its raw docstring's header, or `None`.
///
/// The unbound method of an open class ([`MethodDef::any_receiver`]) stands for a Python
/// function, whose receiver is an ordinary parameter: its signature drops the `$` that marks
/// the receiver, which `inspect` would show positional-only (`(self, /, delay)`); bound, the
/// marked receiver is the one `inspect` leaves out.
fn def_signature(
    rt: &mut Rt,
    def: &'static MethodDef,
    owner: Option<Gc<Type>>,
    bound: Value,
) -> PyResult<Value> {
    let foreign = foreign_doc(rt, def);
    let raw = match foreign.as_deref() {
        Some(doc) => Some(doc),
        None => core_doc(rt, def, owner, bound)?.or(def.doc),
    };
    match raw.and_then(|doc| typeops::text_signature(def.name, doc)) {
        Some(signature) if def.any_receiver && bound.is_unbound() && signature.starts_with("($") => {
            string::from_str(rt, &format!("({}", &signature[2..]))
        }
        Some(signature) => string::from_str(rt, signature),
        None => Ok(Value::NONE),
    }
}

/// The raw docstring CPython 3.15.2 has for a native definition (zero `data`): the
/// attribute of the static type `owner` or, as CPython inherits it, of the first type of
/// its MRO that CPython defines it on; or, without an owner, the function of the module
/// `bound` (by its `__name__`). `None` when the generated table has no entry; an empty
/// docstring for an attribute or function CPython leaves undocumented.
fn core_doc(
    rt: &mut Rt,
    def: &'static MethodDef,
    owner: Option<Gc<Type>>,
    bound: Value,
) -> PyResult<Option<&'static str>> {
    // An open class's member documents itself; the table knows only CPython's types.
    if def.data != 0 || def.any_receiver {
        return Ok(None);
    }
    if let Some(owner) = owner {
        if owner.has_flags(TypeFlags::HEAP_TYPE) {
            return Ok(None);
        }
        // Only a type the table covers (every type x2 defines natively) takes table docs;
        // any other type keeps its definitions' own docs, `None` included. A covered type
        // that defines a method CPython inherits reports the inherited entry, as CPython's
        // lookup finds it.
        if owner.display_name().with_str(typeops::type_doc).is_none() {
            return Ok(None);
        }
        return Ok(mro::mro_types(owner)
            .find_map(|ty| ty.display_name().with_str(|name| typeops::attribute_doc(name, def.name))));
    }
    if bound.is_unbound() || rt.type_of(bound).layout().kind != Some(ObjKind::Module) {
        return Ok(None);
    }
    let key = rt.name(Name::DunderName);
    let Some(module) = attribute::getattr_opt(rt, bound, key)?.and_then(Gc::<Str>::downcast) else {
        return Ok(None);
    };
    // The table's module names are ASCII: a wider or non-ASCII name matches no entry, and
    // an ASCII name's Latin-1 units are its UTF-8.
    Ok(string::narrow_units(&module)
        .and_then(|units| core::str::from_utf8(units).ok())
        .and_then(|module| typeops::function_doc(module, def.name)))
}

/// CPython's `_Py_HashPointer`: an object identity as a hash.
const fn identity_hash(value: Value) -> i64 {
    let rotated = (value.id() as u64).rotate_right(4) as i64;
    if rotated == -1 { -2 } else { rotated }
}

/// An `int` result.
fn int_result(rt: &mut Rt, value: i64) -> PyResult<Value> {
    int::from_i64(rt, value)
}

/// A str attribute value from Rust text.
fn text_result(rt: &mut Rt, text: impl fmt::Display) -> PyResult<Value> {
    string::from_str(rt, &text.to_string())
}

/// The `Instance`-family object behind a descriptor value whose type was checked.
fn instance_of(value: Value) -> Gc<Instance> {
    Gc::<Instance>::downcast(value).expect("the descriptor checked the receiver")
}
