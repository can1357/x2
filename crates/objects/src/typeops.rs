//! Implements operations on `object` and `type`.
//!
//! `object` and `type`: bootstrap of every builtin type ([`init`]), class creation
//! (`type(name, bases, namespace, **kwargs)`), instantiation ([`call_type`]), attribute
//! access on classes ([`type_getattr`], [`type_setattr`]), mutation of classes (`__bases__`,
//! `__class__`, class attributes) with version invalidation, `isinstance`/`issubclass`
//! ([`isinstance`], [`issubclass`]) and the creation of static types by other crates
//! ([`new_static_type`]).
//!
//! Submodules: `object` (the methods of `object`), `metatype` (the methods and attributes of
//! `type`), `class` (class creation), `checks` (`isinstance`/`issubclass`), `docs` (builtin
//! docstrings).

mod checks;
mod class;
mod docs;
mod metatype;
mod object;
mod pickle;

use core::fmt;
use core::hint::black_box;

use abi::{ObjKind, Value};

use crate::call::{call, call_method_value, call_with_self};
use crate::dict::{self, Dict};
use crate::error::{ErrArg, Exc, PyResult, Raised};
use crate::exceptions;
use crate::layout::Gc;
use crate::list::{self, List};
use crate::mro;
use crate::names::{Name, Slot};
use crate::registry::BuiltinType;
use crate::repr;
use crate::runtime::Rt;
use crate::slots::{self, Change};
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{InstanceLayout, MethodDef, Type, TypeFlags};
use crate::{attribute, intern};
use crate::{attrs, descr};

pub use checks::{isinstance, issubclass};
pub use class::new_class;
pub use docs::{TypeDoc, builtin_doc};
pub use metatype::TYPE_METHODS;
pub(crate) use metatype::{doc_without_signature, text_signature};
pub use object::OBJECT_METHODS;
pub use pickle::allocation_size;
pub(crate) use pickle::{getattr_reduction, object_getstate};

/// The `__dict__` attribute classes get when they add a `__dict__` to their instances.
pub static SUBTYPE_DICT: MethodDef =
    MethodDef::getset("__dict__", attrs::dict_get, attrs::dict_set)
        .with_doc("dictionary for instance variables");

/// The `__weakref__` attribute classes get when they add weak-reference support.
pub static SUBTYPE_WEAKREF: MethodDef = MethodDef::getter("__weakref__", attrs::weakref_get)
    .with_doc("list of weak references to the object");

/// Fills every builtin type (contract §5.3): names, bases, MRO, namespace with the method
/// tables the modules recorded, subclass lists, slot tables, flags, versions. Runs last in
/// bootstrap.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.set_builtin_methods(BuiltinType::Object, OBJECT_METHODS);
    rt.set_builtin_methods(BuiltinType::Type, TYPE_METHODS);
    rt.set_builtin_layout(
        BuiltinType::Type,
        InstanceLayout {
            basic_size: size_of::<Type>() as u32,
            ..InstanceLayout::family(ObjKind::Type)
        },
    );
    for &builtin in BuiltinType::ALL {
        let ty = rt.ty(builtin);
        let name = intern::intern_static(rt, builtin.spec().name)?;
        let bases: Vec<Value> = builtin
            .spec()
            .bases
            .iter()
            .map(|&base| rt.ty(base).value(rt))
            .collect();
        let bases = tuple::from_slice(rt, &bases)?;
        let doc = builtin_doc(builtin).doc;
        let methods = rt.builtin_methods(builtin);
        ready_static(
            rt,
            ty,
            StaticNames {
                name,
                qualname: name,
            },
            bases,
            methods,
            doc,
        )?;
    }
    mro::init_method_cache(rt)
}

/// The description of a static type another crate adds after bootstrap (`enumerate`,
/// `zip`, …); see [`new_static_type`].
#[derive(Clone, Copy, Debug)]
pub struct StaticTypeSpec {
    /// `__name__` (and `__qualname__`), without the module.
    pub name: &'static str,
    /// `__module__`; `"builtins"` for builtins. Any other module also qualifies the name
    /// error messages show (CPython's `tp_name`, e.g. `collections.deque`).
    pub module: &'static str,
    /// `__doc__`.
    pub doc: Option<&'static str>,
    /// How instances are stored; the family must match the solid base's.
    pub layout: InstanceLayout,
    /// The type's own flags, for example `BASE_TYPE`, `SEQUENCE` or `METHOD_DESCRIPTOR`;
    /// `IMMUTABLE` and the inherited flags are added.
    pub flags: TypeFlags,
    /// The namespace.
    pub methods: &'static [MethodDef],
}

/// Creates an immutable static type.
///
/// Creates an immutable static type from `spec` with `bases` (empty for `object`), ready to
/// use: MRO, namespace, slot table, flags and version. The type stays alive as long as its
/// bases do (it is in their subclass lists).
pub fn new_static_type(
    rt: &mut Rt,
    spec: &StaticTypeSpec,
    bases: &[Gc<Type>],
) -> PyResult<Gc<Type>> {
    let metatype = rt.ty(BuiltinType::Type);
    let ty = rt.alloc_type(metatype)?;
    let base_values: Vec<Value> = if bases.is_empty() {
        vec![rt.ty(BuiltinType::Object).value(rt)]
    } else {
        bases.iter().map(|base| base.value(rt)).collect()
    };
    let bases = tuple::from_slice(rt, &base_values)?;
    let bases_tuple = Gc::<Tuple>::downcast(bases).expect("tuple::from_slice returns a tuple");
    let mut flags = spec.flags.union(TypeFlags::IMMUTABLE);
    for base in mro::bases_types(bases_tuple) {
        flags = flags.union(
            base.flags()
                .intersection(TypeFlags::INHERITED.without(COLLECTION_FLAGS)),
        );
    }
    ty.flags.set(flags);
    ty.layout.set(spec.layout);
    ty.base.set(Some(mro::best_base(rt, bases_tuple)?));
    rt.barrier(ty);
    let qualname = intern::intern_static(rt, spec.name)?;
    let name = if spec.module == "builtins" {
        qualname
    } else {
        string::from_str(rt, &format!("{}.{}", spec.module, spec.name))?
    };
    ready_static(
        rt,
        ty,
        StaticNames { name, qualname },
        bases,
        spec.methods,
        spec.doc,
    )?;
    let key = rt.name(Name::Module);
    if spec.module != "builtins" && dict::lookup(rt, namespace(ty), key)?.is_none() {
        let module = string::from_str(rt, spec.module)?;
        dict::setitem(rt, namespace(ty), key, module)?;
    }
    Ok(ty)
}

/// The two names of a static type: `name` is CPython's `tp_name`, module-qualified outside
/// `builtins` (what [`Type::name`] holds and error messages show); `qualname` is the bare
/// `__qualname__`. `__name__` is the part of `name` after its last dot.
struct StaticNames {
    name: Value,
    qualname: Value,
}

/// Completes a static type whose flags, layout and base are set: everything else of
/// contract §5.3.
fn ready_static(
    rt: &mut Rt,
    ty: Gc<Type>,
    names: StaticNames,
    bases: Value,
    methods: &'static [MethodDef],
    doc: Option<&'static str>,
) -> PyResult<()> {
    ty.name.set(rt, ty, names.name);
    ty.qualname.set(rt, ty, names.qualname);
    ty.bases.set(rt, ty, bases);
    let namespace_value = dict::new(rt)?;
    ty.dict.set(rt, ty, namespace_value);
    let ns = namespace(ty);
    for def in methods {
        let key = intern::intern_static(rt, def.name)?;
        let value = descr::from_method_def(rt, ty, def)?;
        dict::setitem(rt, ns, key, value)?;
    }
    let doc_key = rt.name(Name::Doc);
    if dict::lookup(rt, ns, doc_key)?.is_none() {
        let doc = match doc {
            Some(text) => string::from_str(rt, text)?,
            None => Value::NONE,
        };
        dict::setitem(rt, ns, doc_key, doc)?;
    }
    finish_ready(rt, ty)
}

/// The steps of `PyType_Ready` shared by static types and classes once the namespace is
/// complete: `__hash__ = None` for a type defining only `__eq__`, the MRO, registration
/// with the bases, the slot table and flags, a version and `READY`.
fn finish_ready(rt: &mut Rt, ty: Gc<Type>) -> PyResult<()> {
    let ns = namespace(ty);
    let (eq_key, hash_key) = (rt.name(Name::Eq), rt.name(Name::Hash));
    if dict::lookup(rt, ns, eq_key)?.is_some() && dict::lookup(rt, ns, hash_key)?.is_none() {
        dict::setitem(rt, ns, hash_key, Value::NONE)?;
    }
    if !mro::resolve(rt, ty)? && ty.mro.get().is_unbound() {
        return Err(rt.raise(Exc::SystemError, "class MRO was not set"));
    }
    inherit_collection_flag(ty);
    let bases = bases_tuple(ty);
    for base in mro::bases_types(bases) {
        add_subclass(rt, base, ty)?;
    }
    slots::refresh(rt, ty);
    let version = rt.new_type_version();
    ty.version.set(version);
    ty.flags.set(ty.flags().union(TypeFlags::READY));
    Ok(())
}

/// The pattern-matching flags (`Py_TPFLAGS_SEQUENCE`, `Py_TPFLAGS_MAPPING`); a type has at
/// most one of them.
pub const COLLECTION_FLAGS: TypeFlags = TypeFlags::SEQUENCE.union(TypeFlags::MAPPING);

/// CPython's `inherit_patma_flags`: a type without a collection flag of its own takes the
/// one of the first class in its MRO (after itself) that has one, so `class X(Seq, Map)` is
/// a sequence and `class X(Map, Seq)` a mapping. Never a union of the bases' flags.
fn inherit_collection_flag(ty: Gc<Type>) {
    if ty.flags().intersects(COLLECTION_FLAGS) {
        return;
    }
    if let Some(class) = mro::mro_types(ty)
        .skip(1)
        .find(|class| class.flags().intersects(COLLECTION_FLAGS))
    {
        ty.flags.set(
            ty.flags()
                .union(class.flags().intersection(COLLECTION_FLAGS)),
        );
    }
}

/// Replaces the collection flag of `ty` and of its existing subclasses.
///
/// Makes `flag` (exactly [`TypeFlags::SEQUENCE`] or [`TypeFlags::MAPPING`]) the collection
/// flag of `ty` and of its existing subclasses, recursively, clearing the other one: what
/// `_abc` does when `collections.abc.Sequence`/`Mapping` registers a class or initialises
/// an ABC (CPython's `set_collection_flag_recursive`). Immutable types are left alone, and
/// the walk stops at a type that already has exactly `flag`. Classes created later inherit
/// the flag by the MRO rule. Runs no Python code.
pub fn set_collection_flag(rt: &mut Rt, ty: Gc<Type>, flag: TypeFlags) -> PyResult<()> {
    if flag != TypeFlags::SEQUENCE && flag != TypeFlags::MAPPING {
        return Err(rt.raise(
            Exc::SystemError,
            "collection flag must be SEQUENCE or MAPPING",
        ));
    }
    if ty.has_flags(TypeFlags::IMMUTABLE) || ty.flags().intersection(COLLECTION_FLAGS) == flag {
        return Ok(());
    }
    rt.check_native_stack(" while setting a collection flag")?;
    ty.flags
        .set(ty.flags().without(COLLECTION_FLAGS).union(flag));
    let Some(subclasses) = Gc::<List>::downcast(ty.subclasses.get()) else {
        return Ok(());
    };
    let mut index = 0;
    while let Some(item) = list::item_at(subclasses, index) {
        if let Some(subclass) = Gc::<Type>::downcast(item) {
            set_collection_flag(rt, subclass, flag)?;
        }
        index += 1;
    }
    Ok(())
}

/// Clears a class's own dictionary and weak-reference descriptors.
///
/// `sys._clear_type_descriptors(cls)` (CPython 3.14, used by `dataclasses` with
/// `slots=True`): removes the class's own `__dict__` and `__weakref__` namespace entries,
/// whatever they hold and without metaclass descriptors, then invalidates the class and its
/// subclasses even when nothing was removed. Instance layout is unchanged: attributes still
/// live in the dict field, but `obj.__dict__` now needs a base class's descriptor.
/// Immutable types raise `TypeError: argument is immutable`.
pub fn clear_type_descriptors(rt: &mut Rt, ty: Gc<Type>) -> PyResult<()> {
    if ty.has_flags(TypeFlags::IMMUTABLE) {
        return Err(rt.raise(Exc::TypeError, "argument is immutable"));
    }
    let ns = namespace(ty);
    let mut removed = [Value::NONE; 2];
    for (slot, name) in removed.iter_mut().zip([Name::Dict, Name::Weakref]) {
        let key = rt.name(name);
        if let Some(value) = dict::lookup(rt, ns, key)? {
            *slot = value;
            dict::delitem(rt, ns, key)?;
        }
    }
    let modified = slots::type_modified(rt, ty, Change::Attribute);
    // The removed values stay reachable from this frame until every cache is invalidated.
    black_box(removed);
    modified
}

/// Appends `subclass` to `base`'s direct subclasses.
fn add_subclass(rt: &mut Rt, base: Gc<Type>, subclass: Gc<Type>) -> PyResult<()> {
    let subclasses = mro::subclasses_list(rt, base)?;
    let value = subclass.value(rt);
    list::append(rt, subclasses, value)
}

/// Removes `subclass` from `base`'s direct subclasses, if it is there.
fn remove_subclass(rt: &mut Rt, base: Gc<Type>, subclass: Gc<Type>) -> PyResult<()> {
    let Some(subclasses) = Gc::<List>::downcast(base.subclasses.get()) else {
        return Ok(());
    };
    for index in 0..list::len(subclasses) {
        let position = slots::index_value(index);
        let item = list::getitem(rt, subclasses, position)?;
        if Gc::<Type>::downcast(item) == Some(subclass) {
            return list::delitem(rt, subclasses, position);
        }
    }
    Ok(())
}

/// A type's namespace dict.
pub(crate) fn namespace(ty: Gc<Type>) -> Gc<Dict> {
    Gc::<Dict>::downcast(ty.dict.get()).expect("a ready type has a namespace dict")
}

/// A type's `__bases__` tuple.
pub(crate) fn bases_tuple(ty: Gc<Type>) -> Gc<Tuple> {
    Gc::<Tuple>::downcast(ty.bases.get()).expect("a ready type has a bases tuple")
}

/// Number of keyword arguments in a vectorcall `kwnames`.
pub(crate) fn keyword_count(kwnames: Value) -> usize {
    Gc::<Tuple>::downcast(kwnames).map_or(0, tuple::len)
}

/// `tuple(value)`: the value itself when it is an exact tuple.
pub fn sequence_tuple(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if value.is_tuple() {
        return Ok(value);
    }
    let class = rt.ty(BuiltinType::Tuple);
    call_type(rt, class, &[value], Value::NONE)
}

/// `list(value)`.
pub(crate) fn sequence_list(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let class = rt.ty(BuiltinType::List);
    call_type(rt, class, &[value], Value::NONE)
}

/// `obj.<name>(*args)` for a method name that is not an interned [`Name`].
pub(crate) fn call_named(
    rt: &mut Rt,
    obj: Value,
    name: &'static str,
    args: &[Value],
) -> PyResult<Value> {
    let key = intern::intern_static(rt, name)?;
    let method = attribute::getattr(rt, obj, key)?;
    call(rt, method, args, Value::NONE)
}

/// A `str` value for `format_args!`; `?` for anything else.
pub(crate) struct Text(pub(crate) Value);

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match Gc::<Str>::downcast(self.0) {
            Some(text) => fmt::Display::fmt(&*text, f),
            None => f.write_str("?"),
        }
    }
}

/// `repr(value)` as a `str` value, for messages that use `%R`.
pub(crate) fn repr_text(rt: &mut Rt, value: Value) -> PyResult<Text> {
    repr::repr(rt, value).map(Text)
}

/// Checks an attribute name and returns it with its hash cached, ready for [`mro::lookup`].
pub(crate) fn attribute_key(rt: &mut Rt, name: Value) -> PyResult<Gc<Str>> {
    let Some(text) = Gc::<Str>::downcast(name) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "attribute name must be string, not '{}'",
                rt.type_name(name)
            ),
        ));
    };
    let _ = string::hash(rt, text);
    Ok(text)
}

/// True when instances of `ty` cannot be created (CPython's `tp_new == NULL`):
/// - `ty` has [`TypeFlags::DISALLOW_INSTANTIATION`] (set on static types only, never
///   inherited), or `ty` is a class that did not define `__new__` and its nearest static
///   base has that flag (the subclass inherits the missing `tp_new`);
/// - or `ty` is a static type deriving from `object` without a `__new__` of its own, or a
///   class whose nearest static base is one.
pub fn instantiation_disallowed(rt: &Rt, ty: Gc<Type>) -> bool {
    if ty.has_flags(TypeFlags::DISALLOW_INSTANTIATION) {
        return true;
    }
    let static_base = mro::base_chain(ty).find(|class| !class.has_flags(TypeFlags::HEAP_TYPE));
    if let Some(base) = static_base
        && base.has_flags(TypeFlags::DISALLOW_INSTANTIATION)
        && ty.slot(Slot::New) == base.slot(Slot::New)
    {
        return true;
    }
    let object = rt.ty(BuiltinType::Object);
    if ty.slot(Slot::New) != object.slot(Slot::New) {
        return false;
    }
    static_base.is_some_and(|class| class != object)
}

/// `TypeError: cannot create 'X' instances`.
pub(crate) fn cannot_create(rt: &mut Rt, ty: Gc<Type>) -> Raised {
    rt.raise(
        Exc::TypeError,
        format_args!("cannot create '{}' instances", ty.display_name()),
    )
}

/// True when calling the class `ty` runs the default `type.__call__` (its metaclass does not
/// override `__call__`), so callers may go straight to [`call_type`].
pub fn uses_default_type_call(rt: &Rt, ty: Gc<Type>) -> bool {
    ty.ty().slot(Slot::Call) == rt.ty(BuiltinType::Type).slot(Slot::Call)
}

/// `type.__call__(ty, *args, **kwargs)`: `type(x)`, or `__new__` and then `__init__`.
///
/// `__init__` runs only when `__new__` returned an instance of `ty` (or a subclass), and
/// it must return `None`. It is skipped when it is `object.__init__` and `__new__` is not
/// `object.__new__`, where `object.__init__` accepts any arguments and does nothing.
pub fn call_type(rt: &mut Rt, ty: Gc<Type>, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let keywords = keyword_count(kwnames);
    let positional = args.len() - keywords;
    if ty == rt.ty(BuiltinType::Type) {
        if positional == 1 {
            if keywords != 0 {
                return Err(rt.raise(Exc::TypeError, "type() takes no keyword arguments"));
            }
            return Ok(rt.type_of(args[0]).value(rt));
        }
        if positional != 3 {
            return Err(rt.raise(Exc::TypeError, "type() takes 1 or 3 arguments"));
        }
    }
    let Some(new) = ty
        .slot(Slot::New)
        .filter(|_| !instantiation_disallowed(rt, ty))
    else {
        return Err(cannot_create(rt, ty));
    };
    let obj = call_new(rt, ty, new, args, kwnames)?;
    let obj_type = rt.type_of(obj);
    if !mro::is_subtype(obj_type, ty) {
        return Ok(obj);
    }
    let Some(init) = obj_type.slot(Slot::Init) else {
        return Ok(obj);
    };
    let object = rt.ty(BuiltinType::Object);
    if Some(init) == object.slot(Slot::Init) && obj_type.slot(Slot::New) != object.slot(Slot::New) {
        return Ok(obj);
    }
    if exceptions::init_is_redundant(obj, init, new, args, kwnames) {
        return Ok(obj);
    }
    let result = call_method_value(rt, init, obj, args, kwnames)?;
    check_init_result(rt, result)?;
    Ok(obj)
}

/// The post-step of a class call (objects-api §16.3): `__init__` must return `None`.
pub fn check_init_result(rt: &mut Rt, result: Value) -> PyResult<()> {
    if result.is_none() {
        return Ok(());
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "__init__() should return None, not '{}'",
            rt.type_name(result)
        ),
    ))
}

/// How calling a class can run without a nested interpreter (objects-api §16.3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClassCallPlan {
    /// Allocate with [`allocate_instance`], then run the Python function `init` with
    /// `(instance, *args, **kwargs)` and check its result with [`check_init_result`].
    PythonInit {
        /// Guard: the class's version.
        class_version: u32,
        /// Guard: the metatype's version.
        metatype_version: u32,
        /// The class's `__init__`, an exact Python function.
        init: Value,
    },
    /// Allocate with [`allocate_instance`]; no `__init__` runs (`object.__init__`).
    AllocateOnly {
        /// Guard: the class's version.
        class_version: u32,
        /// Guard: the metatype's version.
        metatype_version: u32,
    },
    /// Call [`call_type`].
    Generic,
}

/// The [`ClassCallPlan`] of calling the class `ty`. Runs no Python, allocates nothing.
pub fn class_call_plan(rt: &Rt, ty: Gc<Type>) -> ClassCallPlan {
    let class_version = ty.version.get();
    let metatype_version = ty.ty().version.get();
    let object = rt.ty(BuiltinType::Object);
    let applicable = class_version != 0
        && metatype_version != 0
        && uses_default_type_call(rt, ty)
        && !ty.has_flags(TypeFlags::ABSTRACT)
        && !instantiation_disallowed(rt, ty)
        && ty.slot(Slot::New).is_some()
        && ty.slot(Slot::New) == object.slot(Slot::New);
    if !applicable {
        return ClassCallPlan::Generic;
    }
    match ty.slot(Slot::Init) {
        Some(init) if init.is_func() => ClassCallPlan::PythonInit {
            class_version,
            metatype_version,
            init,
        },
        init if init == object.slot(Slot::Init) => ClassCallPlan::AllocateOnly {
            class_version,
            metatype_version,
        },
        _ => ClassCallPlan::Generic,
    }
}

/// The pre-step of a class call (objects-api §16.3): `object.__new__(ty, *args, **kwargs)`,
/// with its rules for excess arguments, returning the new instance. Runs no Python code.
pub fn allocate_instance(
    rt: &mut Rt,
    ty: Gc<Type>,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let class = ty.value(rt);
    object::object_new(rt, class, args, kwnames)
}

/// Calls the `__new__` class attribute `new` of `ty` as `type.__getattribute__` would bind
/// it (a staticmethod unwraps, a builtin `__new__` is called as is), with `ty` first.
pub(crate) fn call_new(
    rt: &mut Rt,
    ty: Gc<Type>,
    new: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let class = ty.value(rt);
    let callable = if slots::is_descriptor(rt, new) {
        slots::descr_get(rt, new, None, class)?
    } else {
        new
    };
    call_with_self(rt, callable, class, args, kwnames)
}

/// Looks up an attribute on a type.
///
/// `type.__getattribute__(ty, name)`: a data descriptor of the metaclass, then the class's
/// own MRO (binding descriptors with no instance), then any other attribute of the
/// metaclass. `Ok(None)` for a miss; no exception is built.
pub fn type_getattr(rt: &mut Rt, ty: Gc<Type>, name: Value) -> PyResult<Option<Value>> {
    let key = attribute_key(rt, name)?;
    let metatype = ty.ty();
    let meta_attribute = mro::lookup_cached(rt, metatype, key);
    if let Some(meta) = meta_attribute
        && slots::is_descriptor(rt, meta)
        && slots::is_data_descriptor(rt, meta)
    {
        let (class, owner) = (ty.value(rt), metatype.value(rt));
        return slots::descr_get(rt, meta, Some(class), owner).map(Some);
    }
    if let Some(attribute) = mro::lookup_cached(rt, ty, key) {
        if slots::is_descriptor(rt, attribute) {
            let class = ty.value(rt);
            return slots::descr_get(rt, attribute, None, class).map(Some);
        }
        return Ok(Some(attribute));
    }
    match meta_attribute {
        Some(meta) if slots::is_descriptor(rt, meta) => {
            let (class, owner) = (ty.value(rt), metatype.value(rt));
            slots::descr_get(rt, meta, Some(class), owner).map(Some)
        }
        found => Ok(found),
    }
}

/// Sets or deletes an attribute on a type.
///
/// `type.__setattr__(ty, name, value)` / `type.__delattr__(ty, name)` (`value` `None`):
/// rejected on immutable types; a data descriptor of the metaclass handles it; otherwise the
/// namespace changes, and the type and its subclasses get new versions and refreshed slots.
pub fn type_setattr(rt: &mut Rt, ty: Gc<Type>, name: Value, value: Option<Value>) -> PyResult<()> {
    if ty.has_flags(TypeFlags::IMMUTABLE) {
        let shown = repr_text(rt, name)?;
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "cannot set {shown} attribute of immutable type '{}'",
                ty.display_name()
            ),
        ));
    }
    let key = attribute_key(rt, name)?;
    let interned = intern::intern(rt, key)?;
    let key = Gc::<Str>::downcast(interned).expect("intern returns a str");
    let metatype = ty.ty();
    if let Some(meta) = mro::lookup_cached(rt, metatype, key)
        && slots::is_data_descriptor(rt, meta)
    {
        let class = ty.value(rt);
        return slots::descr_set(rt, meta, class, value);
    }
    let ns = namespace(ty);
    if let Some(value) = value {
        dict::setitem(rt, ns, interned, value)?;
    } else {
        if dict::lookup(rt, ns, interned)?.is_none() {
            return Err(rt.raise(
                Exc::AttributeError,
                format_args!(
                    "type object '{}' has no attribute '{}'",
                    ty.display_name(),
                    Text(interned)
                ),
            ));
        }
        dict::delitem(rt, ns, interned)?;
    }
    let change = slots::slot_named(rt, interned).map_or(Change::Attribute, Change::Slot);
    slots::type_modified(rt, ty, change)
}

/// Re-raises the pending exception after adding the note `note` builds to it
/// (`BaseException.add_note`), as CPython's `_PyErr_FormatNote` does: the exception is taken
/// first, so `note` may run Python code. A failure to add the note replaces the exception.
pub(crate) fn add_note(rt: &mut Rt, note: impl FnOnce(&mut Rt) -> PyResult<String>) -> Raised {
    let exc = rt.take_exception();
    let added = note(rt)
        .and_then(|note| string::from_str(rt, &note))
        .and_then(|text| call_named(rt, exc, "add_note", &[text]));
    match added {
        Ok(_) => rt.raise_value(exc),
        Err(raised) => raised,
    }
}

/// Raises `UnicodeEncodeError` for a lone surrogate at `position` of `text`, as encoding a
/// type name to UTF-8 does.
pub(crate) fn surrogate_error(rt: &mut Rt, text: Value, position: usize) -> Raised {
    let encoding = match string::from_str(rt, "utf-8") {
        Ok(value) => value,
        Err(raised) => return raised,
    };
    let reason = match string::from_str(rt, "surrogates not allowed") {
        Ok(value) => value,
        Err(raised) => return raised,
    };
    let start = Value::int(position as i64).unwrap_or(Value::NONE);
    let end = Value::int(position as i64 + 1).unwrap_or(Value::NONE);
    match tuple::from_slice(rt, &[encoding, text, start, end, reason]) {
        Ok(args) => rt.raise(Exc::UnicodeEncodeError, ErrArg::Args(args)),
        Err(raised) => raised,
    }
}
