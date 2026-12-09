//! Hash-once cache keys and GC-traced circular LRU links.

use super::*;

const FUNC: usize = 0;
const MAXSIZE: usize = 1;
const TYPED: usize = 2;
const INFO: usize = 3;
const CACHE: usize = 4;
const HITS: usize = 5;
const MISSES: usize = 6;
const ROOT_PREV: usize = 7;
const ROOT_NEXT: usize = 8;
const DICT: usize = 9;
const PREV: usize = 0;
const NEXT: usize = 1;
const KEY: usize = 2;
const RESULT: usize = 3;
// Split a cached i64 into two immediate ints: storing a full hash as a Python
// integer would otherwise allocate a bigint on many ordinary cache misses.
const HASH_LOW: usize = 4;
const HASH_HIGH: usize = 5;

/// Installs the cache wrapper and its private link type.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    install_type(
        vm,
        &LRU_LINK_TYPE,
        "_lru_list_elem",
        instance::layout(6),
        TypeFlags::NONE,
        &[],
        None,
    )?;
    let layout = InstanceLayout {
        dict_field: DICT as u16,
        ..instance::layout(10)
    };
    let class = install_type(
        vm,
        &LRU_CACHE_TYPE,
        "_lru_cache_wrapper",
        layout,
        TypeFlags::METHOD_DESCRIPTOR.union(TypeFlags::SUPPORTS_WEAKREF),
        METHODS,
        Some(
            "Create a cached callable that wraps another function.\n\nuser_function:      the function being cached\n\nmaxsize:  0         for no caching\n          None      for unlimited cache size\n          n         for a bounded cache\n\ntyped:    False     cache f(3) and f(3.0) as identical calls\n          True      cache f(3) and f(3.0) as distinct calls\n\ncache_info_type:    namedtuple class with the fields:\n                        hits misses currsize maxsize\n",
        ),
    )?;
    let value = class.value(&vm.rt);
    crate::module::add(vm, module, "_lru_cache_wrapper", value)
}
fn new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [function, maxsize, typed, info] = parse(
        rt,
        "lru_cache",
        args,
        names,
        ["user_function", "maxsize", "typed", "cache_info_type"],
        0,
        4,
    )?;
    // PyArg's p converter runs before checking the callable and maxsize.
    let typed = Value::from_bool(number::truthy(rt, typed)?);
    if !callable(rt, function) {
        return Err(rt.raise(Exc::TypeError, "the first argument must be callable"));
    }
    let maxsize = if maxsize.is_none() {
        Value::NONE
    } else {
        if rt.type_of(maxsize).slot(Slot::Index).is_none() {
            return Err(rt.raise(Exc::TypeError, "maxsize should be integer or None"));
        }
        let index = number::index(rt, maxsize)?;
        let Some(index) = int::to_i64(index) else {
            return Err(rt.raise(
                Exc::OverflowError,
                format!(
                    "cannot fit '{}' into an index-sized integer",
                    rt.type_name(maxsize)
                ),
            ));
        };
        int::from_i64(rt, index.max(0))?
    };
    let cache = dict::new(rt)?;
    let this = new_instance(rt, class)?;
    set(rt, this, FUNC, function);
    set(rt, this, MAXSIZE, maxsize);
    set(rt, this, TYPED, typed);
    set(rt, this, INFO, info);
    set(rt, this, CACHE, cache);
    set(rt, this, HITS, Value::int(0).expect("zero"));
    set(rt, this, MISSES, Value::int(0).expect("zero"));
    set(rt, this, ROOT_PREV, this);
    set(rt, this, ROOT_NEXT, this);
    Ok(this)
}
fn cache(rt: &Rt, this: Value) -> Gc<dict::Dict> {
    Gc::<dict::Dict>::exact(field(rt, this, CACHE)).expect("LRU cache dict")
}
fn increment(rt: &mut Rt, this: Value, index: usize) -> PyResult<()> {
    let value = int::to_i64(field(rt, this, index))
        .expect("cache counter")
        .wrapping_add(1);
    let value = int::from_i64(rt, value)?;
    set(rt, this, index, value);
    Ok(())
}
fn make_key(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = keyword_count(names);
    let positional = args.len() - keywords;
    let typed = field(rt, this, TYPED) == Value::TRUE;
    if !typed
        && keywords == 0
        && positional == 1
        && (rt.is_exact(args[0], BuiltinType::Int) || rt.is_exact(args[0], BuiltinType::Str))
    {
        return Ok(args[0]);
    }
    let length = positional
        + if keywords == 0 { 0 } else { keywords * 2 + 1 }
        + if typed { args.len() } else { 0 };
    let marker = state(rt, &KEYWORD_MARK);
    rooted(rt, length, |rt, values| {
        values.copy_from_slice(0, &args[..positional]);
        let mut cursor = positional;
        if keywords != 0 {
            values.set(cursor, marker);
            cursor += 1;
            for index in 0..keywords {
                values.set(cursor, keyword(names, index));
                values.set(cursor + 1, args[positional + index]);
                cursor += 2;
            }
        }
        if typed {
            for &value in args {
                values.set(cursor, rt.type_of(value).value(rt));
                cursor += 1;
            }
        }
        tuple::from_slice(rt, values)
    })
}
fn set_link(rt: &Rt, root: Value, link: Value, direction: usize, value: Value) {
    set(
        rt,
        link,
        if root == link {
            ROOT_PREV + direction
        } else {
            direction
        },
        value,
    );
}
fn set_hash(rt: &Rt, link: Value, hash: i64) {
    set(
        rt,
        link,
        HASH_LOW,
        Value::int(i64::from(hash as u32)).expect("32-bit low hash"),
    );
    set(
        rt,
        link,
        HASH_HIGH,
        Value::int(hash >> 32).expect("32-bit high hash"),
    );
}
fn link_hash(rt: &Rt, link: Value) -> i64 {
    let low = int::to_i64(field(rt, link, HASH_LOW)).expect("low hash");
    let high = int::to_i64(field(rt, link, HASH_HIGH)).expect("high hash");
    (high << 32) | low
}
fn extract(rt: &Rt, root: Value, link: Value) {
    let prev = field(rt, link, PREV);
    let next = field(rt, link, NEXT);
    set_link(rt, root, prev, NEXT, next);
    set_link(rt, root, next, PREV, prev);
}
fn append(rt: &Rt, root: Value, link: Value) {
    let last = field(rt, root, ROOT_PREV);
    set_link(rt, root, last, NEXT, link);
    set(rt, root, ROOT_PREV, link);
    set(rt, link, PREV, last);
    set(rt, link, NEXT, root);
}
fn prepend(rt: &Rt, root: Value, link: Value) {
    let first = field(rt, root, ROOT_NEXT);
    set_link(rt, root, first, PREV, link);
    set(rt, root, ROOT_NEXT, link);
    set(rt, link, PREV, root);
    set(rt, link, NEXT, first);
}
fn invoke(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let maxsize = field(rt, this, MAXSIZE);
    if maxsize == Value::int(0).expect("zero") {
        increment(rt, this, MISSES)?;
        return rt.call_kw(field(rt, this, FUNC), args, names);
    }
    let key = make_key(rt, this, args, names)?;
    let hash = hashing::hash(rt, key)?;
    let mapping = cache(rt, this);
    if let Some(value) = dict::lookup_known_hash(rt, mapping, key, hash)? {
        if maxsize.is_none() {
            increment(rt, this, HITS)?;
            return Ok(value);
        }
        // The newest link is already where a hit moves it.
        if field(rt, value, NEXT) != this {
            extract(rt, this, value);
            append(rt, this, value);
        }
        let result = field(rt, value, RESULT);
        increment(rt, this, HITS)?;
        return Ok(result);
    }
    increment(rt, this, MISSES)?;
    let result = rt.call_kw(field(rt, this, FUNC), args, names)?;
    if maxsize.is_none() {
        // Unbounded caches intentionally overwrite a value inserted reentrantly.
        dict::setitem_known_hash(rt, mapping, key, result, hash)?;
        return Ok(result);
    }
    // A recursive invocation may already have filled this key; bounded caches
    // return our computed result without replacing or moving that recursive entry.
    if dict::lookup_known_hash(rt, mapping, key, hash)?.is_some() {
        return Ok(result);
    }
    let maximum = int::to_i64(maxsize).expect("bounded maxsize") as usize;
    if dict::len(mapping) < maximum || field(rt, this, ROOT_NEXT) == this {
        let class = native_type(rt, &LRU_LINK_TYPE);
        let link = instance::new(rt, class)?;
        set(rt, link, KEY, key);
        set(rt, link, RESULT, result);
        set_hash(rt, link, hash);
        // Insertion may execute equality and reenter. Do not publish the link in
        // the recency list until insertion succeeded, matching CPython's order.
        dict::setitem_known_hash(rt, mapping, key, link, hash)?;
        append(rt, this, link);
        return Ok(result);
    }
    let link = field(rt, this, ROOT_NEXT);
    extract(rt, this, link);
    let oldkey = field(rt, link, KEY);
    let oldhash = link_hash(rt, link);
    match dict::pop_known_hash(rt, mapping, oldkey, oldhash) {
        Err(error) => {
            prepend(rt, this, link);
            return Err(error);
        }
        Ok(None) => return Ok(result),
        Ok(Some(_)) => {}
    }
    // Keep evicted objects rooted until every link and dictionary invariant has
    // been restored. Finalizers must never observe a half-reused cache link.
    let oldresult = field(rt, link, RESULT);
    rooted(rt, 2, |rt, roots| {
        roots.set(0, oldkey);
        roots.set(1, oldresult);
        set(rt, link, KEY, key);
        set(rt, link, RESULT, result);
        set_hash(rt, link, hash);
        dict::setitem_known_hash(rt, mapping, key, link, hash)?;
        append(rt, this, link);
        Ok(result)
    })
}
fn info(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let size = dict::len(cache(rt, this));
    let size = int::from_i128(rt, size as i128)?;
    rt.call(
        field(rt, this, INFO),
        &[
            field(rt, this, HITS),
            field(rt, this, MISSES),
            field(rt, this, MAXSIZE),
            size,
        ],
    )
}
fn clear(rt: &mut Rt, this: Value) -> PyResult<Value> {
    set(rt, this, ROOT_PREV, this);
    set(rt, this, ROOT_NEXT, this);
    set(rt, this, HITS, Value::int(0).expect("zero"));
    set(rt, this, MISSES, Value::int(0).expect("zero"));
    let mapping = cache(rt, this);
    dict::clear(rt, mapping);
    Ok(Value::NONE)
}
fn reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = rt.name(objects::Name::QualName);
    attribute::getattr(rt, this, name)
}
const fn copy(_: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    Ok(this)
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)).with_doc("__new__($type, *args, **kwargs)\n--\n\nCreate and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__call__", NativeFn::Keywords(invoke)).with_doc("__call__($self, /, *args, **kwargs)\n--\n\nCall self as a function."),
    MethodDef::method("__get__", NativeFn::Positional { min: 1, max: 2, f: bind_descriptor }).with_doc("__get__($self, instance, owner=None, /)\n--\n\nReturn an attribute of instance, which is of type owner."),
    MethodDef::method("cache_info", NativeFn::NoArgs(info)).with_doc("cache_info($self, /)\n--\n\nReport cache statistics"),
    MethodDef::method("cache_clear", NativeFn::NoArgs(clear)).with_doc("cache_clear($self, /)\n--\n\nClear the cache and cache statistics"),
    MethodDef::method("__reduce__", NativeFn::NoArgs(reduce)),
    MethodDef::method("__copy__", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: copy }),
    MethodDef::method("__deepcopy__", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: copy }),
    MethodDef::getset("__dict__", namespace_get, namespace_set),
];
