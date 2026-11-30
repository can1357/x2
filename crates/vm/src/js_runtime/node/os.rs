//! The system queries of `node:os` that Python has no module for, as natives over the calls
//! libuv makes (`uv_uptime` and `uv_get_free_memory` on macOS, `uv_cpu_info` on macOS,
//! `uv_interface_addresses`), so `node:os` imports no Python package (`ctypes` would run the
//! deferred `site` and import `types` and `struct`; ADR 0215). `node:os` keeps Node's shapes,
//! filtering and errors; these return the raw values.

use abi::Value;
use objects::list::{self, List};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, int};

use super::export_functions;
use crate::js_runtime::new_str;
use crate::state::VmThread;

const fn function(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: 0, f })
}

#[cfg(target_os = "macos")]
static FUNCTIONS: &[MethodDef] = &[
    function("interfaces", interfaces),
    function("bootTime", darwin::boot_time),
    function("freePages", darwin::free_pages),
    function("cpuInfo", darwin::cpu_info),
];
#[cfg(not(target_os = "macos"))]
static FUNCTIONS: &[MethodDef] = &[function("interfaces", interfaces)];

/// Fills `internal:node/os`.
pub(super) fn export(vm: &mut VmThread, module: Value) -> PyResult<()> {
    export_functions(&mut vm.rt, module, FUNCTIONS)
}

/// This thread's `errno`.
fn errno() -> i64 {
    i64::from(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EINVAL))
}

/// A new list in `outer`, which keeps it alive while it is filled.
fn nested(rt: &mut Rt, outer: Gc<List>) -> PyResult<Gc<List>> {
    let inner = list::with_capacity(rt, 0)?;
    list::append(rt, outer, inner.value(rt))?;
    Ok(inner)
}

/// Appends an int to `items`.
fn push_int(rt: &mut Rt, items: Gc<List>, value: i64) -> PyResult<()> {
    let value = int::from_i64(rt, value)?;
    list::append(rt, items, value)
}

/// Appends a string to `items`.
fn push_str(rt: &mut Rt, items: Gc<List>, text: &str) -> PyResult<()> {
    let value = new_str(rt, text)?;
    list::append(rt, items, value)
}

unsafe extern "C" {
    fn inet_ntop(family: libc::c_int, source: *const libc::c_void, target: *mut libc::c_char, size: libc::socklen_t) -> *const libc::c_char;
}

/// `inet_ntop` of the `length` address bytes at `source`.
///
/// # Safety
/// `source` points to `length` readable bytes, 4 for `AF_INET`, 16 for `AF_INET6`.
unsafe fn address_text(family: libc::c_int, source: *const u8) -> String {
    let mut text = [0 as libc::c_char; 64];
    // SAFETY: the caller's address bytes, and a 64-byte buffer (more than INET6_ADDRSTRLEN).
    let result = unsafe { inet_ntop(family, source.cast(), text.as_mut_ptr(), 64) };
    if result.is_null() {
        return String::new();
    }
    // SAFETY: `inet_ntop` wrote a NUL-terminated string into `text`.
    unsafe { core::ffi::CStr::from_ptr(text.as_ptr()) }.to_string_lossy().into_owned()
}

/// The link-layer family `getifaddrs` reports hardware addresses with.
#[cfg(target_os = "macos")]
const AF_LINK: libc::c_int = libc::AF_LINK;
#[cfg(not(target_os = "macos"))]
const AF_LINK: libc::c_int = libc::AF_PACKET;

/// `interfaces()`: `[links, addresses]` from `getifaddrs`, in its order: each link entry is
/// `[name, mac]` (`aa:bb:…`, zeros when shorter than six bytes on macOS), each address entry
/// `[name, flags, isIPv6, address, netmask (null when none), scopeid]` for `AF_INET` and
/// `AF_INET6`; `-errno` when `getifaddrs` fails.
fn interfaces(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let mut head: *mut libc::ifaddrs = core::ptr::null_mut();
    // SAFETY: `head` is writable; freed below.
    if unsafe { libc::getifaddrs(&raw mut head) } != 0 {
        return int::from_i64(rt, -errno());
    }
    /// Frees the list when the scan ends, on every path.
    struct Interfaces(*mut libc::ifaddrs);
    impl Drop for Interfaces {
        fn drop(&mut self) {
            // SAFETY: the list `getifaddrs` returned, freed once.
            unsafe { libc::freeifaddrs(self.0) };
        }
    }
    let _owned = Interfaces(head);
    let result = list::with_capacity(rt, 2)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, result.value(rt));
        let links = nested(rt, result)?;
        let addresses = nested(rt, result)?;
        let mut entry = head;
        while !entry.is_null() {
            // SAFETY: a node of the live list; its name is NUL-terminated and its addresses are
            // null or socket addresses of their family's size.
            unsafe {
                let ifa = &*entry;
                entry = ifa.ifa_next;
                if ifa.ifa_addr.is_null() {
                    continue;
                }
                let name = core::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy();
                let family = libc::c_int::from((*ifa.ifa_addr).sa_family);
                let bytes = ifa.ifa_addr.cast::<u8>();
                if family == AF_LINK {
                    #[cfg(target_os = "macos")]
                    let mac = {
                        let link = &*ifa.ifa_addr.cast::<libc::sockaddr_dl>();
                        let data = bytes.add(8 + usize::from(link.sdl_nlen));
                        if link.sdl_alen >= 6 { Some(core::slice::from_raw_parts(data, 6)) } else { None }
                    };
                    #[cfg(not(target_os = "macos"))]
                    let mac = Some(core::slice::from_raw_parts(bytes.add(12), 6));
                    let text = mac.map_or_else(
                        || "00:00:00:00:00:00".to_owned(),
                        |mac| mac.iter().map(|byte| format!("{byte:02x}")).collect::<Vec<_>>().join(":"),
                    );
                    let item = nested(rt, links)?;
                    push_str(rt, item, &name)?;
                    push_str(rt, item, &text)?;
                    continue;
                }
                let v6 = family == libc::AF_INET6;
                if family != libc::AF_INET && !v6 {
                    continue;
                }
                let offset = if v6 { 8 } else { 4 };
                let item = nested(rt, addresses)?;
                push_str(rt, item, &name)?;
                push_int(rt, item, i64::from(ifa.ifa_flags))?;
                list::append(rt, item, Value::from_bool(v6))?;
                push_str(rt, item, &address_text(family, bytes.add(offset)))?;
                if ifa.ifa_netmask.is_null() {
                    list::append(rt, item, Value::NONE)?;
                } else {
                    push_str(rt, item, &address_text(family, ifa.ifa_netmask.cast::<u8>().add(offset)))?;
                }
                let scope = if v6 { (*ifa.ifa_addr.cast::<libc::sockaddr_in6>()).sin6_scope_id } else { 0 };
                push_int(rt, item, i64::from(scope))?;
            }
        }
        Ok(roots[0])
    })
}

#[cfg(target_os = "macos")]
mod darwin {
    use abi::Value;
    use objects::{PyResult, Rt, int, list};

    use super::{errno, push_int, push_str};

    unsafe extern "C" {
        /// This host's port (`mach_host_self()`).
        fn mach_host_self() -> libc::mach_port_t;
        /// This task's port (what `mach_task_self()` returns).
        static mach_task_self_: libc::mach_port_t;
    }

    /// `sysctlbyname(name)` into `value`; false when the name is unknown or the size differs.
    fn sysctl<T>(name: &core::ffi::CStr, value: &mut T) -> bool {
        let mut size = size_of::<T>();
        // SAFETY: `value` is writable for `size` bytes.
        unsafe {
            libc::sysctlbyname(name.as_ptr(), (value as *mut T).cast(), &raw mut size, core::ptr::null_mut(), 0) == 0
        }
    }

    /// The string `sysctlbyname(name)`; empty when unknown.
    fn sysctl_text(name: &core::ffi::CStr) -> String {
        let mut size = 0;
        // SAFETY: a null buffer asks for the size only.
        if unsafe { libc::sysctlbyname(name.as_ptr(), core::ptr::null_mut(), &raw mut size, core::ptr::null_mut(), 0) } != 0 {
            return String::new();
        }
        let mut buffer = vec![0_u8; size];
        // SAFETY: `buffer` is writable for `size` bytes.
        if unsafe { libc::sysctlbyname(name.as_ptr(), buffer.as_mut_ptr().cast(), &raw mut size, core::ptr::null_mut(), 0) } != 0 {
            return String::new();
        }
        buffer.truncate(size);
        let end = buffer.iter().position(|&byte| byte == 0).unwrap_or(buffer.len());
        String::from_utf8_lossy(&buffer[..end]).into_owned()
    }

    /// `bootTime()`: `kern.boottime`'s seconds, or `-errno`.
    pub(super) fn boot_time(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
        // SAFETY: an all-zero timeval is valid.
        let mut boot: libc::timeval = unsafe { core::mem::zeroed() };
        let seconds = if sysctl(c"kern.boottime", &mut boot) { boot.tv_sec } else { -errno() };
        int::from_i64(rt, seconds)
    }

    /// `freePages()`: the free page count of `host_statistics(HOST_VM_INFO)`, or -1.
    pub(super) fn free_pages(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
        /// `HOST_VM_INFO_COUNT`: `vm_statistics` in `integer_t`s.
        const COUNT: u32 = 15;
        let mut info = [0_i32; COUNT as usize];
        let mut count = COUNT;
        // SAFETY: `info` holds `count` integers.
        let status = unsafe {
            libc::host_statistics(mach_host_self(), libc::HOST_VM_INFO, info.as_mut_ptr(), &raw mut count)
        };
        int::from_i64(rt, if status == 0 { i64::from(info[0].cast_unsigned()) } else { -1 })
    }

    /// `cpuInfo()`: `[model, speedHz, ticks]` with `ticks` the user, system, idle and nice
    /// ticks of each CPU in turn (`host_processor_info(PROCESSOR_CPU_LOAD_INFO)`); the speed
    /// is `hw.cpufrequency`, else `hw.tbfrequency * kern.clockrate.hz` as libuv computes it on
    /// Apple silicon; `null` when the processor information cannot be read.
    pub(super) fn cpu_info(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
        let model = sysctl_text(c"machdep.cpu.brand_string");
        let mut speed = 0_u64;
        if !sysctl(c"hw.cpufrequency", &mut speed) {
            let mut timebase = 0_u64;
            let mut clock = [0_i32; 5];
            speed = if sysctl(c"hw.tbfrequency", &mut timebase) && sysctl(c"kern.clockrate", &mut clock) {
                timebase.saturating_mul(u64::from(clock[0].cast_unsigned()))
            } else {
                0
            };
        }
        let mut cpus = 0_u32;
        let mut info: *mut i32 = core::ptr::null_mut();
        let mut words = 0_u32;
        // SAFETY: the outputs are writable; the array is deallocated below.
        let status = unsafe {
            libc::host_processor_info(mach_host_self(), libc::PROCESSOR_CPU_LOAD_INFO, &raw mut cpus, &raw mut info, &raw mut words)
        };
        if status != 0 {
            return Ok(Value::NONE);
        }
        /// `CPU_STATE_MAX`: user, system, idle, nice.
        const STATES: usize = 4;
        // SAFETY: the kernel returned `words` integers at `info`.
        let ticks = unsafe { core::slice::from_raw_parts(info, words as usize) }.to_vec();
        // SAFETY: the array `host_processor_info` allocated in this task, freed once.
        unsafe {
            libc::vm_deallocate(mach_task_self_, info.addr(), words as usize * size_of::<i32>());
        }
        let result = list::with_capacity(rt, 3)?;
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, result.value(rt));
            push_str(rt, result, &model)?;
            push_int(rt, result, i64::try_from(speed).unwrap_or(i64::MAX))?;
            let all = super::nested(rt, result)?;
            for word in ticks.iter().take(cpus as usize * STATES) {
                push_int(rt, all, i64::from(word.cast_unsigned()))?;
            }
            Ok(roots[0])
        })
    }
}
