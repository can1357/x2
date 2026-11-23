//! Compiled add-property transitions for JS dictionary receivers.

use abi::{Thread, Value};
use objects::Gc;
use objects::dict::{self, Dict, FrozenDict};

use super::{Effects, IrType, TH, VL, runtime};

super::js_helpers!(shapes;
    /// Installs a sealed add-property transition. Returns zero without changing anything
    /// when the receiver's shape, spare capacity or cacheability no longer matches.
    JS_SHAPE_ADD => ("js_shape_add", shape_add, &[TH, VL, VL, VL], IrType::I64,
        Effects::STORE.with(Effects::STORE_DICT)),
);

/// # Safety
/// `th` is the live mutator thread and the arguments are live boxed values. This leaf
/// does not collect, invoke watchers, run Python, or leave an exception pending.
unsafe extern "C" fn shape_add(th: *mut Thread, receiver: Value, target: Value, item: Value) -> i64 {
    let (Some(dict), Some(template)) = (Gc::<Dict>::downcast(receiver), Gc::<FrozenDict>::downcast(target)) else {
        return 0;
    };
    // SAFETY: caller contract; the runtime is only shared for a nonallocating write.
    let rt = unsafe { runtime(th) };
    i64::from(dict::apply_js_transition(rt, dict, template, item))
}
