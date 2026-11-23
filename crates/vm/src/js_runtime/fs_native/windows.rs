//! Submits owned filesystem requests to the Windows system threadpool.

use std::ffi::c_void;
use std::io;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::windows::io::RawSocket;
use std::ptr;

use super::{Work, execute_work, post_work};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn TrySubmitThreadpoolCallback(
        callback: extern "system" fn(*mut c_void, *mut c_void),
        context: *mut c_void,
        environment: *const c_void,
    ) -> i32;
}

#[repr(C)]
struct PollFd {
    socket: usize,
    events: i16,
    returned: i16,
}

#[link(name = "ws2_32")]
unsafe extern "system" {
    fn WSAPoll(fds: *mut PollFd, count: u32, timeout: i32) -> i32;
    fn WSAGetLastError() -> i32;
}

/// Queues a request in the default system pool, reclaiming it if submission is refused.
pub(super) fn dispatch(work: Work) -> io::Result<()> {
    let context = Box::into_raw(Box::new(work));
    // SAFETY: the callback receives the owned context once after a successful submission.
    if unsafe { TrySubmitThreadpoolCallback(run, context.cast(), ptr::null()) } != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    // SAFETY: the pool did not take the context on failure.
    drop(unsafe { Box::from_raw(context) });
    Err(error)
}

extern "system" fn run(_: *mut c_void, context: *mut c_void) {
    // SAFETY: the callback owns this context and never accesses a VM or guest value.
    let work = *unsafe { Box::from_raw(context.cast::<Work>()) };
    post_work(execute_work(work));
}

/// Returns a connected local socket pair; only the sending endpoint can signal the host.
pub(super) fn signal_pair() -> io::Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let writer = TcpStream::connect(listener.local_addr()?)?;
    let expected = writer.local_addr()?;
    loop {
        let (reader, peer) = listener.accept()?;
        if peer == expected {
            writer.set_nodelay(true)?;
            return Ok((reader, writer));
        }
    }
}

/// Waits until the host's completion socket is readable or the event-loop timer expires.
pub(in crate::js_runtime) fn wait(socket: RawSocket, timeout: i32) -> io::Result<()> {
    const POLLRDNORM: i16 = 0x0100;
    let mut fd = PollFd { socket: socket as usize, events: POLLRDNORM, returned: 0 };
    // SAFETY: `fd` is one initialized WSAPOLLFD for a live TCP socket.
    if unsafe { WSAPoll(&raw mut fd, 1, timeout) } < 0 {
        // SAFETY: reads this thread's error for the preceding Winsock call.
        Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }))
    } else {
        Ok(())
    }
}
