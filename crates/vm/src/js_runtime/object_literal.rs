//! Object literal operations that are not calls to user-visible `Object` methods.

use abi::{Value, rooted};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::runtime::{is_lazy_import, try_rooted};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, instance, typeops};

use super::{
    JS_OBJECT_PROTO_KEY, JS_PROTO_DICT_TYPE, PROTO_FIELD, call_this, canonical_index,
    is_js_object, is_proto_dict, js_to_string, name, new_proto_dict_rt, ops_helpers,
    own_keys, proto_dict_proto, registered, state_rt, type_error, type_rt, vm_of,
};
use crate::function::{self, Function, FunctionField};
use crate::registry::TypeKey;
use crate::state::VmThread;

/// Distinct from `JsProtoDict`, so native dict loads and stores can reject accessors by type.
static JS_ACCESSOR_DICT_TYPE: TypeKey = TypeKey::new("JsAccessorDict");
const ACCESSORS_FIELD: u32 = PROTO_FIELD + 1;

pub(super) static SPREAD: MethodDef = MethodDef::method(
    "_js_object_spread",
    NativeFn::Positional { min: 2, max: 2, f: spread },
);
pub(super) static DEFINE: MethodDef = MethodDef::method(
    "_js_object_define",
    NativeFn::Positional { min: 4, max: 4, f: define },
);
pub(super) static WITH_PROTO: MethodDef = MethodDef::method(
    "_js_object_with_proto",
    NativeFn::Positional { min: 2, max: 2, f: with_proto },
);

pub(super) fn install_type(vm: &mut VmThread) -> PyResult<()> {
    let base = registered(&mut vm.rt, &JS_PROTO_DICT_TYPE)?;
    let mut layout = base.layout();
    layout.fields += 1;
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "JsAccessorDict",
            module: "js",
            doc: Some("A JavaScript object literal with accessor properties."),
            layout,
            flags: TypeFlags::NONE,
            methods: &[],
        },
        &[base],
    )?;
    vm.register_type(&JS_ACCESSOR_DICT_TYPE, ty);
    Ok(())
}

fn is_accessor_dict(rt: &Rt, value: Value) -> bool {
    Gc::<Dict>::exact(value).is_none()
        && type_rt(rt, &JS_ACCESSOR_DICT_TYPE)
            .is_some_and(|ty| ty.as_ptr() == rt.type_of(value).as_ptr())
}

fn accessors(rt: &Rt, object: Value) -> Option<Gc<Dict>> {
    if !is_accessor_dict(rt, object) {
        return None;
    }
    Gc::<Dict>::exact(instance::field(rt, object, ACCESSORS_FIELD))
}

fn own_accessor(rt: &mut Rt, object: Value, key: Value) -> PyResult<Option<[Value; 2]>> {
    let Some(table) = accessors(rt, object) else { return Ok(None) };
    let Some(pair) = dict::lookup(rt, table, key)?.and_then(Gc::<Tuple>::exact) else {
        return Ok(None);
    };
    let entries = tuple::as_slice(&pair);
    Ok(Some([entries[0], entries[1]]))
}

pub(super) fn remove_accessor(rt: &mut Rt, object: Value, key: Value) -> PyResult<()> {
    if let Some(table) = accessors(rt, object)
        && dict::lookup(rt, table, key)?.is_some()
    {
        dict::delitem(rt, table, key)?;
    }
    Ok(())
}

/// Reads one already located own property, with the original receiver for an inherited getter.
pub(super) fn read_property(
    rt: &mut Rt,
    holder: Value,
    receiver: Value,
    key: Value,
    value: Value,
) -> PyResult<Value> {
    if value.is_undefined()
        && let Some([get, _]) = own_accessor(rt, holder, key)?
        && !get.is_undefined()
    {
        return rooted(rt, 2, |rt, roots| {
            roots.set(0, get);
            roots.set(1, receiver);
            call_this(rt, get, receiver, &[])
        });
    }
    Ok(value)
}

/// Assignment may call a setter; literal data definition always replaces the own property.
pub(super) fn set_dict_property(
    rt: &mut Rt,
    storage: Gc<Dict>,
    object: Value,
    key: Value,
    value: Value,
) -> PyResult<()> {
    if Gc::<Dict>::exact(object).is_some() {
        return dict::set_js_property(rt, storage, key, value);
    }
    if !is_proto_dict(rt, object) {
        return dict::setitem(rt, storage, key, value);
    }
    let mut holder = object;
    let mut table = storage;
    for _ in 0..ops_helpers::MAX_CHAIN {
        if let Some(current) = dict::lookup(rt, table, key)? {
            if current.is_undefined()
                && let Some([_, set]) = own_accessor(rt, holder, key)?
            {
                if set.is_undefined() {
                    return Err(type_error(rt, "Cannot set a property which has only a getter"));
                }
                rooted(rt, 3, |rt, roots| {
                    roots.set(0, set);
                    roots.set(1, object);
                    roots.set(2, value);
                    call_this(rt, set, object, &[value])
                })?;
                return Ok(());
            }
            return dict::set_js_property(rt, storage, key, value);
        }
        holder = proto_dict_proto(rt, holder);
        if !is_proto_dict(rt, holder) {
            // A plain dict and its default prototype cannot hold accessor metadata.
            return dict::set_js_property(rt, storage, key, value);
        }
        table = Gc::<Dict>::downcast(holder).expect("JS prototype dictionary");
    }
    Err(type_error(rt, "Cyclic __proto__ value"))
}

fn create_data(rt: &mut Rt, target: Gc<Dict>, key: Value, value: Value) -> PyResult<()> {
    dict::set_js_property(rt, target, key, value)?;
    remove_accessor(rt, target.value(rt), key)
}

/// Canonical integer keys precede all other strings; `2**32 - 1` is not an index.
fn array_index(key: Value) -> Option<u32> {
    canonical_index(key)
        .and_then(|index| u32::try_from(index).ok())
        .filter(|&index| index != u32::MAX)
}

/// Snapshot the keys, not the values: a getter can delete or redefine a later property.
/// Keep both the original keys (Python interop) and their JS string forms rooted.
pub(super) fn visit_dict_keys(
    rt: &mut Rt,
    storage: Gc<Dict>,
    include_symbol: bool,
    mut visit: impl FnMut(&mut Rt, Value, Value) -> PyResult<()>,
) -> PyResult<()> {
    let count = dict::len(storage);
    try_rooted(rt, 2 * count, |rt, roots| {
        let mut cursor = 0;
        for i in 0..count {
            let (key, _) = dict::next_item(storage, &mut cursor).expect("snapshot of unmutated dict");
            roots.set(i, key);
        }
        let mut indices = Vec::new();
        for i in 0..count {
            let original = roots[i];
            if super::symbols::is_symbol_value(original) {
                roots.set(count + i, Value::NONE);
                continue;
            }
            let key = js_to_string(rt, original)?;
            roots.set(count + i, key);
            if let Some(index) = array_index(key) {
                indices.push((index, i));
            }
        }
        indices.sort_unstable();
        for (_, i) in indices {
            visit(rt, roots[i], roots[count + i])?;
        }
        for i in 0..count {
            let key = roots[count + i];
            if !key.is_none() && array_index(key).is_none() {
                visit(rt, roots[i], key)?;
            }
        }
        if include_symbol {
            for i in 0..count {
                let key = roots[i];
                if super::symbols::is_symbol_value(key) {
                    visit(rt, key, key)?;
                }
            }
        }
        Ok(())
    })
}

fn spread(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (object, source) = (args[0], args[1]);
    let target = Gc::<Dict>::downcast(object).expect("object spread target is a dict");
    if source.is_none() || source.is_undefined() {
        return Ok(object);
    }
    if let Some(storage) = Gc::<Dict>::downcast(source) {
        spread_dict(rt, target, source, storage)?;
    } else if let Some(items) = Gc::<List>::exact(source) {
        rooted(rt, 1, |rt, roots| {
            for i in 0..list::len(items) {
                if !list::has_own_index(items, i) {
                    continue;
                }
                let value = list::item_at(items, i).expect("spread from an existing array index");
                let key = ops_helpers::integer_to_string(rt, i as i64)?;
                roots.set(0, key);
                create_data(rt, target, key, value)?;
            }
            Ok(())
        })?;
    } else if let Some(text) = Gc::<Str>::exact(source) {
        spread_string(rt, target, text)?;
    } else if !ops_helpers::is_primitive(source) {
        rooted(rt, 2, |rt, roots| {
            let keys = own_keys(rt, source)?;
            roots.set(0, keys.value(rt));
            for i in 0..list::len(keys) {
                let key = list::item_at(keys, i).expect("own key snapshot index");
                let value = ops_helpers::get_prop(rt, source, key)?;
                roots.set(1, value);
                create_data(rt, target, key, value)?;
            }
            Ok(())
        })?;
    }
    Ok(object)
}

fn spread_dict(rt: &mut Rt, target: Gc<Dict>, source: Value, storage: Gc<Dict>) -> PyResult<()> {
    // Ordinary string-keyed dictionaries have neither a callback nor a reordering step.
    if !is_accessor_dict(rt, source) {
        let mut cursor = 0;
        let mut next = dict::next_item(storage, &mut cursor);
        while let Some((key, value)) = next {
            if !key.is_str() || array_index(key).is_some() || is_lazy_import(value) {
                break;
            }
            next = dict::next_item(storage, &mut cursor);
        }
        if next.is_none() {
            cursor = 0;
            while let Some((key, value)) = dict::next_item(storage, &mut cursor) {
                create_data(rt, target, key, value)?;
            }
            return Ok(());
        }
    }
    rooted(rt, 1, |rt, roots| {
        visit_dict_keys(rt, storage, true, |rt, original, key| {
            let Some(value) = dict::lookup(rt, storage, original)? else { return Ok(()) };
            let value = read_property(rt, source, source, key, value)?;
            roots.set(0, value);
            create_data(rt, target, key, value)
        })
    })
}

fn spread_string(rt: &mut Rt, target: Gc<Dict>, text: Gc<Str>) -> PyResult<()> {
    rooted(rt, 2, |rt, roots| {
        let mut index = 0;
        for point in string::code_points(text) {
            let pair;
            let units = if point <= 0xffff {
                core::slice::from_ref(&point)
            } else {
                pair = [0xd800 + ((point - 0x10000) >> 10), 0xdc00 + (point & 0x3ff)];
                &pair
            };
            for &unit in units {
                let key = ops_helpers::integer_to_string(rt, index)?;
                roots.set(0, key);
                let value = string::from_code_points(rt, &[unit])?;
                roots.set(1, value);
                create_data(rt, target, key, value)?;
                index += 1;
            }
        }
        Ok(())
    })
}

fn with_proto(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (object, proto) = (args[0], args[1]);
    if !proto.is_none() && !is_js_object(proto) {
        return Ok(object);
    }
    if is_proto_dict(rt, object) {
        instance::set_field(rt, object, PROTO_FIELD, proto);
        return Ok(object);
    }
    if proto == state_rt(rt, &JS_OBJECT_PROTO_KEY) {
        return Ok(object);
    }
    let target = new_proto_dict_rt(rt, proto)?;
    copy_literal(rt, object, target)
}

/// Copy raw own entries (only unpublished literals enter here, so no getter or setter runs).
fn copy_literal(rt: &mut Rt, source: Value, target: Value) -> PyResult<Value> {
    let source = Gc::<Dict>::downcast(source).expect("object definition source is a dict");
    let storage = Gc::<Dict>::downcast(target).expect("object definition target is a dict");
    rooted(rt, 1, |rt, roots| {
        roots.set(0, target);
        let mut cursor = 0;
        while let Some((key, value)) = dict::next_item(source, &mut cursor) {
            dict::set_js_property(rt, storage, key, value)?;
        }
        Ok(target)
    })
}

fn define(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (object, key, value, flags) = (args[0], args[1], args[2], args[3].as_int());
    if key.is_str() || super::symbols::is_symbol_value(key) {
        return define_property(rt, object, key, value, flags);
    }
    rooted(rt, 1, |rt, roots| {
        let key = js_to_string(rt, key)?;
        roots.set(0, key);
        define_property(rt, object, key, value, flags)
    })
}

fn define_property(rt: &mut Rt, object: Value, key: Value, value: Value, flags: i64) -> PyResult<Value> {
    let kind = flags & 3;
    if flags & 4 != 0
        && let Some(function) = Gc::<Function>::exact(value)
    {
        let key_name = if super::symbols::is_symbol_value(key) {
            super::symbols::function_name(rt, key)?
        } else {
            key
        };
        let key_name = if kind == 0 {
            key_name
        } else {
            rooted(rt, 1, |rt, roots| {
                roots.set(0, key_name);
                let prefix = name(rt, if kind == 1 { "get " } else { "set " })?;
                string::concat(rt, Gc::<Str>::exact(prefix).unwrap(), Gc::<Str>::exact(key_name).unwrap())
            })?
        };
        function::set_field(vm_of(rt), function, FunctionField::Name, key_name);
    }
    if kind == 0 {
        let target = Gc::<Dict>::downcast(object).expect("object definition target is a dict");
        create_data(rt, target, key, value)?;
        return Ok(object);
    }
    rooted(rt, 2, |rt, roots| {
        let object = if is_accessor_dict(rt, object) {
            object
        } else {
            let proto = if is_proto_dict(rt, object) {
                proto_dict_proto(rt, object)
            } else {
                state_rt(rt, &JS_OBJECT_PROTO_KEY)
            };
            let ty = registered(rt, &JS_ACCESSOR_DICT_TYPE)?;
            let target = dict::new_with_type(rt, ty)?.value(rt);
            instance::set_field(rt, target, PROTO_FIELD, proto);
            copy_literal(rt, object, target)?
        };
        roots.set(0, object);
        let mut pair = own_accessor(rt, object, key)?.unwrap_or([Value::UNDEFINED; 2]);
        pair[(kind - 1) as usize] = value;
        let pair = tuple::from_slice(rt, &pair)?;
        roots.set(1, pair);
        let table = match accessors(rt, object) {
            Some(table) => table,
            None => {
                let new = dict::new(rt)?;
                instance::set_field(rt, object, ACCESSORS_FIELD, new);
                Gc::<Dict>::exact(new).expect("fresh accessors table")
            }
        };
        let target = Gc::<Dict>::downcast(object).expect("object definition target is a dict");
        dict::setitem(rt, target, key, Value::UNDEFINED)?;
        dict::setitem(rt, table, key, pair)?;
        Ok(object)
    })
}
