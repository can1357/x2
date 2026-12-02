//! Method resolution order and instance-layout rules.
//!
//! - [`is_subtype`] and [`lookup`] walk a type's `__mro__` without running Python code.
//! - [`linearize`] is CPython's C3 merge (`mro_implementation`), [`resolve`] the full
//!   `mro_internal` step that also honours a metaclass-defined `mro()` and validates its
//!   result.
//! - The layout rules decide which classes can be combined by multiple inheritance
//!   ([`solid_base`], [`best_base`]), which metaclass a class gets ([`calculate_metaclass`]),
//!   and when an object may change its `__class__` or a class its `__bases__`
//!   ([`check_compatible`]).
//!
//! **Layouts.** A type's [`InstanceLayout`](crate::InstanceLayout) is its base's layout plus
//! the fields it adds: its `__slots__` members (in sorted order) and then, if it adds one,
//! the `__dict__` field. Field indices of a base therefore stay valid in every subclass that
//! extends it. As in CPython 3.12+, a `__dict__` does not change the "shape" of a type (CPython
//! keeps it in the pre-header), so a class that only adds a `__dict__` is not a solid base;
//! `__slots__` members, a different family or a different fixed size are.

use core::cell::{Cell, RefCell};
use core::hint::cold_path;
use core::ptr;

use abi::{GcFlags, ObjKind, Value};
use gc::{CollectionKind, Roots};

use crate::call::call_method_value;
use crate::descr;
use crate::dict::{self, Dict};
use crate::error::{Exc, PyResult};
use crate::instance::Instance;
use crate::layout::{Gc, object_of};
use crate::names::{Name, Slot};
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{InstanceLayout, MethodDef, MethodKind, Type, TypeFlags};
use crate::{cobject, container, typeops};

/// The types in `ty`'s `__base__` chain, starting with `ty`.
pub fn base_chain(ty: Gc<Type>) -> impl Iterator<Item = Gc<Type>> {
    core::iter::successors(Some(ty), |t| t.base.get())
}

/// The types of `ty`'s `__mro__` (its base chain while the MRO is not computed yet).
/// Never runs Python code; holds the tuple, not a borrow, so it stays valid across calls.
pub fn mro_types(ty: Gc<Type>) -> MroTypes {
    match Gc::<Tuple>::downcast(ty.mro.get()) {
        Some(mro) => MroTypes::Tuple { mro, next: 0 },
        None => MroTypes::Chain(Some(ty)),
    }
}

/// Iterator returned by [`mro_types`].
pub enum MroTypes {
    /// Walking a computed `__mro__`.
    Tuple {
        /// The MRO tuple.
        mro: Gc<Tuple>,
        /// Index of the next entry.
        next: usize,
    },
    /// Walking the `__base__` chain of a type whose MRO is not set yet.
    Chain(Option<Gc<Type>>),
}

impl Iterator for MroTypes {
    type Item = Gc<Type>;

    fn next(&mut self) -> Option<Gc<Type>> {
        match self {
            Self::Tuple { mro, next } => {
                while *next < tuple::len(*mro) {
                    let item = tuple::item(*mro, *next);
                    *next += 1;
                    if let Some(ty) = Gc::<Type>::downcast(item) {
                        return Some(ty);
                    }
                }
                None
            }
            Self::Chain(current) => {
                let ty = (*current)?;
                *current = ty.base.get();
                Some(ty)
            }
        }
    }
}

/// `issubclass(sub, sup)` for two types, by `sub`'s MRO (`PyType_IsSubtype`). Never runs
/// Python code.
#[inline]
pub fn is_subtype(sub: Gc<Type>, sup: Gc<Type>) -> bool {
    if sub == sup {
        return true;
    }
    match Gc::<Tuple>::downcast(sub.mro.get()) {
        Some(mro) => (0..tuple::len(mro))
            .any(|index| object_of(tuple::item(mro, index)) == Some(sup.header_ptr())),
        None => base_chain(sub).any(|base| base == sup),
    }
}

/// The class attribute `name` as an MRO lookup finds it (`_PyType_Lookup`), without running
/// Python code and without binding descriptors.
///
/// `name` must have its hash cached (every interned string has; hash other names with
/// `string::hash` first), because the namespace probe cannot compute one.
pub fn lookup(ty: Gc<Type>, name: Gc<Str>) -> Option<Value> {
    mro_types(ty).find_map(|class| own_attribute(class, name))
}

/// Number of entries of the method cache (a power of two).
const METHOD_CACHE_ENTRIES: usize = 4096;

/// Capacity the list of young cached names keeps after a collection reported it.
const FRESH_KEPT: usize = 64;

/// One method-cache entry: the name, the type version (0 for an empty entry) and the result
/// (`MISSING` for "not found"). All zero bits are an empty entry (zero bits are an immediate
/// `Value`), so the table starts as untouched zeroed memory.
struct MethodCacheEntry {
    name: Cell<Value>,
    version: Cell<u32>,
    result: Cell<Value>,
}

/// The global method cache (objects-api §15.5): `(type version, name)` to the MRO lookup's
/// result, outside the heap.
///
/// The names are roots (an entry compares its name by identity, so the string must not die
/// and leave its address to another). The results are not traced: an entry is read only
/// while its type has the entry's version, and then the type is alive and its MRO
/// namespaces, unchanged since the lookup (every change bumps the version), hold the result.
/// A dead type's version is never seen again, so a cached result never keeps its class alive
/// (a method whose `__class__` cell or a `__slots__` member whose `__objclass__` is the class).
///
/// A minor collection can only free names stored since the previous collection (older ones
/// are old), so the cache lists the young names it stores (`fresh`) and a minor reports just
/// those; `None` when more were stored than the cache has entries, and then the next report
/// scans every entry, as a major's does.
pub struct MethodCache {
    entries: Box<[MethodCacheEntry]>,
    fresh: RefCell<Option<Vec<Value>>>,
}

impl MethodCache {
    /// An empty cache. Its table is zeroed memory, untouched until entries are stored.
    pub fn new() -> Self {
        // SAFETY: an all-zero entry is a valid empty one (`MethodCacheEntry`).
        let entries = unsafe {
            Box::<[MethodCacheEntry]>::new_zeroed_slice(METHOD_CACHE_ENTRIES).assume_init()
        };
        Self {
            entries,
            fresh: RefCell::new(Some(Vec::new())),
        }
    }

    /// Reports the cached names, the cache's only strong references: in a minor collection
    /// those stored since the previous report, otherwise all.
    pub fn report(&self, roots: &mut Roots<'_>) {
        let mut fresh = self.fresh.borrow_mut();
        match (fresh.as_deref(), roots.kind()) {
            (Some(names), CollectionKind::Minor) => roots.values(names),
            _ => {
                for entry in &self.entries {
                    roots.value(entry.name.get());
                }
            }
        }
        if !roots.is_verify() {
            match fresh.as_mut() {
                Some(names) => {
                    names.clear();
                    // Start-up stores thousands of young names once; later collections
                    // see a few.
                    names.shrink_to(FRESH_KEPT);
                }
                None => *fresh = Some(Vec::new()),
            }
        }
    }

    /// Notes that the name `stored` replaced `previous` in an entry: a young name joins the
    /// names the next minor collection reports.
    fn note_stored(&self, stored: Value, previous: Value) {
        let Some(header) = object_of(stored) else {
            return;
        };
        // SAFETY: a stored name is a live heap object, whose header is initialised.
        if stored == previous || unsafe { header.as_ref() }.flags().contains(GcFlags::OLD) {
            return;
        }
        let mut fresh = self.fresh.borrow_mut();
        if let Some(names) = fresh.as_mut() {
            if names.len() < METHOD_CACHE_ENTRIES {
                names.push(stored);
            } else {
                cold_path();
                *fresh = None;
            }
        }
    }
}

impl Default for MethodCache {
    fn default() -> Self {
        Self::new()
    }
}

/// [`lookup`] through the global method cache, keyed by `(type version, name)`; the result,
/// including a miss, is remembered until the type's version changes (§15.5).
///
/// Same result as `lookup`; never runs Python or allocates.
pub fn lookup_cached(rt: &Rt, ty: Gc<Type>, name: Gc<Str>) -> Option<Value> {
    let version = ty.version.get();
    if version == 0 {
        cold_path();
        return lookup(ty, name);
    }
    let hash = version.wrapping_mul(0x9E37_79B1) ^ ((name.as_ptr().addr() >> 4) as u32);
    let cache = &rt.shared().method_cache;
    let entry = &cache.entries[hash as usize & (METHOD_CACHE_ENTRIES - 1)];
    if entry.version.get() == version && object_of(entry.name.get()) == Some(name.header_ptr()) {
        let result = entry.result.get();
        return (!result.is_missing()).then_some(result);
    }
    let found = lookup(ty, name);
    let stored = name.value(rt);
    let previous = entry.name.replace(stored);
    cache.note_stored(stored, previous);
    entry.version.set(version);
    entry.result.set(found.unwrap_or(Value::MISSING));
    found
}

/// The entry `name` of `ty`'s own namespace.
pub fn own_attribute(ty: Gc<Type>, name: Gc<Str>) -> Option<Value> {
    Gc::<Dict>::downcast(ty.dict.get()).and_then(|namespace| dict::get_str(namespace, name))
}

/// [`lookup`] for an interned identifier.
pub fn lookup_name(rt: &Rt, ty: Gc<Type>, name: Name) -> Option<Value> {
    let text = Gc::<Str>::downcast(rt.name(name))?;
    lookup(ty, text)
}

/// [`lookup_cached`] for an interned identifier: how a special method without a slot of its
/// own (`__round__`, `__format__`, …) is found, as the slot table would have found it.
pub fn lookup_name_cached(rt: &Rt, ty: Gc<Type>, name: Name) -> Option<Value> {
    let text = Gc::<Str>::downcast(rt.name(name))?;
    lookup_cached(rt, ty, text)
}

/// The types in a `__bases__` tuple.
pub(crate) fn bases_types(bases: Gc<Tuple>) -> impl Iterator<Item = Gc<Type>> {
    (0..tuple::len(bases)).filter_map(move |index| Gc::<Type>::downcast(tuple::item(bases, index)))
}

/// CPython's C3 linearisation of `ty` from its `__bases__` (`mro_implementation`): the new
/// `__mro__` as a tuple starting with `ty`.
pub fn linearize(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    let Some(bases) = Gc::<Tuple>::downcast(ty.bases.get()) else {
        let only = ty.value(rt);
        return tuple::from_slice(rt, &[only]);
    };
    let class = ty.value(rt);
    let n = tuple::len(bases);
    if n == 0 {
        return tuple::from_slice(rt, &[class]);
    }
    if n == 1 {
        return match Gc::<Type>::downcast(tuple::item(bases, 0)) {
            Some(base) => {
                let base_mro = complete_mro(rt, base)?;
                tuple::prepend(rt, class, base_mro)
            }
            None => tuple::from_slice(rt, &[class]),
        };
    }
    // Every value collected below is reachable from `ty` (on this frame) or from the MROs
    // of its bases, so the vectors hold no value only they keep alive (G1).
    let mut sequences = Vec::with_capacity(n + 1);
    for base in bases_types(bases) {
        sequences.push(complete_mro(rt, base)?);
    }
    for (index, base) in bases_types(bases).enumerate() {
        if bases_types(bases)
            .skip(index + 1)
            .any(|other| other == base)
        {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("duplicate base class {}", base.display_name()),
            ));
        }
    }
    sequences.push(bases);
    let mut result = vec![class];
    merge(rt, &sequences, &mut result)?;
    tuple::from_slice(rt, &result)
}

/// Returns a base's completed MRO or the error for an incomplete base.
fn complete_mro(rt: &mut Rt, base: Gc<Type>) -> PyResult<Gc<Tuple>> {
    Gc::<Tuple>::downcast(base.mro.get()).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format_args!("Cannot extend an incomplete type '{}'", base.display_name()),
        )
    })
}

/// C3 merge of `sequences` into `result` (CPython's `pmerge`).
fn merge(rt: &mut Rt, sequences: &[Gc<Tuple>], result: &mut Vec<Value>) -> PyResult<()> {
    let mut remain = vec![0_usize; sequences.len()];
    'again: loop {
        let mut empty = 0;
        for (i, &sequence) in sequences.iter().enumerate() {
            if remain[i] >= tuple::len(sequence) {
                empty += 1;
                continue;
            }
            let candidate = tuple::item(sequence, remain[i]);
            let in_a_tail = sequences.iter().zip(&remain).any(|(&other, &start)| {
                (start + 1..tuple::len(other)).any(|index| tuple::item(other, index) == candidate)
            });
            if in_a_tail {
                continue;
            }
            result.push(candidate);
            for (j, &other) in sequences.iter().enumerate() {
                if remain[j] < tuple::len(other) && tuple::item(other, remain[j]) == candidate {
                    remain[j] += 1;
                }
            }
            continue 'again;
        }
        if empty == sequences.len() {
            return Ok(());
        }
        let mut heads: Vec<Gc<Type>> = Vec::new();
        for (&sequence, &start) in sequences.iter().zip(&remain) {
            if start < tuple::len(sequence)
                && let Some(head) = Gc::<Type>::downcast(tuple::item(sequence, start))
                && !heads.contains(&head)
            {
                heads.push(head);
            }
        }
        // `set_mro_error` names each class by its `__name__` (`class_name`), "?" if that is
        // not a string.
        let mut names = Vec::with_capacity(heads.len());
        for head in heads {
            let key = rt.name(Name::DunderName);
            let class = head.value(rt);
            let name = crate::attribute::getattr(rt, class, key)?;
            names.push(
                Gc::<Str>::downcast(name).map_or_else(|| "?".to_owned(), |name| name.to_string()),
            );
        }
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "Cannot create a consistent method resolution order (MRO) for bases {}",
                names.join(", ")
            ),
        ));
    }
}

/// Computes and installs a type’s method resolution order.
///
/// Computes and installs `ty`'s `__mro__` (CPython's `mro_internal`): C3, or the metaclass's
/// own `mro()` when `type(ty)` is not exactly `type`, whose result must be a non-empty
/// sequence of classes with layouts compatible with `ty`'s.
///
/// Returns `false` without changing anything when a reentrant call (from a custom `mro()`)
/// already replaced the MRO.
pub fn resolve(rt: &mut Rt, ty: Gc<Type>) -> PyResult<bool> {
    let old = ty.mro.get();
    let metatype = ty.ty();
    let custom = metatype != rt.ty(BuiltinType::Type);
    let new = if custom {
        let Some(method) = lookup_name(rt, metatype, Name::MroMethod) else {
            let name = rt.name(Name::MroMethod);
            return Err(rt.raise(Exc::AttributeError, name));
        };
        let class = ty.value(rt);
        let result = call_method_value(rt, method, class, &[], Value::NONE)?;
        typeops::sequence_tuple(rt, result)?
    } else {
        linearize(rt, ty)?
    };
    let Some(new_mro) = Gc::<Tuple>::downcast(new) else {
        return Err(rt.raise(Exc::SystemError, "MRO is not a tuple"));
    };
    if tuple::len(new_mro) == 0 {
        return Err(rt.raise(Exc::TypeError, "type MRO must not be empty"));
    }
    if custom {
        check_custom_mro(rt, ty, new_mro)?;
    }
    if ty.mro.get() != old {
        return Ok(false);
    }
    ty.mro.set(rt, ty, new);
    Ok(true)
}

/// CPython's `mro_check`: every entry of a custom MRO is a class whose solid base `ty`'s
/// solid base derives from.
fn check_custom_mro(rt: &mut Rt, ty: Gc<Type>, mro: Gc<Tuple>) -> PyResult<()> {
    let solid = solid_base(ty);
    for index in 0..tuple::len(mro) {
        let item = tuple::item(mro, index);
        let Some(class) = Gc::<Type>::downcast(item) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("mro() returned a non-class ('{}')", rt.type_name(item)),
            ));
        };
        if !is_subtype(solid, solid_base(class)) {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "mro() returned base with unsuitable layout ('{}')",
                    class.display_name()
                ),
            ));
        }
    }
    Ok(())
}

/// Fields of a layout other than the `__dict__`.
const fn member_fields(layout: InstanceLayout) -> u16 {
    layout.fields - if layout.has_dict() { 1 } else { 0 }
}

/// CPython's `shape_differs`: instances of `ty` are laid out differently from those of
/// `base` beyond a `__dict__`.
fn shape_differs(ty: Gc<Type>, base: Gc<Type>) -> bool {
    let (a, b) = (ty.layout(), base.layout());
    // A C type of `sizeof(PyObject)` adds no C fields to `object` (CPython compares
    // `tp_basicsize`), so it is not a solid base of its own.
    if a.kind == Some(ObjKind::CObject)
        && b.kind == Some(ObjKind::Instance)
        && b.basic_size as usize == size_of::<Instance>()
        && a.basic_size == cobject::BARE_SIZE
        && member_fields(a) == member_fields(b)
    {
        return false;
    }
    a.kind != b.kind
        || a.basic_size != b.basic_size
        || member_fields(a) != member_fields(b)
        || !same_native_payload(ty, base)
}

/// The native `__new__` that allocates the Rust payload of `ty`'s instances, when they are
/// `ObjKind::Native` objects: the `__new__` slot of the most derived static type in its base
/// chain. A native payload type is only ever allocated by its own `__new__` (`native::alloc`
/// is generic over the payload), so two static native types with different `__new__`
/// definitions carry different payload types, and inheriting `__new__` means sharing the
/// payload.
fn native_payload(ty: Gc<Type>) -> Option<&'static MethodDef> {
    let class = base_chain(ty).find(|class| !class.has_flags(TypeFlags::HEAP_TYPE))?;
    if class.layout().kind != Some(ObjKind::Native) {
        return None;
    }
    // A type inheriting `object.__new__` names its payload by its allocator.
    match class
        .slot(Slot::New)
        .and_then(descr::native_def)
        .filter(|def| matches!(def.kind, MethodKind::New(_)))
    {
        Some(def) if !crate::typeops::is_object_new(def) => Some(def),
        _ => crate::typeops::native_allocator(class),
    }
}

/// True unless `a` and `b` are native types carrying different payload types: CPython keeps
/// distinct C structs apart by their sizes, which native payloads of equal layout cannot.
fn same_native_payload(a: Gc<Type>, b: Gc<Type>) -> bool {
    match (native_payload(a), native_payload(b)) {
        (Some(x), Some(y)) => ptr::eq(x, y),
        (None, None) => true,
        _ => a.layout().kind != Some(ObjKind::Native) && b.layout().kind != Some(ObjKind::Native),
    }
}

/// The most derived class in `ty`'s base chain that extends its base's instance layout
/// (`solid_base`); `object` for classes that only add a `__dict__`.
pub fn solid_base(ty: Gc<Type>) -> Gc<Type> {
    let mut current = ty;
    while let Some(base) = current.base.get() {
        if shape_differs(current, base) {
            return current;
        }
        current = base;
    }
    current
}

/// `__base__` for a new class with `bases` (CPython's `best_base`): the base whose solid
/// base derives from every other base's solid base. Raises for non-types, non-subclassable
/// types and incompatible layouts.
pub fn best_base(rt: &mut Rt, bases: Gc<Tuple>) -> PyResult<Gc<Type>> {
    choose_base(rt, bases, true)
}

/// [`best_base`] for types built natively (`PyType_Ready`: static types and C-API types),
/// which may derive from types Python code cannot subclass (`odict_keys` from `dict_keys`):
/// no acceptable-base check.
pub fn ready_best_base(rt: &mut Rt, bases: Gc<Tuple>) -> PyResult<Gc<Type>> {
    choose_base(rt, bases, false)
}

fn choose_base(rt: &mut Rt, bases: Gc<Tuple>, check_base_type: bool) -> PyResult<Gc<Type>> {
    let count = tuple::len(bases);
    let mut chosen: Option<(Gc<Type>, Gc<Type>)> = None;
    for index in 0..count {
        let Some(base) = Gc::<Type>::downcast(tuple::item(bases, index)) else {
            return Err(rt.raise(Exc::TypeError, "bases must be types"));
        };
        if check_base_type && !base.has_flags(TypeFlags::BASE_TYPE) {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "type '{}' is not an acceptable base type",
                    base.display_name()
                ),
            ));
        }
        if count == 1 {
            return Ok(base);
        }
        let candidate = solid_base(base);
        match chosen {
            None => chosen = Some((base, candidate)),
            Some((_, winner)) if is_subtype(winner, candidate) => {}
            Some((_, winner)) if is_subtype(candidate, winner) => chosen = Some((base, candidate)),
            Some(_) => {
                return Err(rt.raise(
                    Exc::TypeError,
                    "multiple bases have instance lay-out conflict",
                ));
            }
        }
    }
    match chosen {
        Some((base, _)) => Ok(base),
        None => Ok(rt.ty(BuiltinType::Object)),
    }
}

/// The metaclass of a class with explicit metaclass `metatype` and `bases`: the most derived
/// of `metatype` and the types of the bases (`_PyType_CalculateMetaclass`).
pub fn calculate_metaclass(
    rt: &mut Rt,
    metatype: Gc<Type>,
    bases: Gc<Tuple>,
) -> PyResult<Gc<Type>> {
    let mut winner = metatype;
    for index in 0..tuple::len(bases) {
        let candidate = rt.type_of(tuple::item(bases, index));
        if is_subtype(winner, candidate) {
            continue;
        }
        if is_subtype(candidate, winner) {
            winner = candidate;
            continue;
        }
        return Err(rt.raise(
            Exc::TypeError,
            "metaclass conflict: the metaclass of a derived class must be a (non-strict) \
             subclass of the metaclasses of all its bases",
        ));
    }
    Ok(winner)
}

/// True when instances of `ty` have a `__dict__`: a dict field, or a family that keeps its
/// own namespace (classes, modules, functions).
pub fn has_instance_dict(ty: Gc<Type>) -> bool {
    let layout = ty.layout();
    layout.has_dict()
        || matches!(
            layout.kind,
            Some(ObjKind::Type | ObjKind::Module | ObjKind::Function)
        )
}

/// True when instances of `ty` support weak references ([`TypeFlags::SUPPORTS_WEAKREF`]:
/// set on the builtins that do, inherited, and set on classes that add a `__weakref__`).
pub fn has_weakref(_rt: &Rt, ty: Gc<Type>) -> bool {
    ty.has_flags(TypeFlags::SUPPORTS_WEAKREF)
}

/// CPython's `__itemsize__`: nonzero for the variable-size families, which cannot take
/// `__slots__` members.
pub fn item_size(ty: Gc<Type>) -> usize {
    match ty.layout().kind {
        Some(ObjKind::BigInt) => 4,
        Some(ObjKind::Tuple) => size_of::<Value>(),
        Some(ObjKind::Bytes) => 1,
        Some(ObjKind::Type) => 40,
        _ => 0,
    }
}

/// True when CPython tracks instances of `ty` in its cycle collector (`Py_TPFLAGS_HAVE_GC`):
/// every class, and every builtin except the atomic ones below. Instances of a tracked and
/// an untracked type are freed differently (`tp_free`), so neither `__class__` nor
/// `__bases__` assignment may cross that line.
fn cycle_tracked(ty: Gc<Type>) -> bool {
    let Some(builtin) = ty.builtin.get() else {
        return true;
    };
    !matches!(
        builtin,
        BuiltinType::Object
            | BuiltinType::Int
            | BuiltinType::Bool
            | BuiltinType::Float
            | BuiltinType::Complex
            | BuiltinType::Str
            | BuiltinType::Bytes
            | BuiltinType::ByteArray
            | BuiltinType::Range
            | BuiltinType::NoneType
            | BuiltinType::NotImplementedType
            | BuiltinType::Ellipsis
            | BuiltinType::UndefinedType
            | BuiltinType::Code
            | BuiltinType::RangeIterator
            | BuiltinType::LongRangeIterator
    )
}

/// True when objects of `a` and `b` are freed the same way (CPython's `tp_free` equality).
fn same_deallocator(a: Gc<Type>, b: Gc<Type>) -> bool {
    cycle_tracked(a) == cycle_tracked(b)
}

/// CPython's `compatible_with_tp_base`: `ty` lays out instances exactly like its base.
fn same_layout_as_base(rt: &Rt, ty: Gc<Type>) -> Option<Gc<Type>> {
    let base = ty.base.get()?;
    let same = ty.layout() == base.layout()
        && has_weakref(rt, ty) == has_weakref(rt, base)
        && (ty.has_flags(TypeFlags::HEAP_TYPE) || ty.layout().kind == base.layout().kind)
        && same_native_payload(ty, base);
    same.then_some(base)
}

/// Checks layout compatibility for type or base assignment.
///
/// Checks that an object of type `old` may become one of type `new` (`attr` is
/// `"__class__"`) or that a class whose base was `old` may get base `new` (`"__bases__"`):
/// CPython's `compatible_for_assignment`, plus exact layout equality, which `__class__`
/// assignment needs to keep the fields addressable.
pub fn check_compatible(rt: &mut Rt, old: Gc<Type>, new: Gc<Type>, attr: &str) -> PyResult<()> {
    if !same_deallocator(old, new) {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{attr} assignment: '{}' deallocator differs from '{}'",
                new.display_name(),
                old.display_name()
            ),
        ));
    }
    let mut new_base = new;
    while let Some(base) = same_layout_as_base(rt, new_base) {
        new_base = base;
    }
    let mut old_base = old;
    while let Some(base) = same_layout_as_base(rt, old_base) {
        old_base = base;
    }
    // Hidden private-name fields are no slots: two classes that each added some must not
    // trade instances, or one class's private names would read the other's fields.
    let compatible = (new_base == old_base
        || (new_base.base.get() == old_base.base.get()
            && new_base.js_private_fields.get() == 0
            && old_base.js_private_fields.get() == 0
            && same_slots_added(rt, new_base, old_base)?))
        && old.layout() == new.layout()
        && has_weakref(rt, old) == has_weakref(rt, new)
        && same_native_payload(old, new);
    if compatible {
        return Ok(());
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "{attr} assignment: '{}' object layout differs from '{}'",
            new.display_name(),
            old.display_name()
        ),
    ))
}

/// CPython's `same_slots_added`: two heap classes with the same base that add the same
/// `__slots__` members (by name, in field order) and the same `__dict__`/`__weakref__`.
fn same_slots_added(rt: &mut Rt, a: Gc<Type>, b: Gc<Type>) -> PyResult<bool> {
    if !a.has_flags(TypeFlags::HEAP_TYPE)
        || !b.has_flags(TypeFlags::HEAP_TYPE)
        || a.layout() != b.layout()
        || has_weakref(rt, a) != has_weakref(rt, b)
    {
        return Ok(false);
    }
    let members_a = own_members(rt, a)?;
    let members_b = own_members(rt, b)?;
    // The names are keys of the two namespaces, which nothing mutates while they are
    // compared, and comparing allocates nothing (G1).
    Ok(members_a.len() == members_b.len()
        && members_a
            .iter()
            .zip(&members_b)
            .all(|(&(index_a, name_a), &(index_b, name_b))| {
                index_a == index_b
                    && match (Gc::<Str>::downcast(name_a), Gc::<Str>::downcast(name_b)) {
                        (Some(x), Some(y)) => string::eq(x, y),
                        _ => false,
                    }
            }))
}

/// The `__slots__` members `ty` itself declares: (field index, name), by field index.
fn own_members(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Vec<(u16, Value)>> {
    let mut members = Vec::new();
    let Some(namespace) = Gc::<Dict>::downcast(ty.dict.get()) else {
        return Ok(members);
    };
    let iterator = dict::iter(rt, namespace)?;
    while let Some(key) = container::next(rt, iterator)? {
        let Some(entry) = dict::lookup(rt, namespace, key)? else {
            continue;
        };
        if let Some((owner, index)) = descr::member_field(entry)
            && owner == ty
        {
            members.push((index, key));
        }
    }
    members.sort_unstable_by_key(|&(index, _)| index);
    Ok(members)
}
