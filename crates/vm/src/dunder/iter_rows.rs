//! Allocation-free row steps for `ITER_NEXT_NATIVE`.

use core::hint::cold_path;

use abi::{Value, rooted};
use objects::dict::{self, DictIter};
use objects::range::{self, RangeIter};
use objects::seqiter::{self, SeqIter};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Gc, PyResult, Rt, instance};

use crate::{TypeKey, VmThread};

/// Registry identity of the builtin `enumerate` type.
pub static ENUMERATE_TYPE: TypeKey = TypeKey::new("enumerate");
/// Registry identity of the builtin `zip` type.
pub static ZIP_TYPE: TypeKey = TypeKey::new("zip");
/// Registry identity of `itertools.repeat`; its instance fields are item and remaining count.
pub static REPEAT_TYPE: TypeKey = TypeKey::new("itertools.repeat");

/// Instance field holding the source iterator or tuple of source iterators.
pub const SOURCE_FIELD: u32 = 0;
/// Instance field holding the `enumerate` count or `zip` strict flag.
pub const AUX_FIELD: u32 = 1;

const ONE: Value = match Value::int(1) {
    Some(one) => one,
    None => unreachable!(),
};

enum Source {
    List(Gc<SeqIter>),
    Tuple(Gc<SeqIter>),
    Range(range::SmallStep),
}

impl Source {
    #[inline(always)]
    fn of(value: Value) -> Option<Self> {
        if let Some(it) = Gc::<SeqIter>::downcast(value) {
            return match it.ty().builtin.get() {
                Some(BuiltinType::ListIterator) => Some(Self::List(it)),
                Some(BuiltinType::TupleIterator) => Some(Self::Tuple(it)),
                _ => None,
            };
        }
        range::prepare_small_step(Gc::<RangeIter>::downcast(value)?).map(Self::Range)
    }

    #[inline(always)]
    fn following(&self) -> Option<Self> {
        // The sequence steps read their state when taken. Range steps read it at preparation.
        match self {
            Self::List(it) => Some(Self::List(*it)),
            Self::Tuple(it) => Some(Self::Tuple(*it)),
            Self::Range(step) => step.following().map(Self::Range),
        }
    }

    #[inline(always)]
    fn next(self) -> Option<Value> {
        match self {
            Self::List(it) => seqiter::list_next(it),
            Self::Tuple(it) => seqiter::tuple_next(it),
            Self::Range(step) => step.advance(),
        }
    }
}

/// A fully produced row of an exact dict items iterator, `enumerate` or short `zip`.
#[derive(Clone, Copy, Debug)]
pub enum LeafRow {
    /// A dictionary item, `enumerate` or two-way `zip` row.
    Pair([Value; 2]),
    /// A three-way `zip` row.
    Triple([Value; 3]),
}

impl LeafRow {
    /// Writes the row into matching `UNPACK` targets without allocating.
    ///
    /// Returns `false` when the widths differ (nothing written).
    ///
    /// # Safety
    /// `targets` points to `count` writable slots of the running value stack.
    #[inline(always)]
    pub const unsafe fn write_to(self, targets: *mut Value, count: usize) -> bool {
        match (self, count) {
            // SAFETY: caller contract and matching width; stack slots need no barrier.
            (Self::Pair(values), 2) => unsafe { targets.cast::<[Value; 2]>().write(values) },
            // SAFETY: as above, for three slots.
            (Self::Triple(values), 3) => unsafe { targets.cast::<[Value; 3]>().write(values) },
            _ => {
                cold_path();
                return false;
            }
        }
        true
    }

    /// Materialises the row as a tuple, rooting the items across allocation (G1).
    ///
    /// # Errors
    /// Propagates an allocation error.
    pub fn into_tuple(self, rt: &mut Rt) -> PyResult<Value> {
        let values: &[Value] = match &self {
            Self::Pair(values) => values,
            Self::Triple(values) => values,
        };
        rooted(rt, values.len(), |rt, roots| {
            roots.copy_from_slice(0, values);
            tuple::from_slice(rt, roots)
        })
    }
}

/// Advances an exact dict items iterator into two `UNPACK` targets without allocating.
///
/// `Some(true)` produced a row, `Some(false)` is exhaustion, and `None` leaves the iterator
/// and targets unchanged so the generic step can handle an error or unsupported source.
///
/// # Safety
/// `targets` covers two writable slots in the current value stack.
#[inline(always)]
pub unsafe fn next_dict_items_into(iterator: Gc<DictIter>, targets: *mut Value) -> Option<bool> {
    let Some((key, value)) = dict::next_item_leaf(iterator)? else {
        return Some(false);
    };
    // SAFETY: caller supplies two slots, and a pair writes exactly two.
    Some(unsafe { LeafRow::Pair([key, value]).write_to(targets, 2) })
}

/// Advances an exact `enumerate` or a non-strict `zip` of two or three leaf iterators.
///
/// `None` means the guards missed, with nothing changed; `Some(None)` means exhaustion.
/// No allocation or Python call occurs. The caller must write or root the returned row
/// before any operation that can collect.
#[inline(always)]
pub fn next(vm: &VmThread, iterator: Value) -> Option<Option<LeafRow>> {
    let is_zip = if vm.is_registered_exact(iterator, &ENUMERATE_TYPE) {
        false
    } else if vm.is_registered_exact(iterator, &ZIP_TYPE) {
        true
    } else {
        return None;
    };
    // SAFETY: the exact type guard proves both instance fields exist.
    let (source, aux) = unsafe {
        (
            instance::field_unchecked(iterator, SOURCE_FIELD),
            instance::field_unchecked(iterator, AUX_FIELD),
        )
    };
    if !is_zip {
        if !aux.is_int() {
            return None;
        }
        let next = aux.int_add(ONE)?;
        let item = Source::of(source)?.next();
        return Some(item.map(|item| {
            // SAFETY: the exact `enumerate` guard proves the field exists; `next` is an int.
            unsafe { instance::set_immediate_field_unchecked(iterator, AUX_FIELD, next) };
            LeafRow::Pair([aux, item])
        }));
    }
    if aux != Value::FALSE {
        return None;
    }
    let sources = Gc::<Tuple>::exact(source)?;
    match *tuple::as_slice(&sources) {
        [a, b] => zip_step::<false>(a, b, Value::NONE),
        [a, b, c] => zip_step::<true>(a, b, c),
        _ => None,
    }
}

#[inline(always)]
#[expect(
    clippy::option_option,
    reason = "guard miss and exhaustion are different"
)]
fn zip_step<const THREE: bool>(a: Value, b: Value, c: Value) -> Option<Option<LeafRow>> {
    let first = Source::of(a)?;
    let second = if a == b {
        first.following()?
    } else {
        Source::of(b)?
    };
    let third = if THREE {
        Some(if b == c {
            second.following()?
        } else if a == c {
            first.following()?
        } else {
            Source::of(c)?
        })
    } else {
        None
    };
    // Every guard passed. Step left to right and stop at the first exhausted source.
    let Some(x) = first.next() else {
        return Some(None);
    };
    let Some(y) = second.next() else {
        return Some(None);
    };
    Some(match third {
        Some(third) => third.next().map(|z| LeafRow::Triple([x, y, z])),
        None => Some(LeafRow::Pair([x, y])),
    })
}
