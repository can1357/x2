//! Class construction and the frame-dependent, zero-argument form of `super`.
//!
//! `type.__new__` owns class-cell propagation, `__set_name__` and `__init_subclass__`;
//! this module resolves bases, prepares and executes the body, and checks its returned cell.
//! [`build_open`] makes a Python class described in Rust ([`PyOpenClass`]) the same way,
//! with a namespace the description fills instead of a body.

use std::sync::OnceLock;

use abi::{FUNC_SLOT, Value};
use compiler::{CellSource, CodeFlags};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, MethodKind, Name, NativeFn, PyResult, Rt, Slot, Type,
    attribute, container, descr, intern, mro, repr,
};

use crate::binding::{PyBase, PyMemberKind, PyOpenClass};
use crate::call;
use crate::cell::ClosureCell;
use crate::frame;
use crate::function::Function;
use crate::scratch::rooted;
use crate::state::VmThread;

/// CPython's `__build_class__(func, name, /, *bases, metaclass=..., **keywords)`.
///
/// Arguments use vectorcall layout: positional values followed by the values named by
/// `kwnames`. The caller keeps the argument slice rooted for the duration of the call.
pub fn build_class(vm: &mut VmThread, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let names = Gc::<Tuple>::downcast(kwnames);
    let keywords = names.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if positional < 2 {
        return Err(vm
            .rt
            .raise(Exc::TypeError, "__build_class__: not enough arguments"));
    }
    let Some(function) = Gc::<Function>::exact(args[0]) else {
        return Err(vm
            .rt
            .raise(Exc::TypeError, "__build_class__: func must be a function"));
    };
    let name = args[1];
    if Gc::<Str>::downcast(name).is_none() {
        return Err(vm
            .rt
            .raise(Exc::TypeError, "__build_class__: name is not a string"));
    }
    let original = tuple::from_slice(&mut vm.rt, &args[2..positional])?;
    let js = function.code().has_flags(CodeFlags::JS);
    let bases = resolve_bases(vm, original, &args[2..positional], js)?;
    // Base resolution precedes processing metaclass keywords, including their hashing.
    let mut meta = None;
    let kwdict = if let Some(names) = names {
        let dictionary = dict::new(&mut vm.rt)?;
        let dictionary = Gc::<Dict>::downcast(dictionary).expect("dict::new returns a dict");
        for index in 0..keywords {
            dict::setitem(
                &mut vm.rt,
                dictionary,
                tuple::item(names, index),
                args[positional + index],
            )?;
        }
        let key = intern::intern_static(&mut vm.rt, "metaclass")?;
        meta = dict::lookup(&mut vm.rt, dictionary, key)?;
        if meta.is_some() {
            dict::delitem(&mut vm.rt, dictionary, key)?;
        }
        Some(dictionary)
    } else {
        None
    };
    let bases_tuple = Gc::<Tuple>::downcast(bases).expect("resolved bases are a tuple");
    let meta = meta.unwrap_or_else(|| {
        let class = if tuple::len(bases_tuple) == 0 {
            vm.rt.ty(BuiltinType::Type)
        } else {
            vm.rt.type_of(tuple::item(bases_tuple, 0))
        };
        class.value(&vm.rt)
    });
    let meta = match Gc::<Type>::downcast(meta) {
        Some(class) => mro::calculate_metaclass(&mut vm.rt, class, bases_tuple)?.value(&vm.rt),
        None => meta,
    };
    let count = kwdict.map_or(0, dict::len);
    // The first range builds kwnames; the second is reused for both vectorcalls. Both
    // ranges remain rooted while descriptors, the body and the metaclass run Python.
    rooted(vm, count * 2 + 3, |vm, slots| {
        let (mut names, mut forwarded) = slots.split_at_mut(count);
        forwarded.set(0, name);
        forwarded.set(1, bases);
        if let Some(dictionary) = kwdict {
            let mut cursor = 0;
            for (index, (key, value)) in
                core::iter::from_fn(|| dict::next_item(dictionary, &mut cursor)).enumerate()
            {
                names.set(index, key);
                forwarded.set(2 + index, value);
            }
        }
        let kwnames = if count == 0 {
            Value::NONE
        } else {
            tuple::from_slice(&mut vm.rt, &names)?
        };
        build_in_namespace(vm, function, original, bases, meta, &mut forwarded, kwnames)
    })
}

/// Resolve each original non-type base exactly once, always passing the original tuple.
/// A JS class (`js`) extending a function rather than a class gets the function's base type
/// (`js_runtime::function_base`).
fn resolve_bases(vm: &mut VmThread, original: Value, original_items: &[Value], js: bool) -> PyResult<Value> {
    let bases = Gc::<Tuple>::downcast(original).expect("original bases are a tuple");
    let mut resolved: Option<Gc<List>> = None;
    for index in 0..tuple::len(bases) {
        let base = tuple::item(bases, index);
        let replacement = if js && crate::js_runtime::function_base::needs_base(&vm.rt, base) {
            let base = crate::js_runtime::function_base::base_for(&mut vm.rt, base)?;
            Some(tuple::from_slice(&mut vm.rt, &[base])?)
        } else if Gc::<Type>::downcast(base).is_some() {
            None
        } else {
            let key = vm.rt.name(Name::MroEntries);
            match attribute::getattr_opt(&mut vm.rt, base, key)? {
                Some(method) => Some(call::call_value(vm, method, &[original], Value::NONE)?),
                None => None,
            }
        };
        let Some(replacement) = replacement else {
            if let Some(list) = resolved {
                list::append(&mut vm.rt, list, base)?;
            }
            continue;
        };
        let Some(replacement) = Gc::<Tuple>::downcast(replacement) else {
            return Err(vm
                .rt
                .raise(Exc::TypeError, "__mro_entries__ must return a tuple"));
        };
        let list = if let Some(list) = resolved {
            list
        } else {
            let list = list::from_slice(&mut vm.rt, &original_items[..index])?;
            let list = Gc::<List>::downcast(list).expect("list::from_slice returns a list");
            resolved = Some(list);
            list
        };
        // Tuple subclasses contribute their actual elements, not an overridden iterator.
        for item in 0..tuple::len(replacement) {
            list::append(&mut vm.rt, list, tuple::item(replacement, item))?;
        }
    }
    match resolved {
        None => Ok(original),
        Some(list) => rooted(vm, list::len(list), |vm, slots| {
            for (index, slot) in slots.cells().iter().enumerate() {
                slot.set(list::item_at(list, index).expect("private list cannot shrink"));
            }
            tuple::from_slice(&mut vm.rt, slots)
        }),
    }
}

/// Prepare the namespace, execute the body, and invoke the metaclass with identical keywords.
fn build_in_namespace(
    vm: &mut VmThread,
    function: Gc<Function>,
    original: Value,
    bases: Value,
    meta: Value,
    forwarded: &mut abi::RootSlots<'_>,
    kwnames: Value,
) -> PyResult<Value> {
    let js_class_body = function.code().has_flags(CodeFlags::JS)
        && !function.code().has_flags(CodeFlags::OPTIMIZED);
    let prepare = vm.rt.name(Name::Prepare);
    let namespace = match attribute::getattr_opt(&mut vm.rt, meta, prepare)? {
        Some(prepare) => call::call_value(vm, prepare, &forwarded[..forwarded.len() - 1], kwnames)?,
        None => dict::new(&mut vm.rt)?,
    };
    // PyMapping_Check tests subscription, not the mapping pattern flag: sequences qualify.
    if vm.rt.type_of(namespace).slot(Slot::GetItem).is_none() {
        let owner = Gc::<Type>::downcast(meta).map_or_else(
            || "<metaclass>".to_owned(),
            |class| class.display_name().to_string(),
        );
        let actual = vm.rt.type_name(namespace).to_string();
        return Err(vm.rt.raise(
            Exc::TypeError,
            format_args!("{owner:.200}.__prepare__() must return a mapping, not {actual:.200}"),
        ));
    }
    let cell = call::run_with_locals(vm, function, namespace)?;
    if bases != original {
        let key = vm.rt.name(Name::OrigBases);
        container::setitem(&mut vm.rt, namespace, key, original)?;
    }
    let name = forwarded[0];
    for index in (2..forwarded.len() - 1).rev() {
        forwarded.set(index + 1, forwarded[index]);
    }
    forwarded.set(2, namespace);
    let class = call::call_value(vm, meta, forwarded, kwnames)?;
    if Gc::<Type>::downcast(class).is_some()
        && let Some(cell) = Gc::<ClosureCell>::downcast(cell)
    {
        let contents = cell.get();
        if contents != class {
            if contents.is_unbound() {
                let name = shown(&mut vm.rt, name)?;
                let class = shown(&mut vm.rt, class)?;
                return Err(vm.rt.raise(
                    Exc::RuntimeError,
                    format_args!(
                        "__class__ not set defining {name} as {class}. Was __classcell__ propagated to type.__new__?"
                    ),
                ));
            }
            let contents = shown(&mut vm.rt, contents)?;
            let name = shown(&mut vm.rt, name)?;
            let class = shown(&mut vm.rt, class)?;
            return Err(vm.rt.raise(
                Exc::TypeError,
                format_args!("__class__ set to {contents} defining {name} as {class}"),
            ));
        }
    }
    if js_class_body && let Some(ty) = Gc::<Type>::downcast(class) {
        let rt = &vm.rt;
        let init = Gc::<Str>::exact(rt.name(Name::Init)).expect("interned __init__ name");
        // A custom class factory may return an unrelated existing Python type.
        if meta == rt.ty(BuiltinType::Type).value(rt)
            || Gc::<Dict>::downcast(namespace)
                .and_then(|ns| dict::get_str(ns, init))
                .is_some_and(|init_value| mro::own_attribute(ty, init) == Some(init_value))
        {
            abi::rooted(&mut vm.rt, 2, |rt, roots| {
                roots.set(0, class);
                roots.set(1, cell);
                crate::js_runtime::mark_class(rt, ty, cell)
            })?;
        }
    }
    Ok(class)
}

/// The class `base` names: installed by Rust, or imported (`module`, then each segment of
/// `name`).
fn resolve_open_base(vm: &mut VmThread, base: PyBase) -> PyResult<Value> {
    match base {
        PyBase::Class(install) => install(vm),
        PyBase::Import { module, name } => {
            let module = intern::intern_static(&mut vm.rt, module)?;
            let mut found = crate::import::import_module(vm, module)?;
            for segment in name.split('.') {
                let key = intern::intern_static(&mut vm.rt, segment)?;
                found = attribute::getattr(&mut vm.rt, found, key)?;
            }
            Ok(found)
        }
    }
}

/// `namespace[key] = value` for an interned `key`.
fn define(vm: &mut VmThread, namespace: Value, key: &'static str, value: Value) -> PyResult<()> {
    let key = intern::intern_static(&mut vm.rt, key)?;
    container::setitem(&mut vm.rt, namespace, key, value)
}

/// Builds the class `class` describes as its upstream class statement builds it: the bases
/// resolved (`__mro_entries__` included), the metaclass (explicit, else the most derived of
/// the bases'), the namespace from its `__prepare__`, then `__module__`, `__qualname__`,
/// `__firstlineno__`, `__doc__`, the members in order and `__static_attributes__` stored
/// through the namespace's `__setitem__`, and finally `metaclass(name, bases, namespace)`,
/// whose `type.__new__` runs `__set_name__` and `__init_subclass__`. The methods' owner is
/// the new class once it exists.
///
/// # Errors
/// What any of those steps raises.
pub(crate) fn build_open(vm: &mut VmThread, class: &'static PyOpenClass) -> PyResult<Value> {
    let count = class.bases.len();
    let methods: usize = class.members.iter().map(|member| member.kind.methods()).sum();
    // Bases, then the original tuple, the resolved bases, the metaclass, the name and the
    // namespace, then each method descriptor until its owner is set.
    let (original, resolved, meta, name, namespace, first_method) =
        (count, count + 1, count + 2, count + 3, count + 4, count + 5);
    rooted(vm, first_method + methods, |vm, slots| {
        for (index, &base) in class.bases.iter().enumerate() {
            let base = resolve_open_base(vm, base)?;
            slots.set(index, base);
        }
        let bases = tuple::from_slice(&mut vm.rt, &slots[..count])?;
        slots.set(original, bases);
        let bases = resolve_bases(vm, slots[original], &slots[..count], false)?;
        slots.set(resolved, bases);
        let bases_tuple = Gc::<Tuple>::downcast(bases).expect("resolved bases are a tuple");
        let explicit = match class.metaclass {
            Some(metaclass) => Some(resolve_open_base(vm, metaclass)?),
            None => None,
        };
        let metaclass = explicit.unwrap_or_else(|| {
            let ty = if tuple::len(bases_tuple) == 0 {
                vm.rt.ty(BuiltinType::Type)
            } else {
                vm.rt.type_of(tuple::item(bases_tuple, 0))
            };
            ty.value(&vm.rt)
        });
        slots.set(meta, metaclass);
        let metaclass = match Gc::<Type>::downcast(metaclass) {
            Some(ty) => mro::calculate_metaclass(&mut vm.rt, ty, bases_tuple)?.value(&vm.rt),
            None => metaclass,
        };
        slots.set(meta, metaclass);
        let short = class.qualname.rsplit('.').next().unwrap_or(class.qualname);
        let short = intern::intern_static(&mut vm.rt, short)?;
        slots.set(name, short);
        let prepare = vm.rt.name(Name::Prepare);
        let created = match attribute::getattr_opt(&mut vm.rt, slots[meta], prepare)? {
            Some(prepare) => call::call_value(vm, prepare, &[slots[name], slots[resolved]], Value::NONE)?,
            None => dict::new(&mut vm.rt)?,
        };
        slots.set(namespace, created);
        if vm.rt.type_of(created).slot(Slot::GetItem).is_none() {
            let owner = Gc::<Type>::downcast(slots[meta]).map_or_else(
                || "<metaclass>".to_owned(),
                |ty| ty.display_name().to_string(),
            );
            let actual = vm.rt.type_name(created).to_string();
            return Err(vm.rt.raise(
                Exc::TypeError,
                format_args!("{owner:.200}.__prepare__() must return a mapping, not {actual:.200}"),
            ));
        }
        let module = intern::intern_static(&mut vm.rt, class.module)?;
        define(vm, created, "__module__", module)?;
        let qualname = string::from_str(&mut vm.rt, class.qualname)?;
        define(vm, created, "__qualname__", qualname)?;
        if let Some(line) = class.firstlineno {
            let line = objects::int::from_i64(&mut vm.rt, i64::from(line))?;
            define(vm, created, "__firstlineno__", line)?;
        }
        if let Some(doc) = class.doc {
            let doc = string::from_str(&mut vm.rt, doc)?;
            define(vm, created, "__doc__", doc)?;
        }
        let mut next = first_method;
        for member in class.members {
            let value = match member.kind {
                PyMemberKind::Method(def) => {
                    let method = descr::new_open_method(&mut vm.rt, def)?;
                    slots.set(next, method);
                    next += 1;
                    method
                }
                PyMemberKind::ClassMethod(def) | PyMemberKind::New(def) | PyMemberKind::Static(def) => {
                    let function = descr::new_open_method(&mut vm.rt, def)?;
                    slots.set(next, function);
                    next += 1;
                    let qualname = format!("{}.{}", class.qualname, member.name);
                    let qualname = string::from_str(&mut vm.rt, &qualname)?;
                    let module = intern::intern_static(&mut vm.rt, class.module)?;
                    let class_method = matches!(member.kind, PyMemberKind::ClassMethod(_));
                    descr::new_open_wrapper(&mut vm.rt, slots[next - 1], class_method, module, qualname)?
                }
                PyMemberKind::Property { get, set } => {
                    let getter = descr::new_open_method(&mut vm.rt, get)?;
                    slots.set(next, getter);
                    next += 1;
                    if let Some(set) = set {
                        let setter = descr::new_open_method(&mut vm.rt, set)?;
                        slots.set(next, setter);
                        next += 1;
                    }
                    let accessors = &slots[next - 1 - usize::from(set.is_some())..next];
                    let property = vm.rt.ty(BuiltinType::Property).value(&vm.rt);
                    call::call_value(vm, property, accessors, Value::NONE)?
                }
                PyMemberKind::Value(make) => make(&mut vm.rt)?,
                PyMemberKind::Same(earlier) => {
                    let key = intern::intern_static(&mut vm.rt, earlier)?;
                    container::getitem(&mut vm.rt, slots[namespace], key)?
                }
            };
            // The namespace keeps the value from here on; its aliases name the same object.
            define(vm, slots[namespace], member.name, value)?;
            for &alias in member.aliases {
                define(vm, slots[namespace], alias, value)?;
            }
        }
        let fields = abi::rooted(&mut vm.rt, class.fields.len(), |rt, names| {
            for (index, &field) in class.fields.iter().enumerate() {
                let field = intern::intern_static(rt, field)?;
                names.set(index, field);
            }
            tuple::from_slice(rt, names)
        })?;
        define(vm, slots[namespace], "__static_attributes__", fields)?;
        if slots[resolved] != slots[original] {
            let key = vm.rt.name(Name::OrigBases);
            container::setitem(&mut vm.rt, slots[namespace], key, slots[original])?;
        }
        let made = call::call_value(vm, slots[meta], &[slots[name], slots[resolved], slots[namespace]], Value::NONE)?;
        if let Some(ty) = Gc::<Type>::downcast(made) {
            for index in first_method..next {
                descr::set_method_owner(&vm.rt, slots[index], ty);
            }
        }
        Ok(made)
    })
}

/// An owned, precision-limited repr, matching CPython's `%.200R` error arguments.
fn shown(rt: &mut Rt, value: Value) -> PyResult<String> {
    let value = repr::repr(rt, value)?;
    let text = Gc::<Str>::downcast(value).expect("repr returns a string");
    let mut result = String::new();
    for point in string::code_points(text).take(200) {
        result.push(char::from_u32(point).unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    Ok(result)
}

// Only immutable Rust metadata is global. In particular, no descriptor Value or owner type
// can outlive its VM here. Every bootstrapped runtime uses this same static definition.
static ORIGINAL_SUPER_INIT: OnceLock<&'static MethodDef> = OnceLock::new();

static SUPER_METHODS: &[MethodDef] =
    &[
        MethodDef::method("__init__", NativeFn::Keywords(super_init))
            .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
    ];

/// Install frame-aware `super.__init__`, retaining its original native definition once.
pub fn install(vm: &mut VmThread) -> PyResult<()> {
    if ORIGINAL_SUPER_INIT.get().is_none() {
        let original = vm
            .rt
            .ty(BuiltinType::Super)
            .slot(Slot::Init)
            .and_then(descr::native_def)
            .expect("bootstrapped super.__init__ is a native method");
        let _ = ORIGINAL_SUPER_INIT.set(original);
    }
    vm.install_methods(BuiltinType::Super, SUPER_METHODS)
}

/// Saves the bootstrapped `super.__init__` definition for [`install`]'s replacement in a
/// process whose interpreter came from a heap image (ADR 0213): the image holds the
/// replacement, and this process-wide record is not in it.
pub fn restore_process_state(vm: &VmThread) {
    if ORIGINAL_SUPER_INIT.get().is_none()
        && let Some(original) = vm
            .rt
            .builtin_methods(BuiltinType::Super)
            .iter()
            .find(|def| def.name == "__init__")
    {
        let _ = ORIGINAL_SUPER_INIT.set(original);
    }
}

/// Fill zero-argument `super` from the published Python caller, then use native supercheck.
fn super_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let original = ORIGINAL_SUPER_INIT
        .get()
        .expect("class::install saved super.__init__");
    let MethodKind::Method(NativeFn::Keywords(initialize)) = original.kind else {
        unreachable!("the original super initializer accepts vectorcall arguments");
    };
    if !args.is_empty()
        || Gc::<Tuple>::downcast(kwnames).is_some_and(|names| tuple::len(names) != 0)
    {
        return initialize(rt, this, args, kwnames);
    }
    // SAFETY: VM-installed native methods receive the Rt prefix of a live VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let base = vm.rt.th.base;
    // SAFETY: the published frame, including the bottom sentinel, has a complete header.
    let function = unsafe { frame::header(base, FUNC_SLOT) };
    let Some(function) = Gc::<Function>::exact(function) else {
        return Err(vm.rt.raise(Exc::RuntimeError, "super(): no current frame"));
    };
    let code = function.code();
    if code.argcount() == 0 {
        return Err(vm.rt.raise(Exc::RuntimeError, "super(): no arguments"));
    }
    let first_slot = code.param_base();
    // SAFETY: nonzero argcount guarantees the first positional parameter's frame slot.
    let mut first = unsafe { *base.add(first_slot) };
    let first_is_cell = code
        .cells()
        .iter()
        .any(|cell| matches!(cell.source, CellSource::Slot(slot) if slot as usize == first_slot));
    if first_is_cell && let Some(cell) = Gc::<ClosureCell>::downcast(first) {
        first = cell.get();
    }
    if first.is_unbound() {
        return Err(vm.rt.raise(Exc::RuntimeError, "super(): arg[0] deleted"));
    }
    let class_name = Gc::<Str>::downcast(vm.rt.name(Name::Class)).expect("an interned name");
    for cell in code.cells() {
        // CPython searches free variables only; a local named __class__ does not qualify.
        let CellSource::Closure(index) = cell.source else {
            continue;
        };
        let name = Gc::<Str>::downcast(code.name_at(cell.name)).expect("a code name");
        if !string::eq(name, class_name) {
            continue;
        }
        let closure = Gc::<Tuple>::downcast(function.closure());
        let cell = closure
            .and_then(|closure| tuple::item_at(closure, index as usize))
            .and_then(Gc::<ClosureCell>::downcast);
        let Some(cell) = cell else {
            return Err(vm
                .rt
                .raise(Exc::RuntimeError, "super(): bad __class__ cell"));
        };
        let class = cell.get();
        if class.is_unbound() {
            return Err(vm
                .rt
                .raise(Exc::RuntimeError, "super(): empty __class__ cell"));
        }
        if Gc::<Type>::downcast(class).is_none() {
            return Err(vm.rt.raise(
                Exc::RuntimeError,
                format_args!(
                    "super(): __class__ is not a type ({})",
                    vm.rt.type_name(class)
                ),
            ));
        }
        return initialize(&mut vm.rt, this, &[class, first], Value::NONE);
    }
    Err(vm
        .rt
        .raise(Exc::RuntimeError, "super(): __class__ cell not found"))
}
