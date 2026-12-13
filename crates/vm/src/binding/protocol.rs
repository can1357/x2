//! Protocol calls and module cells (ADR 0218).
//!
//! How a native that stands for Python code reads `self.attr`, calls `self.method(...)` and
//! reads a module global so that everything a Python caller can replace stays replaceable.
//!
//! # Attributes and methods
//!
//! [`getattr`], [`setattr`] and [`method`] take the attribute protocol, so a subclass's
//! override, a method replaced on the class or assigned on the instance, a property or a
//! `__getattr__` runs exactly as for the Python source. They skip its cost through a
//! per-interpreter cache that shares the design of the Node classes' property cache
//! (`js_runtime::node::ic`): two-way sets indexed by the name and the receiver type's
//! version. An entry holds the plan the interpreter's own attribute sites use
//! ([`attrs::LoadPlan`], [`attrs::StorePlan`]: an inline value, a dict entry, a class
//! value, a method with its instance-dict check, a property, a native getter, a data
//! descriptor), and each hit runs that plan's checks. Versions are never reused and every
//! change that would alter a plan assigns a new one, so the class-level values an entry
//! holds are pinned by its version and need no tracing; names are traced. In front of the
//! table, each [`Name`] keeps the last load and store plan it ran (a one-entry cache per
//! name and interpreter: a native's site reading one class's attribute hits it without
//! hashing). A dict-entry plan also answers for another instance of the class whose
//! `__dict__` holds the name at the same entry (instances filled in the same order), so
//! fresh objects need no new probe.
//!
//! [`method`] answers with a [`Found`]: when the lookup finds a method descriptor on the
//! receiver's class that no instance attribute shadows, [`Found::is`] tells whether it is
//! the port's own definition, and the port then calls its Rust body directly; anything else
//! (an override, a replacement, a bound callable stored on the instance) is called through
//! [`Found::call`].
//!
//! ```ignore
//! static HANDLE: Name = Name::new("handle");
//! let found = protocol::method(rt, this, &HANDLE)?;
//! if found.is(Self::PY_HANDLE) { Self::handle(this, rt)?; } else { found.call(rt, &[], Value::NONE)?; }
//! ```
//!
//! # Module globals
//!
//! A [`Global`] is `module.name` read at call time, as the source reads a global of its own
//! or an attribute of an imported module. The module is imported on first use; the value is
//! read through a cell on the module dict: the index of the name's entry, valid while that
//! entry's key is still the name itself (`dict::identical_entry`, which any dict layout
//! answers, a module dict holding a lazy import included). Assigning the attribute
//! (`mock.patch`, `http.client._MAXLINE = 100`) replaces the entry's value in place and the
//! next read sees it; deleting the key or rebuilding the dict moves the name, and the cell
//! looks it up again. A lazy import's placeholder and a name the dict lacks go to the
//! module's attribute protocol (which reifies the import; its `__getattr__`, else
//! `AttributeError`).
//!
//! A port's own globals are read through the module the reading code belongs to, as a Python
//! function reads its `__globals__`: [`Global::get_for`] takes the owner (the method's `self`
//! or `cls`, or the module a module-level native receives) and finds the module of the
//! global's name it belongs to ([`defining_module_named`]): the module itself, or the module
//! of that name recorded on the nearest class of the owner's MRO that `OpenClass::create`
//! built for a port's module. Two module objects of one name (`importlib.reload` excepted,
//! `test.support.import_helper.import_fresh_module` next to the cached module) thus each see
//! their own globals, and a port class deriving from another port module's class reads, in
//! the base's natives, the base module's globals.

use core::cell::Cell;

use abi::Value;
use objects::attrs::{self, LoadPlan, StorePlan};
use objects::dict::{self, Dict};
use objects::native::{self, NativeObject};
use objects::string::{self, Str};
use objects::{Gc, MethodDef, PyResult, Rt, Type, TypeFlags, attribute, descr, instance, intern, mro, slots};

use super::PyOpenClass;
use crate::module::{self, Module};
use crate::registry::{StateKey, TypeKey};
use crate::state::VmThread;

/// The `VmThread` around `rt`, read-only.
const fn vm_ref(rt: &Rt) -> &VmThread {
    // SAFETY: every runtime handed to a native is the `rt` of a live `VmThread`.
    unsafe { VmThread::from_rt_ref(rt) }
}

/// The `VmThread` around `rt`.
const fn vm_mut(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: as in `vm_ref`; the caller uses the result in place of `rt`.
    unsafe { VmThread::from_rt(rt) }
}

/// An attribute name a native reads on many receivers, interned once per interpreter.
///
/// Each `Name` static is also its sites' first-level cache: per interpreter, the plan of the
/// last receiver type it was loaded from and of the last one it was stored to ([`NameCell`]),
/// in front of the shared table. A site reading one attribute of one class's instances hits
/// it without hashing.
///
/// ```ignore
/// static RFILE: Name = Name::new("rfile");
/// let rfile = protocol::getattr(rt, this, &RFILE)?;
/// ```
#[derive(Debug)]
pub struct Name {
    state: StateKey,
    text: &'static str,
}

/// A [`Name`]'s per-interpreter record: the interned string and the last load and store
/// plans ([`Entry`], whose key is this name; an empty one has version 0).
struct NameCell {
    key: Value,
    load: Cell<Entry>,
    store: Cell<Entry>,
}

// SAFETY: the name is the only strong edge; the values plans hold are pinned by their type's
// version, as in the shared table.
unsafe impl NativeObject for NameCell {
    /// After [`clear_caches_for_image`] resets `load` and `store` to `Entry::EMPTY`, the cell
    /// holds only its interned key `Value` and zero cache fields.
    const IMAGE: native::NativeImage = native::NativeImage::Plain;
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.key);
    }
}

static NAME_TYPE: TypeKey = TypeKey::new("binding.NameCell");

/// The [`NameCell`] in `held`.
#[inline(always)]
fn name_cell(held: &Value) -> &NameCell {
    // SAFETY: only `Name::make` stores under a name's key, and it stores a `NameCell`.
    unsafe { native::get_unchecked::<NameCell>(held) }
}

impl Name {
    /// The name `text`.
    pub const fn new(text: &'static str) -> Self {
        Self { state: StateKey::new(text), text }
    }

    /// The spelling.
    pub const fn text(&self) -> &'static str {
        self.text
    }

    /// This interpreter's interned string, with its hash computed.
    ///
    /// # Errors
    /// Allocation failures the first time.
    #[inline]
    pub fn get(&'static self, rt: &mut Rt) -> PyResult<Value> {
        let held = self.held(rt)?;
        Ok(name_cell(&held).key)
    }

    /// This interpreter's [`NameCell`] object.
    #[inline(always)]
    fn held(&'static self, rt: &mut Rt) -> PyResult<Value> {
        let held = vm_ref(rt).state(&self.state);
        if held.is_unbound() { self.make(rt) } else { Ok(held) }
    }

    #[cold]
    fn make(&'static self, rt: &mut Rt) -> PyResult<Value> {
        let key = intern::intern_static(rt, self.text)?;
        if let Some(text) = Gc::<Str>::exact(key) {
            string::hash(rt, text);
        }
        abi::rooted(rt, 1, |rt, held| {
            held.set(0, key);
            let ty = record_type(rt, &NAME_TYPE, "NameCell")?;
            let empty = Entry { key: held[0], ..Entry::EMPTY };
            let record = NameCell { key: held[0], load: Cell::new(empty), store: Cell::new(empty) };
            let record = native::alloc(rt, ty, record)?;
            vm_mut(rt).set_state(&self.state, record);
            Ok(record)
        })
    }
}

// ── the cache ───────────────────────────────────────────────────────────────────────────

/// The table holds `2^SET_BITS` sets of two entries.
const SET_BITS: u32 = 10;
const ENTRIES: usize = 2 << SET_BITS;

/// What an entry describes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Plan {
    Load(LoadPlan),
    Store(StorePlan),
}

#[derive(Clone, Copy)]
struct Entry {
    /// The name; `UNBOUND` in an empty entry.
    key: Value,
    /// The receiver type's version.
    version: u32,
    plan: Plan,
}

impl Entry {
    const EMPTY: Self = Self { key: Value::UNBOUND, version: 0, plan: Plan::Load(LoadPlan::Generic) };
}

/// The per-interpreter table.
struct Table {
    entries: Box<[Cell<Entry>]>,
}

// SAFETY: the names are the only strong edges and are reported; the values plans hold are
// pinned by their type's version (see the module docs). Storing a name runs the barrier.
unsafe impl NativeObject for Table {
    fn trace(&self, tracer: &mut gc::Tracer) {
        for entry in &self.entries {
            let key = entry.get().key;
            if !key.is_unbound() {
                tracer.value(key);
            }
        }
    }
}

static TABLE: StateKey = StateKey::new("binding.propertyCache");
static TABLE_TYPE: TypeKey = TypeKey::new("binding.PropertyCache");

/// A native type without members for the binding's per-interpreter records.
fn record_type(rt: &mut Rt, key: &'static TypeKey, name: &'static str) -> PyResult<Gc<Type>> {
    if let Some(ty) = vm_ref(rt).registered_type(key) {
        return Ok(ty);
    }
    let spec = objects::typeops::StaticTypeSpec {
        name,
        module: "binding",
        doc: None,
        layout: native::layout(0),
        flags: TypeFlags::NONE,
        methods: &[],
    };
    let ty = objects::typeops::new_static_type(rt, &spec, &[])?;
    vm_mut(rt).register_type(key, ty);
    Ok(ty)
}

/// The table object, made on first use with `roots` held across the allocation.
#[inline]
fn table(rt: &mut Rt, roots: [Value; 3]) -> PyResult<Value> {
    let held = vm_ref(rt).state(&TABLE);
    if held.is_unbound() { make_table(rt, roots) } else { Ok(held) }
}

#[cold]
fn make_table(rt: &mut Rt, roots: [Value; 3]) -> PyResult<Value> {
    abi::rooted(rt, roots.len(), |rt, held| {
        held.copy_from_slice(0, &roots);
        let ty = record_type(rt, &TABLE_TYPE, "PropertyCache")?;
        let entries = (0..ENTRIES).map(|_| Cell::new(Entry::EMPTY)).collect();
        let table = native::alloc(rt, ty, Table { entries })?;
        vm_mut(rt).set_state(&TABLE, table);
        Ok(table)
    })
}

#[inline(always)]
fn payload(held: &Value) -> &Table {
    // SAFETY: only `make_table` stores under `TABLE`, and it stores a `Table`.
    unsafe { native::get_unchecked::<Table>(held) }
}

/// The two entries (most recent first) that may hold `key` for `version`.
#[inline(always)]
fn ways(table: &Table, key: Value, version: u32, store: bool) -> &[Cell<Entry>; 2] {
    let mixed = (key.to_bits() ^ (u64::from(version) << 32) ^ u64::from(store)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let index = (mixed >> (64 - SET_BITS)) as usize * 2;
    table.entries[index..index + 2].try_into().expect("two ways")
}

/// The plan cached for `key` on receivers of version `version`, if any.
#[inline(always)]
fn cached(ways: &[Cell<Entry>; 2], key: Value, version: u32, store: bool) -> Option<Plan> {
    ways.iter().map(Cell::get).find(|entry| {
        entry.key == key && entry.version == version && matches!(entry.plan, Plan::Store(_)) == store
    }).map(|entry| entry.plan)
}

/// Stores `entry` as the most recent way and runs the table's barrier.
fn insert(rt: &Rt, held: Value, ways: &[Cell<Entry>; 2], entry: Entry) {
    if ways[0].get().key != entry.key || ways[0].get().version != entry.version {
        ways[1].set(ways[0].get());
    }
    ways[0].set(entry);
    if let Some(object) = objects::object_of(held) {
        rt.barrier_object(object);
    }
}

/// The load plan for `obj.key`: cached, or probed and stored. `None` when the receiver's
/// type has no version (nothing can be cached).
#[inline(always)]
fn load_plan(rt: &mut Rt, obj: Value, key: Value, refresh: bool) -> PyResult<Option<LoadPlan>> {
    let version = rt.type_of(obj).version.get();
    if version == 0 {
        return Ok(None);
    }
    let held = table(rt, [obj, key, Value::NONE])?;
    let ways = ways(payload(&held), key, version, false);
    if !refresh && let Some(Plan::Load(plan)) = cached(ways, key, version, false) {
        return Ok(Some(plan));
    }
    let plan = attrs::probe_load(rt, obj, key)?;
    insert(rt, held, ways, Entry { key, version, plan: Plan::Load(plan) });
    Ok(Some(plan))
}

/// What a load plan answers for `obj`.
enum Hit {
    /// The value.
    Value(Value),
    /// A method descriptor on the class, unshadowed: `function(obj, ...)` calls it.
    Method(Value),
    /// The plan does not apply to this receiver now: probe again.
    Miss,
    /// The plan says to take the protocol.
    Generic,
}

/// The live entry `index` of `obj`'s `__dict__` when its key is `key` itself, under the type
/// version a [`LoadPlan::DictValue`] or [`StorePlan::DictValue`] recorded: the same entry on
/// another instance whose dict was filled in the same order (fresh objects of one class),
/// whose dict has another keys version. The type version proves that no class attribute
/// (a data descriptor) takes precedence, as the plan's probe found.
#[inline(always)]
fn same_entry(rt: &Rt, obj: Value, type_version: u32, index: u32, key: Value) -> Option<(Gc<Dict>, Value)> {
    if type_version == 0 || rt.type_of(obj).version.get() != type_version {
        return None;
    }
    let namespace = attrs::existing_dict(rt, obj)?;
    let value = dict::identical_entry(namespace, index, key)?;
    (!objects::runtime::is_lazy_import(value)).then_some((namespace, value))
}

/// Runs `plan`'s checks and its read for `obj`; Python runs only for a property getter or
/// descriptor the plan names.
#[inline(always)]
fn load(rt: &mut Rt, obj: Value, key: Value, plan: LoadPlan) -> PyResult<Hit> {
    let version = rt.type_of(obj).version.get();
    let matches = |expected: u32| expected != 0 && expected == version;
    Ok(match plan {
        LoadPlan::InlineValue { type_version, index } if matches(type_version) => {
            instance::inline_value(obj, index).map_or(Hit::Miss, Hit::Value)
        }
        LoadPlan::Field { type_version, field } if matches(type_version) => {
            let value = instance::field(rt, obj, field);
            if value.is_unbound() { Hit::Generic } else { Hit::Value(value) }
        }
        LoadPlan::DictValue { type_version, keys_version, index } => {
            match attrs::dict_value(rt, obj, type_version, keys_version, index) {
                Some(value) => Hit::Value(value),
                None => same_entry(rt, obj, type_version, index, key).map_or(Hit::Miss, |(_, value)| Hit::Value(value)),
            }
        }
        LoadPlan::ClassValue { type_version, value, shadow } => {
            if attrs::method_hit(rt, obj, type_version, shadow) { Hit::Value(value) } else { Hit::Miss }
        }
        LoadPlan::Method { type_version, function, shadow } => {
            if attrs::method_hit(rt, obj, type_version, shadow) { Hit::Method(function) } else { Hit::Miss }
        }
        LoadPlan::Property { type_version, getter } if matches(type_version) => {
            Hit::Value(objects::call::call(rt, getter, &[obj], Value::NONE)?)
        }
        LoadPlan::NativeGetter { type_version, descriptor } if matches(type_version) => {
            Hit::Value(descr::getset_get(rt, descriptor, obj)?)
        }
        LoadPlan::Descriptor { type_version, descriptor, descriptor_type_version }
            if matches(type_version) && rt.type_of(descriptor).version.get() == descriptor_type_version =>
        {
            let owner = rt.type_of(obj).value(rt);
            Hit::Value(slots::descr_get(rt, descriptor, Some(obj), owner)?)
        }
        LoadPlan::TypeAttribute { type_version, class_version, value } if matches(type_version) => {
            match Gc::<Type>::downcast(obj) {
                Some(class) if class.version.get() == class_version => Hit::Value(value),
                _ => Hit::Miss,
            }
        }
        LoadPlan::Generic => Hit::Generic,
        _ => Hit::Miss,
    })
}

/// The hit for `obj.name` (`held`: the name's [`NameCell`]): the name's own last plan when it
/// was made for `obj`'s type version, else the shared table's, probing again once when the
/// cached plan does not apply; the plan that answered becomes the name's.
#[inline(always)]
fn find(rt: &mut Rt, obj: Value, held: Value) -> PyResult<Hit> {
    let cell = name_cell(&held);
    let key = cell.key;
    let version = rt.type_of(obj).version.get();
    let first = cell.load.get();
    if version != 0
        && first.version == version
        && let Plan::Load(plan) = first.plan
    {
        match load(rt, obj, key, plan)? {
            Hit::Miss => {}
            hit => return Ok(hit),
        }
    }
    find_shared(rt, obj, held)
}

/// [`find`] through the shared table.
#[inline(never)]
fn find_shared(rt: &mut Rt, obj: Value, held: Value) -> PyResult<Hit> {
    let key = name_cell(&held).key;
    // A plan is the name's for the version it was planned under, read before it runs (a
    // getter may change the class).
    let remember = |version: u32, plan: LoadPlan| {
        name_cell(&held).load.set(Entry { key, version, plan: Plan::Load(plan) });
    };
    let Some(plan) = load_plan(rt, obj, key, false)? else { return Ok(Hit::Generic) };
    let version = rt.type_of(obj).version.get();
    match load(rt, obj, key, plan)? {
        Hit::Miss => match load_plan(rt, obj, key, true)? {
            Some(plan) => {
                let version = rt.type_of(obj).version.get();
                match load(rt, obj, key, plan)? {
                    Hit::Miss => Ok(Hit::Generic),
                    hit => {
                        remember(version, plan);
                        Ok(hit)
                    }
                }
            }
            None => Ok(Hit::Generic),
        },
        hit => {
            remember(version, plan);
            Ok(hit)
        }
    }
}

/// `obj.name`.
///
/// # Errors
/// What the attribute protocol raises (`AttributeError`, a getter's exception).
#[inline]
pub fn getattr(rt: &mut Rt, obj: Value, name: &'static Name) -> PyResult<Value> {
    let held = name.held(rt)?;
    match find(rt, obj, held)? {
        Hit::Value(value) => Ok(value),
        Hit::Method(function) => {
            let owner = rt.type_of(obj).value(rt);
            slots::descr_get(rt, function, Some(obj), owner)
        }
        Hit::Miss | Hit::Generic => attribute::getattr(rt, obj, name_cell(&held).key),
    }
}

/// `obj.name = value`.
///
/// # Errors
/// What the attribute protocol raises (a read-only attribute, a setter's exception).
pub fn setattr(rt: &mut Rt, obj: Value, name: &'static Name, value: Value) -> PyResult<()> {
    let held_name = name.held(rt)?;
    let cell = name_cell(&held_name);
    let key = cell.key;
    let version = rt.type_of(obj).version.get();
    let first = cell.store.get();
    if version != 0
        && first.version == version
        && let Plan::Store(plan) = first.plan
        && store(rt, obj, key, plan, value)?
    {
        return Ok(());
    }
    setattr_shared(rt, obj, held_name, value)
}

/// [`setattr`] through the shared table; the plan that stored becomes the name's.
#[inline(never)]
fn setattr_shared(rt: &mut Rt, obj: Value, held_name: Value, value: Value) -> PyResult<()> {
    let key = name_cell(&held_name).key;
    let version = rt.type_of(obj).version.get();
    if version != 0 {
        let held = table(rt, [obj, key, value])?;
        let ways = ways(payload(&held), key, version, true);
        let plan = if let Some(Plan::Store(plan)) = cached(ways, key, version, true) {
            plan
        } else {
            let plan = attrs::probe_store(rt, obj, key)?;
            // Probing can add the name to the class's shared keys: a new version.
            let version = rt.type_of(obj).version.get();
            if version != 0 {
                let ways = self::ways(payload(&held), key, version, true);
                insert(rt, held, ways, Entry { key, version, plan: Plan::Store(plan) });
            }
            plan
        };
        // The plan is the name's for the version it was planned under (a setter may change
        // the class).
        let planned = rt.type_of(obj).version.get();
        if store(rt, obj, key, plan, value)? {
            name_cell(&held_name).store.set(Entry { key, version: planned, plan: Plan::Store(plan) });
            return Ok(());
        }
    }
    attribute::setattr(rt, obj, key, value)
}

/// Stores through `plan`; `false` (nothing stored) leaves it to the protocol.
#[inline(always)]
fn store(rt: &mut Rt, obj: Value, key: Value, plan: StorePlan, value: Value) -> PyResult<bool> {
    let version = rt.type_of(obj).version.get();
    let matches = |expected: u32| expected != 0 && expected == version;
    Ok(match plan {
        StorePlan::InlineValue { type_version, index } if matches(type_version) => {
            instance::set_inline_value(rt, obj, index, value)
        }
        StorePlan::Field { type_version, field } if matches(type_version) => {
            instance::set_field(rt, obj, field, value);
            true
        }
        StorePlan::Property { type_version, setter } if matches(type_version) => {
            objects::call::call(rt, setter, &[obj, value], Value::NONE)?;
            true
        }
        StorePlan::DictValue { type_version, keys_version, index } => {
            attrs::set_dict_value(rt, obj, (type_version, keys_version), index, value)
                || match same_entry(rt, obj, type_version, index, key) {
                    // A watched dict reports its stores: the protocol makes them.
                    Some((namespace, _)) if dict::watchers(namespace) == 0 => {
                        // SAFETY: `index` is a live entry of this mutable instance dict (its
                        // key was just read there); overwriting a value keeps its keys.
                        unsafe { dict::set_value_at(rt, namespace, index, value) };
                        true
                    }
                    _ => false,
                }
        }
        _ => false,
    })
}

/// What `obj.name(...)` calls: [`method`]'s answer.
#[derive(Clone, Copy, Debug)]
pub struct Found {
    callable: Value,
    /// The receiver to pass first, or `Value::NO_SELF` when `callable` is already bound or
    /// is no method.
    receiver: Value,
}

impl Found {
    /// Whether the lookup found the method `def` itself on the receiver's class, unshadowed:
    /// the port may run its Rust body directly instead of [`Self::call`].
    #[inline(always)]
    pub fn is(&self, def: &'static MethodDef) -> bool {
        self.receiver != Value::NO_SELF
            && descr::native_def(self.callable).is_some_and(|found| core::ptr::eq(found, def))
    }

    /// The callable found (unbound when [`Self::receiver`] is a value).
    pub const fn callable(&self) -> Value {
        self.callable
    }

    /// The receiver the call passes first, or `Value::NO_SELF`.
    pub const fn receiver(&self) -> Value {
        self.receiver
    }

    /// Calls what was found with `args` (positional values, then one per keyword name in
    /// the `kwnames` tuple, or `Value::NONE`), as `obj.name(*args)` calls it.
    ///
    /// # Errors
    /// What the call raises; `TypeError` if the attribute is not callable.
    pub fn call(&self, rt: &mut Rt, args: &[Value], kwnames: Value) -> PyResult<Value> {
        if self.receiver == Value::NO_SELF {
            objects::call::call(rt, self.callable, args, kwnames)
        } else {
            objects::call::call_with_self(rt, self.callable, self.receiver, args, kwnames)
        }
    }
}

/// What `obj.name(...)` calls, found as `LOAD_METHOD` finds it.
///
/// # Errors
/// What the attribute protocol raises when the cache cannot answer.
#[inline]
pub fn method(rt: &mut Rt, obj: Value, name: &'static Name) -> PyResult<Found> {
    let held = name.held(rt)?;
    match find(rt, obj, held)? {
        Hit::Method(function) => Ok(Found { callable: function, receiver: obj }),
        Hit::Value(value) => Ok(Found { callable: value, receiver: Value::NO_SELF }),
        Hit::Miss | Hit::Generic => {
            let (callable, receiver) = attrs::method_lookup(rt, obj, name_cell(&held).key)?;
            Ok(Found { callable, receiver })
        }
    }
}

/// `obj.name(*args)`.
///
/// # Errors
/// What the lookup or the call raises.
pub fn call_method(rt: &mut Rt, obj: Value, name: &'static Name, args: &[Value], kwnames: Value) -> PyResult<Value> {
    method(rt, obj, name)?.call(rt, args, kwnames)
}

/// `super().name` as the method `def` of `class` sees it, for a Rust body that delegates
/// to the next class in its receiver's MRO (a mixin's `super().__init__(...)`).
///
/// The class whose namespace holds `def` (the class `super()` names in the source, found
/// in `type(obj).__mro__`, the subclass's copy included), else the interpreter's current
/// `class`, whose check then raises as `super()` does for an unrelated receiver.
///
/// # Errors
/// `TypeError` when `obj` is no instance of that class; `AttributeError` when no later
/// class has `name`; `SystemError` if `class` was never built.
pub fn super_method(
    rt: &mut Rt,
    class: &'static PyOpenClass,
    def: &'static MethodDef,
    obj: Value,
    name: &'static Name,
) -> PyResult<Found> {
    let key = name.get(rt)?;
    let own = intern::intern_static(rt, def.name)?;
    let own = Gc::<Str>::exact(own).expect("interned names are exact strings");
    let ty = rt.type_of(obj);
    let receiver_class = Gc::<Type>::downcast(obj).unwrap_or(ty);
    let reader: &Rt = rt;
    // The class defining `def`: in the receiver class's MRO for an instance or a class method,
    // else in the type's MRO (a metaclass method called with a class, `EnumType.__setattr__`);
    // the registered class only when neither has it. The registered one is the newest build,
    // which another module object's classes (a fresh import) do not derive from.
    let defining = mro::mro_types(receiver_class)
        .chain((receiver_class != ty).then(|| mro::mro_types(ty)).into_iter().flatten())
        .find(|base| mro::own_attribute(*base, own).is_some_and(|value| defines(reader, value, def)))
        .or_else(|| vm_ref(reader).registered_type(&class.key));
    let Some(defining) = defining else {
        return Err(rt.raise(objects::Exc::SystemError, format_args!("{} was never built", class.qualname)));
    };
    let Some(key_text) = Gc::<Str>::exact(key) else { unreachable!("names are strings") };
    let (callable, receiver) = descr::super_lookup(rt, defining, obj, key_text, true)?;
    Ok(Found { callable, receiver })
}

/// Whether the namespace entry `value` is `def`: the method descriptor itself, or the
/// `classmethod`, `staticmethod` or `property` around it.
fn defines(rt: &Rt, value: Value, def: &'static MethodDef) -> bool {
    let inner = descr::wrapped_callable(rt, value)
        .or_else(|| rt.is_exact(value, objects::BuiltinType::Property).then(|| descr::cached_getter(value)).flatten())
        .unwrap_or(value);
    descr::native_def(inner).is_some_and(|found| core::ptr::eq(found, def))
}

// ── module globals ──────────────────────────────────────────────────────────────────────

/// `module.name`, read at call time through a cell on the module's dict.
///
/// ```ignore
/// static MAXLINE: Global = Global::new("http.client", "_MAXLINE");
/// let limit = MAXLINE.get(rt)?;
/// ```
#[derive(Debug)]
pub struct Global {
    state: StateKey,
    module: &'static str,
    name: &'static str,
}

/// A [`Global`]'s per-interpreter cell: the module, its dict, the name, and where the name's
/// entry was last found.
struct GlobalCell {
    module: Value,
    /// The module's namespace, or `None` for a `sys.modules` entry that is no module.
    dict: Value,
    key: Value,
    /// The index of the entry whose key was `key`; [`GlobalCell::NOWHERE`] before it is found.
    index: Cell<u32>,
    /// The type (its bits; not traced) whose instances [`Global::get_for`] last resolved to
    /// this cell's module, at the type version `owner_version` (0: none). Type versions are
    /// never reused, so a freed type's bits cannot match again with its version.
    owner_type: Cell<u64>,
    owner_version: Cell<u32>,
}

impl GlobalCell {
    /// No index: never an entry.
    const NOWHERE: u32 = u32::MAX;

    /// The value of `key` in `namespace` when the cached entry still holds it and is no lazy
    /// import's placeholder.
    #[inline(always)]
    fn read(&self, namespace: Gc<Dict>) -> Option<Value> {
        let value = dict::identical_entry(namespace, self.index.get(), self.key)?;
        (!objects::runtime::is_lazy_import(value)).then_some(value)
    }
}

// SAFETY: the three values are fixed at construction and reported.
unsafe impl NativeObject for GlobalCell {
    /// After [`clear_caches_for_image`] clears the cached owner type, the cell holds only its
    /// three `Value`s and plain integers.
    const IMAGE: native::NativeImage = native::NativeImage::Plain;
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.module);
        tracer.value(self.dict);
        tracer.value(self.key);
    }
}

static GLOBAL_TYPE: TypeKey = TypeKey::new("binding.GlobalCell");

impl Global {
    /// The global `name` of the module `module` (absolute, dotted for a submodule).
    pub const fn new(module: &'static str, name: &'static str) -> Self {
        Self { state: StateKey::new(name), module, name }
    }

    /// The current value of `name` in the module of [`Self::new`]'s name that `owner` belongs
    /// to ([`defining_module_named`], the cell's module first): a port's native reads its own
    /// module's global, passing its `self`, its `cls` or (a module-level native) its module. An
    /// owner no such port module claims reads the module named at [`Self::new`], as
    /// [`Self::get`] does.
    ///
    /// # Errors
    /// As [`Self::get`]: `AttributeError` (or what the module's `__getattr__` raises, an
    /// implementation import's import error) when the module has no such name.
    #[inline]
    pub fn get_for(&'static self, rt: &mut Rt, owner: Value) -> PyResult<Value> {
        let held = vm_ref(rt).state(&self.state);
        if held.is_unbound() {
            let Some((module, _)) = self.owning_module(rt, owner, Value::NONE) else {
                return self.get(rt);
            };
            let held = self.cell(rt, module)?;
            return Self::refresh(rt, held);
        }
        // SAFETY: only `cell` stores under this key, and it stores a `GlobalCell`.
        let cell = unsafe { native::get_unchecked::<GlobalCell>(&held) };
        // An instance of the type last resolved to the cell's module, at the same version:
        // its MRO, hence its records, are the same.
        let ty = rt.type_of(owner);
        let version = ty.version.get();
        let instance = Gc::<Type>::downcast(owner).is_none() && Gc::<Module>::downcast(owner).is_none();
        if instance
            && version != 0
            && cell.owner_version.get() == version
            && cell.owner_type.get() == ty.value(rt).to_bits()
            && let Some(namespace) = Gc::<Dict>::exact(cell.dict)
        {
            if let Some(value) = cell.read(namespace) {
                return Ok(value);
            }
            return Self::refresh(rt, held);
        }
        let Some((module, namespace)) = self.owning_module(rt, owner, cell.dict) else {
            return self.get(rt);
        };
        if cell.dict == namespace.value(rt) {
            if instance && version != 0 {
                cell.owner_type.set(ty.value(rt).to_bits());
                cell.owner_version.set(version);
            }
            if let Some(value) = cell.read(namespace) {
                return Ok(value);
            }
            return Self::refresh(rt, held);
        }
        // Another module object of this name (a fresh import next to the cached one): its
        // namespace, read now.
        Self::read(rt, module, namespace, cell.key)
    }

    /// The module of this global's name that `owner` belongs to: `owner` itself when it is a
    /// module, else the defining module recorded on a class of `owner`'s MRO (or of its type's)
    /// whose namespace is `cached` (the cell's dict) or, failing that, whose module is named
    /// [`Self::new`]'s `module`. A port class deriving from another port's class (a loop of
    /// `asyncio.unix_events` over `asyncio.base_events`) so reads the globals of the module that
    /// defines the native, not the subclass's.
    fn owning_module(&'static self, rt: &Rt, owner: Value, cached: Value) -> Option<(Value, Gc<Dict>)> {
        if Gc::<Module>::downcast(owner).is_none() && cached != Value::NONE {
            let class = Gc::<Type>::downcast(owner).unwrap_or_else(|| rt.type_of(owner));
            let in_class = records_in_mro(class);
            let in_type = Gc::<Type>::downcast(owner).map(|_| records_in_mro(rt.type_of(owner)));
            if let Some(found) = in_class.chain(in_type.into_iter().flatten()).find(|(_, namespace)| namespace.value(rt) == cached) {
                return Some(found);
            }
        }
        defining_module_named(rt, owner, self.module)
    }

    /// `name` in `namespace`, else through `module`'s attribute protocol.
    #[cold]
    fn read(rt: &mut Rt, module: Value, namespace: Gc<Dict>, key: Value) -> PyResult<Value> {
        if let Some(name) = Gc::<Str>::exact(key)
            && let Some(value) = dict::get_str(namespace, name)
        {
            return Ok(value);
        }
        attribute::getattr(rt, module, key)
    }

    /// The current value.
    ///
    /// # Errors
    /// What importing the module raises the first time; `AttributeError` (or what the
    /// module's `__getattr__` raises) when the module has no such name.
    #[inline]
    pub fn get(&'static self, rt: &mut Rt) -> PyResult<Value> {
        let held = vm_ref(rt).state(&self.state);
        if held.is_unbound() {
            return self.first(rt);
        }
        // SAFETY: only `first` stores under this key, and it stores a `GlobalCell`.
        let cell = unsafe { native::get_unchecked::<GlobalCell>(&held) };
        if let Some(namespace) = Gc::<Dict>::exact(cell.dict)
            && let Some(value) = cell.read(namespace)
        {
            return Ok(value);
        }
        Self::refresh(rt, held)
    }

    /// The module object, imported on first use.
    ///
    /// # Errors
    /// As [`Self::get`].
    pub fn module(&'static self, rt: &mut Rt) -> PyResult<Value> {
        let held = vm_ref(rt).state(&self.state);
        let held = if held.is_unbound() { self.make(rt)? } else { held };
        // SAFETY: as in `get`.
        Ok(unsafe { native::get_unchecked::<GlobalCell>(&held) }.module)
    }

    #[cold]
    fn first(&'static self, rt: &mut Rt) -> PyResult<Value> {
        let held = self.make(rt)?;
        Self::refresh(rt, held)
    }

    /// Imports the module and makes the cell.
    fn make(&'static self, rt: &mut Rt) -> PyResult<Value> {
        let name = intern::intern_static(rt, self.module)?;
        let module = crate::import::import_module(vm_mut(rt), name)?;
        self.cell(rt, module)
    }

    /// Makes the cell on `module`.
    fn cell(&'static self, rt: &mut Rt, module: Value) -> PyResult<Value> {
        abi::rooted(rt, 1, |rt, held| {
            held.set(0, module);
            let key = intern::intern_static(rt, self.name)?;
            if let Some(text) = Gc::<Str>::exact(key) {
                string::hash(rt, text);
            }
            let dict = match Gc::<Module>::downcast(held[0]) {
                Some(found) => module::namespace(found).value(rt),
                None => Value::NONE,
            };
            let ty = record_type(rt, &GLOBAL_TYPE, "GlobalCell")?;
            let cell = GlobalCell {
                module: held[0],
                dict,
                key,
                index: Cell::new(GlobalCell::NOWHERE),
                owner_type: Cell::new(0),
                owner_version: Cell::new(0),
            };
            let cell = native::alloc(rt, ty, cell)?;
            vm_mut(rt).set_state(&self.state, cell);
            Ok(cell)
        })
    }

    /// Finds the entry again and remembers where; reads through the module's attribute
    /// protocol when the dict lacks the name or holds a lazy import's placeholder for it.
    #[cold]
    fn refresh(rt: &mut Rt, held: Value) -> PyResult<Value> {
        // SAFETY: as in `get`.
        let cell = unsafe { native::get_unchecked::<GlobalCell>(&held) };
        let (module, key) = (cell.module, cell.key);
        if let (Some(namespace), Some(name)) = (Gc::<Dict>::exact(cell.dict), Gc::<Str>::exact(key))
            && let Some(index) = dict::str_entry_index(namespace, name)
        {
            cell.index.set(index);
            if let Some(value) = cell.read(namespace) {
                return Ok(value);
            }
        }
        attribute::getattr(rt, module, key)
    }
}

/// A port class's defining module: the module object a port's `exec` built it for and that
/// module's namespace, kept in the class's `Type::native_data` ([`record_defining_module`]).
struct DefiningModule {
    module: Value,
    namespace: Value,
}

// SAFETY: both values are fixed at construction and reported.
unsafe impl NativeObject for DefiningModule {
    /// Two `Value`s only: heap images take it as it is.
    const IMAGE: native::NativeImage = native::NativeImage::Plain;
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.module);
        tracer.value(self.namespace);
    }
}

/// Drops the shared property-cache [`Table`] and resets every [`NameCell`] and [`GlobalCell`]
/// cache before a heap image capture (ADR 0213), so no Rust-heap table or cached native plan
/// pointer enters the image.
pub(crate) fn clear_caches_for_image(vm: &mut VmThread) {
    vm.set_state(&TABLE, Value::UNBOUND);
    vm.rt.heap().visit_objects(|object| {
        // SAFETY: the heap visits allocated objects; Native payloads are inspected by TypeId.
        unsafe {
            if object.as_ref().kind() != abi::ObjKind::Native {
                return;
            }
            let obj = Gc::<native::Native>::from_header(object);
            if let Some(cell) = obj.downcast_ref::<NameCell>() {
                // Zero the full `Entry` storage before writing `Entry::EMPTY` so no stale
                // pointer from a larger `Plan` variant lingers in unused enum payload bytes.
                core::ptr::write_bytes(cell.load.as_ptr().cast::<u8>(), 0, size_of::<Entry>());
                cell.load.set(Entry::EMPTY);
                core::ptr::write_bytes(cell.store.as_ptr().cast::<u8>(), 0, size_of::<Entry>());
                cell.store.set(Entry::EMPTY);
            } else if let Some(cell) = obj.downcast_ref::<GlobalCell>() {
                cell.owner_type.set(0);
                cell.owner_version.set(0);
            }
        }
    });
}

static DEFINING_TYPE: TypeKey = TypeKey::new("binding.DefiningModule");

/// Records `module` (whose namespace is `namespace`) as the defining module of `class`, a class
/// a port's `exec` just built for it (`OpenClass::create`, or a class of its members file whose
/// methods it replaces with natives).
///
/// # Errors
/// Allocation failures.
pub fn record_defining_module(rt: &mut Rt, class: Gc<Type>, module: Value, namespace: Gc<Dict>) -> PyResult<()> {
    let namespace = namespace.value(rt);
    let class = class.value(rt);
    abi::rooted(rt, 3, |rt, held| {
        held.set(0, class);
        held.set(1, module);
        held.set(2, namespace);
        let ty = record_type(rt, &DEFINING_TYPE, "DefiningModule")?;
        let record = native::alloc(rt, ty, DefiningModule { module: held[1], namespace: held[2] })?;
        let class = Gc::<Type>::downcast(held[0]).expect("a class");
        class.native_data.set(rt, class, record);
        Ok(())
    })
}

/// The module named `name` that `owner` belongs to, with its namespace: `owner` itself when
/// it is a module, else the defining module named `name` recorded on the nearest class of
/// `owner`'s MRO (`owner` a class) or of its type's MRO (an instance, or after the class's
/// own). A port native reads its own module's globals through it, passing its module's name:
/// a port class deriving from another port's class (an `asyncio.unix_events` loop over
/// `asyncio.base_events`) so finds the module that defines the native, not the subclass's;
/// `None` when no such class is found.
pub fn defining_module_named(rt: &Rt, owner: Value, name: &str) -> Option<(Value, Gc<Dict>)> {
    if let Some(found) = Gc::<Module>::downcast(owner) {
        return Some((owner, module::namespace(found)));
    }
    let key = rt.name(objects::Name::DunderName);
    let named = |(module, namespace): &(Value, Gc<Dict>)| {
        let _ = module;
        module_named(namespace, key, name)
    };
    let class = Gc::<Type>::downcast(owner).unwrap_or_else(|| rt.type_of(owner));
    if let Some(found) = records_in_mro(class).find(named) {
        return Some(found);
    }
    Gc::<Type>::downcast(owner)?;
    records_in_mro(rt.type_of(owner)).find(named)
}

/// Every defining module recorded on the classes of `class`'s MRO, in MRO order.
fn records_in_mro(class: Gc<Type>) -> impl Iterator<Item = (Value, Gc<Dict>)> {
    let mro = Gc::<objects::tuple::Tuple>::exact(class.mro.get());
    let count = mro.map_or(0, objects::tuple::len);
    (0..count.max(1)).filter_map(move |index| {
        let ty = match mro {
            Some(mro) => Gc::<Type>::downcast(objects::tuple::item(mro, index))?,
            None => class,
        };
        let data = ty.native_data.get();
        let record = native::get::<DefiningModule>(&data)?;
        Some((record.module, Gc::<Dict>::exact(record.namespace)?))
    })
}

/// Whether the module namespace `namespace` is named `name` (its `__name__`, read through
/// the interned key `key`).
fn module_named(namespace: &Gc<Dict>, key: Value, name: &str) -> bool {
    Gc::<Str>::exact(key)
        .and_then(|key| dict::get_str(*namespace, key))
        .and_then(Gc::<Str>::exact)
        .is_some_and(|value| string::narrow_units(&value) == Some(name.as_bytes()))
}

