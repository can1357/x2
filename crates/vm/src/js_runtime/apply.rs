//! Argument sources whose `length` and indexed reads cannot run guest code.

use abi::Value;
use objects::list::{self, List};
use objects::{Gc, PyResult, Rt};

use super::buffers::{JsTypedArray, typed_array};
use super::{StateKey, name, state_rt, vm_of};

static LENGTH: StateKey = StateKey::new("js.apply.length");

pub(super) fn install(rt: &mut Rt) -> PyResult<()> {
    let key = name(rt, "length")?;
    vm_of(rt).set_state(&LENGTH, key);
    Ok(())
}

/// The interned key for the length lookup shared by the VM and trace guards.
pub fn length_key(rt: &Rt) -> Value {
    state_rt(rt, &LENGTH)
}

/// Whether a native callable can consult `Function.prototype.apply` without first doing
/// an observable lookup or materializing its own properties.
pub fn pristine_native(rt: &Rt, target: Value) -> bool {
    objects::descr::native_def(target).is_some_and(|def| super::host::promisified_timer(def).is_none())
        && objects::descr::native_js_properties(target).is_none()
        && super::proxy::bound_target(target).is_none()
        && !super::class_prototype::reparented(rt, rt.type_of(target))
}

/// Limit unrolling to small argument lists; longer calls use the native binder.
pub const MAX_PACKED_APPLY: usize = 32;

/// The storage and observed count of a bounded argument list that needs no property calls.
#[derive(Clone, Copy)]
pub enum ApplySource {
    /// A nullish `Function.prototype.apply` source.
    Empty,
    /// An exact dense array, or an untouched strict `arguments` object.
    List(Gc<List>, usize),
    /// The fixed live span of a numeric typed array with its intrinsic length getter.
    Typed(Value, usize),
}

impl ApplySource {
    /// Test whether `source` can be read directly up to the trace's unroll limit.
    pub fn of(rt: &mut Rt, source: Value, nullish: bool) -> Option<Self> {
        if source.is_none() || source.is_undefined() {
            return nullish.then_some(Self::Empty);
        }
        if let Some(items) = Gc::<List>::exact(source).or_else(|| {
            super::arguments::items(rt, source).filter(|_| super::native_expando::storage(rt, source).is_none())
        }) {
            let len = list::len(items);
            return (len <= MAX_PACKED_APPLY && !list::has_holes(items)).then_some(Self::List(items, len));
        }
        let array = typed_array(&source)?;
        let len = array.length();
        if len > MAX_PACKED_APPLY || !array.is_fixed_length() || array.kind().is_bigint()
            || array.byte_span().is_none()
        {
            return None;
        }
        let key = length_key(rt);
        let plan = super::typed_array::member_plan(rt, source, key, false)?;
        (plan.member == super::typed_array::Member::Metadata).then_some(Self::Typed(source, len))
    }

    /// The observed argument count.
    pub const fn count(self) -> usize {
        match self {
            Self::Empty => 0,
            Self::List(_, len) | Self::Typed(_, len) => len,
        }
    }

    /// Reads an observed argument without calling guest code or allocating. The source must
    /// not have been exposed to guest code since discovery; missing formals bind `undefined`.
    pub fn get(self, rt: &mut Rt, index: usize) -> Value {
        if index >= self.count() {
            return Value::UNDEFINED;
        }
        match self {
            Self::Empty => Value::UNDEFINED,
            Self::List(items, _) => list::item_at(items, index).expect("packed apply item"),
            Self::Typed(source, _) => {
                let array: &JsTypedArray = typed_array(&source).expect("packed apply view");
                array.get(rt, index).expect("numeric elements do not allocate")
            }
        }
    }
}

pub(super) fn check_count(rt: &mut Rt, count: usize) -> PyResult<()> {
    // Refuse an oversized argument window before allocating or reading indexed properties.
    if count >= 1 << 20 {
        return Err(super::range_error(rt, "Maximum call stack size exceeded."));
    }
    Ok(())
}

pub(super) fn invoke(rt: &mut Rt, target: Value, this: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(class) = Gc::<objects::Type>::downcast(target)
        && super::class_prototype::is_js_class(class)
    {
        let name = Gc::<objects::string::Str>::exact(class.name.get()).map_or_else(String::new, super::rust_text);
        return Err(super::type_error(rt, format_args!("Cannot call a class constructor {name} without |new|")));
    }
    super::proxy::call(rt, target, this, args)
}
