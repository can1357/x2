//! Exact native definitions and no-callback entry points for JS trace leaves.

use abi::Value;
use objects::descr::{NativeEntry, native_entry};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::{Gc, MethodDef, PyResult, Rt, Type};

use super::{collections, globals, protos, weak_collections};

pub use super::collections::Pick as IteratorPick;
use super::collections::TableStep;

/// A supported JS builtin, identified by its immutable definition, not a property name.
#[allow(missing_docs)]
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum JsLeaf {
    Sqrt,
    Sin,
    Cos,
    Floor,
    Ceil,
    Round,
    Abs,
    Min,
    Max,
    Imul,
    Clz32,
    Trunc,
    Fround,
    ArrayPush,
    ArrayPop,
    ArrayJoin,
    ArraySlice,
    ArrayIndexOf,
    StringCharCodeAt,
    StringCodePointAt,
    StringIndexOf,
    StringSlice,
    ObjectKeys,
    ObjectIs,
    ObjectHasOwn,
    ObjectHasOwnProperty,
    DeepEquals,
    MapGet,
    MapSet,
    MapHas,
    MapDelete,
    /// A counter step on a `Map`'s table, which no method is: `map.set(key, (map.get(key) ??
    /// 0) + 1)` and its spellings, fused by the recorder. Its result is the new count.
    MapIncrement,
    MapKeys,
    MapValues,
    MapEntries,
    MapSize,
    SetKeys,
    SetEntries,
    SetSize,
    IteratorNext,
    SetAdd,
    SetHas,
    SetDelete,
    StringSplit,
    StringUpper,
    StringLower,
    StringPadStart,
    StringPadEnd,
    StringCharAt,
    StringAt,
    StringMatch,
    StringReplace,
    RegExpTest,
    RegExpExec,
    StringLocaleCompare,
    StringTrim,
    StringIncludes,
    StringLastIndexOf,
    ArrayIncludes,
    ReflectGet,
    ParseFloat,
    ArrayLastIndexOf,
    ArrayShift,
    ArrayUnshift,
    WeakMapGet,
    WeakMapSet,
    WeakMapHas,
    WeakMapDelete,
    WeakSetAdd,
    WeakSetHas,
    WeakSetDelete,
    ObjectCreate,
    ObjectGetPrototypeOf,
    /// `String.prototype.substring`.
    StringSubstring,
    /// The shared global and `Number.parseInt` function.
    ParseInt,
    /// `Math.pow`.
    Pow,
    /// `Math.sign`.
    Sign,
    /// `Math.hypot`.
    Hypot,
    /// `Math.random`.
    Random,
}

/// The weak collection a [`JsLeaf::weak`] leaf runs on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WeakKind {
    Map,
    Set,
}

impl JsLeaf {
    /// Recognizes a leaf on an actual native callable (including a collection descriptor).
    pub fn of(callee: Value) -> Option<Self> {
        let def = match native_entry(callee)? {
            NativeEntry::Bound { def, .. } | NativeEntry::Unbound { def, .. } => def,
        };
        use JsLeaf::*;
        let in_table = |defs: &'static [MethodDef]| {
            defs.as_ptr_range().contains(&core::ptr::from_ref(def))
        };
        Some(if in_table(globals::MATH_FUNCTIONS) {
            match def.name {
                "sqrt" => Sqrt,
                "pow" => Pow,
                "sign" => Sign,
                "hypot" => Hypot,
                "random" => Random,
                "sin" => Sin,
                "cos" => Cos,
                "floor" => Floor,
                "ceil" => Ceil,
                "round" => Round,
                "abs" => Abs,
                "min" => Min,
                "max" => Max,
                "imul" => Imul,
                "clz32" => Clz32,
                "trunc" => Trunc,
                "fround" => Fround,
                _ => return None,
            }
        } else if in_table(globals::GLOBAL_FUNCTIONS) {
            match def.name {
                "parseFloat" => ParseFloat,
                "parseInt" => ParseInt,
                _ => return None,
            }
        } else if in_table(super::proxy::REFLECT_FUNCTIONS) && def.name == "get" {
            ReflectGet
        } else if in_table(super::runtime_native::RUNTIME_FUNCTIONS) && def.name == "deepEquals" {
            DeepEquals
        } else if in_table(globals::OBJECT_STATICS) {
            match def.name {
                "keys" => ObjectKeys,
                "is" => ObjectIs,
                "hasOwn" => ObjectHasOwn,
                "create" => ObjectCreate,
                "getPrototypeOf" => ObjectGetPrototypeOf,
                _ => return None,
            }
        } else if in_table(protos::ARRAY_METHODS) {
            match def.name {
                "push" => ArrayPush,
                "pop" => ArrayPop,
                "join" => ArrayJoin,
                "slice" => ArraySlice,
                "indexOf" => ArrayIndexOf,
                "lastIndexOf" => ArrayLastIndexOf,
                "shift" => ArrayShift,
                "unshift" => ArrayUnshift,
                "includes" => ArrayIncludes,
                _ => return None,
            }
        } else if in_table(protos::STRING_METHODS) {
            match def.name {
                "split" => StringSplit,
                "toUpperCase" => StringUpper,
                "toLowerCase" => StringLower,
                "padStart" => StringPadStart,
                "padEnd" => StringPadEnd,
                "charAt" => StringCharAt,
                "at" => StringAt,
                "charCodeAt" => StringCharCodeAt,
                "codePointAt" => StringCodePointAt,
                "indexOf" => StringIndexOf,
                "match" => StringMatch,
                "replace" => StringReplace,
                "localeCompare" => StringLocaleCompare,
                "trim" => StringTrim,
                "includes" => StringIncludes,
                "lastIndexOf" => StringLastIndexOf,
                "slice" => StringSlice,
                "substring" => StringSubstring,
                _ => return None,
            }
        } else if in_table(super::regexp::REGEXP_METHODS) {
            match def.name {
                "test" => RegExpTest,
                "exec" => RegExpExec,
                _ => return None,
            }
        } else if in_table(protos::OBJECT_METHODS) && def.name == "hasOwnProperty" {
            ObjectHasOwnProperty
        } else if in_table(collections::MAP_METHODS) {
            match def.name {
                "get" => MapGet,
                "set" => MapSet,
                "has" => MapHas,
                "delete" => MapDelete,
                "keys" => MapKeys,
                "values" => MapValues,
                "entries" | "__iter__" => MapEntries,
                _ => return None,
            }
        } else if in_table(collections::SET_METHODS) {
            match def.name {
                "add" => SetAdd,
                "has" => SetHas,
                "delete" => SetDelete,
                "keys" | "values" | "__iter__" => SetKeys,
                "entries" => SetEntries,
                _ => return None,
            }
        } else if in_table(weak_collections::WEAK_MAP_METHODS) {
            match def.name {
                "get" => WeakMapGet,
                "set" => WeakMapSet,
                "has" => WeakMapHas,
                "delete" => WeakMapDelete,
                _ => return None,
            }
        } else if in_table(weak_collections::WEAK_SET_METHODS) {
            match def.name {
                "add" => WeakSetAdd,
                "has" => WeakSetHas,
                "delete" => WeakSetDelete,
                _ => return None,
            }
        } else if in_table(collections::ITERATOR_METHODS) && def.name == "next" {
            IteratorNext
        } else {
            return None;
        })
    }

    /// The exact Map/Set getset descriptor selected by the attribute lookup plan.
    pub fn size_getter(descriptor: Value) -> Option<Self> {
        let def = objects::descr::native_def(descriptor)?;
        if def.name != "size" {
            return None;
        }
        let ptr = core::ptr::from_ref(def);
        if collections::MAP_METHODS.as_ptr_range().contains(&ptr) {
            Some(Self::MapSize)
        } else if collections::SET_METHODS.as_ptr_range().contains(&ptr) {
            Some(Self::SetSize)
        } else {
            None
        }
    }

    const fn map(self) -> bool {
        use JsLeaf::*;
        matches!(self, MapGet | MapSet | MapHas | MapDelete | MapIncrement | MapKeys | MapValues | MapEntries | MapSize)
    }

    /// The builtin's ordinary positional receiver (unlike bound collection descriptors).
    pub const fn takes_positional_this(self) -> bool {
        use JsLeaf::*;
        matches!(self, ArrayPush | ArrayPop | ArrayJoin | ArraySlice | ArrayIndexOf
            | StringCharCodeAt | StringCodePointAt | StringIndexOf | StringSlice | StringSubstring
            | StringSplit | StringUpper | StringLower | StringPadStart | StringPadEnd | ObjectHasOwnProperty
            | StringCharAt | StringAt | StringMatch | StringReplace | StringLocaleCompare | StringTrim
            | StringIncludes | StringLastIndexOf | ArrayIncludes | ArrayLastIndexOf | ArrayShift | ArrayUnshift)
    }

    /// A `WeakMap` or `WeakSet` leaf, and which.
    const fn weak(self) -> Option<WeakKind> {
        use JsLeaf::*;
        match self {
            WeakMapGet | WeakMapSet | WeakMapHas | WeakMapDelete => Some(WeakKind::Map),
            WeakSetAdd | WeakSetHas | WeakSetDelete => Some(WeakKind::Set),
            _ => None,
        }
    }

    /// Whether the operation uses an exact Map, Set, WeakMap or WeakSet receiver's storage.
    pub const fn collection(self) -> bool {
        use JsLeaf::*;
        self.map() || self.weak().is_some() || matches!(self, SetAdd | SetHas | SetDelete | SetKeys | SetEntries | SetSize)
    }

    /// A lookup into an empty, initialized exact collection, decided independently
    /// of its key. The trace must guard the live count before returning this result.
    pub fn empty_lookup(self, rt: &Rt, receiver: Value) -> Option<Value> {
        let miss = match self {
            Self::MapGet => Value::UNDEFINED,
            Self::MapHas | Self::SetHas | Self::MapDelete | Self::SetDelete => Value::FALSE,
            _ => return None,
        };
        collections::trace_empty(rt, receiver, self.map()).then_some(miss)
    }

    /// A lookup in, a removal from or the size of a collection that has no table yet,
    /// decided independently of its key: the result and the receiver's exact class, which
    /// the trace guards beside the unbound [`Self::TABLE_FIELD`].
    pub fn absent_table(self, rt: &Rt, receiver: Value) -> Option<(Gc<Type>, Value)> {
        let result = match self {
            Self::MapGet => Value::UNDEFINED,
            Self::MapHas | Self::SetHas | Self::MapDelete | Self::SetDelete => Value::FALSE,
            Self::MapSize | Self::SetSize => super::int_value(0),
            _ => return None,
        };
        Some((collections::trace_absent(rt, receiver, self.map())?, result))
    }

    /// Metadata for a non-iterating Map/Set operation on a probeable key.
    pub fn collection_probe(
        self,
        rt: &Rt,
        receiver: Value,
        key: Value,
    ) -> Option<collections::CollectionProbe> {
        if !matches!(self, Self::MapGet | Self::MapHas | Self::MapSet | Self::SetHas
            | Self::SetAdd | Self::MapDelete | Self::SetDelete | Self::MapIncrement) {
            return None;
        }
        collections::trace_collection_probe(rt, receiver, self.map(), key)
    }

    /// For `get`/`has` of an exact `Map` or `Set` `receiver` and the string `key`: the key of
    /// the entry the table hints when it equals `key` by content
    /// ([`Self::TABLE_HINT_POS_OFFSET`]).
    pub fn hinted_text(self, rt: &Rt, receiver: Value, key: Value) -> Option<Value> {
        if !matches!(self, Self::MapGet | Self::MapHas | Self::SetHas) {
            return None;
        }
        collections::trace_hinted_text(rt, receiver, self.map(), key)
    }

    /// Number of arguments examined (not including the receiver). `None` is truly variadic.
    pub const fn arg_limit(self) -> Option<usize> {
        use JsLeaf::*;
        match self {
            Min | Max | ArrayPush | ArrayUnshift => None,
            ArrayShift => Some(0),
            ArrayLastIndexOf => Some(2),
            DeepEquals => Some(3),
            ArrayPop | StringUpper | StringLower | StringTrim | MapKeys | MapValues | MapEntries | MapSize
            | SetKeys | SetEntries | SetSize | IteratorNext => Some(0),
            Imul | ArraySlice | ArrayIndexOf | StringIndexOf | StringLastIndexOf | StringIncludes | StringSlice | ObjectHasOwn
            | StringSplit | StringReplace | StringPadStart | StringPadEnd | ArrayIncludes | ReflectGet | MapSet
            | WeakMapSet | ObjectIs | ParseInt | ObjectCreate => Some(2),
            _ => Some(1),
        }
    }

    /// Whether a fixed-arity call currently qualifies, without executing or allocating.
    pub fn accepts(self, rt: &Rt, receiver: Value, a0: Value, a1: Value) -> bool {
        use JsLeaf::*;
        match self {
            Sqrt | Sin | Cos | Floor | Ceil | Round | Abs | Clz32 | Trunc | Fround => plain(a0),
            Imul => plain(a0) && plain(a1),
            ArrayPush => receiver.is_list(),
            ArrayPop => dense_list(receiver).is_some(),
            ArraySlice => dense_list(receiver).is_some() && plain(a0) && plain(a1),
            ArrayIndexOf | ArrayIncludes | ArrayLastIndexOf => Gc::<List>::exact(receiver)
                .is_some_and(|l| l.header().aux() == 0) && (a1.is_int() || a1.is_undefined() || a1.is_float()),
            ArrayShift | ArrayUnshift => Gc::<List>::exact(receiver).is_some_and(|l| l.header().aux() == 0),
            ReflectGet => a0.is_dict() && a1.is_str() && super::own_data(rt, a0, a1).is_some(),
            ParseFloat => a0.is_str(),
            // `null` or an object as the prototype, without a properties argument (whose
            // descriptors are read through getters).
            ObjectCreate => (a0.is_none() || super::is_js_object(a0)) && a1.is_undefined(),
            // An ordinary object: a proxy's or a module namespace's prototype is a trap's.
            ObjectGetPrototypeOf => super::is_js_object(a0) && !super::proxy::is_proxy(rt, a0),
            StringSubstring | ParseInt | ObjectIs | Pow | Sign | Hypot | Random => false,
            ArrayJoin => plain(a0) && dense_list(receiver).is_some_and(|items| {
                (0..list::len(items)).all(|i| plain(list::item_at(items, i).expect("in bounds")))
            }),
            StringSplit => receiver.is_str() && (a0.is_str() || a0.is_undefined()) && plain(a1),
            StringMatch => receiver.is_str() && super::regexp::trace_readable(rt, a0, true),
            StringReplace => receiver.is_str() && a1.is_str() && super::regexp::trace_replaceable(rt, a0),
            RegExpTest => a0.is_str() && super::regexp::trace_readable(rt, receiver, false),
            RegExpExec => a0.is_str() && super::regexp::trace_step(rt, receiver, false) == Some(false),
            StringLocaleCompare => receiver.is_str() && a0.is_str() && super::intl::default_collator_ready(rt),
            StringUpper | StringLower | StringTrim => receiver.is_str(),
            StringIncludes | StringLastIndexOf => receiver.is_str() && a0.is_str()
                && (a1.is_undefined() || a1.is_int() || a1.is_float()),
            StringPadStart | StringPadEnd => receiver.is_str() && plain(a0) && plain(a1),
            StringCharCodeAt | StringCodePointAt | StringCharAt | StringAt => receiver.is_str() && plain(a0),
            StringIndexOf | StringSlice => receiver.is_str() && plain(a0) && plain(a1),
            ObjectKeys => own_keys_supported(a0),
            ObjectHasOwn | ObjectHasOwnProperty => {
                let (object, key) = if self == ObjectHasOwn { (a0, a1) } else { (receiver, a0) };
                match Gc::<Dict>::exact(object) {
                    Some(storage) => key.is_str() && dict::lookup_fast(rt, storage, key).is_some(),
                    None => (dense_list(object).is_some() || plain(object)) && plain(key)
                        && !(self == ObjectHasOwn && (object.is_none() || object.is_undefined())),
                }
            }
            IteratorNext => collections::is_iterator(rt, receiver),
            MapKeys | MapValues | MapEntries | SetKeys | SetEntries => {
                collections::trace_storage(rt, receiver, self.map()).is_some()
            }
            MapSize | SetSize => {
                collections::trace_storage(rt, receiver, self.map()).is_some()
                    || self.absent_table(rt, receiver).is_some()
            }
            // A counter step needs an int count below the int range's end, or none.
            MapIncrement => collections::trace_key_supported(a0)
                && collections::trace_storage(rt, receiver, true).is_some_and(|storage| {
                    collections::trace_probe(rt, storage, a0).is_some_and(|found| {
                        found.is_none_or(|count| count.is_int() && Value::int(count.as_int() + 1).is_some())
                    })
                }),
            MapGet | MapHas | MapDelete | SetHas | SetDelete => {
                collections::trace_key_supported(a0)
                    && collections::trace_storage(rt, receiver, self.map()).is_some()
                    || self.absent_table(rt, receiver).is_some()
            }
            // The first insertion makes the table in the method itself.
            MapSet | SetAdd => {
                collections::trace_key_supported(a0)
                    && collections::trace_storage(rt, receiver, self.map()).is_some()
            }
            // Any key reads or deletes (a primitive has no entry); a store needs one the
            // table can hold, or the method throws.
            WeakMapGet | WeakMapHas | WeakMapDelete | WeakSetHas | WeakSetDelete => {
                self.table_classes(rt, receiver).is_some()
            }
            WeakMapSet | WeakSetAdd => {
                weak_collections::can_be_held_weakly(a0) && self.table_classes(rt, receiver).is_some()
            }
            // The recorder checks arity and the third (strict) argument for DeepEquals.
            DeepEquals => true,
            Min | Max => false,
        }
    }

    /// Calls an eligible fixed leaf directly. `UNBOUND` declines before the first effect.
    /// Collection leaves and iterator steps run through [`Self::run_on_table`] and
    /// [`Self::step_iterator`] instead.
    pub fn run(self, rt: &mut Rt, receiver: Value, a0: Value, a1: Value) -> PyResult<Value> {
        use JsLeaf::*;
        if matches!(self, ObjectHasOwn | ObjectHasOwnProperty) {
            let (object, key) = if self == ObjectHasOwn { (a0, a1) } else { (receiver, a0) };
            if let Some(storage) = Gc::<Dict>::exact(object) {
                return Ok(if key.is_str() {
                    dict::lookup_fast(rt, storage, key)
                        .map_or(Value::UNBOUND, |value| Value::from_bool(value.is_some()))
                } else {
                    Value::UNBOUND
                });
            }
            if self.accepts(rt, receiver, a0, a1) {
                return protos::has_own(rt, object, key).map(Value::from_bool);
            }
            return Ok(Value::UNBOUND);
        }
        if !self.accepts(rt, receiver, a0, a1) {
            return Ok(Value::UNBOUND);
        }
        let args = [a0, a1];
        let method = [receiver, a0, a1];
        match self {
            Sqrt => globals::math_sqrt(rt, Value::NONE, &args),
            Sin => globals::math_sin(rt, Value::NONE, &args),
            Cos => globals::math_cos(rt, Value::NONE, &args),
            Floor => globals::math_floor(rt, Value::NONE, &args),
            Ceil => globals::math_ceil(rt, Value::NONE, &args),
            Round => globals::math_round(rt, Value::NONE, &args),
            Abs => globals::math_abs(rt, Value::NONE, &args),
            Imul => objects::descr::call_def(rt, &globals::imul::JS, Value::NONE, &args)
                .expect("imul takes every JS call window"),
            Clz32 => globals::math_clz32(rt, Value::NONE, &args),
            Trunc => globals::math_trunc(rt, Value::NONE, &args),
            Fround => objects::descr::call_def(rt, &globals::fround::JS, Value::NONE, &args)
                .expect("fround takes every JS call window"),
            ArrayPop => protos::array_pop(rt, Value::NONE, &method),
            ArrayJoin => protos::array_join(rt, Value::NONE, &method),
            ArraySlice => protos::array_slice(rt, Value::NONE, &method),
            ArrayIndexOf | ArrayIncludes | ArrayLastIndexOf => Ok(self.dense_search(receiver, a0, a1)),
            ArrayShift => Ok(self.dense_front(rt, receiver, &[])),
            ReflectGet => Ok(super::own_data(rt, a0, a1).unwrap_or(Value::UNBOUND)),
            ParseFloat => globals::parse_float(rt, Value::NONE, &args),
            ObjectCreate => globals::object_create(rt, Value::NONE, &args[..1]),
            ObjectGetPrototypeOf => globals::object_get_prototype_of(rt, Value::NONE, &args[..1]),
            StringSplit => protos::string_split(rt, Value::NONE, &method),
            StringUpper => protos::string_upper(rt, Value::NONE, &method),
            StringLower => protos::string_lower(rt, Value::NONE, &method),
            StringPadStart => protos::string_pad_start(rt, Value::NONE, &method),
            StringPadEnd => protos::string_pad_end(rt, Value::NONE, &method),
            StringCharCodeAt => protos::string_char_code_at(rt, Value::NONE, &method),
            StringCodePointAt => protos::string_code_point_at(rt, Value::NONE, &method),
            StringCharAt => protos::string_char_at(rt, Value::NONE, &method),
            StringAt => protos::string_at(rt, Value::NONE, &method),
            StringIndexOf => protos::string_index_of(rt, Value::NONE, &method),
            StringSlice => protos::string_slice(rt, Value::NONE, &method),
            StringTrim => protos::string_trim(rt, Value::NONE, &method),
            StringIncludes => protos::string_includes(rt, Value::NONE, &method),
            StringLastIndexOf => protos::string_last_index_of(rt, Value::NONE, &method),
            StringMatch => super::regexp::regexp_match(rt, a0, receiver),
            StringReplace => super::regexp::regexp_replace(rt, a0, receiver, a1, false),
            RegExpTest => Ok(super::regexp::trace_test(rt, receiver, a0)),
            RegExpExec => super::regexp::regexp_exec(rt, receiver, &[a0]),
            StringLocaleCompare => super::intl::locale_compare(rt, receiver, a0, Value::UNDEFINED, Value::UNDEFINED),
            ObjectKeys => globals::object_keys(rt, Value::NONE, &args),
            _ => unreachable!("fixed JS leaf"),
        }
    }

    /// Whether a fixed-arity call qualifies only through [`Self::run_storing`]: a callback-free
    /// `exec`/`test` step of a global or sticky `RegExp`, which writes its `lastIndex` field
    /// (memory a trace may have read), on a string.
    pub fn stores(self, rt: &Rt, receiver: Value, a0: Value) -> bool {
        matches!(self, Self::RegExpTest | Self::RegExpExec)
            && a0.is_str()
            && super::regexp::trace_step(rt, receiver, self == Self::RegExpTest) == Some(true)
    }

    /// [`Self::run`] for a call that [`Self::accepts`] or that [`Self::stores`]; `UNBOUND`
    /// (nothing done) for any other.
    ///
    /// # Errors
    /// The leaf's own errors (allocation failures).
    pub fn run_storing(self, rt: &mut Rt, receiver: Value, a0: Value, a1: Value) -> PyResult<Value> {
        if self.accepts(rt, receiver, a0, a1) {
            return self.run(rt, receiver, a0, a1);
        }
        if !self.stores(rt, receiver, a0) {
            return Ok(Value::UNBOUND);
        }
        match self {
            Self::RegExpTest => super::regexp::regexp_test(rt, receiver, &[a0]),
            Self::RegExpExec => super::regexp::regexp_exec(rt, receiver, &[a0]),
            _ => unreachable!("storing JS leaf"),
        }
    }

    /// Executes a typed numeric leaf without a runtime borrow or allocation.
    ///
    /// The recorder uses this only for operations whose immediate int inputs can first go
    /// through `f64` exactly (except floor/ceil/trunc of an int, which are kept in integer IR).
    pub fn run_numeric(self, a0: f64) -> Value {
        use JsLeaf::*;
        match self {
            Floor => super::number_value(a0.floor()),
            Ceil => super::number_value(a0.ceil()),
            Round => super::number_value(globals::js_round(a0)),
            Trunc => super::number_value(a0.trunc()),
            Fround => Value::from_f64(f64::from(a0 as f32)),
            _ => unreachable!("typed numeric JS leaf"),
        }
    }

    /// A typed `Math.min` or `Math.max` step, shared with the interpreter.
    pub fn extreme_step(self, best: f64, value: f64) -> f64 {
        debug_assert!(matches!(self, Self::Min | Self::Max));
        globals::extreme_step(best, value, self == Self::Max)
    }

    /// Executes a variadic leaf with the exact argument count, or declines before effects.
    pub fn run_variadic(self, rt: &mut Rt, receiver: Value, args: &[Value]) -> PyResult<Value> {
        if self == Self::ArrayUnshift {
            return Ok(self.dense_front(rt, receiver, args));
        }
        if self == Self::ArrayPush {
            return match Gc::<List>::exact(receiver) {
                Some(items) => protos::array_push_items(rt, items, args),
                None => Ok(Value::UNBOUND),
            };
        }
        if !args.iter().copied().all(plain) {
            return Ok(Value::UNBOUND);
        }
        match self {
            Self::Min => globals::math_min(rt, Value::NONE, args),
            Self::Max => globals::math_max(rt, Value::NONE, args),
            _ => unreachable!("variadic JS leaf"),
        }
    }

    /// The trailing field of an exact `Map`/`Set`/`WeakMap`/`WeakSet` that holds its table.
    pub const TABLE_FIELD: u32 = collections::STORAGE;

    /// Byte offset of the live count in the guarded table (a usize bounded by `u32::MAX`).
    pub const TABLE_LIVE_OFFSET: i64 = collections::TABLE_LIVE_OFFSET;

    /// Byte offset of the head position in the guarded table: while any entry is live, the
    /// first one's, whose words lie at [`Self::ITERATOR_ENTRY_LAYOUT`] from
    /// `entries + head * stride` (`entries` at [`Self::TABLE_ENTRIES_OFFSET`]). A fresh
    /// iterator's first step yields that entry.
    pub const TABLE_HEAD_OFFSET: i64 = collections::TABLE_HEAD_OFFSET;

    /// Byte offset of the entry buffer address in the guarded table.
    pub const TABLE_ENTRIES_OFFSET: i64 = collections::TABLE_ENTRIES_OFFSET;

    /// Byte offset of the hint's entry position (a `u32`) in the guarded table: the entry the
    /// last helper or interpreter lookup or insertion found or added, or
    /// [`Self::TABLE_NO_HINT`].
    pub const TABLE_HINT_POS_OFFSET: i64 = collections::TABLE_HINT_POS_OFFSET;

    /// The hint position naming no entry.
    pub const TABLE_NO_HINT: u32 = collections::TABLE_NO_HINT;

    /// For a collection leaf on `receiver` (a `Map`, `Set`, `WeakMap` or `WeakSet`), the
    /// classes a trace guards so that the leaf runs on the receiver's table directly
    /// ([`Self::run_on_table`]): the receiver's exact class and the private class of the table
    /// in its [`Self::TABLE_FIELD`]. A subclass instance (`class LRU extends Map`) qualifies
    /// when its class has a version: the trace guards that class exactly. `None` for another
    /// leaf or a collection without a table yet.
    pub fn table_classes(self, rt: &Rt, receiver: Value) -> Option<(Gc<Type>, Gc<Type>)> {
        if !self.collection() {
            return None;
        }
        match self.weak() {
            Some(kind) => weak_collections::trace_classes(rt, receiver, kind == WeakKind::Set),
            None => collections::trace_classes(rt, receiver, self.map()),
        }
    }

    /// Runs the collection leaf on `storage`, the table of its receiver: the value, `undefined`
    /// or a bool as the method returns it, `None` after a set or add (the method returns its
    /// receiver, which the trace holds), a fresh iterator, the new count of
    /// [`Self::MapIncrement`], or `UNBOUND` before any effect for a key the table declines (a
    /// Python int beyond `i128`) or a count [`Self::MapIncrement`] declines.
    ///
    /// # Safety
    /// `storage` is the [`Self::TABLE_FIELD`] of a receiver of the exact class
    /// [`Self::table_classes`] gave, and has that function's table class (the trace guarded
    /// both).
    pub unsafe fn run_on_table(self, rt: &mut Rt, storage: Value, key: Value, value: Value) -> PyResult<Value> {
        use collections::Pick;
        use JsLeaf::*;
        // SAFETY (each guarded call): caller contract.
        Ok(match self {
            MapGet => unsafe { collections::guarded_probe(rt, storage, key) }
                .map_or(Value::UNBOUND, |found| found.unwrap_or(Value::UNDEFINED)),
            MapHas | SetHas => unsafe { collections::guarded_probe(rt, storage, key) }
                .map_or(Value::UNBOUND, |found| Value::from_bool(found.is_some())),
            MapSet | SetAdd => {
                let value = (self == MapSet).then_some(value);
                match unsafe { collections::guarded_store(rt, storage, key, value) } {
                    Some(stored) => {
                        stored?;
                        Value::NONE
                    }
                    None => Value::UNBOUND,
                }
            }
            MapDelete | SetDelete => unsafe { collections::guarded_delete(rt, storage, key) }
                .map_or(Value::UNBOUND, Value::from_bool),
            MapIncrement => match unsafe { collections::guarded_increment(rt, storage, key) } {
                Some(count) => count?,
                None => Value::UNBOUND,
            },
            WeakMapGet => unsafe { weak_collections::trace_get(storage, key) }.unwrap_or(Value::UNDEFINED),
            WeakMapHas | WeakSetHas => Value::from_bool(unsafe { weak_collections::trace_get(storage, key) }.is_some()),
            WeakMapSet | WeakSetAdd => {
                let value = if self == WeakSetAdd { Value::TRUE } else { value };
                if weak_collections::trace_store(rt, storage, key, value)? { Value::NONE } else { Value::UNBOUND }
            }
            WeakMapDelete | WeakSetDelete => Value::from_bool(weak_collections::trace_remove(rt, storage, key)?),
            MapKeys | SetKeys => return collections::trace_iterator(rt, storage, self.map(), Pick::Keys),
            MapValues => return collections::trace_iterator(rt, storage, true, Pick::Values),
            MapEntries | SetEntries => {
                return collections::trace_iterator(rt, storage, self.map(), Pick::Entries);
            }
            _ => unreachable!("collection JS leaf"),
        })
    }

    /// The exact class of `receiver` when it is a `Map`/`Set` iterator, which a trace guards
    /// before [`Self::step_iterator`] steps it.
    pub fn iterator_class(rt: &Rt, receiver: Value) -> Option<Gc<Type>> {
        collections::trace_iterator_class(rt, receiver)
    }

    /// [`JsLeaf::IteratorNext`] on a receiver whose exact iterator class the trace guarded:
    /// the `{ value, done }` result.
    pub fn step_iterator(rt: &mut Rt, iterator: Value) -> PyResult<Value> {
        collections::iterator_next(rt, iterator)
    }

    /// The class of the `Map` (`map`) or `Set` iterators a trace makes in IR (fields
    /// `ITERATOR_*` inline, no slots); `None` before the first one exists.
    pub fn iterator_type(rt: &Rt, map: bool) -> Option<Gc<Type>> {
        collections::trace_iterator_type(rt, map)
    }

    /// For a `Map`/`Set` iterator whose next step a trace can take in IR: its exact class
    /// (fields `ITERATOR_*` inline, no slots), what it yields and what the step does
    /// ([`collections::trace_table_step`]).
    pub fn iterator_step(rt: &Rt, iterator: Value) -> Option<(Gc<Type>, IteratorPick, TableStep)> {
        collections::trace_table_step(rt, iterator)
    }

    /// Entry stride and offsets of the key, value and hash words of an entry, at
    /// `entries + position * stride` (`entries` at [`Self::TABLE_ENTRIES_OFFSET`]).
    pub const ITERATOR_ENTRY_LAYOUT: [i64; 4] = collections::TRACE_ENTRY_LAYOUT;
    /// Offset of an entry's `u64` sequence number in [`Self::ITERATOR_ENTRY_LAYOUT`]'s terms:
    /// a step past the entry leaves the iterator's sequence number one more.
    pub const ITERATOR_ENTRY_SEQ: i64 = collections::TRACE_ENTRY_SEQ_OFFSET;
    /// Byte offset of a guarded table's entry count (holes included, native-sized).
    pub const TABLE_COUNT_OFFSET: i64 = collections::TABLE_COUNT_OFFSET;
    /// Byte offset of a guarded table's `u64` epoch: an iterator's position is valid while its
    /// epoch field equals it.
    pub const TABLE_EPOCH_OFFSET: i64 = collections::TABLE_EPOCH_OFFSET;
    /// Field of a `Map`/`Set` iterator holding its table, `None` once it is done.
    pub const ITERATOR_TABLE: u32 = collections::ITER_TABLE;
    /// Field of a `Map`/`Set` iterator holding its entry position (an int).
    pub const ITERATOR_POS: u32 = collections::ITER_POS;
    /// Field of a `Map`/`Set` iterator holding its sequence number (an int).
    pub const ITERATOR_SEQ: u32 = collections::ITER_SEQ;
    /// Field of a `Map`/`Set` iterator holding the epoch its position is valid in (an int).
    pub const ITERATOR_EPOCH: u32 = collections::ITER_EPOCH;
    /// Field of a `Map`/`Set` iterator holding its [`IteratorPick`] (an int).
    pub const ITERATOR_PICK: u32 = collections::ITER_PICK;
    /// Field of a `Map`/`Set` iterator counting the items it yielded (an int).
    pub const ITERATOR_STEPS: u32 = collections::ITER_STEPS;
}

/// A primitive whose ToNumber/ToString cannot invoke a JS or Python callback.
pub const fn plain(value: Value) -> bool {
    value.is_int_or_bool() || value.is_float() || value.is_none() || value.is_undefined()
        || value.is_str() || value.is_bigint()
}

// A hole's inherited indexed property can run user code; the trace only reads own data.
fn dense_list(value: Value) -> Option<Gc<List>> {
    Gc::<List>::exact(value).filter(|&items| !list::has_holes(items))
}

fn own_keys_supported(value: Value) -> bool {
    if let Some(storage) = Gc::<Dict>::exact(value) {
        let mut cursor = 0;
        while let Some((key, _)) = dict::next_item(storage, &mut cursor) {
            if !plain(key) {
                return false;
            }
        }
        return true;
    }
    dense_list(value).is_some() || (plain(value) && !value.is_none() && !value.is_undefined())
}
