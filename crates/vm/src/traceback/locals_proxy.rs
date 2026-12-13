//! `FrameLocalsProxy` (PEP 667): `frame.f_locals` of a function frame, as CPython 3.15.2's
//! `Objects/frameobject.c` implements it.
//!
//! A proxy is a write-through view of one frame object's locals. The frame's own locals are
//! its fixed slots (a slot holding one of the code's cells reads and writes the cell's
//! contents) and the function's closure cells, in CPython's `co_localsplusnames` order
//! (`co_varnames`, the other cell variables, the free variables); compiler temporaries
//! (names starting with `.`) are hidden. Keys that are not locals live in the frame object's
//! extra-locals dict. Where the slots are depends on the frame object
//! ([`View`]): the value stack while the frame runs, a generator's image, the slot copy a
//! frame object received when its frame was popped, or, for a frame object that has no
//! slots (cleared, or made for a traceback entry recorded without its frame), a dict of
//! names.
use super::{
    F_EXTRA, F_FUNCTION, F_LIVE, F_LOCALS, FRAME_TYPE, field, generator_of, running_frame,
    set_field, vm_of,
};
use crate::callables;
use crate::cell::{self, ClosureCell};
use crate::code::Code;
use crate::function::Function;
use crate::generator::AnyGen;
use crate::modules::text;
use crate::registry::TypeKey;
use crate::state::VmThread;
use abi::Value;
use compiler::{CellSource, VirtualTuple};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::native::{self, NativeObject};
use objects::string::{self, Str};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, RichOp, Rt, TypeFlags, attribute,
    call as object_call, compare, container, hashing, intern, repr, tuple,
};

/// The `FrameLocalsProxy` type (`types.FrameLocalsProxyType`).
pub static FRAME_LOCALS_PROXY_TYPE: TypeKey = TypeKey::new("FrameLocalsProxy");

const DOC: &str = "FrameLocalsProxy($frame)\n--\n\nCreate a write-through view of the locals dictionary for a frame.\n\n  frame\n    the frame object to wrap.";

const NO_DELETE: &str = "cannot remove local variables from FrameLocalsProxy";

/// A proxy's payload: the frame object it views.
struct Proxy {
    frame: Value,
}

// SAFETY: `trace` reports the one Value edge; dropping frees nothing.
unsafe impl NativeObject for Proxy {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.frame);
    }
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(proxy_new)),
    MethodDef::none("__hash__"),
    MethodDef::method("__repr__", NativeFn::NoArgs(proxy_repr)),
    MethodDef::method("__len__", NativeFn::NoArgs(proxy_len)),
    MethodDef::method("__iter__", NativeFn::NoArgs(proxy_iter)),
    MethodDef::method("__getitem__", NativeFn::OneArg(proxy_getitem)),
    MethodDef::method(
        "__setitem__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: proxy_setitem,
        },
    ),
    MethodDef::method("__delitem__", NativeFn::OneArg(proxy_delitem)),
    MethodDef::method("__contains__", NativeFn::OneArg(proxy_contains)),
    MethodDef::method("__eq__", NativeFn::OneArg(proxy_eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(proxy_ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(proxy_lt)),
    MethodDef::method("__le__", NativeFn::OneArg(proxy_le)),
    MethodDef::method("__gt__", NativeFn::OneArg(proxy_gt)),
    MethodDef::method("__ge__", NativeFn::OneArg(proxy_ge)),
    MethodDef::method("__or__", NativeFn::OneArg(proxy_or)),
    MethodDef::method("__ror__", NativeFn::OneArg(proxy_ror)),
    MethodDef::method("__ior__", NativeFn::OneArg(proxy_ior)),
    MethodDef::method("update", NativeFn::OneArg(proxy_update)),
    MethodDef::method("__reversed__", NativeFn::NoArgs(proxy_reversed)),
    MethodDef::method("copy", NativeFn::NoArgs(proxy_copy)),
    MethodDef::method("keys", NativeFn::NoArgs(proxy_keys)),
    MethodDef::method("values", NativeFn::NoArgs(proxy_values)),
    MethodDef::method("items", NativeFn::NoArgs(proxy_items)),
    MethodDef::method(
        "get",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: proxy_get,
        },
    ),
    MethodDef::method(
        "pop",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: proxy_pop,
        },
    ),
    MethodDef::method(
        "setdefault",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: proxy_setdefault,
        },
    ),
];

/// Creates and registers the `FrameLocalsProxy` type.
pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "FrameLocalsProxy",
            module: "builtins",
            doc: Some(DOC),
            layout: native::layout(0),
            flags: TypeFlags::MAPPING,
            methods: METHODS,
        },
        &[],
    )?;
    vm.register_type(&FRAME_LOCALS_PROXY_TYPE, ty);
    Ok(())
}

/// A new proxy viewing the frame object `frame`.
pub(super) fn new_proxy(vm: &mut VmThread, frame: Value) -> PyResult<Value> {
    let ty = vm
        .registered_type(&FRAME_LOCALS_PROXY_TYPE)
        .expect("traceback::init registered FrameLocalsProxy");
    native::alloc(&mut vm.rt, ty, Proxy { frame })
}

fn is_proxy(vm: &VmThread, value: Value) -> bool {
    vm.is_registered_exact(value, &FRAME_LOCALS_PROXY_TYPE)
}

fn frame_of(proxy: Value) -> Value {
    native::get::<Proxy>(&proxy)
        .expect("a FrameLocalsProxy payload")
        .frame
}

fn proxy_new(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let nkw = Gc::<tuple::Tuple>::downcast(kwnames).map_or(0, tuple::len);
    let npos = args.len() - nkw;
    if npos != 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("FrameLocalsProxy expected 1 argument, got {npos}"),
        ));
    }
    let vm = vm_of(rt);
    let frame = args[0];
    if !vm.is_registered_exact(frame, &FRAME_TYPE) {
        return Err(vm.rt.raise(
            Exc::TypeError,
            format!("expect frame, not {}", vm.rt.type_name(frame)),
        ));
    }
    if nkw != 0 {
        return Err(vm.rt.raise(
            Exc::TypeError,
            "FrameLocalsProxy takes no keyword arguments",
        ));
    }
    let ty = Gc::<objects::Type>::downcast(class).expect("new receives its class");
    native::alloc(&mut vm.rt, ty, Proxy { frame })
}

// ---------------------------------------------------------------------------------------
// The frame's locals
// ---------------------------------------------------------------------------------------

/// Where one local of the code lives.
#[derive(Clone, Copy)]
enum Place {
    /// Fixed slot `index`; `cell` when the slot holds one of the code's own cells.
    Slot { index: usize, cell: bool },
    /// A named tuple reconstructed from hidden fixed slots.
    Virtual(VirtualTuple),
    /// Entry `index` of the function's closure.
    Free(usize),
}

/// The code's addressable locals in CPython's order (`co_localsplusnames`): `co_varnames`,
/// then the cell variables that are not parameters (`co_cellvars` order), then the free
/// variables, with their names (owned by the code, which the frame object keeps alive).
fn places(code: Gc<Code>) -> Vec<(Value, Place)> {
    // A module or class body's slots are its inlined comprehensions' variables (PEP 709) and
    // the class cells, which CPython does not count among them.
    let namespace = code.locals_slot().is_some();
    let is_cell = |slot: usize| {
        code.cells()
            .iter()
            .any(|cell| cell.source.local_slot() == Some(slot as u32))
    };
    let mut result = Vec::with_capacity(code.nlocals() + code.cells().len());
    for index in callables::local_slots(code) {
        let name = code.slot_name(index);
        if Gc::<Str>::downcast(name).is_none_or(|text| text.to_string().starts_with('.'))
            || (namespace && is_class_cell(name))
        {
            continue;
        }
        let place = code.virtual_tuple(index).map_or_else(
            || Place::Slot { index, cell: is_cell(index) },
            Place::Virtual,
        );
        result.push((name, place));
    }
    for index in callables::cellvar_indices(code) {
        let cell = code.cells()[index];
        if let Some(slot) = cell.source.local_slot()
            && slot as usize >= code.clear_start()
            && !(namespace && is_class_cell(code.name_at(cell.name)))
        {
            let place = Place::Slot {
                index: slot as usize,
                cell: true,
            };
            result.push((code.name_at(cell.name), place));
        }
    }
    for index in callables::freevar_indices(code) {
        let cell = code.cells()[index];
        if let CellSource::Closure(closure) = cell.source {
            result.push((code.name_at(cell.name), Place::Free(closure as usize)));
        }
    }
    result
}

/// Whether `name` is one of a class body's implicit cells.
fn is_class_cell(name: Value) -> bool {
    Gc::<Str>::downcast(name).is_some_and(|text| {
        matches!(
            &*text.to_string(),
            "__class__" | "__classdict__" | "__conditional_annotations__"
        )
    })
}

/// Whether the module or class body at `base` (its code has a locals slot) has a bound hidden
/// local: a variable of an inlined comprehension that is running (CPython's
/// `_PyFrame_HasHiddenLocals`). `frame.f_locals` is then a proxy over those variables and
/// `locals()` a dict of them, not the namespace.
///
/// # Safety
/// `base` is a live frame running `code`.
pub(super) unsafe fn has_hidden_locals(base: *mut Value, code: Gc<Code>) -> bool {
    code.locals_slot().is_some()
        && places(code).iter().any(|&(_, place)| match place {
            // SAFETY: caller contract: a fixed slot of the live frame.
            Place::Slot { index, .. } => !unsafe { base.add(index).read() }.is_unbound(),
            Place::Free(_) | Place::Virtual(_) => false,
        })
}

/// Where a frame object's slots are now.
#[derive(Clone, Copy)]
enum View {
    /// The frame is running: its slots on the value stack.
    Stack(*mut Value),
    /// A generator's frame that is not running: the generator's image.
    Image(AnyGen),
    /// The frame was popped: the slot copy its frame object received.
    Slots(Gc<List>),
    /// A frame object without slots (cleared, or made for a traceback entry recorded
    /// without its frame): bound names only.
    Names(Gc<Dict>),
}

/// The frame object a proxy views, its function and where its slots are.
struct Target {
    frame: Value,
    function: Gc<Function>,
    view: View,
    // Only for a physical JS frame: a side exit may legitimately omit the slot of
    // a dead binding, leaving an older, unrelated value in that stack word.
    js_row: Option<usize>,
}

fn js_row(vm: &VmThread, base: *mut Value, function: Gc<Function>) -> Option<usize> {
    if vm.config().js_keep_dead_locals {
        return None;
    }
    let code = function.code();
    let sets = code.js_local_sets()?;
    let (_, pc) = super::stack_frame(vm, base.addr(), function.value(&vm.rt))?;
    sets.row_containing(code.offset_of(pc)?)
}

fn target(vm: &mut VmThread, proxy: Value) -> PyResult<Target> {
    let frame = frame_of(proxy);
    if let Some(object) = generator_of(&vm.rt, frame) {
        let view =
            running_frame(vm, object).map_or(View::Image(object), |(base, _)| View::Stack(base));
        return Ok(Target {
            frame,
            function: object.func(),
            view,
            js_row: None,
        });
    }
    let function =
        Gc::<Function>::exact(field(&vm.rt, frame, F_FUNCTION)).expect("frames hold functions");
    let live = field(&vm.rt, frame, F_LIVE);
    let view = if let Some(base) = super::live_base(live) {
        View::Stack(base)
    } else {
        let stored = field(&vm.rt, frame, F_LOCALS);
        if let Some(slots) = Gc::<List>::exact(stored) {
            View::Slots(slots)
        } else if let Some(names) = Gc::<Dict>::exact(stored) {
            View::Names(names)
        } else {
            let names = dict::new(&mut vm.rt)?;
            set_field(&vm.rt, frame, F_LOCALS, names);
            View::Names(Gc::<Dict>::exact(names).expect("new dict"))
        }
    };
    Ok(Target {
        frame,
        function,
        view,
        js_row: match view {
            View::Stack(base) => js_row(vm, base, function),
            _ => None,
        },
    })
}

/// The raw slot word `index` of the target, or `None` when the view has no slots.
fn raw_slot(target: &Target, index: usize) -> Option<Value> {
    match target.view {
        View::Stack(base) => {
            if let Some(row) = target.js_row
                && !target
                    .function
                    .code()
                    .js_local_sets()
                    .expect("cached JS local row")
                    .needs_input(row, index as u32)
            {
                return None;
            }
            // SAFETY: a fixed slot of the physical frame, not omitted by its root mask.
            Some(unsafe { base.add(index).read() })
        }
        View::Image(object) => (index < object.image_capacity()).then(|| {
            // SAFETY: fixed slots fit the physical image; set_frame initialized them.
            unsafe { object.slots().add(index).read() }
        }),
        View::Slots(slots) => list::item_at(slots, index),
        View::Names(_) => None,
    }
}

fn closure_cell(function: Gc<Function>, index: usize) -> Option<Gc<ClosureCell>> {
    let closure = Gc::<tuple::Tuple>::downcast(function.closure())?;
    (index < tuple::len(closure))
        .then(|| Gc::<ClosureCell>::downcast(tuple::item(closure, index)))
        .flatten()
}

/// The value of one local, or `None` while it is unbound (`framelocalsproxy_getval`).
fn value_of(rt: &mut Rt, target: &Target, name: Value, place: Place) -> PyResult<Option<Value>> {
    let value = match place {
        Place::Virtual(tuple) => return virtual_value(rt, target, name, tuple),
        Place::Free(index) => closure_cell(target.function, index).map(|cell| cell.get()),
        Place::Slot { index, cell } => {
            if let View::Names(names) = target.view {
                return dict::lookup(rt, names, name);
            }
            raw_slot(target, index).map(|raw| {
                // With inlined comprehensions a cell variable's slot may hold a plain value.
                match Gc::<ClosureCell>::downcast(raw).filter(|_| cell) {
                    Some(contents) => contents.get(),
                    None => raw,
                }
            })
        }
    };
    Ok(value.filter(|value| !value.is_unbound()))
}

fn virtual_value(
    rt: &mut Rt,
    target: &Target,
    name: Value,
    tuple: VirtualTuple,
) -> PyResult<Option<Value>> {
    if let View::Names(names) = target.view {
        return match dict::lookup(rt, names, name)? {
            Some(value) => {
                let items = Gc::<tuple::Tuple>::downcast(value).expect("stored virtual tuple");
                tuple::from_slice(rt, tuple::as_slice(&items)).map(Some)
            }
            None => Ok(None),
        };
    }
    let first = tuple.first as usize;
    let Some(value) = raw_slot(target, first).filter(|value| !value.is_unbound()) else {
        return Ok(None);
    };
    abi::rooted(rt, tuple.len as usize, |rt, values| {
        values.set(0, value);
        for index in 1..values.len() {
            values.set(index, raw_slot(target, first + index).expect("virtual component slot"));
        }
        tuple::from_slice(rt, values).map(Some)
    })
}

fn is_bound(rt: &mut Rt, target: &Target, name: Value, place: Place) -> PyResult<bool> {
    if let Place::Virtual(tuple) = place {
        return match target.view {
            View::Names(names) => dict::contains(rt, names, name),
            _ => Ok(raw_slot(target, tuple.first as usize).is_some_and(|value| !value.is_unbound())),
        };
    }
    Ok(value_of(rt, target, name, place)?.is_some())
}

fn store_slot(
    rt: &mut Rt,
    view: View,
    index: usize,
    name: Value,
    value: Value,
) -> PyResult<()> {
    match view {
        // SAFETY: a running frame's fixed slots are inside the value stack, a GC root;
        // fast locals are never cached, so the store needs no invalidation.
        View::Stack(base) => unsafe { base.add(index).write(value) },
        View::Image(object) => object.set_slot(rt, index, value),
        View::Slots(slots) => {
            let key = Value::int(index as i64).expect("slot index");
            list::setitem(rt, slots, key, value)?;
        }
        View::Names(names) => dict::setitem(rt, names, name, value)?,
    }
    Ok(())
}

/// Stores one local (`framelocalsproxy_setitem` for a fast local).
fn store(
    vm: &mut VmThread,
    target: &Target,
    name: Value,
    place: Place,
    value: Value,
) -> PyResult<()> {
    match place {
        Place::Virtual(tuple) => {
            let count = tuple.len as usize;
            let items = Gc::<tuple::Tuple>::downcast(value).filter(|items| tuple::len(*items) == count);
            let Some(items) = items else {
                return Err(vm.rt.raise(Exc::TypeError, format!(
                    "virtual tuple local '{}' requires a tuple of length {count}",
                    text(name).unwrap_or_default(),
                )));
            };
            if let View::Names(names) = target.view {
                return dict::setitem(&mut vm.rt, names, name, value);
            }
            for (index, &item) in tuple::as_slice(&items).iter().enumerate().rev() {
                store_slot(&mut vm.rt, target.view, tuple.first as usize + index, name, item)?;
            }
        }
        Place::Free(index) => {
            if let Some(contents) = closure_cell(target.function, index) {
                cell::set_external(&vm.rt, contents, value);
            }
        }
        Place::Slot { index, cell } => {
            if let Some(contents) = raw_slot(target, index)
                .and_then(Gc::<ClosureCell>::downcast)
                .filter(|_| cell)
            {
                cell::set_external(&vm.rt, contents, value);
                return Ok(());
            }
            let value = if Gc::<ClosureCell>::downcast(value).is_some()
                && target.function.code().cells().iter().any(|desc| desc.source == CellSource::LazySlot(index as u32))
                && !matches!(target.view, View::Names(_))
            {
                cell::new(&mut vm.rt, value)?.value(&vm.rt)
            } else {
                value
            };
            store_slot(&mut vm.rt, target.view, index, name, value)?;
        }
    }
    Ok(())
}

/// The local `key` names: for reading, only a bound one; for writing, any
/// (`framelocalsproxy_getkeyindex`). Unhashable keys raise `TypeError`.
fn find(
    rt: &mut Rt,
    target: &Target,
    places: &[(Value, Place)],
    key: Value,
    read: bool,
) -> PyResult<Option<(Value, Place)>> {
    let key_hash = hashing::hash(rt, key)?;
    let mut found = false;
    for &(name, place) in places {
        if name == key {
            if !read || is_bound(rt, target, name, place)? {
                return Ok(Some((name, place)));
            }
            found = true;
        }
    }
    if found {
        // An unbound local: reading it falls back to the extra locals.
        return Ok(None);
    }
    for &(name, place) in places {
        let name_hash = Gc::<Str>::downcast(name).map_or(0, |text| string::hash(rt, text));
        if name_hash != key_hash || !compare::compare_bool(rt, name, key, RichOp::Eq)? {
            continue;
        }
        if !read || is_bound(rt, target, name, place)? {
            return Ok(Some((name, place)));
        }
    }
    Ok(None)
}

fn extra(rt: &Rt, frame: Value) -> Option<Gc<Dict>> {
    Gc::<Dict>::exact(field(rt, frame, F_EXTRA))
}

/// Visits bound local names and extra keys without materializing tuple values.
fn each_key(vm: &mut VmThread, proxy: Value, mut visit: impl FnMut(Value)) -> PyResult<()> {
    let target = target(vm, proxy)?;
    for (name, place) in places(target.function.code()) {
        if is_bound(&mut vm.rt, &target, name, place)? {
            visit(name);
        }
    }
    if let Some(extra) = extra(&vm.rt, target.frame) {
        let mut cursor = 0;
        while let Some((name, _)) = dict::next_item(extra, &mut cursor) {
            visit(name);
        }
    }
    Ok(())
}

/// Lists values or pairs, rooting each freshly materialized tuple before allocating again.
fn entries_list(vm: &mut VmThread, proxy: Value, pairs: bool) -> PyResult<Value> {
    let target = target(vm, proxy)?;
    abi::rooted(&mut vm.rt, 2, |rt, roots| {
        let result = list::from_slice(rt, &[])?;
        roots.set(0, result);
        let output = Gc::<List>::exact(result).expect("new list");
        let mut append = |rt: &mut Rt, name, value| -> PyResult<()> {
            roots.set(1, value);
            if pairs {
                let pair = tuple::from_slice(rt, &[name, value])?;
                roots.set(1, pair);
            }
            list::append(rt, output, roots[1])
        };
        for (name, place) in places(target.function.code()) {
            if let Some(value) = value_of(rt, &target, name, place)? {
                append(rt, name, value)?;
            }
        }
        if let Some(extra) = extra(rt, target.frame) {
            let mut cursor = 0;
            while let Some((name, value)) = dict::next_item(extra, &mut cursor) {
                append(rt, name, value)?;
            }
        }
        Ok(result)
    })
}

/// `locals()` of the running function frame at `base`: a new dict of its bound locals, in
/// `f_locals` order.
///
/// # Safety
/// `base` is a live frame running `function`.
pub(super) unsafe fn live_snapshot(
    vm: &mut VmThread,
    base: *mut Value,
    function: Gc<Function>,
) -> PyResult<Value> {
    let target = Target {
        frame: Value::NONE,
        function,
        view: View::Stack(base),
        js_row: js_row(vm, base, function),
    };
    abi::rooted(&mut vm.rt, 2, |rt, roots| {
        let result = dict::new(rt)?;
        roots.set(0, result);
        let output = Gc::<Dict>::exact(result).expect("new dict");
        for (name, place) in places(function.code()) {
            if let Some(value) = value_of(rt, &target, name, place)? {
                roots.set(1, value);
                dict::setitem(rt, output, name, value)?;
            }
        }
        Ok(result)
    })
}

/// `proxy[key]` (`framelocalsproxy_getitem`).
fn getitem(vm: &mut VmThread, proxy: Value, key: Value) -> PyResult<Value> {
    let target = target(vm, proxy)?;
    let places = places(target.function.code());
    if let Some((name, place)) = find(&mut vm.rt, &target, &places, key, true)? {
        return Ok(value_of(&mut vm.rt, &target, name, place)?.expect("a bound local"));
    }
    if let Some(extra) = extra(&vm.rt, target.frame)
        && let Some(value) = dict::lookup(&mut vm.rt, extra, key)?
    {
        return Ok(value);
    }
    let shown = repr::repr(&mut vm.rt, key)?;
    let message = format!(
        "local variable '{}' is not defined",
        text(shown).unwrap_or_default()
    );
    let message = string::from_str(&mut vm.rt, &message)?;
    Err(vm.rt.raise(Exc::KeyError, message))
}

/// `proxy[key] = value`, or `del proxy[key]` for `None` (`framelocalsproxy_setitem`).
fn setitem(vm: &mut VmThread, proxy: Value, key: Value, value: Option<Value>) -> PyResult<()> {
    let target = target(vm, proxy)?;
    let places = places(target.function.code());
    if let Some((name, place)) = find(&mut vm.rt, &target, &places, key, false)? {
        let Some(value) = value else {
            return Err(vm.rt.raise(Exc::ValueError, NO_DELETE));
        };
        return store(vm, &target, name, place, value);
    }
    let extra = match (extra(&vm.rt, target.frame), value) {
        (Some(extra), _) => extra,
        (None, None) => return Err(vm.rt.raise(Exc::KeyError, key)),
        (None, Some(_)) => {
            let created = dict::new(&mut vm.rt)?;
            set_field(&vm.rt, target.frame, F_EXTRA, created);
            Gc::<Dict>::exact(created).expect("new dict")
        }
    };
    match value {
        Some(value) => dict::setitem(&mut vm.rt, extra, key, value),
        None => dict::delitem(&mut vm.rt, extra, key),
    }
}

fn contains(vm: &mut VmThread, proxy: Value, key: Value) -> PyResult<bool> {
    let target = target(vm, proxy)?;
    let places = places(target.function.code());
    if find(&mut vm.rt, &target, &places, key, true)?.is_some() {
        return Ok(true);
    }
    match extra(&vm.rt, target.frame) {
        Some(extra) => dict::contains(&mut vm.rt, extra, key),
        None => Ok(false),
    }
}

/// `dict.update` as CPython's `PyDict_Update` does it: a non-dict source is read through its
/// `keys()` (an `AttributeError` when it has none) and subscription.
fn dict_update(rt: &mut Rt, target: Gc<Dict>, source: Value) -> PyResult<()> {
    if Gc::<Dict>::downcast(source).is_some() {
        return dict::update_mapping(rt, target, source);
    }
    let keys = intern::intern_static(rt, "keys")?;
    let keys = attribute::getattr(rt, source, keys)?;
    let keys = object_call::call(rt, keys, &[], Value::NONE)?;
    let iterator = container::iter(rt, keys)?;
    while let Some(key) = container::next(rt, iterator)? {
        let value = container::getitem(rt, source, key)?;
        dict::setitem(rt, target, key, value)?;
    }
    Ok(())
}

/// `dict(proxy)`.
fn snapshot(vm: &mut VmThread, proxy: Value) -> PyResult<Value> {
    let result = dict::new(&mut vm.rt)?;
    let output = Gc::<Dict>::exact(result).expect("new dict");
    dict_update(&mut vm.rt, output, proxy)?;
    Ok(result)
}

fn is_dict_or_proxy(vm: &VmThread, value: Value) -> bool {
    Gc::<Dict>::downcast(value).is_some() || is_proxy(vm, value)
}

/// `framelocalsproxy_merge`: every item of a dict or proxy stored through the proxy; `false`
/// when `other` is neither.
fn merge(vm: &mut VmThread, proxy: Value, other: Value) -> PyResult<bool> {
    if !is_dict_or_proxy(vm, other) {
        return Ok(false);
    }
    let keys = if is_proxy(vm, other) {
        keys_list(vm, other)?
    } else {
        let list_type = vm.rt.ty(BuiltinType::List).value(&vm.rt);
        object_call::call(&mut vm.rt, list_type, &[other], Value::NONE)?
    };
    let iterator = container::iter(&mut vm.rt, keys)?;
    while let Some(key) = container::next(&mut vm.rt, iterator)? {
        let value = container::getitem(&mut vm.rt, other, key)?;
        setitem(vm, proxy, key, Some(value))?;
    }
    Ok(true)
}

fn keys_list(vm: &mut VmThread, proxy: Value) -> PyResult<Value> {
    let mut names = Vec::new();
    each_key(vm, proxy, |name| names.push(name))?;
    list::from_slice(&mut vm.rt, &names)
}

// ---------------------------------------------------------------------------------------
// Methods
// ---------------------------------------------------------------------------------------

fn proxy_getitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    getitem(vm_of(rt), this, key)
}

fn proxy_setitem(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    setitem(vm_of(rt), this, args[0], Some(args[1])).map(|()| Value::NONE)
}

fn proxy_delitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    setitem(vm_of(rt), this, key, None).map(|()| Value::NONE)
}

fn proxy_contains(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    contains(vm_of(rt), this, key).map(Value::from_bool)
}

fn proxy_len(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mut count = 0;
    each_key(vm_of(rt), this, |_| count += 1)?;
    Ok(Value::int(count as i64).expect("a local count fits an immediate"))
}

fn proxy_keys(rt: &mut Rt, this: Value) -> PyResult<Value> {
    keys_list(vm_of(rt), this)
}

fn proxy_iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let keys = keys_list(vm_of(rt), this)?;
    container::iter(rt, keys)
}

fn proxy_reversed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    let mut names = Vec::new();
    each_key(vm, this, |name| names.push(name))?;
    names.reverse();
    list::from_slice(&mut vm.rt, &names)
}

fn proxy_values(rt: &mut Rt, this: Value) -> PyResult<Value> {
    entries_list(vm_of(rt), this, false)
}

fn proxy_items(rt: &mut Rt, this: Value) -> PyResult<Value> {
    entries_list(vm_of(rt), this, true)
}

fn proxy_copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    snapshot(vm_of(rt), this)
}

fn proxy_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if rt.repr_enter(this) {
        return string::from_str(rt, "{...}");
    }
    let result = snapshot(vm_of(rt), this).and_then(|copy| repr::repr(rt, copy));
    rt.repr_leave(this);
    result
}

fn proxy_update(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    if matches!(merge(vm, this, other), Ok(true)) {
        return Ok(Value::NONE);
    }
    // CPython replaces whatever failed with the argument-type error.
    vm.rt.clear_exception();
    Err(vm.rt.raise(
        Exc::TypeError,
        "update() argument must be dict or another FrameLocalsProxy",
    ))
}

fn proxy_or(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    if !is_dict_or_proxy(vm, other) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let result = snapshot(vm, this)?;
    let output = Gc::<Dict>::exact(result).expect("new dict");
    dict_update(&mut vm.rt, output, other)?;
    Ok(result)
}

/// `other | proxy` when `other.__or__` declined: CPython's `nb_or` with the proxy on the
/// right merges `other` (through `keys()`) and then the proxy.
fn proxy_ror(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    let result = dict::new(&mut vm.rt)?;
    let output = Gc::<Dict>::exact(result).expect("new dict");
    dict_update(&mut vm.rt, output, other)?;
    dict_update(&mut vm.rt, output, this)?;
    Ok(result)
}

fn proxy_ior(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    if matches!(merge(vm, this, other), Ok(true)) {
        return Ok(this);
    }
    vm.rt.clear_exception();
    Ok(Value::NOT_IMPLEMENTED)
}

/// `framelocalsproxy_richcompare`: two proxies are equal when they view the same frame; a
/// dict compares with `dict(proxy)`.
fn compare_with(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    let vm = vm_of(rt);
    if is_proxy(vm, other) {
        let same = frame_of(this) == frame_of(other);
        return Ok(match op {
            RichOp::Eq => Value::from_bool(same),
            RichOp::Ne => Value::from_bool(!same),
            _ => Value::NOT_IMPLEMENTED,
        });
    }
    if Gc::<Dict>::downcast(other).is_some() {
        let copy = snapshot(vm, this)?;
        return compare::rich_compare(&mut vm.rt, copy, other, op);
    }
    Ok(Value::NOT_IMPLEMENTED)
}

fn proxy_eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare_with(rt, this, other, RichOp::Eq)
}

fn proxy_ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare_with(rt, this, other, RichOp::Ne)
}

fn proxy_lt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare_with(rt, this, other, RichOp::Lt)
}

fn proxy_le(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare_with(rt, this, other, RichOp::Le)
}

fn proxy_gt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare_with(rt, this, other, RichOp::Gt)
}

fn proxy_ge(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare_with(rt, this, other, RichOp::Ge)
}

/// `get(key, default=None)`.
fn proxy_get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    if !(1..=2).contains(&args.len()) {
        return Err(rt.raise(Exc::TypeError, "get expected 1 or 2 arguments"));
    }
    let fallback = args.get(1).copied().unwrap_or(Value::NONE);
    match getitem(vm_of(rt), this, args[0]) {
        Err(_) if rt.catch(Exc::KeyError) => Ok(fallback),
        other => other,
    }
}

/// `setdefault(key, default=None)`.
fn proxy_setdefault(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    if !(1..=2).contains(&args.len()) {
        return Err(rt.raise(Exc::TypeError, "setdefault expected 1 or 2 arguments"));
    }
    let fallback = args.get(1).copied().unwrap_or(Value::NONE);
    let vm = vm_of(rt);
    match getitem(vm, this, args[0]) {
        Err(_) if vm.rt.catch(Exc::KeyError) => {
            setitem(vm, this, args[0], Some(fallback))?;
            Ok(fallback)
        }
        other => other,
    }
}

/// `pop(key[, default])`: only extra locals can be removed.
fn proxy_pop(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    if args.is_empty() {
        return Err(rt.raise(Exc::TypeError, "pop expected at least 1 argument, got 0"));
    }
    if args.len() > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("pop expected at most 2 arguments, got {}", args.len()),
        ));
    }
    let (key, fallback) = (args[0], args.get(1).copied());
    let vm = vm_of(rt);
    let target = target(vm, this)?;
    let places = places(target.function.code());
    if find(&mut vm.rt, &target, &places, key, false)?.is_some() {
        return Err(vm.rt.raise(Exc::ValueError, NO_DELETE));
    }
    let popped = match extra(&vm.rt, target.frame) {
        Some(extra) => {
            let hash = hashing::hash(&mut vm.rt, key)?;
            dict::pop_known_hash(&mut vm.rt, extra, key, hash)?
        }
        None => None,
    };
    match (popped, fallback) {
        (Some(value), _) | (None, Some(value)) => Ok(value),
        (None, None) => Err(vm.rt.raise(Exc::KeyError, key)),
    }
}
