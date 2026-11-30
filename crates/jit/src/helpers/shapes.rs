//! Guarded insertion into a dictionary with reserved inline values.

use abi::{Thread, Value};
use objects::Gc;
use objects::dict::{self, Dict, FrozenDict};

use super::{ArgKind, Effects, IrType, TH, VL, runtime};

super::js_helpers!(shapes;
    /// Installs a sealed add-property transition. Returns zero without changing anything
    /// when the receiver's shape, spare capacity or cacheability no longer matches.
    DICT_SHAPE_ADD => ("dict_shape_add", shape_add, &[TH, VL, VL, VL], IrType::I64,
        Effects::STORE.with(Effects::STORE_DICT)),
    /// The guarded JS own store may canonicalize a new computed string by spelling;
    /// unlike a Python subscription it need not preserve the supplied key's identity.
    JS_DICT_SET => ("js_dict_set", super::dict_set::<true>, &[TH, VL, VL, VL], IrType::VAL,
        super::ALLOC_RAISE_STORE.with(Effects::STORE_DICT)),
    /// Length without exposing a detached dict's metadata as fields on the receiver.
    DICT_LEN => ("dict_len", dict_len, &[VL], IrType::I64, Effects::LOAD),
    /// Read a live entry of a version-guarded dict of any physical representation.
    DICT_ENTRY_AT => ("dict_entry_at", entry_at, &[VL, ArgKind::I64], IrType::VAL,
        Effects::LOAD.with(Effects::LOAD_DICT)),
);

extern "C" fn dict_len(receiver: Value) -> i64 {
    dict::len(Gc::<Dict>::downcast(receiver).expect("guarded dict")) as i64
}

unsafe extern "C" fn entry_at(receiver: Value, index: i64) -> Value {
    let dict = Gc::<Dict>::downcast(receiver).expect("guarded dict");
    // SAFETY: the recorder guarded the unique keys version at which it observed this index.
    unsafe { dict::value_at(dict, index as u32) }
}

/// # Safety
/// `th` is the live mutator thread and the arguments are live boxed values. This leaf
/// does not collect, invoke watchers, run Python, or leave an exception pending.
unsafe extern "C" fn shape_add(th: *mut Thread, receiver: Value, target: Value, item: Value) -> i64 {
    let (Some(dict), Some(template)) = (Gc::<Dict>::downcast(receiver), Gc::<FrozenDict>::downcast(target)) else {
        return 0;
    };
    // SAFETY: caller contract; the runtime is only shared for a nonallocating write.
    let rt = unsafe { runtime(th) };
    i64::from(dict::apply_transition(rt, dict, template, item))
}
