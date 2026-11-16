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
use crate::typeobj::{InstanceLayout, MethodDef, MethodKind, NativeFn, Type};
use crate::typeops::{self, Text, keyword_count};
use crate::{attribute, int, string};

pub use bound::new_bound_method;
pub use member::{MemberAccess, member_field, new_member, new_native_member, new_tuple_member};
pub use property::{cached_getter, cached_setter};

/// A native function or descriptor: a static [`MethodDef`], its owner type and, for bound
/// builtin functions, the receiver.
#[repr(C)]
pub struct NativeFunction {
    header: GcHeader,
    def: Cell<Option<&'static MethodDef>>,
    owner: Cell<Option<Gc<Type>>>,
    bound: ValueCell,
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
    }
}

impl NativeFunction {
    /// The definition; every constructed native function has one.
    pub const fn def(&self) -> &'static MethodDef {
        self.def
            .get()
            .expect("native functions are constructed with a definition")
    }

    /// The type whose namespace defines it (the receiver type of a descriptor); `None` for
    /// free functions.
    pub const fn owner(&self) -> Option<Gc<Type>> {
        self.owner.get()
    }

    /// `__self__` of a builtin function or method: the receiver, the class of a class
    /// method or `__new__`, a module, or `None`.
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
    Ok(function.value(rt))
}

/// A `builtin_function_or_method` calling `def`'s body with `self_` as its receiver (no
/// receiver check). For `builtins`, tests and key functions.
pub fn new_native_function(rt: &mut Rt, def: &'static MethodDef, self_: Value) -> PyResult<Value> {
    alloc_native(rt, BuiltinType::BuiltinFunction, def, None, self_)
}

/// The dunders CPython implements as slot wrappers (`wrapper_descriptor`); every other
/// method is a `method_descriptor`.
const WRAPPER_NAMES: &[&str] = &[
    "__getattribute__",
    "__getattr__",
    "__setattr__",
    "__delattr__",
    "__repr__",
    "__hash__",
    "__call__",
    "__str__",
    "__lt__",
    "__le__",
    "__eq__",
    "__ne__",
    "__gt__",
    "__ge__",
    "__iter__",
    "__next__",
    "__get__",
    "__set__",
    "__delete__",
    "__init__",
    "__del__",
    "__await__",
    "__aiter__",
    "__anext__",
    "__add__",
    "__radd__",
    "__sub__",
    "__rsub__",
    "__mul__",
    "__rmul__",
    "__mod__",
    "__rmod__",
    "__divmod__",
    "__rdivmod__",
    "__pow__",
    "__rpow__",
    "__neg__",
    "__pos__",
    "__abs__",
    "__bool__",
    "__invert__",
    "__lshift__",
    "__rlshift__",
    "__rshift__",
    "__rrshift__",
    "__and__",
    "__rand__",
    "__xor__",
    "__rxor__",
    "__or__",
    "__ror__",
    "__int__",
    "__float__",
    "__iadd__",
    "__isub__",
    "__imul__",
    "__imod__",
    "__ipow__",
    "__ilshift__",
    "__irshift__",
    "__iand__",
    "__ixor__",
    "__ior__",
    "__floordiv__",
    "__rfloordiv__",
    "__truediv__",
    "__rtruediv__",
    "__ifloordiv__",
    "__itruediv__",
    "__index__",
    "__matmul__",
    "__rmatmul__",
    "__imatmul__",
    "__len__",
    "__getitem__",
    "__setitem__",
    "__delitem__",
    "__contains__",
];

/// Builds the value installed by a descriptor definition.
///
/// The value `def` installs in `owner`'s namespace: a method, class-method or slot-wrapper
/// descriptor, a `staticmethod` around a builtin function, the `__new__` builtin bound to
/// `owner`, a getset descriptor, or `None`.
pub fn from_method_def(rt: &mut Rt, owner: Gc<Type>, def: &'static MethodDef) -> PyResult<Value> {
    match def.kind {
        MethodKind::Method(_) => {
            let kind = if WRAPPER_NAMES.contains(&def.name) {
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
            wrappers::new_static_method(rt, function)
        }
        MethodKind::New(_) => {
            let class = owner.value(rt);
            alloc_native(rt, BuiltinType::BuiltinFunction, def, Some(owner), class)
        }
        MethodKind::Getter(_) | MethodKind::GetSet(..) => alloc_native(
            rt,
            BuiltinType::GetSetDescriptor,
            def,
            Some(owner),
            Value::UNBOUND,
        ),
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

/// True when a receiver of exact type `receiver_type` may be passed to an
/// [`NativeEntry::Unbound`] of `owner` (what the descriptor's receiver check would accept).
#[inline]
pub fn receiver_fits(receiver_type: Gc<Type>, owner: Gc<Type>) -> bool {
    mro::is_subtype(receiver_type, owner)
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
    let (MethodKind::Method(function)
    | MethodKind::ClassMethod(function)
    | MethodKind::StaticMethod(function)) = def.kind
    else {
        return None;
    };
    Some(match function {
        NativeFn::NoArgs(f) if args.is_empty() => f(rt, self_),
        NativeFn::OneArg(f) if args.len() == 1 => f(rt, self_, args[0]),
        NativeFn::Positional { min, max, f }
            if args.len() >= usize::from(min)
                && (max == NativeFn::VARARGS || args.len() <= usize::from(max)) =>
        {
            f(rt, self_, args)
        }
        NativeFn::Keywords(f) => f(rt, self_, args, Value::NONE),
        _ => return None,
    })
}

/// The [`MethodDef`] behind a native function or descriptor.
pub fn native_def(value: Value) -> Option<&'static MethodDef> {
    Gc::<NativeFunction>::downcast(value).and_then(|function| function.def.get())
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

    /// `qualname` as CPython's `_PyObject_FunctionStr` shows it: `owner.name`, or
    /// `type(self).name` for a builtin bound to an object, or the bare name.
    fn qualified(&self, rt: &Rt) -> String {
        let class = self.owner.or_else(|| {
            let bound = self.bound;
            if bound.is_none()
                || bound.is_unbound()
                || rt.type_of(bound).layout().kind == Some(ObjKind::Module)
            {
                return None;
            }
            Some(Gc::<Type>::downcast(bound).unwrap_or_else(|| rt.type_of(bound)))
        });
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
        MethodKind::Getter(_) | MethodKind::GetSet(..) | MethodKind::NoneValue => None,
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

/// Calls a native function or descriptor: the receiver check of an unbound descriptor, the
/// `__new__` checks, the arity check, then the body.
pub fn call_native(
    rt: &mut Rt,
    function: Gc<NativeFunction>,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let callee = Callee::of(function);
    let Some(nf) = body(callee.def.kind) else {
        return Err(not_callable(rt, function));
    };
    let positional = args.len() - keyword_count(kwnames);
    match function.ty().builtin.get() {
        Some(BuiltinType::BuiltinFunction) => {
            if matches!(callee.def.kind, MethodKind::New(_)) {
                return call_new(rt, &callee, nf, args, kwnames);
            }
            invoke(rt, &callee, Style::Method, nf, callee.bound, args, kwnames)
        }
        Some(BuiltinType::MethodDescriptor) => {
            if positional == 0 {
                let name = callee.qualified(rt);
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("unbound method {name}() needs an argument"),
                ));
            }
            check_receiver(rt, &callee, args[0])?;
            invoke(rt, &callee, Style::Method, nf, args[0], &args[1..], kwnames)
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
            invoke(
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
            invoke(rt, &callee, Style::Method, nf, args[0], &args[1..], kwnames)
        }
        _ => Err(not_callable(rt, function)),
    }
}

/// `descriptor 'name' for 'Owner' objects doesn't apply to a 'X' object` unless `receiver`
/// is an instance of the descriptor's owner.
fn check_receiver(rt: &mut Rt, callee: &Callee, receiver: Value) -> PyResult<()> {
    let owner = callee.owner.expect("descriptors have an owner");
    if mro::is_subtype(rt.type_of(receiver), owner) {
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
/// static base uses this same `__new__`.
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
            return Err(typeops::cannot_create(rt, subtype));
        }
        if !native_new(base).is_some_and(|def| ptr::eq(def, callee.def)) {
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
    invoke(rt, callee, Style::Method, nf, args[0], &args[1..], kwnames)
}

/// The native `__new__` definition `ty`'s `__new__` slot holds, if it is one (rather than a
/// Python-level `__new__`).
fn native_new(ty: Gc<Type>) -> Option<&'static MethodDef> {
    ty.slot(Slot::New)
        .and_then(native_def)
        .filter(|def| matches!(def.kind, MethodKind::New(_)))
}

/// Checks keywords and arity for `nf` (contract §5.4), then runs it with `self_`.
fn invoke(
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
    if keyword_count(kwnames) != 0 {
        let message = match style {
            Style::Method => format!("{}() takes no keyword arguments", callee.function_str(rt)?),
            Style::Wrapper => format!("wrapper {}() takes no keyword arguments", callee.def.name),
        };
        return Err(rt.raise(Exc::TypeError, message));
    }
    let given = args.len();
    match nf {
        NativeFn::NoArgs(f) if given == 0 => f(rt, self_),
        NativeFn::OneArg(f) if given == 1 => f(rt, self_, args[0]),
        NativeFn::NoArgs(_) => {
            let message = match style {
                Style::Method => format!(
                    "{}() takes no arguments ({given} given)",
                    callee.function_str(rt)?
                ),
                Style::Wrapper => format!("expected 0 arguments, got {given}"),
            };
            Err(rt.raise(Exc::TypeError, message))
        }
        NativeFn::OneArg(_) => {
            let message = match style {
                Style::Method => {
                    format!(
                        "{}() takes exactly one argument ({given} given)",
                        callee.function_str(rt)?
                    )
                }
                Style::Wrapper => format!("expected 1 argument, got {given}"),
            };
            Err(rt.raise(Exc::TypeError, message))
        }
        NativeFn::Positional { min, max, f } => {
            let (min, max) = (usize::from(min), usize::from(max));
            if given < min || (max != usize::from(NativeFn::VARARGS) && given > max) {
                return Err(arity_error(rt, callee.def.name, min, max, given));
            }
            f(rt, self_, args)
        }
        NativeFn::Keywords(_) => unreachable!("handled above"),
    }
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

/// `__doc__` of a definition: its docstring without a signature header, or `None`.
fn def_doc(rt: &mut Rt, def: &MethodDef) -> PyResult<Value> {
    match def.doc {
        Some(doc) => string::from_str(rt, typeops::doc_without_signature(def.name, doc)),
        None => Ok(Value::NONE),
    }
}

/// `__text_signature__` of a definition: the signature in its docstring header, or `None`.
fn def_signature(rt: &mut Rt, def: &MethodDef) -> PyResult<Value> {
    match def
        .doc
        .and_then(|doc| typeops::text_signature(def.name, doc))
    {
        Some(signature) => string::from_str(rt, &signature),
        None => Ok(Value::NONE),
    }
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
