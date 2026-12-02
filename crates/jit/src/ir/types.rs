//! IR result types, their flag bits, and boxing to and from `abi::Value` bits (jit-ir.md §2).

use abi::{Kind, Value};

/// The type byte of an IR instruction: a type number in the low five bits plus flag bits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
#[repr(transparent)]
pub struct IrType(pub u8);

/// Names of the type numbers, indexed by number.
const NAMES: [&str; IrType::COUNT as usize] = [
    "nil", "none", "false", "true", "bool", "int", "flt", "str", "list", "dict", "tuple", "bigint",
    "func", "obj", "val", "ptr", "i64", "i32", "u32", "u16", "u8", "f32",
];

/// `Value::NAN_BASE | k << 47`, the tag word of kind `k`.
const fn tag(kind: Kind) -> u64 {
    Value::NAN_BASE | ((kind as u64) << 47)
}

/// Tag word of immediate ints.
pub const TAG_INT: u64 = tag(Kind::Int);
/// Tag word of bools.
pub const TAG_BOOL: u64 = tag(Kind::Bool);
/// The int payload shift: an IR `int` is the payload shifted left by this many bits.
pub const INT_SHIFT: u32 = 17;
/// Mask of the low bits that are zero in every IR `int`.
pub const INT_LOW_MASK: u64 = (1 << INT_SHIFT) - 1;

impl IrType {
    /// No result (guards, stores, `LOOP`).
    pub const NIL: Self = Self(0);
    /// `None`.
    pub const NONE: Self = Self(1);
    /// `False`.
    pub const FALSE: Self = Self(2);
    /// `True`.
    pub const TRUE: Self = Self(3);
    /// A dynamic bool held as 0 or 1.
    pub const BOOL: Self = Self(4);
    /// An immediate int held as its payload shifted left by [`INT_SHIFT`].
    pub const INT: Self = Self(5);
    /// A float held as canonical f64 bits.
    pub const FLT: Self = Self(6);
    /// Exact `str`, held as its address.
    pub const STR: Self = Self(7);
    /// Exact `list`, held as its address.
    pub const LIST: Self = Self(8);
    /// Exact `dict`, held as its address.
    pub const DICT: Self = Self(9);
    /// Exact `tuple`, held as its address.
    pub const TUPLE: Self = Self(10);
    /// Exact big `int`, held as its address.
    pub const BIGINT: Self = Self(11);
    /// Exact Python function, held as its address.
    pub const FUNC: Self = Self(12);
    /// Any other heap object, held as its address.
    pub const OBJ: Self = Self(13);
    /// A boxed `Value` passed through unchecked.
    pub const VAL: Self = Self(14);
    /// A raw machine address.
    pub const PTR: Self = Self(15);
    /// A raw signed 64-bit integer.
    pub const I64: Self = Self(16);
    /// A raw signed 32-bit integer, sign-extended.
    pub const I32: Self = Self(17);
    /// A raw unsigned 32-bit integer, zero-extended.
    pub const U32: Self = Self(18);
    /// A raw unsigned 16-bit integer, zero-extended.
    pub const U16: Self = Self(19);
    /// A raw unsigned 8-bit integer, zero-extended.
    pub const U8: Self = Self(20);
    /// A raw binary32 float in the low 32 bits of a floating-point register: the narrowed
    /// operands and results of single-precision arithmetic (jit-ir.md §2). Never boxed,
    /// never in a snapshot; `CONV f32.flt` widens it exactly.
    pub const F32: Self = Self(21);
    /// Number of type numbers.
    pub const COUNT: u8 = 22;

    /// Mask of the type number.
    pub const TYPE_MASK: u8 = 0x1f;
    /// Scratch flag for optimisation passes.
    pub const MARK: u8 = 0x20;
    /// Flag: the instruction is an operand of a `PHI`.
    pub const PHI: u8 = 0x40;
    /// Flag: the instruction is a guard and exits on failure.
    pub const GUARD: u8 = 0x80;

    /// The type number without flags.
    #[inline]
    pub const fn base(self) -> Self {
        Self(self.0 & Self::TYPE_MASK)
    }

    /// True when the guard flag is set.
    #[inline]
    pub const fn is_guard(self) -> bool {
        self.0 & Self::GUARD != 0
    }

    /// True when the PHI flag is set.
    #[inline]
    pub const fn is_phi(self) -> bool {
        self.0 & Self::PHI != 0
    }

    /// True when the scratch mark is set.
    #[inline]
    pub const fn is_marked(self) -> bool {
        self.0 & Self::MARK != 0
    }

    /// This type with the guard flag set.
    #[inline]
    pub const fn guarded(self) -> Self {
        Self(self.0 | Self::GUARD)
    }

    /// This type with the flag bits `flags` set.
    #[inline]
    pub const fn with(self, flags: u8) -> Self {
        Self(self.0 | flags)
    }

    /// This type with the flag bits `flags` cleared.
    #[inline]
    pub const fn without(self, flags: u8) -> Self {
        Self(self.0 & !flags)
    }

    /// True for a valid type number (flags ignored).
    #[inline]
    pub const fn is_valid(self) -> bool {
        self.base().0 < Self::COUNT
    }

    /// True for the constant-only primitives `none`, `false` and `true`.
    #[inline]
    pub const fn is_prim(self) -> bool {
        let n = self.base().0;
        n >= Self::NONE.0 && n <= Self::TRUE.0
    }

    /// True for the heap kinds `str` through `obj`, held as addresses.
    #[inline]
    pub const fn is_heap(self) -> bool {
        let n = self.base().0;
        n >= Self::STR.0 && n <= Self::OBJ.0
    }

    /// True for types that box to a `Value` (`none` through `val`).
    #[inline]
    pub const fn is_value(self) -> bool {
        let n = self.base().0;
        n >= Self::NONE.0 && n <= Self::VAL.0
    }

    /// True for the raw machine types `ptr` through `u8`.
    #[inline]
    pub const fn is_raw(self) -> bool {
        let n = self.base().0;
        n >= Self::PTR.0 && n < Self::COUNT
    }

    /// True for raw integer types (`i64` through `u8`).
    #[inline]
    pub const fn is_raw_int(self) -> bool {
        let n = self.base().0;
        n >= Self::I64.0 && n <= Self::U8.0
    }

    /// True when values of this type live in floating-point registers (`flt`, `f32`).
    #[inline]
    pub const fn is_fp(self) -> bool {
        let n = self.base().0;
        n == Self::FLT.0 || n == Self::F32.0
    }

    /// Width in bytes of a raw type in memory (8 for every other type).
    #[inline]
    pub const fn width(self) -> u32 {
        match self.base().0 {
            17 | 18 | 21 => 4,
            19 => 2,
            20 => 1,
            _ => 8,
        }
    }

    /// The `Value` kind whose tag a value of this type carries, for typed value types.
    pub const fn kind(self) -> Option<Kind> {
        match self.base().0 {
            1 => Some(Kind::None),
            2..=4 => Some(Kind::Bool),
            5 => Some(Kind::Int),
            6 => Some(Kind::Float),
            7 => Some(Kind::Str),
            8 => Some(Kind::List),
            9 => Some(Kind::Dict),
            10 => Some(Kind::Tuple),
            11 => Some(Kind::BigInt),
            12 => Some(Kind::Func),
            13 => Some(Kind::Obj),
            _ => None,
        }
    }

    /// The heap type for a heap `Value` kind.
    pub const fn of_heap_kind(kind: Kind) -> Option<Self> {
        match kind {
            Kind::Str => Some(Self::STR),
            Kind::List => Some(Self::LIST),
            Kind::Dict => Some(Self::DICT),
            Kind::Tuple => Some(Self::TUPLE),
            Kind::BigInt => Some(Self::BIGINT),
            Kind::Func => Some(Self::FUNC),
            Kind::Obj => Some(Self::OBJ),
            _ => None,
        }
    }

    /// The dump name of the type number (flags ignored).
    pub const fn name(self) -> &'static str {
        if self.is_valid() {
            NAMES[self.base().0 as usize]
        } else {
            "?"
        }
    }

    /// The type named `name` in dumps.
    pub fn from_name(name: &str) -> Option<Self> {
        NAMES
            .iter()
            .position(|candidate| *candidate == name)
            .map(|index| Self(index as u8))
    }
}

/// Canonicalises f64 bits the way `Value::from_f64` does: every NaN becomes the quiet NaN with
/// payload zero and its sign kept; everything else is unchanged.
#[inline]
pub const fn canonical_f64(bits: u64) -> u64 {
    Value::from_f64(f64::from_bits(bits)).to_bits()
}

/// Reverses the bytes of a raw word, preserving the IR type's register representation.
pub(crate) const fn byte_swap(t: IrType, bits: u64) -> u64 {
    match t {
        IrType::U16 => (bits as u16).swap_bytes() as u64,
        IrType::I32 => (bits as i32).swap_bytes() as i64 as u64,
        IrType::U32 => (bits as u32).swap_bytes() as u64,
        IrType::I64 | IrType::FLT => bits.swap_bytes(),
        _ => unreachable!(),
    }
}

/// Boxes the register contents `raw` of type `t` into `Value` bits; `None` for types that do
/// not box (`nil` and the raw types).
pub const fn box_bits(t: IrType, raw: u64) -> Option<u64> {
    let base = t.base();
    Some(match base.0 {
        1 => Value::NONE.to_bits(),
        2 => Value::FALSE.to_bits(),
        3 => Value::TRUE.to_bits(),
        4 => TAG_BOOL | (raw & 1),
        5 => TAG_INT | (raw >> INT_SHIFT),
        6 => canonical_f64(raw),
        7..=13 => match t.kind() {
            Some(kind) => tag(kind) | (raw & Value::PAYLOAD_MASK),
            None => return None,
        },
        14 => raw,
        _ => return None,
    })
}

/// Checks that `bits` is a `Value` of type `t` and returns its register contents; `None` when
/// the check fails or `t` is not a value type. With `ints`, a bool is accepted as an `int`.
pub const fn unbox_bits(t: IrType, bits: u64, ints: bool) -> Option<u64> {
    let value = Value::from_bits(bits);
    let base = t.base();
    match base.0 {
        1 => check(value.is_none(), bits),
        2 => check(bits == Value::FALSE.to_bits(), bits),
        3 => check(bits == Value::TRUE.to_bits(), bits),
        4 => check(value.is_bool(), bits & 1),
        5 => {
            let accepted = if ints {
                value.is_int_or_bool()
            } else {
                value.is_int()
            };
            check(accepted, bits << INT_SHIFT)
        }
        6 => check(value.is_float(), bits),
        7..=13 => match t.kind() {
            Some(kind) => check(value.is_kind(kind), bits & Value::PAYLOAD_MASK),
            None => None,
        },
        14 => Some(bits),
        _ => None,
    }
}

/// `Some(raw)` when `ok`.
const fn check(ok: bool, raw: u64) -> Option<u64> {
    if ok { Some(raw) } else { None }
}

/// The IR `int` (shifted) of a Python int payload, or `None` outside the immediate range.
pub const fn int_raw(payload: i64) -> Option<u64> {
    if payload < Value::INT_MIN || payload > Value::INT_MAX {
        None
    } else {
        Some((payload << INT_SHIFT) as u64)
    }
}

/// The Python int payload of an IR `int`.
#[inline]
pub const fn int_payload(raw: u64) -> i64 {
    (raw as i64) >> INT_SHIFT
}

/// High half of an unsigned 128-bit product of two register words.
pub(crate) const fn umulh(a: u64, b: u64) -> u64 {
    ((a as u128 * b as u128) >> 64) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_match_value() {
        assert_eq!(TAG_INT, 0xfff8_8000_0000_0000);
        assert_eq!(TAG_BOOL, 0xfff9_0000_0000_0000);
        assert_eq!(Value::NONE.to_bits(), 0xfff9_8000_0000_0000);
        assert_eq!(tag(Kind::Obj), 0xfffc_0000_0000_0000);
        assert_eq!(tag(Kind::Func), 0xffff_0000_0000_0000);
        assert_eq!(Value::TAGGED_MIN, 0xfff8_8000_0000_0000);
    }

    #[test]
    fn names_round_trip() {
        for n in 0..IrType::COUNT {
            let t = IrType(n);
            assert_eq!(IrType::from_name(t.name()), Some(t));
        }
        assert_eq!(IrType::from_name("nope"), None);
    }

    #[test]
    fn int_boxing_matches_value() {
        for payload in [0, 1, -1, 42, Value::INT_MAX, Value::INT_MIN, -12345] {
            let value = Value::int(payload).expect("immediate");
            let raw = unbox_bits(IrType::INT, value.to_bits(), false).expect("int");
            assert_eq!(raw, int_raw(payload).expect("range"));
            assert_eq!(int_payload(raw), payload);
            assert_eq!(raw & INT_LOW_MASK, 0);
            assert_eq!(box_bits(IrType::INT, raw), Some(value.to_bits()));
        }
        assert_eq!(int_raw(Value::INT_MAX + 1), None);
    }

    #[test]
    fn bool_as_int_needs_ints_flag() {
        let t = Value::TRUE.to_bits();
        assert_eq!(unbox_bits(IrType::INT, t, false), None);
        assert_eq!(unbox_bits(IrType::INT, t, true), int_raw(1));
        assert_eq!(unbox_bits(IrType::BOOL, t, false), Some(1));
        assert_eq!(box_bits(IrType::BOOL, 0), Some(Value::FALSE.to_bits()));
    }

    #[test]
    fn float_boxing_is_identity_on_canonical_bits() {
        for f in [
            0.0,
            -0.0,
            1.5,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            -f64::NAN,
        ] {
            let bits = Value::from_f64(f).to_bits();
            assert_eq!(unbox_bits(IrType::FLT, bits, false), Some(bits));
            assert_eq!(box_bits(IrType::FLT, bits), Some(bits));
        }
        // The default NaNs of both instruction sets are floats, not tags.
        for nan in [0x7ff8_0000_0000_0000_u64, 0xfff8_0000_0000_0000] {
            assert!(Value::from_bits(nan).is_float());
            assert_eq!(canonical_f64(nan), nan);
        }
        // A payload-carrying negative NaN would alias a tag; canonicalisation removes it.
        let alias = 0xfff8_8000_0000_0001_u64;
        assert!(!Value::from_bits(alias).is_float());
        assert_eq!(canonical_f64(alias), 0xfff8_0000_0000_0000);
        assert_eq!(unbox_bits(IrType::FLT, Value::NONE.to_bits(), false), None);
    }

    #[test]
    fn heap_boxing_checks_the_kind() {
        let addr = 0x1234_5670_u64;
        let list = box_bits(IrType::LIST, addr).expect("heap");
        assert!(Value::from_bits(list).is_list());
        assert_eq!(unbox_bits(IrType::LIST, list, false), Some(addr));
        assert_eq!(unbox_bits(IrType::TUPLE, list, false), None);
        assert_eq!(unbox_bits(IrType::VAL, list, false), Some(list));
        assert_eq!(box_bits(IrType::PTR, addr), None);
        assert_eq!(unbox_bits(IrType::I64, list, false), None);
    }

    #[test]
    fn flags_and_ranges() {
        let t = IrType::INT.guarded().with(IrType::PHI);
        assert!(t.is_guard() && t.is_phi() && !t.is_marked());
        assert_eq!(t.base(), IrType::INT);
        assert_eq!(t.without(IrType::PHI).base(), IrType::INT);
        assert!(IrType::OBJ.is_heap() && !IrType::VAL.is_heap());
        assert!(IrType::VAL.is_value() && !IrType::PTR.is_value());
        assert!(IrType::U8.is_raw_int() && !IrType::PTR.is_raw_int() && !IrType::F32.is_raw_int());
        assert!(IrType::F32.is_raw() && IrType::F32.is_fp() && !IrType::F32.is_value());
        assert_eq!(IrType::F32.width(), 4);
        assert_eq!(IrType::U16.width(), 2);
        assert_eq!(IrType::of_heap_kind(Kind::Func), Some(IrType::FUNC));
    }
}
