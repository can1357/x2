//! `sendmsg`, `recvmsg` and `recvmsg_into` with ancillary data, and `CMSG_LEN`/`CMSG_SPACE`.
//!
//! Scatter/gather buffers are joined into one contiguous message before `sendmsg` and split
//! after `recvmsg`, so each Python buffer is acquired one at a time (a buffer view borrows
//! the runtime exclusively). The kernel still sees exactly one message per call.

use core::ffi::{c_int, c_uint};
use core::{mem, ptr};

use abi::Value;
use objects::buffer::{self, BufferFlags};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, bytes, call, int, list, tuple,
};

use super::address::{self, SockAddr, small};
use super::object::{outcome, sock_call, state};
use super::{audit, c_int as c_int_arg, ssize};

/// `CMSG_LEN(0)`: the aligned header size preceding ancillary data.
const fn header_length() -> usize {
    // SAFETY: CMSG_LEN is pure arithmetic on its argument.
    unsafe { libc::CMSG_LEN(0) as usize }
}

/// The largest control length CPython accepts (`SOCKLEN_T_LIMIT`).
const LIMIT: usize = i32::MAX as usize;

fn cmsg_len(length: usize) -> Option<usize> {
    (length <= LIMIT - header_length()).then(|| length + header_length())
}

fn cmsg_space(length: usize) -> Option<usize> {
    if length > LIMIT {
        return None;
    }
    // SAFETY: CMSG_SPACE is pure arithmetic; length <= INT_MAX cannot overflow c_uint.
    let space = unsafe { libc::CMSG_SPACE(length as c_uint) } as usize;
    (space >= length && space <= LIMIT).then_some(space)
}

/// Converts an iterable to a tuple like `PySequence_Fast`, replacing `TypeError`.
fn sequence(rt: &mut Rt, value: Value, message: &str) -> PyResult<Gc<tuple::Tuple>> {
    if let Some(items) = Gc::<tuple::Tuple>::exact(value) {
        return Ok(items);
    }
    let class = rt.ty(BuiltinType::Tuple).value(rt);
    match call::call(rt, class, &[value], Value::NONE) {
        Ok(items) => Ok(Gc::<tuple::Tuple>::downcast(items).expect("tuple() result")),
        Err(error) => {
            if rt.catch(Exc::TypeError) {
                return Err(rt.raise(Exc::TypeError, message.to_owned()));
            }
            Err(error)
        }
    }
}

/// A `msghdr` describing one contiguous buffer and optional control storage.
const fn header(
    name: *mut libc::sockaddr,
    name_length: libc::socklen_t,
    vector: *mut libc::iovec,
    control: *mut u8,
    control_length: usize,
) -> libc::msghdr {
    // SAFETY: msghdr is integers and nullable pointers, valid when zeroed.
    let mut message: libc::msghdr = unsafe { mem::zeroed() };
    message.msg_name = name.cast();
    message.msg_namelen = name_length;
    message.msg_iov = vector;
    message.msg_iovlen = 1 as _;
    if control_length > 0 {
        message.msg_control = control.cast();
        message.msg_controllen = control_length as _;
    }
    message
}

/// Builds the control buffer of `sendmsg` from `(level, type, data)` items, returning the
/// u64-aligned storage and its used byte length.
fn control_buffer(rt: &mut Rt, ancillary: Value) -> PyResult<(Vec<u64>, usize)> {
    let items = sequence(rt, ancillary, "sendmsg() argument 2 must be an iterable")?;
    let mut parsed = Vec::with_capacity(tuple::len(items));
    let mut total = 0_usize;
    for index in 0..tuple::len(items) {
        let item = tuple::item(items, index);
        let Some(fields) = Gc::<tuple::Tuple>::downcast(item) else {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "[sendmsg() ancillary data items]() argument must be 3-item tuple, not {}",
                    rt.type_name(item)
                ),
            ));
        };
        if tuple::len(fields) != 3 {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "[sendmsg() ancillary data items]() argument must be tuple of length 3, not {}",
                    tuple::len(fields)
                ),
            ));
        }
        let level = c_int_arg(rt, tuple::item(fields, 0))?;
        let kind = c_int_arg(rt, tuple::item(fields, 1))?;
        let data = buffer::to_vec(rt, tuple::item(fields, 2))?;
        let Some(space) = cmsg_space(data.len()).filter(|_| cmsg_len(data.len()).is_some()) else {
            return Err(rt.raise(Exc::OverflowError, "ancillary data item too large"));
        };
        total = match total.checked_add(space).filter(|&total| total <= LIMIT) {
            Some(total) => total,
            None => return Err(rt.raise(Exc::OSError, "too much ancillary data")),
        };
        parsed.push((level, kind, data));
    }
    let mut control = vec![0_u64; total.div_ceil(size_of::<u64>())];
    if total == 0 {
        return Ok((control, 0));
    }
    let message = header(
        ptr::null_mut(),
        0,
        ptr::null_mut(),
        control.as_mut_ptr().cast(),
        total,
    );
    // SAFETY: the header describes `total` bytes of zeroed, u64-aligned control storage.
    let mut cursor = unsafe { libc::CMSG_FIRSTHDR(&raw const message) };
    for (level, kind, data) in parsed {
        // SAFETY: the storage holds CMSG_SPACE(len) bytes per item, so each header and its
        // data fit; CMSG_NXTHDR stays within msg_controllen.
        unsafe {
            (*cursor).cmsg_level = level;
            (*cursor).cmsg_type = kind;
            (*cursor).cmsg_len = (header_length() + data.len()) as _;
            ptr::copy_nonoverlapping(data.as_ptr(), libc::CMSG_DATA(cursor), data.len());
            cursor = libc::CMSG_NXTHDR(&raw const message, cursor);
        }
    }
    Ok((control, total))
}

/// `sendmsg(buffers[, ancdata[, flags[, address]]])`.
pub(super) fn sendmsg(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let sock = state(rt, &this)?;
    let flags = match args.get(2) {
        Some(&value) => c_int_arg(rt, value)?,
        None => 0,
    };
    let target = args.get(3).copied().unwrap_or(Value::NONE);
    let mut address = if target.is_none() {
        None
    } else {
        Some(address::parse(rt, sock.family.get(), target, "sendmsg")?)
    };
    audit(rt, "socket.sendmsg", &[this, target])?;
    let parts = sequence(rt, args[0], "sendmsg() argument 1 must be an iterable")?;
    let mut data = Vec::new();
    for index in 0..tuple::len(parts) {
        let part = buffer::to_vec(rt, tuple::item(parts, index))?;
        data.extend_from_slice(&part);
    }
    let (mut control, control_length) = match args.get(1) {
        Some(&ancillary) => control_buffer(rt, ancillary)?,
        None => (Vec::new(), 0),
    };
    let count = sock_call(rt, sock, true, |_, fd| {
        let mut vector = libc::iovec {
            iov_base: data.as_mut_ptr().cast(),
            iov_len: data.len(),
        };
        let (name, name_length) = match address.as_mut() {
            Some(address) => (address.as_mut_ptr(), address.len),
            None => (ptr::null_mut(), 0),
        };
        let message = header(
            name,
            name_length,
            &raw mut vector,
            control.as_mut_ptr().cast(),
            control_length,
        );
        // SAFETY: the header points at live data, control and address storage.
        Ok(outcome(unsafe {
            libc::sendmsg(fd, &raw const message, flags)
        }))
    })?;
    int::from_i64(rt, count as i64)
}

/// One received message: data bytes, `(level, type, data)` list, flags and sender.
struct Received {
    data: Vec<u8>,
    ancillary: Value,
    flags: c_int,
    address: Value,
}

fn ancillary_size(rt: &mut Rt, args: &[Value]) -> PyResult<usize> {
    let Some(&value) = args.get(1) else {
        return Ok(0);
    };
    usize::try_from(ssize(rt, value)?)
        .map_err(|_| rt.raise(Exc::ValueError, "invalid ancillary data buffer length"))
}

/// Receives one message of at most `size` bytes with `ancillary` bytes of control space.
fn receive(
    rt: &mut Rt,
    this: Value,
    size: usize,
    ancillary: usize,
    flags: c_int,
) -> PyResult<Received> {
    let sock = state(rt, &this)?;
    let mut data = Vec::new();
    data.try_reserve_exact(size)
        .map_err(|_| rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
    let mut control = vec![0_u64; ancillary.div_ceil(size_of::<u64>())];
    let (count, message_flags, control_length, sender) = sock_call(rt, sock, false, |_, fd| {
        let mut sender = SockAddr::empty();
        let mut vector = libc::iovec {
            iov_base: data.spare_capacity_mut().as_mut_ptr().cast(),
            iov_len: size,
        };
        let mut message = header(
            sender.as_mut_ptr(),
            sender.len,
            &raw mut vector,
            control.as_mut_ptr().cast(),
            ancillary,
        );
        // SAFETY: the header points at live data, control and address storage.
        let result = outcome(unsafe { libc::recvmsg(fd, &raw mut message, flags) });
        Ok(result.map(|count| {
            sender.len = message.msg_namelen;
            (
                count,
                message.msg_flags,
                message.msg_controllen as usize,
                sender,
            )
        }))
    })?;
    // SAFETY: recvmsg initialized count <= size bytes of the reserved storage.
    unsafe { data.set_len(count) };
    let items = list::from_slice(rt, &[])?;
    let entries = Gc::<list::List>::exact(items).expect("list");
    let control_length = control_length.min(ancillary);
    if control_length > 0 {
        let base = control.as_mut_ptr().cast::<u8>();
        let message = header(ptr::null_mut(), 0, ptr::null_mut(), base, control_length);
        // SAFETY: the header describes the control bytes the kernel reported.
        let mut cursor = unsafe { libc::CMSG_FIRSTHDR(&raw const message) };
        while !cursor.is_null() {
            // SAFETY: cursor points at a complete header inside the control bytes.
            let (level, kind, length, start) = unsafe {
                (
                    (*cursor).cmsg_level,
                    (*cursor).cmsg_type,
                    (*cursor).cmsg_len as usize,
                    libc::CMSG_DATA(cursor),
                )
            };
            let offset = start.addr() - base.addr();
            let available = control_length.saturating_sub(offset);
            let length = length.saturating_sub(header_length()).min(available);
            // SAFETY: start..start+length lies within the reported control bytes.
            let payload = unsafe { core::slice::from_raw_parts(start, length) };
            let payload = bytes::from_bytes(rt, payload)?;
            let entry = tuple::from_slice(
                rt,
                &[small(i64::from(level)), small(i64::from(kind)), payload],
            )?;
            list::append(rt, entries, entry)?;
            // SAFETY: CMSG_NXTHDR stays within msg_controllen or returns null.
            cursor = unsafe { libc::CMSG_NXTHDR(&raw const message, cursor) };
        }
    }
    let address = address::to_python(rt, &sender)?;
    Ok(Received {
        data,
        ancillary: items,
        flags: message_flags,
        address,
    })
}

/// `recvmsg(bufsize[, ancbufsize[, flags]])`.
pub(super) fn recvmsg(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    state(rt, &this)?;
    let size = usize::try_from(ssize(rt, args[0])?)
        .map_err(|_| rt.raise(Exc::ValueError, "negative buffer size in recvmsg()"))?;
    let ancillary = ancillary_size(rt, args)?;
    let flags = match args.get(2) {
        Some(&value) => c_int_arg(rt, value)?,
        None => 0,
    };
    let received = receive(rt, this, size, ancillary, flags)?;
    let data = bytes::from_bytes(rt, &received.data)?;
    tuple::from_slice(
        rt,
        &[
            data,
            received.ancillary,
            small(i64::from(received.flags)),
            received.address,
        ],
    )
}

/// `recvmsg_into(buffers[, ancbufsize[, flags]])`.
pub(super) fn recvmsg_into(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    state(rt, &this)?;
    let ancillary = ancillary_size(rt, args)?;
    let flags = match args.get(2) {
        Some(&value) => c_int_arg(rt, value)?,
        None => 0,
    };
    let targets = sequence(rt, args[0], "recvmsg_into() argument 1 must be an iterable")?;
    let mut total = 0_usize;
    for index in 0..tuple::len(targets) {
        let target = tuple::item(targets, index);
        let length = match buffer::get(rt, target, BufferFlags::WRITABLE).map(|view| view.nbytes())
        {
            Ok(length) => length,
            Err(error) => {
                if rt.pending_matches(Exc::TypeError) || rt.pending_matches(Exc::BufferError) {
                    rt.clear_exception();
                    return Err(rt.raise(
                        Exc::TypeError,
                        "recvmsg_into() argument 1 must be an iterable of single-segment read-write buffers",
                    ));
                }
                return Err(error);
            }
        };
        total = total.saturating_add(length);
    }
    let received = receive(rt, this, total, ancillary, flags)?;
    let mut offset = 0;
    for index in 0..tuple::len(targets) {
        if offset >= received.data.len() {
            break;
        }
        let target = tuple::item(targets, index);
        let mut view = buffer::get(rt, target, BufferFlags::WRITABLE)?;
        if let Some(output) = view.as_mut_slice() {
            let chunk = output.len().min(received.data.len() - offset);
            output[..chunk].copy_from_slice(&received.data[offset..offset + chunk]);
            offset += chunk;
        }
    }
    let count = int::from_i64(rt, received.data.len() as i64)?;
    tuple::from_slice(
        rt,
        &[
            count,
            received.ancillary,
            small(i64::from(received.flags)),
            received.address,
        ],
    )
}

fn cmsg_len_fn(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let length = ssize(rt, value)?;
    match usize::try_from(length).ok().and_then(cmsg_len) {
        Some(result) => int::from_i64(rt, result as i64),
        None => Err(rt.raise(Exc::OverflowError, "CMSG_LEN() argument out of range")),
    }
}

fn cmsg_space_fn(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let length = ssize(rt, value)?;
    match usize::try_from(length).ok().and_then(cmsg_space) {
        Some(result) => int::from_i64(rt, result as i64),
        None => Err(rt.raise(Exc::OverflowError, "CMSG_SPACE() argument out of range")),
    }
}

pub(super) static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("CMSG_LEN", NativeFn::OneArg(cmsg_len_fn)).with_doc(
        "CMSG_LEN(length) -> control message length\n\nReturn the total length, without trailing padding, of an ancillary\ndata item with associated data of the given length.  This value can\noften be used as the buffer size for recvmsg() to receive a single\nitem of ancillary data, but RFC 3542 requires portable applications to\nuse CMSG_SPACE() and thus include space for padding, even when the\nitem will be the last in the buffer.  Raises OverflowError if length\nis outside the permissible range of values.",
    ),
    MethodDef::method("CMSG_SPACE", NativeFn::OneArg(cmsg_space_fn)).with_doc(
        "CMSG_SPACE(length) -> buffer size\n\nReturn the buffer size needed for recvmsg() to receive an ancillary\ndata item with associated data of the given length, along with any\ntrailing padding.  The buffer space needed to receive multiple items\nis the sum of the CMSG_SPACE() values for their associated data\nitems.  Raises OverflowError if length is outside the permissible\nrange of values.",
    ),
];
