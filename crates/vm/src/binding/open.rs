//! Open classes: JavaScript heap classes whose members are natives, the runtime half of
//! `#[native(js, open)]` on an impl block (ADR 0200).
//!
//! A sealed [`Class`](super::Class) owns a Rust payload inside each instance, which is why
//! nothing can extend it. An open class has no payload: its instances are ordinary JS objects,
//! so `class X extends Readable` keeps inline values, `Readable.call(this, opts)` initializes
//! any object (`util.inherits` code), and the methods run on whatever receiver they are
//! called with (a mixin's function, an object made by `Object.create`). State is the
//! receiver's own properties and the sealed records they point to.
//!
//! [`OpenClass::install`] builds the class as a TS class body would: `type(name, bases,
//! namespace)` and `mark_class`, then the members in declaration order through the prototype
//! and the constructor, with the attributes Node's assignments give them: methods are
//! enumerable, accessors are not, unless the declaration says otherwise.
//!
//! ```ignore
//! /// Node's `EventEmitter`.
//! pub struct EventEmitter;
//!
//! #[native(js, open, module = "events", fields = ["_events", "_eventsCount", "_maxListeners"])]
//! impl EventEmitter {
//!     #[constructor]
//!     fn new(this: This, rt: &mut Rt, options: Value) -> PyResult<()> { .. }
//!     #[native(alias = "on")]
//!     fn add_listener(this: This, rt: &mut Rt, event: Value, listener: Value) -> PyResult<This> { .. }
//!     fn emit(this: This, rt: &mut Rt, event: Value, args: &[Value]) -> PyResult<bool> { .. }
//!     #[native(setup)]
//!     fn setup(rt: &mut Rt, class: Value, prototype: Value) -> PyResult<()> { .. }
//! }
//! let class = EventEmitter::JS.install(vm)?;
//! ```

use abi::Value;
use objects::{MethodDef, PyResult, Rt};

use crate::registry::TypeKey;
use crate::state::VmThread;

/// What an open class extends.
#[derive(Debug, Clone, Copy)]
pub enum Base {
    /// Another open class, installed first.
    Class(&'static OpenClass),
    /// A class some other code makes (a TS class a module exports), produced at install.
    Resolve(fn(&mut VmThread) -> PyResult<Value>),
}

/// The `#[native(setup)]` function: runs with the class and its prototype before the members
/// are defined, for the data properties a declaration cannot express (`Proto.x = undefined`
/// precedes Node's method assignments, so it comes first in key order).
pub type Setup = fn(&mut Rt, Value, Value) -> PyResult<()>;

/// One own property of a prototype or constructor.
#[derive(Debug)]
pub struct Member {
    /// The property name, or a well-known symbol written `[Symbol.iterator]`.
    pub key: &'static str,
    /// Further names of the same function object (`on` for `addListener`).
    pub aliases: &'static [&'static str],
    /// The property itself.
    pub kind: MemberKind,
}

/// The property a [`Member`] defines; every one is writable (data) and configurable.
#[derive(Debug)]
pub enum MemberKind {
    /// A native function: a method takes the receiver first (`MethodDef::js_receiver`), a
    /// static does not.
    Method {
        /// The function.
        def: &'static MethodDef,
        /// Whether `for…in` and `Object.keys` see it.
        enumerable: bool,
    },
    /// Native getter and setter functions.
    Accessor {
        /// The getter (`undefined` when absent).
        get: Option<&'static MethodDef>,
        /// The setter (`undefined` when absent).
        set: Option<&'static MethodDef>,
        /// Whether `for…in` and `Object.keys` see it.
        enumerable: bool,
    },
}

/// An open class: one `static` per class, whose address identifies it.
#[derive(Debug)]
pub struct OpenClass {
    key: TypeKey,
    pub(crate) module: &'static str,
    pub(crate) name: &'static str,
    base: Option<Base>,
    /// The own properties the initializer creates, which size inline storage: names, and
    /// `[description]` for each symbol-keyed one (a symbol property takes two inline slots).
    pub(crate) fields: &'static [&'static str],
    /// The `__init__`, a `js_receiver`, `js_es5_init` native.
    pub(crate) init: Option<&'static MethodDef>,
    pub(crate) prototype: &'static [Member],
    pub(crate) statics: &'static [Member],
    pub(crate) setup: Option<Setup>,
}

impl OpenClass {
    /// Describes the class `module.name`. Without an `init`, the base's initializer runs.
    #[expect(clippy::too_many_arguments, reason = "the macro fills every part")]
    pub const fn new(
        module: &'static str,
        name: &'static str,
        base: Option<Base>,
        fields: &'static [&'static str],
        init: Option<&'static MethodDef>,
        prototype: &'static [Member],
        statics: &'static [Member],
        setup: Option<Setup>,
    ) -> Self {
        Self {
            key: TypeKey::new(name),
            module,
            name,
            base,
            fields,
            init,
            prototype,
            statics,
            setup,
        }
    }

    /// The class in `vm`'s interpreter, built on the first call (its base first) and
    /// returned again by later ones. The interpreter keeps it alive; binding it to a module
    /// is the caller's step.
    ///
    /// # Errors
    /// Propagates a guest exception raised while the base resolves or the class is built;
    /// `TypeError` if a resolved base is not a class.
    pub fn install(&'static self, vm: &mut VmThread) -> PyResult<Value> {
        if let Some(ty) = vm.registered_type(&self.key) {
            return Ok(ty.value(&vm.rt));
        }
        let base = match self.base {
            Some(Base::Class(base)) => Some(base.install(vm)?),
            Some(Base::Resolve(resolve)) => Some(resolve(vm)?),
            None => None,
        };
        let ty = crate::js_runtime::build_open_class(&mut vm.rt, self, base)?;
        vm.register_type(&self.key, ty);
        Ok(ty.value(&vm.rt))
    }
}
