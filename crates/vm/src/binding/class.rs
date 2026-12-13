//! Guest classes backed by a Rust payload: the runtime half of `#[native]` on a struct and
//! its impl block.
//!
//! A [`Class`] is a static description (module, name, method table). [`Class::install`]
//! turns it into a real VM type once per interpreter, whose methods are ordinary method
//! descriptors. One Rust type may back several classes (one per language, with differently
//! named methods and their own property-storage policy), and [`class_ref`] recovers
//! the payload from an instance of any of them.
//!
//! # Two layouts
//!
//! - **Sealed** (the default). Instances are native objects holding the Rust value inline,
//!   built by `__new__` ([`MethodDef::new`]). JS exports reserve a trailing, lazy
//!   own-property dictionary; Python exports do not. The class cannot be subclassed: a subclass
//!   instance is allocated before its constructor has the arguments the payload needs.
//! - **Subclassable** (`subclass` on the struct, [`ClassInfo::SUBCLASS`]). Instances are
//!   ordinary instances with one hidden field pointing to an object that holds the Rust
//!   value, as `Map` and `Set` keep their tables. `__new__` allocates an empty instance of
//!   the class being constructed, and `__init__` runs the Rust constructor and attaches its
//!   result. A Python subclass reaches it with `super().__init__(...)`, a JavaScript one
//!   with `super(...)`, and their instances are ordinary instances of their language: a
//!   `__dict__`, own properties, overridable methods. The price is a second allocation per
//!   instance and one more load per method call.
//!
//! A payload is attached once and never replaced, so it lives exactly as long as its
//! instance and [`class_ref`] borrows it for as long as the instance is held.
//!
//! # Ownership and collection
//!
//! The payload is dropped when the collector frees the object holding it, so
//! [`NativeObject`]'s contract applies: `trace` reports every [`Value`] the payload holds,
//! and `Drop` frees Rust resources only (no allocation, no guest code, no other GC object).
//!
//! Methods receive `&self` and never the owning instance, so they cannot run the owner's
//! write barrier. The payload's GC edges are therefore fixed at construction: state that
//! grows or changes belongs in a VM container (a list or dict created by the constructor
//! and held as one `Value`), which runs its own barriers, or in Rust data without `Value`s.
//! While the constructor builds the payload, keep fresh `Value`s inline in it, not in a
//! Rust heap container: the stack scan finds only the former until [`class_alloc`] roots
//! them all.
//!
//! # Reentrancy
//!
//! Guest code called from a method (a listener, a coercion, a getter) can call any method
//! of the same instance before the first one returns, and both calls see the same `&T`.
//! That is why methods cannot take `&mut self`. Interior mutability is fine as long as no
//! `RefCell` borrow or lock is held across a call that can run guest code or collect.

use abi::{ObjKind, Value, rooted};
use objects::native::{self, Native, NativeObject};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, InstanceLayout, MethodDef, NativeFn, PyResult, Raised, Rt, Type,
    TypeFlags, descr, dict, instance, intern,
};

use super::schema::FieldDescriptor;
use crate::registry::TypeKey;
use crate::state::VmThread;

/// Byte size of the `Native` object header preceding an inline payload (`align_of::<T>() <= NATIVE_HEADER_ALIGN`).
pub const NATIVE_HEADER_SIZE: usize = size_of::<Native>();

/// Alignment of the `Native` object header.
pub const NATIVE_HEADER_ALIGN: usize = align_of::<Native>();

/// The class identity of a payload type.
///
/// `#[native]` on the struct records it for the classes its `#[native] impl` block
/// generates. Implement it by hand, with [`NativeObject`], for a payload the attribute
/// cannot derive.
pub trait ClassInfo: NativeObject {
    /// The class's `__module__`.
    const MODULE: &'static str;
    /// The class name, unless the impl block renames it for a language.
    const NAME: &'static str;
    /// The class's `__doc__`: the struct's doc comment.
    const DOC: Option<&'static str>;
    /// Whether guests can subclass the class: `subclass` on the struct. It selects the
    /// layout that keeps the payload outside the instance.
    const SUBCLASS: bool = false;
    /// Python field-accessor definitions generated from `#[native(get, set)]` / `#[native(flags(...))]`.
    const FIELDS_PY: &'static [MethodDef] = &[];
    /// JavaScript field-accessor definitions generated from `#[native(get, set)]` / `#[native(flags(...))]`.
    const FIELDS_JS: &'static [MethodDef] = &[];
    /// Layout descriptors of declared payload fields.
    const FIELD_LAYOUT: &'static [FieldDescriptor] = &[];
}

/// The hidden field of a subclassable class's instances that points to the payload object.
const PAYLOAD: u32 = 0;

/// The type of the objects that hold the payloads of subclassable classes. Guests never see
/// one: it is reachable only through its instance's [`PAYLOAD`] field.
static HOLDER: TypeKey = TypeKey::new("binding.Payload");

/// The `VmThread` around `rt`.
const fn vm_of(rt: &Rt) -> &VmThread {
    // SAFETY: every runtime handed to a native entry is the `rt` of a live `VmThread`.
    unsafe { VmThread::from_rt_ref(rt) }
}

/// The registered [`HOLDER`] type, which the first subclassable class's install creates.
fn holder_type(rt: &mut Rt) -> PyResult<Gc<Type>> {
    vm_of(rt).registered_type(&HOLDER).ok_or_else(|| {
        rt.raise(
            Exc::SystemError,
            "no subclassable native class is installed",
        )
    })
}

/// `__new__` of a subclassable class: an empty instance of the class being constructed,
/// whatever the arguments of the construction are. `__init__` gets those.
fn allocate(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    match Gc::<Type>::downcast(class) {
        Some(class) => instance::new(rt, class),
        None => Err(rt.raise(Exc::TypeError, "__new__ needs the class to instantiate")),
    }
}

/// The `__new__` entry of a subclassable class with a constructor.
pub const ALLOCATE: MethodDef = MethodDef::new(NativeFn::Keywords(allocate));

/// A guest class over a Rust payload. Declare one `static` per guest class; the address
/// identifies the class, so a `const` cannot stand in for it.
#[derive(Debug)]
pub struct Class {
    key: TypeKey,
    module: &'static str,
    name: &'static str,
    doc: Option<&'static str>,
    methods: &'static [MethodDef],
    fields: &'static [MethodDef],
    subclass: bool,
    constructor: bool,
    js_properties: bool,
}

impl Class {
    /// Describes the class `module.name` with the namespace `methods`. A class is
    /// constructible only if `methods` has a [`MethodDef::new`] entry, which receives the
    /// class to instantiate and passes it to [`class_alloc`].
    pub const fn new(
        module: &'static str,
        name: &'static str,
        doc: Option<&'static str>,
        methods: &'static [MethodDef],
    ) -> Self {
        Self {
            key: TypeKey::new(name),
            module,
            name,
            doc,
            methods,
            fields: &[],
            subclass: false,
            constructor: false,
            js_properties: false,
        }
    }

    /// Attaches field-accessor definitions declared on the payload struct (`ClassInfo::FIELDS_*`).
    pub const fn with_fields(mut self, fields: &'static [MethodDef]) -> Self {
        self.fields = fields;
        self
    }

    /// The class's exported name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// The class's module name.
    #[must_use]
    pub const fn module(&self) -> &'static str {
        self.module
    }

    /// The class's docstring, if any.
    #[must_use]
    pub const fn doc(&self) -> Option<&'static str> {
        self.doc
    }

    /// The method table declared on the impl block.
    #[must_use]
    pub const fn methods(&self) -> &'static [MethodDef] {
        self.methods
    }

    /// The field-accessor table declared on the payload struct.
    #[must_use]
    pub const fn fields(&self) -> &'static [MethodDef] {
        self.fields
    }

    /// Whether guests may subclass this class.
    #[must_use]
    pub const fn is_subclass(&self) -> bool {
        self.subclass
    }

    /// Allocates an instance of this class holding `data`, installing the class lazily on
    /// first use.
    ///
    /// # Errors
    /// Propagates class installation or allocation failures.
    pub fn alloc<T: ClassInfo>(&'static self, rt: &mut Rt, data: T) -> PyResult<Value> {
        class_instance(rt, self, data)
    }

    /// The same class with the layout `T` asks for ([`ClassInfo::SUBCLASS`]).
    ///
    /// With `constructor`, the method table starts with the two halves of construction in
    /// both layouts' forms: first the `__init__` that calls [`class_init`], then `__new__`,
    /// which is [`ALLOCATE`] for a subclassable class and otherwise builds the payload and
    /// calls [`class_alloc`]. A sealed class installs without the first.
    pub const fn for_payload<T: ClassInfo>(mut self, constructor: bool) -> Self {
        self.subclass = T::SUBCLASS;
        self.constructor = constructor;
        self
    }

    /// Opts the JS export of this class into ordinary own-property storage. The Python
    /// export (even of the same payload) remains a separate, unchanged type.
    pub const fn with_js_properties(mut self) -> Self {
        self.js_properties = true;
        self
    }

    /// The definition of the method named `name`, to recognise the built-in where a guest
    /// may have replaced it (`is_native`).
    pub fn method(&'static self, name: &str) -> Option<&'static MethodDef> {
        self.methods.iter().find(|def| def.name == name)
    }

    /// The class object of `vm`'s interpreter, created on the first call and returned again
    /// by later ones. The interpreter keeps it alive; binding it to a module or global is
    /// the caller's step.
    ///
    /// # Errors
    /// Propagates a guest exception raised while the type is built.
    pub fn install(&'static self, vm: &mut VmThread) -> PyResult<Value> {
        if let Some(ty) = vm.registered_type(&self.key) {
            return Ok(ty.value(&vm.rt));
        }
        let create = if self.js_properties {
            crate::js_runtime::native_expando::new_type
        } else {
            typeops::new_static_type
        };
        let ty = if self.subclass {
            let object = vm.rt.ty(BuiltinType::Object);
            if vm.registered_type(&HOLDER).is_none() {
                let spec = StaticTypeSpec {
                    name: "Payload",
                    module: "binding",
                    doc: None,
                    layout: native::layout(0),
                    flags: TypeFlags::NONE,
                    methods: &[],
                };
                let holder = typeops::new_static_type(&mut vm.rt, &spec, &[object])?;
                vm.register_type(&HOLDER, holder);
            }
            // The payload field, then a `__dict__`: the class's own instances take own
            // properties (a guest shadowing a method, Node's `parser.free = ...`) as a
            // subclass's do.
            let mut layout = object.layout();
            debug_assert_eq!(u32::from(layout.fields), PAYLOAD);
            layout.fields += 1;
            layout.dict_field = layout.fields;
            layout.fields += 1;
            let spec = self.spec(layout, TypeFlags::BASE_TYPE, 0);
            create(&mut vm.rt, &spec, &[object])?
        } else {
            // A sealed class constructs in `__new__` alone: its `__init__` entry is left out.
            let spec = self.spec(
                native::layout(0),
                TypeFlags::NONE,
                usize::from(self.constructor),
            );
            create(&mut vm.rt, &spec, &[])?
        };
        if !self.fields.is_empty() {
            let ty_val = ty.value(&vm.rt);
            rooted(vm, 1, |vm, roots| {
                roots.set(0, ty_val);
                let ns = crate::js_runtime::type_namespace(ty);
                for def in self.fields {
                    let key = intern::intern_static(&mut vm.rt, def.name)?;
                    if dict::lookup(&mut vm.rt, ns, key)?.is_none() {
                        let value = descr::from_method_def(&mut vm.rt, ty, def)?;
                        dict::setitem(&mut vm.rt, ns, key, value)?;
                    }
                }
                Ok(())
            })?;
        }
        vm.register_type(&self.key, ty);
        Ok(ty.value(&vm.rt))
    }

    fn spec(&self, layout: InstanceLayout, flags: TypeFlags, skip: usize) -> StaticTypeSpec {
        StaticTypeSpec {
            name: self.name,
            module: self.module,
            doc: self.doc,
            layout,
            flags,
            methods: &self.methods[skip..],
        }
    }
}

#[cold]
fn install_lazy(rt: &mut Rt, class: &'static Class) -> PyResult<Gc<Type>> {
    // SAFETY: every native entry receives the `Rt` embedded in its running `VmThread`.
    let vm = unsafe { VmThread::from_rt(rt) };
    let value = class.install(vm)?;
    Ok(Gc::<Type>::downcast(value).expect("Class::install returns a Type"))
}

/// A new instance of `class` holding `data`: the result of a function returning `Self`.
/// The instance is of the class itself, never of a subclass, whose constructor did not run.
/// Installs `class` lazily if it has not been installed in this interpreter yet.
///
/// # Errors
/// Propagates class installation and `MemoryError`.
pub fn class_instance<T: ClassInfo>(
    rt: &mut Rt,
    class: &'static Class,
    data: T,
) -> PyResult<Value> {
    let ty = match vm_of(rt).registered_type(&class.key) {
        Some(ty) => ty,
        None => install_lazy(rt, class)?,
    };
    if !T::SUBCLASS {
        return native::alloc(rt, ty, data);
    }
    let holder = holder_type(rt)?;
    // `native::alloc` roots what `data` holds; the holder then stays on the native stack
    // across the allocation of its instance.
    let holder = native::alloc(rt, holder, data)?;
    let object = instance::new(rt, ty)?;
    instance::set_field(rt, object, PAYLOAD, holder);
    Ok(object)
}

/// `__init__` of a subclassable class: attaches `data`, which the Rust constructor made from
/// the arguments, to the instance `this`.
///
/// # Errors
/// Raises `TypeError` if `this` already has its payload: a payload is never replaced, so
/// that a borrow of it lasts as long as its instance. Propagates `MemoryError`.
pub fn class_init<T: ClassInfo>(rt: &mut Rt, this: Value, data: T) -> PyResult<Value> {
    if !instance::field(rt, this, PAYLOAD).is_unbound() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("{} object is already initialized", T::NAME),
        ));
    }
    let holder = holder_type(rt)?;
    let holder = native::alloc(rt, holder, data)?;
    instance::set_field(rt, this, PAYLOAD, holder);
    Ok(Value::NONE)
}

/// Allocates an instance of the sealed class `class` holding `data` inline. `class` is the
/// receiver of the constructor ([`MethodDef::new`]): the class the guest asked for.
///
/// # Errors
/// Raises `TypeError` if `class` is not a class with native instances, and propagates
/// `MemoryError`. `data` is dropped on either.
pub fn class_alloc<T: NativeObject>(rt: &mut Rt, class: Value, data: T) -> PyResult<Value> {
    match Gc::<Type>::downcast(class) {
        Some(ty) if ty.layout().kind == Some(ObjKind::Native) => native::alloc(rt, ty, data),
        Some(ty) => Err(rt.raise(
            Exc::TypeError,
            format_args!("'{}' is not a native class", ty.display_name()),
        )),
        None => Err(rt.raise(
            Exc::TypeError,
            format_args!("expected a native class, not {}", rt.type_name(class)),
        )),
    }
}

/// The payload of the argument `value`, borrowed in place: a `&T` parameter of a generated
/// entry.
///
/// # Errors
/// Raises `L`'s `TypeError` if `value` is not an instance of a class of `T`.
pub fn class_arg<'a, L: super::Language, T: ClassInfo>(
    rt: &mut Rt,
    value: &'a Value,
) -> PyResult<&'a T> {
    class_payload::<T>(rt, value).ok_or_else(|| {
        let found = rt.type_name(*value);
        L::type_error(rt, format_args!("expected {}, not {found}", T::NAME))
    })
}

/// The payload `value` holds, if it is an instance of a class of `T` that has one: the
/// non-raising [`class_ref`], for code that also meets values of other types.
pub fn class_payload<'a, T: ClassInfo>(rt: &Rt, value: &'a Value) -> Option<&'a T> {
    if !T::SUBCLASS {
        return native::get::<T>(value);
    }
    let holder = instance::field(rt, *value, PAYLOAD);
    let payload = core::ptr::from_ref(native::get::<T>(&holder)?);
    // SAFETY: `holder` is a live native object whose payload is a `T` (`native::get`).
    // Only `class_instance` and `class_init` write the field, once, so `value` references
    // the holder for as long as it lives, and objects never move: the payload outlives `'a`.
    Some(unsafe { &*payload })
}

/// The object holding the payload of the instance `value` of a subclassable class (its
/// hidden payload field), or `None` for any other value.
pub(crate) fn payload_holder(rt: &Rt, value: Value) -> Option<Value> {
    let holder_type = vm_of(rt).registered_type(&HOLDER)?;
    Gc::<objects::instance::Instance>::downcast(value)?;
    let holder = instance::field(rt, value, PAYLOAD);
    (rt.type_of(holder) == holder_type).then_some(holder)
}

/// The error of deleting the property `name`, which generated setters raise.
#[doc(hidden)]
pub fn undeletable(rt: &mut Rt, name: &str) -> Raised {
    rt.raise(
        Exc::AttributeError,
        format_args!("cannot delete attribute '{name}'"),
    )
}

/// The payload of the instance `this`, borrowed in place for as long as the caller holds
/// `this` (a method's receiver stays rooted for the whole call).
///
/// # Errors
/// Raises `TypeError` if `this` has no `T` payload: it is not an instance of a class of
/// `T`, or it is an instance of a subclass whose constructor never ran `T`'s `__init__`.
pub fn class_ref<'a, T: ClassInfo>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a T> {
    class_payload::<T>(rt, this).ok_or_else(|| {
        let found = rt.type_name(*this);
        let name = T::NAME;
        let reason = if T::SUBCLASS {
            ": its __init__() did not run"
        } else {
            ""
        };
        rt.raise(
            Exc::TypeError,
            format_args!("'{found}' object has no {name} state{reason}"),
        )
    })
}
