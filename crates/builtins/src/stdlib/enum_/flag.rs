//! `enum.Flag` and `enum.IntFlag`: enumerations whose members combine with `|`, `&`, `^`
//! and `~` into pseudo-members.

use objects::compare::RichOp;
use objects::number::{BinOp, UnaryOp};
use objects::{BuiltinType, Exc, number};
use vm::binding::{Name, PyResult, Rt, This, Value, native};

use super::enums::{Enum, ReprEnum};
use super::support::{
    ALL_BITS, BIT_COUNT, BOUNDARY, CLASS, DUNDER_NAME, FLAG_MASK, G_BIN, G_CONFORM, G_EJECT,
    G_KEEP, G_STRICT, GET_VALUE, INVERTED, ITER_MEMBER, MEMBER_MAP, MEMBER_TYPE, NAME_, NEW,
    NUMERIC_REPR, QUALNAME, SINGLES_MASK, VALUE2MEMBER_MAP, VALUE_, ITEMS, append, binary,
    bit_length, builtin, builtin_function, call, call_method, compare_bool, contains, eq, get,
    global, has, held, in_pair, is_a, isinstance, iter, new_list, new_str, next, repr_text, set,
    setdefault, setitem, small, str_text, truthy, type_of, unpack,
};

static HOLDER: Name = Name::new("Flag");
static ITER_MEMBER_BY_VALUE: Name = Name::new("_iter_member_by_value_");
static ITER_MEMBER_BY_DEF_HELD: Name = Name::new("_iter_member_by_def_");
static DUNDER_ITER: Name = Name::new("__iter__");
static MAX: Name = Name::new("max");
static JOIN: Name = Name::new("join");

/// `enum.Flag`.
pub(super) struct Flag;

#[native(py, open, module = "enum", name = "Flag", firstlineno = 1429, bases = [Enum],
         fields = ["_inverted_"], doc = "\nSupport for flags\n")]
impl Flag {
    /// `repr`, which shows the unnamed bits of a pseudo-member's name.
    #[native(attr)]
    fn _numeric_repr_(rt: &mut Rt) -> PyResult<Value> {
        builtin_function(rt, &super::support::REPR_FLAG)
    }

    /// The next power of two.
    #[native(signature = "(name, start, count, last_values)", doc = "\nGenerate the next value when not given.\n\nname: the name of the member\nstart: the initial start value or None\ncount: the number of existing members\nlast_values: the last value assigned or None\n")]
    fn _generate_next_value_(rt: &mut Rt, name: Value, start: Value, count: Value, last_values: Value) -> PyResult<Value> {
        let _ = name;
        generate_next_value(rt, start, count, last_values)
    }

    /// `_iter_member_by_value_` of the members file (also `_iter_member_`).
    #[native(attr, alias = "_iter_member_")]
    fn _iter_member_by_value_(rt: &mut Rt) -> PyResult<Value> {
        held(rt, &HOLDER, &ITER_MEMBER_BY_VALUE)
    }

    /// `_iter_member_by_def_` of the members file.
    #[native(attr)]
    fn _iter_member_by_def_(rt: &mut Rt) -> PyResult<Value> {
        held(rt, &HOLDER, &ITER_MEMBER_BY_DEF_HELD)
    }

    /// The pseudo-member for an int `value`, within the class's boundary.
    #[native(class, signature = "(cls, value)", doc = "\nCreate a composite member containing all canonical members present in `value`.\n\nIf non-member values are present, result depends on `_boundary_` setting.\n")]
    fn _missing_(this: This, rt: &mut Rt, value: Value) -> PyResult<Value> {
        missing(rt, this.value(), value)
    }

    /// Whether `other`'s flags are all set in this one.
    #[native(signature = "(self, other)", doc = "\nReturns True if self has at least the same flags set as other.\n")]
    fn __contains__(this: This, rt: &mut Rt, other: Value) -> PyResult<bool> {
        let this = this.value();
        let class = get(rt, this, &CLASS)?;
        if !isinstance(rt, other, class)? {
            let other_type = type_of(rt, other);
            let other_name = get(rt, other_type, &QUALNAME)?;
            let other_name = repr_text(rt, other_name)?;
            let own_name = get(rt, class, &QUALNAME)?;
            let own_name = repr_text(rt, own_name)?;
            return Err(rt.raise(
                Exc::TypeError,
                format!("unsupported operand type(s) for 'in': {other_name} and {own_name}"),
            ));
        }
        let other_value = get(rt, other, &VALUE_)?;
        let own_value = get(rt, this, &VALUE_)?;
        let common = binary(rt, BinOp::And, other_value, own_value)?;
        eq(rt, common, other_value)
    }

    /// `__iter__` of the members file: the flags in definition order.
    #[native(attr)]
    fn __iter__(rt: &mut Rt) -> PyResult<Value> {
        held(rt, &HOLDER, &DUNDER_ITER)
    }

    /// The number of set bits.
    #[native(signature = "(self)")]
    fn __len__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let value = get(rt, this.value(), &VALUE_)?;
        call_method(rt, value, &BIT_COUNT, &[])
    }

    /// `<Class.A|B: value>`, or `<Class: value>` without a name.
    #[native(signature = "(self)")]
    fn __repr__(this: This, rt: &mut Rt) -> PyResult<String> {
        let this = this.value();
        let class = get(rt, this, &CLASS)?;
        let class_name = get(rt, class, &DUNDER_NAME)?;
        let class_name = str_text(rt, class_name)?;
        let custom = get(rt, class, &super::support::VALUE_REPR)?;
        let value = get(rt, this, &VALUE_)?;
        let shown = if truthy(rt, custom)? {
            let shown = call(rt, custom, &[value])?;
            str_text(rt, shown)?
        } else {
            repr_text(rt, value)?
        };
        let name = get(rt, this, &NAME_)?;
        if name.is_none() {
            Ok(format!("<{class_name}: {shown}>"))
        } else {
            let name = str_text(rt, name)?;
            Ok(format!("<{class_name}.{name}: {shown}>"))
        }
    }

    /// `Class.A|B`, or `Class(value)` without a name.
    #[native(signature = "(self)")]
    fn __str__(this: This, rt: &mut Rt) -> PyResult<String> {
        let this = this.value();
        let class = get(rt, this, &CLASS)?;
        let class_name = get(rt, class, &DUNDER_NAME)?;
        let class_name = str_text(rt, class_name)?;
        let name = get(rt, this, &NAME_)?;
        if name.is_none() {
            let value = get(rt, this, &VALUE_)?;
            let value = repr_text(rt, value)?;
            Ok(format!("{class_name}({value})"))
        } else {
            let name = str_text(rt, name)?;
            Ok(format!("{class_name}.{name}"))
        }
    }

    /// Whether any bit is set.
    #[native(signature = "(self)")]
    fn __bool__(this: This, rt: &mut Rt) -> PyResult<bool> {
        let value = get(rt, this.value(), &VALUE_)?;
        truthy(rt, value)
    }

    /// The value of `flag` when it can combine with this flag, else `NotImplemented`.
    #[native(signature = "(self, flag)")]
    fn _get_value(this: This, rt: &mut Rt, flag: Value) -> PyResult<Value> {
        get_value(rt, this.value(), flag)
    }

    /// `self | other`.
    #[native(signature = "(self, other)")]
    fn __or__(this: This, rt: &mut Rt, other: Value) -> PyResult<Value> {
        combine(rt, this.value(), other, BinOp::Or, "|")
    }

    /// `self & other`.
    #[native(signature = "(self, other)")]
    fn __and__(this: This, rt: &mut Rt, other: Value) -> PyResult<Value> {
        combine(rt, this.value(), other, BinOp::And, "&")
    }

    /// `self ^ other`.
    #[native(signature = "(self, other)")]
    fn __xor__(this: This, rt: &mut Rt, other: Value) -> PyResult<Value> {
        combine(rt, this.value(), other, BinOp::Xor, "^")
    }

    /// `~self`, within the class's boundary.
    #[native(signature = "(self)")]
    fn __invert__(this: This, rt: &mut Rt) -> PyResult<Value> {
        invert(rt, this.value())
    }

    #[native(py = "__rand__", same = "__and__")]
    fn rand_alias() {}

    #[native(py = "__ror__", same = "__or__")]
    fn ror_alias() {}

    #[native(py = "__rxor__", same = "__xor__")]
    fn rxor_alias() {}
}

/// `enum.IntFlag`.
pub(super) struct IntFlag;

#[native(py, open, module = "enum", name = "IntFlag", firstlineno = 1664,
         bases = ["builtins.int", ReprEnum, Flag], doc = "\nSupport for integer-based Flags\n")]
impl IntFlag {}

/// `Flag._generate_next_value_`.
fn generate_next_value(rt: &mut Rt, start: Value, count: Value, last_values: Value) -> PyResult<Value> {
    if !truthy(rt, count)? {
        return Ok(if start.is_none() { small(1) } else { start });
    }
    let max = builtin_function(rt, &MAX)?;
    let last_value = call(rt, max, &[last_values])?;
    // `_high_bit(last_value)`, as a Rust copy (`value.bit_length() - 1`): this staticmethod
    // has no receiver to find its module's globals through, as the module's other private
    // helpers it uses (docs/contracts/builtins.md, "`enum`").
    let high_bit = super::support::bit_length(rt, last_value)
        .and_then(|bits| binary(rt, BinOp::Sub, bits, small(1)));
    let high_bit = match high_bit {
        Ok(bit) => bit,
        Err(_) if rt.pending_matches(Exc::Exception) => {
            let handled = rt.take_exception();
            let shown = super::support::percent_r(rt, last_value)?;
            return Err(super::support::raise_from_none(rt, Exc::TypeError, format!("invalid flag value {shown}"), handled));
        }
        Err(raised) => return Err(raised),
    };
    let exponent = binary(rt, BinOp::Add, high_bit, small(1))?;
    number::power(rt, small(2), exponent, Value::NONE)
}

/// `Flag._missing_`.
#[expect(clippy::too_many_lines, reason = "one upstream function, followed step by step")]
fn missing(rt: &mut Rt, cls: Value, value: Value) -> PyResult<Value> {
    if !is_a(rt, value, BuiltinType::Int) {
        let shown = repr_text(rt, value)?;
        let qualname = get(rt, cls, &QUALNAME)?;
        let qualname = str_text(rt, qualname)?;
        return Err(rt.raise(Exc::ValueError, format!("{shown} is not a valid {qualname}")));
    }
    // check boundaries
    // - value must be in range (e.g. -16 <-> +15, i.e. ~15 <-> 15)
    // - value must not include any skipped flags (e.g. if bit 2 is not
    //   defined, then 0d10 is invalid)
    let flag_mask = get(rt, cls, &FLAG_MASK)?;
    let singles_mask = get(rt, cls, &SINGLES_MASK)?;
    let all_bits = get(rt, cls, &ALL_BITS)?;
    let mut value = value;
    let mut neg_value = Value::NONE;
    let boundary = get(rt, cls, &BOUNDARY)?;
    let strict = global(rt, cls, &G_STRICT)?;
    let conform = global(rt, cls, &G_CONFORM)?;
    let eject = global(rt, cls, &G_EJECT)?;
    let keep = global(rt, cls, &G_KEEP)?;
    let low = number::unary_op(rt, UnaryOp::Invert, all_bits)?;
    let in_range = compare_bool(rt, low, value, RichOp::Le)? && compare_bool(rt, value, all_bits, RichOp::Le)?;
    let skipped = if in_range {
        let gaps = binary(rt, BinOp::Xor, all_bits, flag_mask)?;
        let skipped = binary(rt, BinOp::And, value, gaps)?;
        truthy(rt, skipped)?
    } else {
        false
    };
    if !in_range || skipped {
        if boundary == strict {
            let value_bits = bit_length(rt, value)?;
            let mask_bits = bit_length(rt, flag_mask)?;
            let max_bits = if compare_bool(rt, mask_bits, value_bits, RichOp::Gt)? { mask_bits } else { value_bits };
            let shown_cls = repr_text(rt, cls)?;
            let shown_value = repr_text(rt, value)?;
            let bin = global(rt, cls, &G_BIN)?;
            let given = call(rt, bin, &[value, max_bits])?;
            let given = str_text(rt, given)?;
            let allowed = call(rt, bin, &[flag_mask, max_bits])?;
            let allowed = str_text(rt, allowed)?;
            return Err(rt.raise(
                Exc::ValueError,
                format!("{shown_cls} invalid value {shown_value}\n    given {given}\n  allowed {allowed}"),
            ));
        } else if boundary == conform {
            value = binary(rt, BinOp::And, value, flag_mask)?;
        } else if boundary == eject {
            return Ok(value);
        } else if boundary == keep {
            if compare_bool(rt, value, small(0), RichOp::Lt)? {
                let above = binary(rt, BinOp::Add, all_bits, small(1))?;
                let value_bits = bit_length(rt, value)?;
                let power = number::power(rt, small(2), value_bits, Value::NONE)?;
                let larger = if compare_bool(rt, power, above, RichOp::Gt)? { power } else { above };
                value = binary(rt, BinOp::Add, larger, value)?;
            }
        } else {
            let shown_cls = repr_text(rt, cls)?;
            let shown = repr_text(rt, boundary)?;
            return Err(rt.raise(Exc::ValueError, format!("{shown_cls} unknown flag boundary {shown}")));
        }
    }
    if compare_bool(rt, value, small(0), RichOp::Lt)? {
        neg_value = value;
        if in_pair(rt, boundary, eject, keep)? {
            let above = binary(rt, BinOp::Add, all_bits, small(1))?;
            value = binary(rt, BinOp::Add, above, value)?;
        } else {
            value = binary(rt, BinOp::And, singles_mask, value)?;
        }
    }
    // get members and unknown
    let not_flags = number::unary_op(rt, UnaryOp::Invert, flag_mask)?;
    let mut unknown = binary(rt, BinOp::And, value, not_flags)?;
    let not_singles = number::unary_op(rt, UnaryOp::Invert, singles_mask)?;
    let aliases = binary(rt, BinOp::And, value, not_singles)?;
    let member_value = binary(rt, BinOp::And, value, singles_mask)?;
    if truthy(rt, unknown)? && boundary != keep {
        let class_name = get(rt, cls, &DUNDER_NAME)?;
        let class_name = str_text(rt, class_name)?;
        let shown_value = repr_text(rt, value)?;
        let shown_unknown = repr_text(rt, unknown)?;
        let bin = global(rt, cls, &G_BIN)?;
        let bits = call(rt, bin, &[unknown])?;
        let bits = str_text(rt, bits)?;
        return Err(rt.raise(
            Exc::ValueError,
            format!("{class_name}({shown_value}) -->  unknown values {shown_unknown} [{bits}]"),
        ));
    }
    // normal Flag?
    let member_type = get(rt, cls, &MEMBER_TYPE)?;
    let object = builtin(rt, BuiltinType::Object);
    let pseudo_member = if member_type == object {
        // construct a singleton enum pseudo-member
        let new = get(rt, object, &NEW)?;
        call(rt, new, &[cls])?
    } else {
        let new = get(rt, member_type, &NEW)?;
        call(rt, new, &[cls, value])?
    };
    if !has(rt, pseudo_member, &VALUE_)? {
        set(rt, pseudo_member, &VALUE_, value)?;
    }
    if truthy(rt, member_value)? || truthy(rt, aliases)? {
        let members = new_list(rt)?;
        let mut combined_value = small(0);
        let found = call_method(rt, cls, &ITER_MEMBER, &[member_value])?;
        let found = iter(rt, found)?;
        while let Some(member) = next(rt, found)? {
            append(rt, members, member)?;
            let member_bits = get(rt, member, &VALUE_)?;
            combined_value = binary(rt, BinOp::Or, combined_value, member_bits)?;
        }
        if truthy(rt, aliases)? {
            value = binary(rt, BinOp::Or, member_value, aliases)?;
            let map = get(rt, cls, &MEMBER_MAP)?;
            let entries = call_method(rt, map, &ITEMS, &[])?;
            let entries = iter(rt, entries)?;
            while let Some(entry) = next(rt, entries)? {
                let [_, pm] = unpack::<2>(rt, entry)?;
                if contains(rt, members, pm)? {
                    continue;
                }
                let pm_value = get(rt, pm, &VALUE_)?;
                if !truthy(rt, pm_value)? {
                    continue;
                }
                let common = binary(rt, BinOp::And, pm_value, value)?;
                if eq(rt, common, pm_value)? {
                    append(rt, members, pm)?;
                    combined_value = binary(rt, BinOp::Or, combined_value, pm_value)?;
                }
            }
        }
        unknown = binary(rt, BinOp::Xor, value, combined_value)?;
        let names = new_list(rt)?;
        let all = iter(rt, members)?;
        while let Some(member) = next(rt, all)? {
            let name = get(rt, member, &NAME_)?;
            append(rt, names, name)?;
        }
        let bar = new_str(rt, "|")?;
        let joined = call_method(rt, bar, &JOIN, &[names])?;
        set(rt, pseudo_member, &NAME_, joined)?;
        if !truthy(rt, combined_value)? {
            set(rt, pseudo_member, &NAME_, Value::NONE)?;
        } else if truthy(rt, unknown)? && boundary == strict {
            let shown_cls = repr_text(rt, cls)?;
            let shown = repr_text(rt, unknown)?;
            return Err(rt.raise(Exc::ValueError, format!("{shown_cls}: no members with value {shown}")));
        } else if truthy(rt, unknown)? {
            let numeric = get(rt, cls, &NUMERIC_REPR)?;
            let shown = call(rt, numeric, &[unknown])?;
            let suffix = format!("|{}", super::support::percent_s(rt, shown)?);
            let suffix = new_str(rt, &suffix)?;
            let name = get(rt, pseudo_member, &NAME_)?;
            let name = binary(rt, BinOp::Add, name, suffix)?;
            set(rt, pseudo_member, &NAME_, name)?;
        }
    } else {
        set(rt, pseudo_member, &NAME_, Value::NONE)?;
    }
    // use setdefault in case another thread already created a composite
    // with this value
    // note: zero is a special case -- always add it
    let map = get(rt, cls, &VALUE2MEMBER_MAP)?;
    let pseudo_member = setdefault(rt, map, value, pseudo_member)?;
    if !neg_value.is_none() {
        let map = get(rt, cls, &VALUE2MEMBER_MAP)?;
        setitem(rt, map, neg_value, pseudo_member)?;
    }
    Ok(pseudo_member)
}

/// `Flag._get_value`.
fn get_value(rt: &mut Rt, this: Value, flag: Value) -> PyResult<Value> {
    let class = get(rt, this, &CLASS)?;
    if isinstance(rt, flag, class)? {
        return get(rt, flag, &VALUE_);
    }
    let member_type = get(rt, this, &MEMBER_TYPE)?;
    if member_type != builtin(rt, BuiltinType::Object) && isinstance(rt, flag, member_type)? {
        return Ok(flag);
    }
    Ok(Value::NOT_IMPLEMENTED)
}

/// `Flag.__or__`, `__and__` and `__xor__`.
fn combine(rt: &mut Rt, this: Value, other: Value, op: BinOp, symbol: &str) -> PyResult<Value> {
    let other_value = call_method(rt, this, &GET_VALUE, &[other])?;
    if other_value == Value::NOT_IMPLEMENTED {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    for flag in [this, other] {
        if call_method(rt, this, &GET_VALUE, &[flag])?.is_none() {
            let shown = format_text(rt, flag)?;
            return Err(rt.raise(
                Exc::TypeError,
                format!("'{shown}' cannot be combined with other flags with {symbol}"),
            ));
        }
    }
    let value = get(rt, this, &VALUE_)?;
    let combined = binary(rt, op, value, other_value)?;
    let class = get(rt, this, &CLASS)?;
    call(rt, class, &[combined])
}

/// `Flag.__invert__`.
fn invert(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if call_method(rt, this, &GET_VALUE, &[this])?.is_none() {
        let shown = format_text(rt, this)?;
        return Err(rt.raise(Exc::TypeError, format!("'{shown}' cannot be inverted")));
    }
    let inverted = get(rt, this, &INVERTED)?;
    if inverted.is_none() {
        let boundary = get(rt, this, &BOUNDARY)?;
        let eject = global(rt, this, &G_EJECT)?;
        let keep = global(rt, this, &G_KEEP)?;
        let value = get(rt, this, &VALUE_)?;
        let flipped = number::unary_op(rt, UnaryOp::Invert, value)?;
        let target = if in_pair(rt, boundary, eject, keep)? {
            flipped
        } else {
            let singles = get(rt, this, &SINGLES_MASK)?;
            binary(rt, BinOp::And, singles, flipped)?
        };
        let class = get(rt, this, &CLASS)?;
        let made = call(rt, class, &[target])?;
        set(rt, this, &INVERTED, made)?;
    }
    get(rt, this, &INVERTED)
}

/// `f"{value}"`.
fn format_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let empty = new_str(rt, "")?;
    let shown = objects::repr::format(rt, value, empty)?;
    Ok(super::support::text(shown))
}
