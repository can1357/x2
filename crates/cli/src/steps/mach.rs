//! Single-stepping on macOS arm64: the thread's debug state and a Mach exception port.
//!
//! The kernel turns a set single-step bit (`MDSCR_EL1.SS`) into a breakpoint exception after
//! the thread's next instruction, and clears the bit as it does. The exception goes to the
//! thread's own exception port, which the tracer replaces with one it receives on: each
//! message carries the thread's registers, and the thread waits until the tracer replies, by
//! when the tracer has set the bit again. Everything here is a Mach call on this task's own
//! threads and ports, which needs no entitlement.

#![expect(deprecated, reason = "use libc's existing Darwin ABI declarations without a second Mach dependency")]

use std::mem::{self, offset_of};

use super::{QUIET, Stop, call};

/// A thread of this task (a send right to its port).
pub type Thread = libc::mach_port_t;

/// `EXC_MASK_BREAKPOINT`: the exceptions single steps raise.
const EXC_MASK_BREAKPOINT: u32 = 1 << 6;
/// `EXCEPTION_STATE | MACH_EXCEPTION_CODES`: messages carry the thread's registers.
const BEHAVIOR: i32 = 2 | i32::MIN;
const ARM_THREAD_STATE64: i32 = 6;
const ARM_THREAD_STATE64_COUNT: u32 = 68;
const RAISE_STATE: i32 = 2406;
const ARM_DEBUG_STATE64: i32 = 15;
/// `ARM_DEBUG_STATE64_COUNT`: 64 breakpoint and watchpoint registers and `MDSCR_EL1`, in
/// 32-bit words.
const DEBUG_WORDS: usize = 130;
/// The word of `MDSCR_EL1` holding the single-step bit (bit 0).
const MDSCR: usize = 128;
/// The pc in `ARM_THREAD_STATE64` (after `x0`–`x28`, `fp`, `lr` and `sp`), in 32-bit words.
const PC: usize = 64;
const LR: usize = 60;
/// `THREAD_STATE_MAX`: the largest thread state, in 32-bit words.
const STATE_WORDS: usize = 1296;
const MACH_PORT_RIGHT_RECEIVE: u32 = 1;
const MACH_MSG_TYPE_MAKE_SEND: u32 = 20;
const MACH_SEND_MSG: i32 = 1;
const MACH_RCV_MSG: i32 = 2;
const MACH_RCV_TIMEOUT: i32 = 0x100;
const MACH_RCV_TIMED_OUT: i32 = 0x1000_4003;
/// `MACH_MSGH_BITS_REMOTE_MASK`.
const REMOTE_BITS: u32 = 0x1f;
/// MIG reply ids follow their request's by 100.
const REPLY_ID: i32 = 100;
const EXC_TYPES_COUNT: usize = 14;
/// `NDR_record` here: little-endian integers, ASCII characters, IEEE floats.
const NDR: [u8; 8] = [0, 0, 0, 0, 1, 0, 0, 0];

/// `mach_msg_header_t`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Header {
    bits: u32,
    size: u32,
    remote_port: u32,
    local_port: u32,
    voucher_port: u32,
    id: i32,
}

/// `mach_exception_raise_state`'s request, with room for the largest state and trailer. Every
/// field is 4-byte aligned, so `repr(C)` lays it out as MIG's `pack(4)` does.
#[repr(C)]
struct Request {
    header: Header,
    ndr: [u8; 8],
    exception: i32,
    code_count: u32,
    code: [u32; 4],
    flavor: i32,
    state_count: u32,
    state: [u32; STATE_WORDS],
    trailer: [u8; 68],
}

/// `mach_exception_raise_state`'s reply.
#[repr(C)]
struct Reply {
    header: Header,
    ndr: [u8; 8],
    ret_code: i32,
    flavor: i32,
    state_count: u32,
    state: [u32; STATE_WORDS],
}

/// The handlers `thread_swap_exception_ports` replaced.
struct Handlers {
    count: u32,
    masks: [u32; EXC_TYPES_COUNT],
    ports: [u32; EXC_TYPES_COUNT],
    behaviors: [i32; EXC_TYPES_COUNT],
    flavors: [i32; EXC_TYPES_COUNT],
}

unsafe extern "C" {
    fn mach_port_allocate(task: u32, right: u32, name: *mut u32) -> i32;
    fn mach_vm_read_overwrite(
        task: u32,
        address: u64,
        size: u64,
        data: u64,
        actual: *mut u64,
    ) -> i32;
    fn mach_port_insert_right(task: u32, name: u32, right: u32, disposition: u32) -> i32;
    fn thread_swap_exception_ports(
        thread: u32,
        mask: u32,
        port: u32,
        behavior: i32,
        flavor: i32,
        masks: *mut u32,
        count: *mut u32,
        ports: *mut u32,
        behaviors: *mut i32,
        flavors: *mut i32,
    ) -> i32;
    fn thread_set_exception_ports(
        thread: u32,
        mask: u32,
        port: u32,
        behavior: i32,
        flavor: i32,
    ) -> i32;
    fn thread_get_state(thread: u32, flavor: i32, state: *mut u32, count: *mut u32) -> i32;
    fn thread_set_state(thread: u32, flavor: i32, state: *const u32, count: u32) -> i32;
    fn mach_msg(
        message: *mut Header,
        option: i32,
        send_size: u32,
        receive_size: u32,
        receive_port: u32,
        timeout: u32,
        notify: u32,
    ) -> i32;
}

/// Read one instruction via the kernel; the mapping may have vanished since capture.
pub(super) fn read_word(pc: u64, word: &mut [u8; 4]) -> bool {
    let mut actual = 0;
    // SAFETY: The destination is a live four-byte buffer. Mach validates the read address.
    let result = unsafe {
        mach_vm_read_overwrite(
            libc::mach_task_self(),
            pc,
            4,
            word.as_mut_ptr().addr() as u64,
            &raw mut actual,
        )
    };
    result == 0 && actual == 4
}

/// Whether executing at `pc` can legitimately leave the PC unchanged.
fn can_branch_to_self(pc: u64, state: &[u32; STATE_WORDS], prior_lr: u64) -> bool {
    let mut bytes = [0; 4];
    if !read_word(pc, &mut bytes) {
        return true;
    }
    let word = u32::from_le_bytes(bytes);
    match word & 0xffff_fc1f {
        // BR, BLR, RET. BLR may have changed LR since the branch executed.
        0xd61f_0000 | 0xd63f_0000 | 0xd65f_0000 => {
            let operand = ((word >> 5) & 31) as usize * 2;
            (if operand == LR { prior_lr } else { register(state, operand) }) == pc
        }
        // Other indirect branches can require pointer authentication.
        _ if word & 0xfe00_0000 == 0xd600_0000 => true,
        _ => isa::relative_target(&bytes, pc) == Some(pc),
    }
}

/// Read one 64-bit register from the 32-bit words in a Mach exception message.
fn register(state: &[u32; STATE_WORDS], index: usize) -> u64 {
    u64::from(state[index]) | u64::from(state[index + 1]) << 32
}

/// The calling thread.
pub fn current() -> Thread {
    // SAFETY: `mach_thread_self` has no preconditions.
    unsafe { libc::mach_thread_self() }
}

/// What dyld slid the image `info` describes by.
pub fn slide(_pc: u64, info: &libc::Dl_info) -> u64 {
    // SAFETY: dyld's image list calls have no preconditions; an index past a concurrently
    // unloaded image answers null, which matches nothing.
    unsafe {
        (0..libc::_dyld_image_count())
            .find(|&index| libc::_dyld_get_image_header(index).addr() == info.dli_fbase.addr())
            .map_or(0, |index| libc::_dyld_get_image_vmaddr_slide(index) as u64)
    }
}

/// Steps `thread` until `pcs` holds `count` addresses; `pcs` has room for them.
pub fn step(thread: Thread, pcs: &mut Vec<u64>, count: usize) -> Result<(), Stop> {
    // SAFETY: Mach calls on this task's own thread and a port it allocates, with buffers of the
    // sizes they are given.
    unsafe {
        let task = libc::mach_task_self();
        let mut port = 0;
        call(
            "mach_port_allocate",
            mach_port_allocate(task, MACH_PORT_RIGHT_RECEIVE, &raw mut port).into(),
        )?;
        call(
            "mach_port_insert_right",
            mach_port_insert_right(task, port, port, MACH_MSG_TYPE_MAKE_SEND).into(),
        )?;
        let mut debug = [0_u32; DEBUG_WORDS];
        let mut words = DEBUG_WORDS as u32;
        call(
            "thread_get_state",
            thread_get_state(
                thread,
                ARM_DEBUG_STATE64,
                debug.as_mut_ptr(),
                &raw mut words,
            )
            .into(),
        )?;
        let mut old = Handlers {
            count: EXC_TYPES_COUNT as u32,
            masks: [0; EXC_TYPES_COUNT],
            ports: [0; EXC_TYPES_COUNT],
            behaviors: [0; EXC_TYPES_COUNT],
            flavors: [0; EXC_TYPES_COUNT],
        };
        call(
            "thread_swap_exception_ports",
            thread_swap_exception_ports(
                thread,
                EXC_MASK_BREAKPOINT,
                port,
                BEHAVIOR,
                ARM_THREAD_STATE64,
                old.masks.as_mut_ptr(),
                &raw mut old.count,
                old.ports.as_mut_ptr(),
                old.behaviors.as_mut_ptr(),
                old.flavors.as_mut_ptr(),
            )
            .into(),
        )?;
        let stepped = take_steps(thread, port, &mut debug, pcs, count);
        for index in 0..old.count as usize {
            thread_set_exception_ports(
                thread,
                old.masks[index],
                old.ports[index],
                old.behaviors[index],
                old.flavors[index],
            );
        }
        stepped
    }
}

/// Sets the single-step bit of `thread`'s `debug` state, receives its exceptions on `port` and
/// replies to each until `pcs` holds `count` addresses, clearing the bit before the last reply.
/// The kernel can report the same PC twice without executing an instruction. Drop such a
/// stop only when that instruction cannot branch to itself.
///
/// # Safety
/// `port` is a receive right holding `thread`'s breakpoint exception port, and `pcs` has room
/// for `count` addresses.
unsafe fn take_steps(
    thread: Thread,
    port: u32,
    debug: &mut [u32; DEBUG_WORDS],
    pcs: &mut Vec<u64>,
    count: usize,
) -> Result<(), Stop> {
    // SAFETY: both are plain integers and arrays.
    let (mut request, mut reply): (Request, Reply) = unsafe { (mem::zeroed(), mem::zeroed()) };
    // SAFETY: as for the callers, on this task's own thread with a state of its flavor's size.
    let set = |debug: &[u32; DEBUG_WORDS]| unsafe {
        thread_set_state(
            thread,
            ARM_DEBUG_STATE64,
            debug.as_ptr(),
            DEBUG_WORDS as u32,
        )
    };
    debug[MDSCR] |= 1;
    call("thread_set_state", set(debug).into())?;
    let mut previous = None;
    let mut prior_lr = 0;
    loop {
        // SAFETY: `request` has room for the largest exception message `port` receives.
        let received = unsafe {
            mach_msg(
                &raw mut request.header,
                MACH_RCV_MSG | MACH_RCV_TIMEOUT,
                0,
                size_of::<Request>() as u32,
                port,
                QUIET.as_millis() as u32,
                0,
            )
        };
        if received != 0 {
            // A step may still come after this; nothing answers it, and the process ends.
            debug[MDSCR] &= !1;
            set(debug);
            return Err(if received == MACH_RCV_TIMED_OUT {
                Stop::Quiet
            } else {
                Stop::Call("mach_msg", received.into())
            });
        }
        let single_step = request.header.id == RAISE_STATE
            && request.exception == 6
            && request.code_count == 2
            && request.code == [1, 0, 0, 0]
            && request.flavor == ARM_THREAD_STATE64
            && request.state_count == ARM_THREAD_STATE64_COUNT;
        let pc = register(&request.state, PC);
        let repeated = previous == Some(pc);
        let ambiguous = single_step && repeated && can_branch_to_self(pc, &request.state, prior_lr);
        if single_step && !repeated {
            if let Some(executed) = previous.replace(pc) {
                pcs.push(executed);
            }
            prior_lr = register(&request.state, LR);
        }
        let done = !single_step || ambiguous || pcs.len() == count;
        if done {
            debug[MDSCR] &= !1;
        }
        let armed = set(debug);
        let words = ARM_THREAD_STATE64_COUNT as usize;
        reply.header = Header {
            bits: request.header.bits & REMOTE_BITS,
            size: if single_step {
                (offset_of!(Reply, state) + 4 * words) as u32
            } else {
                offset_of!(Reply, flavor) as u32
            },
            remote_port: request.header.remote_port,
            local_port: 0,
            voucher_port: 0,
            id: request.header.id + REPLY_ID,
        };
        reply.ndr = NDR;
        // An unrelated breakpoint must go to the task's registered exception handler.
        reply.ret_code = if single_step { 0 } else { 5 }; // KERN_FAILURE
        reply.flavor = request.flavor;
        reply.state_count = words as u32;
        reply.state[..words].copy_from_slice(&request.state[..words]);
        // SAFETY: `reply` is a complete reply message of the size its header gives.
        let sent = unsafe {
            mach_msg(
                &raw mut reply.header,
                MACH_SEND_MSG,
                reply.header.size,
                0,
                0,
                0,
                0,
            )
        };
        call("thread_set_state", armed.into())?;
        call("mach_msg", sent.into())?;
        if !single_step {
            return Err(Stop::UnexpectedTrap);
        }
        if done {
            return if ambiguous {
                Err(Stop::Ambiguous(pc))
            } else {
                Ok(())
            };
        }
    }
}
