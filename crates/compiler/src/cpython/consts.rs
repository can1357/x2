//! Constants of CPython code objects and the runtime's part in folding them.

use frontend::ast::PyString;

use super::CodeObject;
use crate::code::Int;

/// A constant of a CPython code object (`co_consts` entry, or a folded intermediate).
#[derive(Clone, Debug, PartialEq)]
pub enum Const {
    /// `None`.
    None,
    /// `...`.
    Ellipsis,
    /// `True` or `False`.
    Bool(bool),
    /// An `int`.
    Int(Int),
    /// A `float`, by bit pattern.
    Float(u64),
    /// A `complex`, by the bit patterns of its parts.
    Complex {
        /// Bits of the real part.
        real: u64,
        /// Bits of the imaginary part.
        imag: u64,
    },
    /// A `str` (lone surrogates allowed).
    Str(PyString),
    /// A `bytes`.
    Bytes(Box<[u8]>),
    /// A `tuple`.
    Tuple(Box<[Self]>),
    /// A `frozenset`, items in insertion order.
    FrozenSet(Box<[Self]>),
    /// A `slice(start, stop, step)`.
    Slice(Box<[Self; 3]>),
    /// A nested code object.
    Code(Box<CodeObject>),
}

impl Const {
    /// The `str` constant `text`.
    pub fn str(text: &str) -> Self {
        let mut value = PyString::new();
        value.push_str(text);
        Self::Str(value)
    }

    /// Whether `self` and `other` are one entry of a constant table: CPython's
    /// `_PyCode_ConstantKey` equality. Types differ (`1`, `1.0`, `True` are distinct), floats
    /// compare by bits (so `0.0` and `-0.0` differ) except that a NaN, which only a fold can
    /// produce and then as a fresh object, equals no other entry; containers by their items' keys (a
    /// frozenset's as a set, in any order), and code objects as `code.__eq__` compares them
    /// ([`CodeObject::same_code`]), so two identical nested functions share one constant.
    pub fn same_key(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Code(a), Self::Code(b)) => a.same_code(b),
            (Self::Tuple(a), Self::Tuple(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.same_key(y))
            }
            (Self::FrozenSet(a), Self::FrozenSet(b)) => {
                a.len() == b.len() && a.iter().all(|x| b.iter().any(|y| x.same_key(y)))
            }
            (Self::Slice(a), Self::Slice(b)) => a.iter().zip(&**b).all(|(x, y)| x.same_key(y)),
            (Self::Float(a), Self::Float(b)) => a == b && !f64::from_bits(*a).is_nan(),
            (Self::Complex { real, imag }, Self::Complex { .. }) => {
                self == other && !f64::from_bits(*real).is_nan() && !f64::from_bits(*imag).is_nan()
            }
            _ => self == other,
        }
    }

    /// `PyObject_IsTrue` of the constant; `None` for a code object (CPython never asks).
    pub fn is_true(&self) -> Option<bool> {
        Some(match self {
            Self::None => false,
            Self::Ellipsis => true,
            Self::Bool(value) => *value,
            Self::Int(Int::Small(value)) => *value != 0,
            Self::Int(Int::Big { .. }) => true,
            Self::Float(bits) => f64::from_bits(*bits) != 0.0,
            Self::Complex { real, imag } => {
                f64::from_bits(*real) != 0.0 || f64::from_bits(*imag) != 0.0
            }
            Self::Str(text) => !text.as_py_str().is_empty(),
            Self::Bytes(bytes) => !bytes.is_empty(),
            Self::Tuple(items) | Self::FrozenSet(items) => !items.is_empty(),
            Self::Slice(_) => true,
            Self::Code(_) => return None,
        })
    }
}

/// A unary operation the optimiser folds (`fold_const_unaryop`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryKind {
    /// `-x` (`UNARY_NEGATIVE`).
    Negative,
    /// `~x` (`UNARY_INVERT`).
    Invert,
    /// `+x` (`CALL_INTRINSIC_1 INTRINSIC_UNARY_POSITIVE`).
    Positive,
}

/// The runtime's arithmetic on constants, for constant folding.
///
/// CPython's optimiser evaluates a foldable operation with the object protocol
/// (`PyNumber_Add`, `PyObject_GetItem`, …) after its own size checks
/// (`Python/flowgraph.c` `eval_const_binop`); the size checks are ported, the evaluation is
/// this trait. Each method returns the result, or `None` when the operation raised (CPython
/// clears the error and leaves the instruction alone) or its result is not a [`Const`].
pub trait Fold {
    /// `left op right` for `BINARY_OP` argument `nb_op` (`NB_ADD` … `NB_SUBSCR`).
    fn binary(&mut self, nb_op: u32, left: &Const, right: &Const) -> Option<Const>;

    /// `op operand`.
    fn unary(&mut self, op: UnaryKind, operand: &Const) -> Option<Const>;
}

/// A [`Fold`] that folds nothing, for tests of shapes that never fold.
pub struct NoFold;

impl Fold for NoFold {
    fn binary(&mut self, _: u32, _: &Const, _: &Const) -> Option<Const> {
        None
    }

    fn unary(&mut self, _: UnaryKind, _: &Const) -> Option<Const> {
        None
    }
}
