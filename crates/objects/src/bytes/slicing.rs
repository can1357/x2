use core::hint::black_box;

use abi::Value;

use crate::{Exc, PyResult, Rt, slice};

use super::{View, build_uninit, receiver, result_like};

/// Reads a slice from a native bytes or bytearray receiver, given its raw parts.
pub fn get_slice(
    rt: &mut Rt,
    this: Value,
    start: Value,
    stop: Value,
    step: Value,
) -> PyResult<Value> {
    let (start, stop, step) = slice::unpack_parts(rt, start, stop, step)?;
    let view = receiver(this);
    let (start, _, step, count) = slice::normalize(start, stop, step, view.len());
    if step == 1 {
        let start = start.max(0) as usize;
        return result_like(rt, this, &view.data()[start..start + count]);
    }
    // SAFETY: the normalized bounds identify `count` valid indices.
    unsafe {
        build_uninit(rt, this, count, |out| {
            let data = view.data();
            let mut index = start;
            for slot in out {
                slot.write(data[index as usize]);
                index = index.wrapping_add(step);
            }
        })
    }
}

/// Copies a slice and an exact `bytes` suffix straight into their final allocation, or
/// returns the operand the unfused slice and sum would (`b[:] + b""`, `b[i:i] + s`).
pub fn slice_add_exact(
    rt: &mut Rt,
    this: Value,
    start: Value,
    stop: Value,
    step: Value,
    suffix: Value,
) -> Option<PyResult<Value>> {
    let lhs @ View::Bytes(_) = View::exact(rt, this)? else {
        return None;
    };
    let rhs @ View::Bytes(_) = View::exact(rt, suffix)? else {
        return None;
    };
    let result = (|| {
        let (start, stop, step) = slice::unpack_parts(rt, start, stop, step)?;
        let (start, _, step, count) = slice::normalize(start, stop, step, lhs.len());
        // The operands themselves where the unfused slice and sum return them.
        if step == 1 && count == lhs.len() && rhs.len() == 0 {
            return Ok(this);
        }
        if count == 0 && rhs.len() != 0 {
            return Ok(suffix);
        }
        let len = count
            .checked_add(rhs.len())
            .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
        // SAFETY: the normalized bounds identify `count` valid indices, and the suffix
        // fills the remaining bytes.
        unsafe {
            build_uninit(rt, this, len, |out| {
                let (head, tail) = out.split_at_mut(count);
                let data = lhs.data();
                if step == 1 {
                    let start = start.max(0) as usize;
                    head.write_copy_of_slice(&data[start..start + count]);
                } else {
                    let mut index = start;
                    for slot in head {
                        slot.write(data[index as usize]);
                        index = index.wrapping_add(step);
                    }
                }
                tail.write_copy_of_slice(rhs.data());
            })
        }
    })();
    black_box(suffix);
    Some(result)
}
