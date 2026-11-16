//! Replacement-field formatting vectors; core owns `format` and `percent_format`.

use abi::Value;
use objects::attribute::getattr;
use objects::call::call;
use objects::container::{getitem, len};
use objects::{PyResult, Rt, int, string, tuple};

use crate::registry::Registry;
use crate::support::with_roots;

/// Registers the replacement-field operation without duplicating core registrations.
pub fn register(registry: &mut Registry) {
    registry.add("str.format", 3, str_format);
}

fn str_format(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let positional = len(rt, args[1])?;
    let keywords = len(rt, args[2])?;
    with_roots(rt, positional + 2 * keywords, |rt, slots| {
        for (index, slot) in slots[..positional].iter_mut().enumerate() {
            let key = int::from_i64(rt, index as i64)?;
            *slot = getitem(rt, args[1], key)?;
        }
        for index in 0..keywords {
            let key = int::from_i64(rt, index as i64)?;
            let pair = getitem(rt, args[2], key)?;
            let zero = int::from_i64(rt, 0)?;
            slots[positional + keywords + index] = getitem(rt, pair, zero)?;
            let one = int::from_i64(rt, 1)?;
            slots[positional + index] = getitem(rt, pair, one)?;
        }
        let names = tuple::from_slice(rt, &slots[positional + keywords..])?;
        let name = string::from_str(rt, "format")?;
        let method = getattr(rt, args[0], name)?;
        call(rt, method, &slots[..positional + keywords], names)
    })
}
