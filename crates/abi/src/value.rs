//! The 8-byte NaN-boxed [`Value`] (PLAN.md §2.2, rules V1–V8).
//!
//! ```text
//! float   any u64 below 0xfff8_8000_0000_0000, stored raw
//! tagged  0xfff8_0000_0000_0000 | k << 47 | payload47
//! ```
//!
//! `k` is the [`Kind`] tag. Tags 8 and above carry a heap address, so a single unsigned
//! compare against [`Value::HEAP_MIN`] separates heap pointers from everything else (V1).

use core::cmp::Ordering;
use core::fmt;
use core::ptr::with_exposed_provenance_mut;

/// Which kind of Python value a [`Value`] holds; the discriminant is the NaN-box tag `k`.
///
/// Tags 5–7 and 15 are reserved and never produced. Heap kinds other than [`Kind::Obj`]
/// mean the object's type is *exactly* that builtin (V2); subclasses use [`Kind::Obj`].
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Kind {
    /// An IEEE double stored raw; the only kind without a tag.
    Float = 0,
    /// Signed 47-bit integer in `[Value::INT_MIN, Value::INT_MAX]`.
    Int = 1,
    /// `True` or `False`; payload 1 or 0.
    Bool = 2,
    /// The `None` singleton.
    None = 3,
    /// Internal sentinels plus `Ellipsis`, `NotImplemented` and `JavaScript`'s `undefined`; see
    /// [`Value::UNBOUND`].
    Special = 4,
    /// Any heap object without a dedicated kind: instances, subclasses of builtins, types,
    /// modules and every other boxed object.
    Obj = 8,
    /// Exact `str`.
    Str = 9,
    /// Exact `list`.
    List = 10,
    /// Exact `dict`.
    Dict = 11,
    /// Exact `tuple`.
    Tuple = 12,
    /// Exact `int` outside the immediate range (V3: never holds an immediate-range value).
    BigInt = 13,
    /// Exact Python function.
    Func = 14,
}

impl Kind {
    /// The kind whose tag is `tag`, or `None` for 0, the reserved tags 5–7 and 15, and
    /// anything above 15. Float has no tag and is never returned.
    #[inline]
    pub const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(Self::Int),
            2 => Some(Self::Bool),
            3 => Some(Self::None),
            4 => Some(Self::Special),
            8 => Some(Self::Obj),
            9 => Some(Self::Str),
            10 => Some(Self::List),
            11 => Some(Self::Dict),
            12 => Some(Self::Tuple),
            13 => Some(Self::BigInt),
            14 => Some(Self::Func),
            _ => None,
        }
    }

    /// True for the kinds whose payload is a heap address.
    #[inline(always)]
    pub const fn is_heap(self) -> bool {
        self as u8 >= Self::Obj as u8
    }

    /// The tag bits shared by every value of this kind, payload zero.
    #[inline(always)]
    const fn tag_bits(self) -> u64 {
        Value::NAN_BASE | ((self as u64) << Value::TAG_SHIFT)
    }
}

/// A Python value in 64 bits. Floats are stored raw; everything else lives in the
/// negative-quiet-NaN space as `NAN_BASE | k << 47 | payload47`.
///
/// `==` on `Value` is bit equality, which is Python's `is` (V6), never Python's `==`.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct Value(u64);

impl Value {
    /// Base of the tagged space: the negative quiet NaN with tag 0.
    pub const NAN_BASE: u64 = 0xfff8_0000_0000_0000;
    /// Every bit pattern below this is a float.
    pub const TAGGED_MIN: u64 = Kind::Int.tag_bits();
    /// Every bit pattern at or above this is a heap pointer: one unsigned compare for the GC.
    pub const HEAP_MIN: u64 = Kind::Obj.tag_bits();
    /// The 47 payload bits below the tag.
    pub const PAYLOAD_MASK: u64 = (1 << Self::TAG_SHIFT) - 1;
    /// Smallest immediate int, `-2**46`.
    pub const INT_MIN: i64 = -(1 << 46);
    /// Largest immediate int, `2**46 - 1`.
    pub const INT_MAX: i64 = (1 << 46) - 1;
    /// The canonical quiet NaN every NaN is reduced to (sign kept), so no float aliases a tag.
    pub const CANON_NAN: u64 = 0x7ff8_0000_0000_0000;

    /// Bit position of the kind tag.
    const TAG_SHIFT: u32 = 47;
    /// Shift that moves a 47-bit payload to the top of the word (and back, arithmetically).
    const PAYLOAD_SHIFT: u32 = 64 - Self::TAG_SHIFT;
    /// Sign bit of an IEEE double.
    const SIGN_BIT: u64 = 1 << 63;

    /// Python `None`.
    pub const NONE: Self = Self::tagged(Kind::None, 0);
    /// Python `False`.
    pub const FALSE: Self = Self::tagged(Kind::Bool, 0);
    /// Python `True`.
    pub const TRUE: Self = Self::tagged(Kind::Bool, 1);
    /// An unassigned local, cell or global; never reaches Python code.
    pub const UNBOUND: Self = Self::tagged(Kind::Special, 0);
    /// `LOAD_METHOD` found no receiver to pass (F6); never reaches Python code.
    pub const NO_SELF: Self = Self::tagged(Kind::Special, 1);
    /// A lookup found nothing, without allocating an exception; never reaches Python code.
    pub const MISSING: Self = Self::tagged(Kind::Special, 2);
    /// A helper raised: the exception is in `th.exc`; never reaches Python code.
    pub const ERR: Self = Self::tagged(Kind::Special, 3);
    /// Python `Ellipsis` (`...`).
    pub const ELLIPSIS: Self = Self::tagged(Kind::Special, 4);
    /// Python `NotImplemented`.
    pub const NOT_IMPLEMENTED: Self = Self::tagged(Kind::Special, 5);
    /// A dead temporary the collector cleared under `--gc-verify` (in place of `None`); reading
    /// it as a Python value traps in debug builds (`Rt::type_of`). Never reaches Python code.
    pub const CLEARED: Self = Self::tagged(Kind::Special, 6);
    /// `JavaScript`/`TypeScript` `undefined`; a first-class value of type `UndefinedType`.
    pub const UNDEFINED: Self = Self::tagged(Kind::Special, 7);

    #[inline(always)]
    const fn tagged(kind: Kind, payload: u64) -> Self {
        Self(kind.tag_bits() | payload)
    }

    /// `bits >> 47`: identical for every value of one tagged kind.
    #[inline(always)]
    const fn tag17(self) -> u64 {
        self.0 >> Self::TAG_SHIFT
    }

    #[inline(always)]
    const fn payload(self) -> u64 {
        self.0 & Self::PAYLOAD_MASK
    }

    /// The int payload moved to the top of the word, so CPU overflow flags are exact for
    /// 47 bits and an arithmetic shift right recovers the value.
    #[inline(always)]
    const fn shifted_int(self) -> i64 {
        (self.0 << Self::PAYLOAD_SHIFT) as i64
    }

    /// Re-tags a [`Self::shifted_int`] result whose low 17 bits are zero.
    #[inline(always)]
    const fn from_shifted_int(shifted: i64) -> Self {
        Self(Kind::Int.tag_bits() | (shifted as u64 >> Self::PAYLOAD_SHIFT))
    }

    // ── raw bits and kind ──────────────────────────────────────────────────────────

    /// The raw 64-bit word, for code that stores or transports values opaquely.
    #[inline(always)]
    pub const fn to_bits(self) -> u64 {
        self.0
    }

    /// Reinterprets a raw word produced by [`Self::to_bits`]. A word with a reserved tag
    /// makes [`Self::kind`] panic; a heap payload is only meaningful if it is a live object.
    #[inline(always)]
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// The kind of this value.
    ///
    /// # Panics
    /// If the value carries a reserved tag, which only [`Self::from_bits`] can produce.
    #[inline]
    pub const fn kind(self) -> Kind {
        if self.is_float() {
            return Kind::Float;
        }
        match Kind::from_tag((self.tag17() & 0xf) as u8) {
            Some(kind) => kind,
            None => panic!("Value carries a reserved kind tag"),
        }
    }

    /// True when this value is of `kind`. For a constant `kind` this is one compare of
    /// `bits >> 47`, the exact-type fast path of V2.
    #[inline(always)]
    pub const fn is_kind(self, kind: Kind) -> bool {
        match kind {
            Kind::Float => self.is_float(),
            _ => self.tag17() == kind.tag_bits() >> Self::TAG_SHIFT,
        }
    }

    /// A stable `id()` for this value. Heap values use their address, which is 16-byte
    /// aligned; immediates map injectively to numbers with a nonzero low nibble, so the two
    /// ranges never collide (V6). Immediate ids exceed 64 bits.
    #[inline]
    pub const fn id(self) -> u128 {
        if self.is_heap() {
            self.addr() as u128
        } else {
            ((self.0 as u128) << 4) | 1
        }
    }

    // ── floats ─────────────────────────────────────────────────────────────────────

    /// Boxes a float. NaNs are reduced to [`Self::CANON_NAN`] with their sign kept, so no
    /// float can alias a tagged value and arithmetic on stored floats stays untagged (V5).
    #[inline(always)]
    pub const fn from_f64(f: f64) -> Self {
        let bits = f.to_bits();
        if f.is_nan() {
            Self(Self::CANON_NAN | (bits & Self::SIGN_BIT))
        } else {
            Self(bits)
        }
    }

    /// True for floats.
    #[inline(always)]
    pub const fn is_float(self) -> bool {
        self.0 < Self::TAGGED_MIN
    }

    /// The float held by a float value.
    #[inline(always)]
    pub const fn as_f64(self) -> f64 {
        debug_assert!(self.is_float(), "as_f64 on a non-float Value");
        f64::from_bits(self.0)
    }

    // ── ints and bools ─────────────────────────────────────────────────────────────

    /// Boxes an immediate int; `None` outside `[INT_MIN, INT_MAX]`, where the caller
    /// allocates a bigint instead (V3).
    #[inline(always)]
    pub const fn int(i: i64) -> Option<Self> {
        if (i << Self::PAYLOAD_SHIFT) >> Self::PAYLOAD_SHIFT == i {
            Some(Self::tagged(Kind::Int, i as u64 & Self::PAYLOAD_MASK))
        } else {
            None
        }
    }

    /// True for immediate ints (not bools).
    #[inline(always)]
    pub const fn is_int(self) -> bool {
        self.is_kind(Kind::Int)
    }

    /// True for immediate ints and bools: Python's `bool ⊂ int` in one compare.
    #[inline(always)]
    pub const fn is_int_or_bool(self) -> bool {
        self.tag17()
            .wrapping_sub(Kind::Int.tag_bits() >> Self::TAG_SHIFT)
            <= 1
    }

    /// The payload of an int or bool, sign-extended.
    #[inline(always)]
    pub const fn as_int(self) -> i64 {
        debug_assert!(
            self.is_int_or_bool(),
            "as_int on a Value that is not int or bool"
        );
        self.shifted_int() >> Self::PAYLOAD_SHIFT
    }

    /// `self + other` for two ints or bools; `None` when the sum leaves the immediate range.
    /// Uses the CPU overflow flag on the shifted payloads (V4; arm64 `lsl; adds; b.vs; orr`).
    #[inline(always)]
    pub const fn int_add(self, other: Self) -> Option<Self> {
        match self.shifted_int().overflowing_add(other.shifted_int()) {
            (sum, false) => Some(Self::from_shifted_int(sum)),
            (_, true) => None,
        }
    }

    /// `self - other` for two ints or bools; `None` when the difference leaves the range.
    #[inline(always)]
    pub const fn int_sub(self, other: Self) -> Option<Self> {
        match self.shifted_int().overflowing_sub(other.shifted_int()) {
            (diff, false) => Some(Self::from_shifted_int(diff)),
            (_, true) => None,
        }
    }

    /// `self * other` for two ints or bools; `None` when the product leaves the range.
    #[inline(always)]
    pub const fn int_mul(self, other: Self) -> Option<Self> {
        match self.as_int().checked_mul(other.as_int()) {
            Some(product) => Self::int(product),
            None => None,
        }
    }

    /// `-self` for an int or bool; `None` only for `-INT_MIN`.
    #[inline(always)]
    pub const fn int_neg(self) -> Option<Self> {
        Self::int(-self.as_int())
    }

    /// `self < other` for two ints or bools.
    #[inline(always)]
    pub const fn int_lt(self, other: Self) -> bool {
        self.shifted_int() < other.shifted_int()
    }

    /// `self <= other` for two ints or bools.
    #[inline(always)]
    pub const fn int_le(self, other: Self) -> bool {
        self.shifted_int() <= other.shifted_int()
    }

    /// `self == other` for two ints or bools; unlike bit equality, `True == 1`.
    #[inline(always)]
    pub const fn int_eq(self, other: Self) -> bool {
        self.shifted_int() == other.shifted_int()
    }

    /// Three-way comparison of two ints or bools.
    #[inline]
    pub const fn int_cmp(self, other: Self) -> Ordering {
        let (a, b) = (self.shifted_int(), other.shifted_int());
        if a < b {
            Ordering::Less
        } else if a == b {
            Ordering::Equal
        } else {
            Ordering::Greater
        }
    }

    /// `True` or `False`.
    #[inline(always)]
    pub const fn from_bool(b: bool) -> Self {
        Self::tagged(Kind::Bool, b as u64)
    }

    /// True for `True` and `False`.
    #[inline(always)]
    pub const fn is_bool(self) -> bool {
        self.is_kind(Kind::Bool)
    }

    /// The truth of a bool value.
    #[inline(always)]
    pub const fn as_bool(self) -> bool {
        debug_assert!(self.is_bool(), "as_bool on a non-bool Value");
        self.payload() != 0
    }

    // ── None and specials ──────────────────────────────────────────────────────────

    /// True for `None`.
    #[inline(always)]
    pub const fn is_none(self) -> bool {
        self.0 == Self::NONE.0
    }

    /// True for every [`Kind::Special`] value, internal sentinels included.
    #[inline(always)]
    pub const fn is_special(self) -> bool {
        self.is_kind(Kind::Special)
    }

    /// True for [`Self::UNBOUND`].
    #[inline(always)]
    pub const fn is_unbound(self) -> bool {
        self.0 == Self::UNBOUND.0
    }

    /// True for [`Self::NO_SELF`].
    #[inline(always)]
    pub const fn is_no_self(self) -> bool {
        self.0 == Self::NO_SELF.0
    }

    /// True for [`Self::MISSING`].
    #[inline(always)]
    pub const fn is_missing(self) -> bool {
        self.0 == Self::MISSING.0
    }

    /// An argument binder's slot array: `positional` in its leading slots, [`Self::MISSING`]
    /// in the rest. Built element-wise so it compiles to a few selects rather than the
    /// `memset_pattern16` + `memmove` calls of `[MISSING; N]` + `copy_from_slice`.
    ///
    /// # Panics
    /// When `positional` holds more than `N` values (binders check the count first).
    #[inline(always)]
    pub fn padded<const N: usize>(positional: &[Self]) -> [Self; N] {
        assert!(positional.len() <= N, "more positional values than slots");
        core::array::from_fn(|i| positional.get(i).copied().unwrap_or(Self::MISSING))
    }

    /// True for [`Self::ERR`].
    #[inline(always)]
    pub const fn is_err(self) -> bool {
        self.0 == Self::ERR.0
    }

    /// True for [`Self::ELLIPSIS`].
    #[inline(always)]
    pub const fn is_ellipsis(self) -> bool {
        self.0 == Self::ELLIPSIS.0
    }

    /// True for [`Self::NOT_IMPLEMENTED`].
    #[inline(always)]
    pub const fn is_not_implemented(self) -> bool {
        self.0 == Self::NOT_IMPLEMENTED.0
    }

    /// True for [`Self::CLEARED`].
    #[inline(always)]
    pub const fn is_cleared(self) -> bool {
        self.0 == Self::CLEARED.0
    }

    /// True for [`Self::UNDEFINED`].
    #[inline(always)]
    pub const fn is_undefined(self) -> bool {
        self.0 == Self::UNDEFINED.0
    }

    // ── heap values ────────────────────────────────────────────────────────────────

    /// Boxes a pointer to a heap object of the given heap `kind`, exposing its provenance
    /// so [`Self::as_ptr`] can rebuild it. The address must be 16-byte aligned and below
    /// `2**47` (V7).
    #[inline(always)]
    pub fn heap<T>(kind: Kind, ptr: *mut T) -> Self {
        let addr = ptr.expose_provenance() as u64;
        debug_assert!(kind.is_heap(), "Value::heap with non-heap kind {kind:?}");
        debug_assert!(
            addr <= Self::PAYLOAD_MASK,
            "heap address {addr:#x} above 2**47"
        );
        debug_assert!(
            addr.is_multiple_of(16),
            "heap address {addr:#x} not 16-byte aligned"
        );
        Self::tagged(kind, addr)
    }

    /// True for heap pointers of any kind (V1).
    #[inline(always)]
    pub const fn is_heap(self) -> bool {
        self.0 >= Self::HEAP_MIN
    }

    /// The address of a heap value.
    #[inline(always)]
    pub const fn addr(self) -> usize {
        debug_assert!(self.is_heap(), "addr on a non-heap Value");
        self.payload() as usize
    }

    /// The object pointer of a heap value, with the provenance exposed by [`Self::heap`].
    #[inline(always)]
    pub const fn as_ptr<T>(self) -> *mut T {
        with_exposed_provenance_mut(self.addr())
    }

    /// True for heap objects without a dedicated kind ([`Kind::Obj`]).
    #[inline(always)]
    pub const fn is_obj(self) -> bool {
        self.is_kind(Kind::Obj)
    }

    /// True for exact `str`.
    #[inline(always)]
    pub const fn is_str(self) -> bool {
        self.is_kind(Kind::Str)
    }

    /// True for exact `list`.
    #[inline(always)]
    pub const fn is_list(self) -> bool {
        self.is_kind(Kind::List)
    }

    /// True for exact `dict`.
    #[inline(always)]
    pub const fn is_dict(self) -> bool {
        self.is_kind(Kind::Dict)
    }

    /// True for exact `tuple`.
    #[inline(always)]
    pub const fn is_tuple(self) -> bool {
        self.is_kind(Kind::Tuple)
    }

    /// True for exact `int` outside the immediate range.
    #[inline(always)]
    pub const fn is_bigint(self) -> bool {
        self.is_kind(Kind::BigInt)
    }

    /// True for exact Python functions.
    #[inline(always)]
    pub const fn is_func(self) -> bool {
        self.is_kind(Kind::Func)
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind() {
            Kind::Float => write!(f, "Value::from_f64({:?})", self.as_f64()),
            Kind::Int => write!(f, "Value::int({})", self.as_int()),
            Kind::Bool if self.as_bool() => f.write_str("Value::TRUE"),
            Kind::Bool => f.write_str("Value::FALSE"),
            Kind::None => f.write_str("Value::NONE"),
            Kind::Special => match *self {
                Self::UNBOUND => f.write_str("Value::UNBOUND"),
                Self::NO_SELF => f.write_str("Value::NO_SELF"),
                Self::MISSING => f.write_str("Value::MISSING"),
                Self::ERR => f.write_str("Value::ERR"),
                Self::ELLIPSIS => f.write_str("Value::ELLIPSIS"),
                Self::NOT_IMPLEMENTED => f.write_str("Value::NOT_IMPLEMENTED"),
                Self::CLEARED => f.write_str("Value::CLEARED"),
                Self::UNDEFINED => f.write_str("Value::UNDEFINED"),
                _ => write!(f, "Value(special {})", self.payload()),
            },
            kind => write!(f, "Value::heap({kind:?}, {:#x})", self.addr()),
        }
    }
}

#[cfg(test)]
mod tests {
    use core::cmp::Ordering;
    use core::hint::black_box;
    use core::ptr::with_exposed_provenance_mut;

    use super::{Kind, Value};

    const fn int(i: i64) -> Value {
        Value::int(i).unwrap()
    }

    fn heap(kind: Kind, addr: usize) -> Value {
        Value::heap(kind, with_exposed_provenance_mut::<u8>(addr))
    }

    const SPECIALS: [Value; 7] = [
        Value::UNBOUND,
        Value::NO_SELF,
        Value::MISSING,
        Value::ERR,
        Value::ELLIPSIS,
        Value::NOT_IMPLEMENTED,
        Value::UNDEFINED,
    ];

    const HEAP_KINDS: [Kind; 7] = [
        Kind::Obj,
        Kind::Str,
        Kind::List,
        Kind::Dict,
        Kind::Tuple,
        Kind::BigInt,
        Kind::Func,
    ];

    /// One or more values of every kind, at the edges of each payload range.
    fn samples() -> Vec<Value> {
        let mut values = vec![
            Value::from_f64(0.0),
            Value::from_f64(-0.0),
            Value::from_f64(f64::NEG_INFINITY),
            Value::from_f64(f64::NAN),
            Value::from_f64(-f64::NAN),
            Value::from_f64(f64::MIN),
            int(0),
            int(-1),
            int(Value::INT_MIN),
            int(Value::INT_MAX),
            Value::TRUE,
            Value::FALSE,
            Value::NONE,
        ];
        values.extend(SPECIALS);
        for kind in HEAP_KINDS {
            values.push(heap(kind, 0x10));
            values.push(heap(kind, 0x7fff_ffff_fff0));
        }
        values
    }

    #[test]
    fn layout_constants() {
        assert_eq!(Value::TAGGED_MIN, 0xfff8_8000_0000_0000);
        assert_eq!(Value::HEAP_MIN, 0xfffc_0000_0000_0000);
        assert_eq!(Value::PAYLOAD_MASK, 0x7fff_ffff_ffff);
        assert_eq!(Value::INT_MIN, -0x4000_0000_0000);
        assert_eq!(Value::INT_MAX, 0x3fff_ffff_ffff);
        assert_eq!(Value::NONE.to_bits(), 0xfff9_8000_0000_0000);
        assert_eq!(Value::TRUE.to_bits(), 0xfff9_0000_0000_0001);
        assert_eq!(Value::UNBOUND.to_bits(), 0xfffa_0000_0000_0000);
        assert_eq!(Value::NOT_IMPLEMENTED.to_bits(), 0xfffa_0000_0000_0005);
    }

    #[test]
    fn ints_round_trip_and_reject_out_of_range() {
        for i in [
            0,
            1,
            -1,
            Value::INT_MAX,
            Value::INT_MIN,
            12_345_678_901_234,
            -68_765_432_109_876,
        ] {
            let v = int(i);
            assert!(v.is_int() && v.is_int_or_bool() && !v.is_float() && !v.is_heap());
            assert_eq!(v.as_int(), i);
            assert_eq!(Value::from_bits(v.to_bits()), v);
        }
        for i in [Value::INT_MAX + 1, Value::INT_MIN - 1, i64::MAX, i64::MIN] {
            assert!(Value::int(i).is_none(), "{i}");
        }
    }

    #[test]
    fn int_add_sub_overflow_at_the_range_edges() {
        assert!(int(Value::INT_MAX).int_add(int(1)).is_none());
        assert!(int(Value::INT_MIN).int_add(int(-1)).is_none());
        assert!(int(Value::INT_MIN).int_sub(int(1)).is_none());
        assert!(int(Value::INT_MAX).int_sub(int(-1)).is_none());
        assert!(int(0).int_sub(int(Value::INT_MIN)).is_none());
        assert_eq!(
            int(Value::INT_MAX).int_add(int(-1)).unwrap().as_int(),
            Value::INT_MAX - 1
        );
        assert_eq!(
            int(Value::INT_MAX)
                .int_add(int(Value::INT_MIN))
                .unwrap()
                .as_int(),
            -1
        );
        assert_eq!(int(-5).int_add(int(3)).unwrap().as_int(), -2);
        assert_eq!(int(-5).int_sub(int(3)).unwrap().as_int(), -8);
        assert_eq!(
            int(-1).int_sub(int(Value::INT_MAX)).unwrap(),
            int(Value::INT_MIN)
        );
        assert_eq!(Value::TRUE.int_add(Value::TRUE).unwrap(), int(2));
        assert_eq!(Value::FALSE.int_sub(Value::TRUE).unwrap(), int(-1));
    }

    #[test]
    fn int_mul_overflow_at_the_range_edges() {
        let two_23 = 1 << 23;
        assert!(int(two_23).int_mul(int(two_23)).is_none());
        assert_eq!(
            int(two_23).int_mul(int(-two_23)).unwrap(),
            int(Value::INT_MIN)
        );
        assert!(int(Value::INT_MIN).int_mul(int(-1)).is_none());
        assert!(int(Value::INT_MAX).int_mul(int(2)).is_none());
        assert!(int(Value::INT_MAX).int_mul(int(Value::INT_MAX)).is_none());
        assert!(int(Value::INT_MIN).int_mul(int(Value::INT_MIN)).is_none());
        assert_eq!(
            int(Value::INT_MAX).int_mul(int(1)).unwrap(),
            int(Value::INT_MAX)
        );
        assert_eq!(
            int(Value::INT_MIN).int_mul(int(1)).unwrap(),
            int(Value::INT_MIN)
        );
        assert_eq!(
            int(Value::INT_MAX).int_mul(int(-1)).unwrap(),
            int(-Value::INT_MAX)
        );
        assert_eq!(int(0).int_mul(int(Value::INT_MIN)).unwrap(), int(0));
        assert_eq!(int(-7).int_mul(int(6)).unwrap(), int(-42));
        assert_eq!(Value::TRUE.int_mul(int(9)).unwrap(), int(9));
    }

    #[test]
    fn int_neg_overflows_only_for_int_min() {
        assert!(int(Value::INT_MIN).int_neg().is_none());
        assert_eq!(
            int(Value::INT_MIN + 1).int_neg().unwrap(),
            int(Value::INT_MAX)
        );
        assert_eq!(
            int(Value::INT_MAX).int_neg().unwrap(),
            int(Value::INT_MIN + 1)
        );
        assert_eq!(int(0).int_neg().unwrap(), int(0));
        assert_eq!(int(-1).int_neg().unwrap(), int(1));
        assert_eq!(Value::TRUE.int_neg().unwrap(), int(-1));
    }

    #[test]
    fn int_ordering_and_equality() {
        assert!(int(-5).int_lt(int(3)) && !int(3).int_lt(int(-5)));
        assert!(!int(3).int_lt(int(3)) && int(3).int_le(int(3)));
        assert!(int(Value::INT_MIN).int_lt(int(Value::INT_MAX)));
        assert!(!int(Value::INT_MAX).int_le(int(Value::INT_MIN)));
        assert!(int(1).int_eq(Value::TRUE) && int(0).int_eq(Value::FALSE));
        assert_ne!(int(1), Value::TRUE);
        assert!(!int(-1).int_eq(int(1)));
        assert_eq!(int(-1).int_cmp(int(0)), Ordering::Less);
        assert_eq!(int(7).int_cmp(int(7)), Ordering::Equal);
        assert_eq!(
            int(Value::INT_MAX).int_cmp(int(Value::INT_MIN)),
            Ordering::Greater
        );
        assert_eq!(Value::FALSE.int_cmp(Value::TRUE), Ordering::Less);
    }

    #[test]
    fn floats_round_trip_and_arithmetic_stays_untagged() {
        let floats = [
            0.0,
            -0.0,
            1.5,
            -1.5,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
            f64::MIN,
            f64::MIN_POSITIVE,
            f64::NAN,
            -f64::NAN,
            black_box(0.0_f64) / 0.0,
            -(black_box(0.0_f64) / 0.0),
            f64::from_bits(0xfffc_dead_beef_0001),
            f64::from_bits(u64::MAX),
        ];
        for f in floats {
            let v = Value::from_f64(f);
            assert!(
                v.is_float() && !v.is_heap() && !v.is_int_or_bool(),
                "{:x}",
                v.to_bits()
            );
            assert_eq!(v.kind(), Kind::Float);
            if f.is_nan() {
                assert!(v.as_f64().is_nan());
                let sign = f.to_bits() & (1 << 63);
                assert_eq!(v.to_bits(), Value::CANON_NAN | sign);
            } else {
                assert_eq!(v.as_f64().to_bits(), f.to_bits());
            }
            // Arithmetic on stored floats must never produce a tagged bit pattern.
            let x = v.as_f64();
            for g in [1.0, f64::NAN, -f64::NAN, f64::INFINITY] {
                for r in [x + g, x * g, -x, x - black_box(x), x / g, x.sqrt()] {
                    assert!(
                        black_box(r).to_bits() < Value::TAGGED_MIN,
                        "{:x} -> {:x}",
                        v.to_bits(),
                        r.to_bits()
                    );
                }
            }
        }
    }

    #[test]
    fn immediates_and_heap_split_at_heap_min() {
        for (v, is_heap, int_like) in [
            (Value::NONE, false, false),
            (Value::TRUE, false, true),
            (Value::FALSE, false, true),
            (Value::UNBOUND, false, false),
            (heap(Kind::Obj, 0x1_0000_1000), true, false),
            (heap(Kind::Func, 0x7fff_ffff_fff0), true, false),
        ] {
            assert_eq!(v.is_heap(), is_heap);
            assert_eq!(v.is_int_or_bool(), int_like);
            assert!(!v.is_float());
        }
        assert!(!Value::from_bits(Value::HEAP_MIN - 1).is_heap());
        assert!(Value::from_bits(Value::HEAP_MIN).is_heap());
        assert!(!Value::from_bits(Value::TAGGED_MIN - 1).is_heap());
        assert!(Value::from_bits(Value::TAGGED_MIN - 1).is_float());
        assert!(!Value::from_bits(Value::TAGGED_MIN).is_float());
    }

    #[test]
    fn heap_pointers_round_trip() {
        let list = heap(Kind::List, 0x1234_5678_9ab0);
        assert_eq!(list.addr(), 0x1234_5678_9ab0);
        assert_eq!(list.as_ptr::<u8>().addr(), 0x1234_5678_9ab0);
        assert!(list.is_kind(Kind::List) && !list.is_kind(Kind::Obj));
        assert_eq!(list.kind(), Kind::List);

        for kind in HEAP_KINDS {
            for addr in [0x10, 0x7fff_ffff_fff0] {
                let v = heap(kind, addr);
                assert_eq!((v.kind(), v.addr()), (kind, addr));
            }
        }
    }

    #[test]
    fn kind_predicates_are_mutually_exclusive() {
        type Predicate = fn(Value) -> bool;
        let predicates: [(Kind, Predicate); 12] = [
            (Kind::Float, Value::is_float),
            (Kind::Int, Value::is_int),
            (Kind::Bool, Value::is_bool),
            (Kind::None, Value::is_none),
            (Kind::Special, Value::is_special),
            (Kind::Obj, Value::is_obj),
            (Kind::Str, Value::is_str),
            (Kind::List, Value::is_list),
            (Kind::Dict, Value::is_dict),
            (Kind::Tuple, Value::is_tuple),
            (Kind::BigInt, Value::is_bigint),
            (Kind::Func, Value::is_func),
        ];
        for v in samples() {
            let kind = v.kind();
            let mut hits = 0;
            for (k, predicate) in predicates {
                assert_eq!(predicate(v), k == kind, "{v:?} vs {k:?}");
                assert_eq!(v.is_kind(k), k == kind, "{v:?} vs {k:?}");
                hits += usize::from(predicate(v));
            }
            assert_eq!(hits, 1, "{v:?}");
            assert_eq!(v.is_heap(), kind.is_heap(), "{v:?}");
            assert_eq!(
                v.is_int_or_bool(),
                matches!(kind, Kind::Int | Kind::Bool),
                "{v:?}"
            );
        }
    }

    #[test]
    fn specials_are_distinct_and_each_has_one_predicate() {
        let predicates: [fn(Value) -> bool; 7] = [
            Value::is_unbound,
            Value::is_no_self,
            Value::is_missing,
            Value::is_err,
            Value::is_ellipsis,
            Value::is_not_implemented,
            Value::is_undefined,
        ];
        for (i, v) in SPECIALS.into_iter().enumerate() {
            assert!(v.is_special() && !v.is_heap() && !v.is_none(), "{v:?}");
            for (j, predicate) in predicates.into_iter().enumerate() {
                assert_eq!(predicate(v), i == j, "{v:?}");
            }
        }
        for v in [
            Value::NONE,
            Value::FALSE,
            int(0),
            Value::from_f64(0.0),
            heap(Kind::Obj, 0),
        ] {
            assert!(predicates.iter().all(|predicate| !predicate(v)), "{v:?}");
        }
    }

    #[test]
    fn undefined_is_distinct_special() {
        let v = Value::UNDEFINED;
        assert_eq!(v.to_bits(), 0xfffa_0000_0000_0007);
        assert_eq!(v.kind(), Kind::Special);
        assert!(v.is_undefined() && v.is_special() && !v.is_heap());
        assert!(!v.is_none() && !v.is_cleared() && !v.is_not_implemented());
        assert_eq!(format!("{v:?}"), "Value::UNDEFINED");
        for other in [Value::NONE, Value::CLEARED, Value::FALSE, int(0), int(7)] {
            assert!(!other.is_undefined(), "{other:?}");
            assert_ne!(other, v);
        }
    }

    #[test]
    fn bools() {
        assert_eq!(Value::from_bool(true), Value::TRUE);
        assert_eq!(Value::from_bool(false), Value::FALSE);
        assert!(Value::TRUE.as_bool() && !Value::FALSE.as_bool());
        assert_eq!((Value::TRUE.as_int(), Value::FALSE.as_int()), (1, 0));
        assert!(!Value::TRUE.is_int() && Value::TRUE.is_int_or_bool());
    }

    #[test]
    fn kind_tags() {
        for tag in [0, 5, 6, 7, 15, 16, 255] {
            assert_eq!(Kind::from_tag(tag), None);
        }
        for tag in (1..=4).chain(8..=14) {
            assert_eq!(Kind::from_tag(tag).map(|k| k as u8), Some(tag));
        }
        assert!(!Kind::Special.is_heap() && Kind::Obj.is_heap() && Kind::Func.is_heap());
    }

    #[test]
    #[should_panic(expected = "reserved kind tag")]
    fn reserved_tag_has_no_kind() {
        let _ = Value::from_bits(0xfffb_8000_0000_0000).kind();
    }

    #[test]
    fn ids_separate_heap_from_immediates() {
        let (heaps, immediates): (Vec<Value>, Vec<Value>) =
            samples().into_iter().partition(|v| v.is_heap());
        for v in &heaps {
            assert_eq!(v.id(), v.addr() as u128);
            assert_eq!(v.id() & 0xf, 0);
        }
        for v in &immediates {
            assert_ne!(v.id() & 0xf, 0, "{v:?}");
            assert_eq!(v.id(), Value::from_bits(v.to_bits()).id());
        }
        let mut ids: Vec<u128> = immediates.iter().map(|v| v.id()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), immediates.len());
    }
}
