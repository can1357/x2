//! Open classes: heap classes whose members are natives, the runtime half of
//! `#[native(js, open)]` (ADR 0200) and `#[native(py, open)]` (ADR 0218) on an impl block.
//! [`OpenClass`] is the JavaScript form, [`PyOpenClass`] the Python one (below).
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

use crate::import::PortModule;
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

// ── Python ──────────────────────────────────────────────────────────────────────────────
//
// A [`PyOpenClass`] is a ported library class (ADR 0218): a heap class built the way its
// upstream class statement builds it, `metaclass(name, bases, namespace)` after the
// metaclass's `__prepare__`, so it can be subclassed, mixed with Python classes and have its
// attributes assigned, and `__set_name__` and `__init_subclass__` run. Its methods are
// natives that accept any receiver; instance state is the instance's own attributes under
// the upstream names.
//
// ```ignore
// /// Base class for various socket-based server classes.
// pub struct TCPServer;
//
// #[native(py, open, module = "socketserver", bases = [BaseServer], firstlineno = 432,
//          fields = ["socket"])]
// impl TCPServer {
//     #[native(attr)]
//     fn address_family(rt: &mut Rt) -> PyResult<Value> { .. }
//     #[native(signature = "(self, server_address, RequestHandlerClass, bind_and_activate=True)")]
//     fn __init__(this: This, rt: &mut Rt, address: Value, handler: Value, activate: Option<bool>) -> PyResult<()> { .. }
//     fn fileno(this: This, rt: &mut Rt) -> PyResult<Value> { .. }
// }
// let class = TCPServer::PY.create(vm)?;
// ```

/// A base, or the metaclass, of a [`PyOpenClass`].
#[derive(Debug, Clone, Copy)]
pub enum PyBase {
    /// A class Rust installs: another open class, or a payload class (`subclass` on its
    /// struct, the root of a hierarchy that keeps a hidden payload). Its `install`.
    Class(fn(&mut VmThread) -> PyResult<Value>),
    /// The attribute `name` (dotted for a nested class) of the module `module`, imported
    /// when the class is built: a Python class, a class of another port, a native type
    /// (`builtins.dict`, `io.BufferedIOBase`, `_socket.socket`, `builtins.Exception`).
    Import {
        /// The absolute module name.
        module: &'static str,
        /// The attribute path within it.
        name: &'static str,
    },
}

/// What a [`PyMember`] puts into the class namespace.
#[derive(Debug, Clone, Copy)]
pub enum PyMemberKind {
    /// A method: a `method_descriptor` accepting any receiver ([`MethodDef::any_receiver`]).
    Method(&'static MethodDef),
    /// A `classmethod` over such a method, whose receiver is the class.
    ClassMethod(&'static MethodDef),
    /// `__new__`: a `staticmethod` over such a method, whose receiver is the class to make.
    New(&'static MethodDef),
    /// A `staticmethod` over a builtin function without a receiver
    /// ([`MethodDef::static_method`], marked [`MethodDef::any_receiver`] as an open member).
    Static(&'static MethodDef),
    /// A `property` over methods: the getter, and the setter if any. Its `__doc__` is the
    /// getter's.
    Property {
        /// `fget`.
        get: &'static MethodDef,
        /// `fset`.
        set: Option<&'static MethodDef>,
    },
    /// A data attribute: the value the function returns when the class is built.
    Value(fn(&mut Rt) -> PyResult<Value>),
    /// What the namespace holds for an earlier member's name (`namespace[name]`, through
    /// the prepared namespace's `__getitem__`), bound again at this position.
    Same(&'static str),
}

/// One entry of a [`PyOpenClass`]'s namespace, in class-body order.
#[derive(Debug)]
pub struct PyMember {
    /// The attribute name.
    pub name: &'static str,
    /// Further names bound to the same object right after it (`get = __getitem__`).
    pub aliases: &'static [&'static str],
    /// The value.
    pub kind: PyMemberKind,
}

impl PyMemberKind {
    /// How many `method_descriptor`s the member makes (their owner is set once the class
    /// exists).
    pub(crate) const fn methods(self) -> usize {
        match self {
            Self::Method(_) | Self::ClassMethod(_) | Self::New(_) | Self::Static(_) | Self::Property { set: None, .. } => 1,
            Self::Property { set: Some(_), .. } => 2,
            Self::Value(_) | Self::Same(_) => 0,
        }
    }
}

/// A Python class built from Rust: one `static` per class, whose address identifies it.
#[derive(Debug)]
pub struct PyOpenClass {
    pub(crate) key: TypeKey,
    pub(crate) module: &'static str,
    /// `__qualname__`; `__name__` is its last segment.
    pub(crate) qualname: &'static str,
    pub(crate) doc: Option<&'static str>,
    /// `__firstlineno__`: the line of the upstream `class` statement, for `inspect`.
    pub(crate) firstlineno: Option<u32>,
    pub(crate) bases: &'static [PyBase],
    /// The explicit `metaclass=`; otherwise the metaclass derives from the bases.
    pub(crate) metaclass: Option<PyBase>,
    /// `__static_attributes__`: the attributes the upstream methods assign on `self`.
    pub(crate) fields: &'static [&'static str],
    pub(crate) members: &'static [PyMember],
}

impl PyOpenClass {
    /// Describes the class `module.qualname`.
    #[expect(clippy::too_many_arguments, reason = "the macro fills every part")]
    pub const fn new(
        module: &'static str,
        qualname: &'static str,
        doc: Option<&'static str>,
        firstlineno: Option<u32>,
        bases: &'static [PyBase],
        metaclass: Option<PyBase>,
        fields: &'static [&'static str],
        members: &'static [PyMember],
    ) -> Self {
        Self {
            key: TypeKey::new(qualname),
            module,
            qualname,
            doc,
            firstlineno,
            bases,
            metaclass,
            fields,
            members,
        }
    }

    /// The definition of the method, class method, `__new__`, static or property getter
    /// named `name`: what a native compares a looked-up method with
    /// ([`super::protocol::Found::is`]) when it is not the generated constant at hand.
    pub fn def(&'static self, name: &str) -> Option<&'static MethodDef> {
        self.members.iter().find(|member| member.name == name).and_then(|member| match member.kind {
            PyMemberKind::Method(def)
            | PyMemberKind::ClassMethod(def)
            | PyMemberKind::New(def)
            | PyMemberKind::Static(def)
            | PyMemberKind::Property { get: def, .. } => Some(def),
            PyMemberKind::Value(_) | PyMemberKind::Same(_) => None,
        })
    }

    /// Builds a new class of the port module `target` in `vm`'s interpreter, which becomes the
    /// one [`Self::install`] returns. A port's module initializer calls it for each of its
    /// classes in upstream order, so that `importlib.reload` makes new classes as re-running
    /// the source does. The class records `target` as its defining module, whose globals its
    /// natives read ([`crate::binding::protocol::Global::get_for`]); binding the class to a
    /// name in the module is the caller's step.
    ///
    /// # Errors
    /// What resolving a base or the metaclass raises (an import, a missing attribute), what
    /// `__prepare__`, a data attribute's function, `__set_name__`, `__init_subclass__` or
    /// the metaclass raise; `TypeError` for an incompatible layout or metaclass.
    pub fn create(&'static self, vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<Value> {
        let class = self.build(vm)?;
        if let Some(ty) = objects::Gc::<objects::Type>::downcast(class) {
            super::protocol::record_defining_module(&mut vm.rt, ty, target.module, target.namespace)?;
        }
        Ok(class)
    }

    /// The interpreter's current class, built by the first call (or [`Self::create`]); a class
    /// built here belongs to no port module.
    ///
    /// # Errors
    /// As [`Self::create`].
    pub fn install(&'static self, vm: &mut VmThread) -> PyResult<Value> {
        match vm.registered_type(&self.key) {
            Some(ty) => Ok(ty.value(&vm.rt)),
            None => self.build(vm),
        }
    }

    /// Builds the class and registers it as the interpreter's current one.
    fn build(&'static self, vm: &mut VmThread) -> PyResult<Value> {
        let class = crate::class::build_open(vm, self)?;
        if let Some(ty) = objects::Gc::<objects::Type>::downcast(class) {
            vm.register_type(&self.key, ty);
        }
        Ok(class)
    }
}
