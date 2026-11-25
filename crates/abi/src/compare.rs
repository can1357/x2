//! Comparison ids and the `C` flags operand of `BR_CMP_VV` / `BR_CMP_VK` (PLAN.md §2.6).
//!
//! ```text
//! C = id | k_left << 4 | sense << 7
//! id: CmpOp (0..=9); bit 4: the constant is the left operand (BR_CMP_VK or CMP_K);
//! bits 5–6 zero; bit 7 set: branch when the comparison is false.
//! ```
//!
//! Int and float fast paths never switch on the id: they compute a [`CmpOrdering`] and test
//! one bit of a per-id mask ([`CmpOp::accepts`]), then apply the sense
//! ([`CmpFlags::taken`]).

use core::cmp::Ordering;

/// A comparison id: the operation `BR_CMP_*` performs, numbered as PLAN.md §2.6 lists them.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum CmpOp {
    /// `==`
    Eq = 0,
    /// `!=`
    Ne = 1,
    /// `<`
    Lt = 2,
    /// `<=`
    Le = 3,
    /// `>`
    Gt = 4,
    /// `>=`
    Ge = 5,
    /// `is`
    Is = 6,
    /// `is not`
    IsNot = 7,
    /// `in`
    In = 8,
    /// `not in`
    NotIn = 9,
}

/// Acceptance mask per ordering comparison: bit `o` is set when outcome `o` satisfies it.
/// Identity and membership ids have no mask.
const ACCEPT_MASK: [u8; 10] = [
    0b0010, // EQ: equal
    0b1101, // NE: less, greater, unordered
    0b0001, // LT: less
    0b0011, // LE: less, equal
    0b0100, // GT: greater
    0b0110, // GE: equal, greater
    0, 0, 0, 0,
];

impl CmpOp {
    /// Every comparison, in id order.
    pub const ALL: [Self; 10] = [
        Self::Eq,
        Self::Ne,
        Self::Lt,
        Self::Le,
        Self::Gt,
        Self::Ge,
        Self::Is,
        Self::IsNot,
        Self::In,
        Self::NotIn,
    ];

    /// The comparison with id `id`, or `None` above 9.
    #[inline]
    pub const fn from_u8(id: u8) -> Option<Self> {
        if (id as usize) < Self::ALL.len() {
            Some(Self::ALL[id as usize])
        } else {
            None
        }
    }

    /// The name the disassembler prints: `EQ`, `NE`, …, `IS_NOT`, `IN`, `NOT_IN`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Eq => "EQ",
            Self::Ne => "NE",
            Self::Lt => "LT",
            Self::Le => "LE",
            Self::Gt => "GT",
            Self::Ge => "GE",
            Self::Is => "IS",
            Self::IsNot => "IS_NOT",
            Self::In => "IN",
            Self::NotIn => "NOT_IN",
        }
    }

    /// The comparison named `name`, as printed by [`Self::name`].
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|op| op.name() == name)
    }

    /// True for `EQ`, `NE`, `LT`, `LE`, `GT` and `GE`: the ids decided by an ordering
    /// outcome on the fast paths.
    #[inline(always)]
    pub const fn is_ordering(self) -> bool {
        (self as u8) <= Self::Ge as u8
    }

    /// Whether `outcome` satisfies this ordering comparison: `MASK[id] >> ord & 1`, no
    /// branch on the id. An unordered outcome (a NaN operand) satisfies only `NE`.
    #[inline(always)]
    pub const fn accepts(self, outcome: CmpOrdering) -> bool {
        debug_assert!(
            self.is_ordering(),
            "accepts on an identity or membership comparison"
        );
        (ACCEPT_MASK[self as usize] >> outcome as u8) & 1 != 0
    }
}

/// Result of comparing two numbers: the index into an acceptance mask.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum CmpOrdering {
    /// Left operand is smaller.
    Less = 0,
    /// Operands are equal.
    Equal = 1,
    /// Left operand is larger.
    Greater = 2,
    /// At least one operand is NaN.
    Unordered = 3,
}

impl CmpOrdering {
    /// Every outcome, in mask-bit order.
    pub const ALL: [Self; 4] = [Self::Less, Self::Equal, Self::Greater, Self::Unordered];

    /// The outcome of a total comparison, such as [`Value::int_cmp`](crate::Value::int_cmp).
    #[inline(always)]
    pub const fn from_ordering(ordering: Ordering) -> Self {
        match ordering {
            Ordering::Less => Self::Less,
            Ordering::Equal => Self::Equal,
            Ordering::Greater => Self::Greater,
        }
    }

    /// The IEEE comparison of two floats; `Unordered` when either is NaN.
    #[inline(always)]
    pub const fn of_f64(a: f64, b: f64) -> Self {
        if a < b {
            Self::Less
        } else if a > b {
            Self::Greater
        } else if a == b {
            Self::Equal
        } else {
            Self::Unordered
        }
    }
}

/// Which truth value of the comparison makes `BR_CMP_*` jump.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum BranchSense {
    /// Jump when the comparison holds (bit 7 clear).
    IfTrue,
    /// Jump when the comparison does not hold (bit 7 set).
    IfFalse,
}

/// The decoded `C` operand of `BR_CMP_VV` / `BR_CMP_VK`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct CmpFlags {
    op: CmpOp,
    sense: BranchSense,
    constant_left: bool,
}

impl CmpFlags {
    /// Bit 7: branch when the comparison is false.
    const IF_FALSE_BIT: u8 = 1 << 7;
    const CONSTANT_LEFT_BIT: u8 = 1 << 4;
    /// Bits 0–3: the comparison id.
    const ID_MASK: u8 = 0x0f;

    /// Flags for comparison `op` jumping on `sense`.
    #[inline(always)]
    pub const fn new(op: CmpOp, sense: BranchSense) -> Self {
        Self {
            op,
            sense,
            constant_left: false,
        }
    }

    /// Selects `K op R` rather than `R op K` for a constant comparison.
    pub const fn with_constant_left(self) -> Self {
        Self {
            constant_left: true,
            ..self
        }
    }

    /// Whether the constant precedes the register in source order.
    pub const fn constant_left(self) -> bool {
        self.constant_left
    }

    /// Arranges a register and its counterpart (another register or a pool operand)
    /// in Python source order, without reflecting the comparison operator.
    #[inline(always)]
    pub const fn operands<T>(self, register: T, second: T) -> (T, T) {
        if self.constant_left {
            (second, register)
        } else {
            (register, second)
        }
    }

    /// Decodes a `C` byte; `None` when either of bits 5–6 is set or the id is above 9.
    #[inline(always)]
    pub const fn from_u8(byte: u8) -> Option<Self> {
        if byte & !(Self::IF_FALSE_BIT | Self::CONSTANT_LEFT_BIT | Self::ID_MASK) != 0 {
            return None;
        }
        let sense = if byte & Self::IF_FALSE_BIT == 0 {
            BranchSense::IfTrue
        } else {
            BranchSense::IfFalse
        };
        match CmpOp::from_u8(byte & Self::ID_MASK) {
            Some(op) => Some(Self {
                op,
                sense,
                constant_left: byte & Self::CONSTANT_LEFT_BIT != 0,
            }),
            None => None,
        }
    }

    /// The `C` byte to encode.
    #[inline(always)]
    pub const fn to_u8(self) -> u8 {
        let side = if self.constant_left { Self::CONSTANT_LEFT_BIT } else { 0 };
        let sense = match self.sense {
            BranchSense::IfTrue => 0,
            BranchSense::IfFalse => Self::IF_FALSE_BIT,
        };
        self.op as u8 | side | sense
    }

    /// The comparison.
    #[inline(always)]
    pub const fn op(self) -> CmpOp {
        self.op
    }

    /// The branch sense.
    #[inline(always)]
    pub const fn sense(self) -> BranchSense {
        self.sense
    }

    /// The opposite branch with identical operands and operation.
    pub const fn inverted(self) -> Self {
        let sense = match self.sense {
            BranchSense::IfTrue => BranchSense::IfFalse,
            BranchSense::IfFalse => BranchSense::IfTrue,
        };
        Self { sense, ..self }
    }

    /// Fast path: whether the branch is taken for an ordering comparison with `outcome`.
    #[inline(always)]
    pub const fn taken(self, outcome: CmpOrdering) -> bool {
        self.branches_on(self.op.accepts(outcome))
    }

    /// Generic path: whether the branch is taken when the comparison's result has Python
    /// truth `truth`.
    #[inline(always)]
    pub const fn branches_on(self, truth: bool) -> bool {
        truth ^ matches!(self.sense, BranchSense::IfFalse)
    }
}

#[cfg(test)]
mod tests {
    use super::{BranchSense, CmpFlags, CmpOp, CmpOrdering};

    /// The obvious definition, written as Python would evaluate it on numbers.
    fn holds(op: CmpOp, outcome: CmpOrdering) -> bool {
        match (op, outcome) {
            (CmpOp::Ne, CmpOrdering::Unordered) => true,
            (_, CmpOrdering::Unordered) => false,
            (CmpOp::Eq, o) => o == CmpOrdering::Equal,
            (CmpOp::Ne, o) => o != CmpOrdering::Equal,
            (CmpOp::Lt, o) => o == CmpOrdering::Less,
            (CmpOp::Le, o) => o != CmpOrdering::Greater,
            (CmpOp::Gt, o) => o == CmpOrdering::Greater,
            (CmpOp::Ge, o) => o != CmpOrdering::Less,
            (op, _) => unreachable!("{op:?} is not an ordering comparison"),
        }
    }

    #[test]
    fn ids_names_and_ordering_class() {
        let names = [
            "EQ", "NE", "LT", "LE", "GT", "GE", "IS", "IS_NOT", "IN", "NOT_IN",
        ];
        for (id, (op, name)) in (0_u8..).zip(CmpOp::ALL.into_iter().zip(names)) {
            assert_eq!(op as u8, id);
            assert_eq!(CmpOp::from_u8(id), Some(op));
            assert_eq!(op.name(), name);
            assert_eq!(CmpOp::from_name(name), Some(op));
            assert_eq!(op.is_ordering(), id <= 5, "{op:?}");
        }
        assert_eq!(CmpOp::from_u8(10), None);
        assert_eq!(CmpOp::from_name("LTE"), None);
    }

    #[test]
    fn masks_match_the_obvious_definition() {
        for op in CmpOp::ALL.into_iter().filter(|op| op.is_ordering()) {
            for outcome in CmpOrdering::ALL {
                assert_eq!(
                    op.accepts(outcome),
                    holds(op, outcome),
                    "{op:?} {outcome:?}"
                );
                let if_true = CmpFlags::new(op, BranchSense::IfTrue);
                let if_false = CmpFlags::new(op, BranchSense::IfFalse);
                assert_eq!(if_true.taken(outcome), holds(op, outcome));
                assert_eq!(if_false.taken(outcome), !holds(op, outcome));
            }
        }
    }

    #[test]
    fn outcomes_from_ints_and_floats() {
        assert_eq!(CmpOrdering::from_ordering(1.cmp(&2)), CmpOrdering::Less);
        assert_eq!(CmpOrdering::from_ordering(2.cmp(&2)), CmpOrdering::Equal);
        assert_eq!(CmpOrdering::from_ordering(3.cmp(&2)), CmpOrdering::Greater);
        assert_eq!(CmpOrdering::of_f64(-0.0, 0.0), CmpOrdering::Equal);
        assert_eq!(CmpOrdering::of_f64(1.0, f64::INFINITY), CmpOrdering::Less);
        assert_eq!(
            CmpOrdering::of_f64(f64::INFINITY, 1.0),
            CmpOrdering::Greater
        );
        assert_eq!(
            CmpOrdering::of_f64(f64::NAN, f64::NAN),
            CmpOrdering::Unordered
        );
        assert_eq!(CmpOrdering::of_f64(1.0, f64::NAN), CmpOrdering::Unordered);
    }

    #[test]
    fn flag_bytes_round_trip() {
        for op in CmpOp::ALL {
            let if_true = CmpFlags::new(op, BranchSense::IfTrue);
            let if_false = CmpFlags::new(op, BranchSense::IfFalse);
            assert_eq!(if_true.to_u8(), op as u8);
            assert_eq!(if_false.to_u8(), op as u8 | 0x80);
            for flags in [
                if_true,
                if_false,
                if_true.with_constant_left(),
                if_false.with_constant_left(),
            ] {
                let decoded = CmpFlags::from_u8(flags.to_u8()).unwrap();
                assert_eq!(decoded, flags);
                assert_eq!((decoded.op(), decoded.sense()), (flags.op(), flags.sense()));
            }
        }
        let identity = CmpFlags::new(CmpOp::IsNot, BranchSense::IfFalse);
        assert!(identity.branches_on(false) && !identity.branches_on(true));
        let membership = CmpFlags::new(CmpOp::In, BranchSense::IfTrue);
        assert!(membership.branches_on(true) && !membership.branches_on(false));
    }

    #[test]
    fn decode_rejects_reserved_bits_and_large_ids() {
        for bit in 5..=6 {
            for base in [0x00, 0x02, 0x80, 0x89] {
                assert_eq!(
                    CmpFlags::from_u8(base | (1 << bit)),
                    None,
                    "{base:#x} bit {bit}"
                );
            }
        }
        for id in 10..=15 {
            assert_eq!(CmpFlags::from_u8(id), None);
            assert_eq!(CmpFlags::from_u8(id | 0x80), None);
        }
        let accepted = (0..=u8::MAX)
            .filter(|&b| CmpFlags::from_u8(b).is_some())
            .count();
        assert_eq!(accepted, 40);
    }
}
