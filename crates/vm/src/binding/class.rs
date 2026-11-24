//! Guest classes backed by a Rust payload: the runtime half of `#[native]` on a struct and
//! its impl block.
//!
//! A [`Class`] is a static description (module, name, method table). [`Class::install`]
//! turns it into a real VM type once per interpreter: instances are native objects holding
//! the Rust value inline, its methods are ordinary method descriptors, and its constructor is
//! the type's `__new__` ([`MethodDef::new`]). Python calls the class; JavaScript `new`s it
//! (a type that is not a JS class constructs through the same type call) and calls its
//! methods with the instance as receiver. Nothing here is specific to either language: one
//! Rust type may back several classes (one per language, with differently named methods),
//! and [`class_ref`] recovers the payload from an instance of any of them.
//!
//! # Ownership and collection
//!
//! The payload lives inside the instance and is dropped when the collector frees it, so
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

use abi::{ObjKind, Value};
use objects::native::{self, NativeObject};
use objects::typeops::{self, StaticTypeSpec};
use objects::{Exc, Gc, MethodDef, PyResult, Raised, Rt, Type, TypeFlags};

use crate::registry::TypeKey;
use crate::state::VmThread;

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
}

/// A guest class over a Rust payload. Declare one `static` per guest class; the address
/// identifies the class, so a `const` cannot stand in for it.
#[derive(Debug)]
pub struct Class {
    key: TypeKey,
    module: &'static str,
    name: &'static str,
    doc: Option<&'static str>,
    methods: &'static [MethodDef],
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
        }
    }

    /// The class object of `vm`'s interpreter, created on the first call and returned again
    /// by later ones. The interpreter keeps it alive; binding it to a module or global is
    /// the caller's step.
    ///
    /// The class cannot be subclassed: a subclass instance would be allocated by the
    /// subclass's own rules (a JS `extends` allocates before the constructor runs) and have
    /// no payload.
    ///
    /// # Errors
    /// Propagates a guest exception raised while the type is built.
    pub fn install(&'static self, vm: &mut VmThread) -> PyResult<Value> {
        if let Some(ty) = vm.registered_type(&self.key) {
            return Ok(ty.value(&vm.rt));
        }
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name: self.name,
                module: self.module,
                doc: self.doc,
                layout: native::layout(0),
                flags: TypeFlags::NONE,
                methods: self.methods,
            },
            &[],
        )?;
        vm.register_type(&self.key, ty);
        Ok(ty.value(&vm.rt))
    }
}

/// Allocates an instance of `class` holding `data`. `class` is the receiver of the
/// constructor ([`MethodDef::new`]): the class the guest asked for, never a fixed one.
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
    native::get::<T>(value).ok_or_else(|| {
        let found = rt.type_name(*value);
        L::type_error(rt, format_args!("expected {}, not {found}", T::NAME))
    })
}

/// The class of the instance `this`, which a method returning `Self` instantiates.
#[doc(hidden)]
pub fn class_of(rt: &Rt, this: Value) -> Value {
    rt.type_of(this).value(rt)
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
/// Raises `TypeError` if `this` is not a native object whose payload is a `T`.
pub fn class_ref<'a, T: NativeObject>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a T> {
    native::get::<T>(this).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format_args!("invalid native payload for '{}'", rt.type_name(*this)),
        )
    })
}
