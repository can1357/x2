//! The module object family.
//!
//! The `module` family: a header and one trailing field, the namespace dict (`__dict__`,
//! field 0). Modules are always tagged `Obj` (`__class__` assignment is allowed on them,
//! V2), and the type is subclassable, so subclass instances share this layout.
//!
//! Attribute access goes through the generic attribute code, which finds module attributes
//! in the `__dict__` field.
//!
//! # Python-visible attributes (for the builtins engineers)
//!
//! | Attribute | Behaviour |
//! |---|---|
//! | `__dict__` | read-only getter returning [`namespace`] (`AttributeError: readonly attribute` on set) |
//! | `__new__`, `__init__(name, doc=None)` | `__new__` allocates with [`alloc`]; `__init__` sets `__name__`, `__doc__`, `__package__ = None`, `__loader__ = None`, `__spec__ = None` like [`new`] |
//! | `__getattribute__` | the generic lookup, then the module's own `__getattr__` (PEP 562), then `AttributeError: module 'm' has no attribute 'x'` |
//! | `__dir__` | `__dir__` of the namespace if callable, else its keys |
//! | `__repr__` | `<module 'm' from 'path'>`, `<module 'm' (built-in)>`, or the loader's `module_repr` |

use abi::{GcHeader, ObjKind, Value};
use objects::dict::{self, Dict};
use objects::{BuiltinType, Gc, HeapObject, InstanceLayout, Name, PyResult, Rt, Type};

/// The index of the namespace among a module's trailing fields.
pub const DICT_FIELD: u16 = 0;

/// A module object (its namespace is trailing field [`DICT_FIELD`]).
#[repr(C)]
pub struct Module {
    header: GcHeader,
}

// SAFETY: `#[repr(C)]`, header only; the namespace is a trailing field the shared code
// traces; fixed size.
unsafe impl HeapObject for Module {
    const KIND: ObjKind = ObjKind::Module;
}

/// Registers the `Module` family and the `module` type's layout (one `__dict__` field).
pub fn init(rt: &mut Rt) {
    rt.register_kind::<Module>();
    // A module holds only its header and trailing fields: heap images take it as it is.
    rt.admit_image_kind(ObjKind::Module, 0..0);
    rt.set_builtin_layout(
        BuiltinType::Module,
        InstanceLayout {
            kind: Some(ObjKind::Module),
            fields: 1,
            dict_field: DICT_FIELD,
            basic_size: size_of::<Module>() as u32,
        },
    );
}

/// A module object of type `ty` (`module` or a subclass) with an empty namespace.
pub fn alloc(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Gc<Module>> {
    let module = rt.alloc::<Module>(ty, size_of::<Module>())?;
    let namespace = dict::new(rt)?;
    module.fields().set(rt, usize::from(DICT_FIELD), namespace);
    Ok(module)
}

/// A new `module` named `name` (a str): the namespace holds `__name__`, `__doc__ = None`,
/// `__package__ = None`, `__loader__ = None` and `__spec__ = None`, as CPython's
/// `module.__init__` leaves it.
pub fn new(rt: &mut Rt, name: Value) -> PyResult<Gc<Module>> {
    let ty = rt.ty(BuiltinType::Module);
    let module = alloc(rt, ty)?;
    let namespace = namespace(module);
    let entries = [
        (Name::DunderName, name),
        (Name::Doc, Value::NONE),
        (Name::Package, Value::NONE),
        (Name::Loader, Value::NONE),
        (Name::Spec, Value::NONE),
    ];
    for (key, value) in entries {
        let key = rt.name(key);
        dict::setitem(rt, namespace, key, value)?;
    }
    Ok(module)
}

/// The module's namespace dict.
pub fn namespace(module: Gc<Module>) -> Gc<Dict> {
    Gc::<Dict>::downcast(module.fields().get(usize::from(DICT_FIELD)))
        .expect("a module's namespace is a dict")
}
