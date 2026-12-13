//! `internal:runtime`: the natives behind `Bun`'s runtime helpers (`lib/ts/bun/index.ts`):
//! `Bun.color`, `Bun.hash`, the `gc`/`heapSize`/`memoryFootprint`/`heapReport` observability
//! calls, `sleepSync`, `gcAggressionLevel`, `setJitDeferral`, and `Bun.Image`'s backend selector.
//!
//! Nothing here is platform-specific beyond what [`memory_footprint_entry`] can ask the
//! system, so the module is built on every platform; it lived in `spawn_native` (a POSIX
//! module) only because that came first, which kept `Bun.color` and `Bun.hash` off Windows.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use abi::Value;
use objects::{MethodDef, NativeSig, PyResult, Rt, SigEffects, SigRet};

use super::native_entry::{V1, int_arg, natives_module, positional, value_entry, value_sig};
use super::{arg, int_value, vm_of};
use crate::VmThread;
use crate::registry::StateKey;

/// The `internal:runtime` module object (a dict, built once per interpreter).
static RUNTIME_MODULE: StateKey = StateKey::new("js.internal_runtime");

// Workers have separate module instances but share Bun.Image.backend.
static IMAGE_SYSTEM_BACKEND: AtomicBool = AtomicBool::new(cfg!(any(target_os = "macos", windows)));

fn image_system_backend(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let next = arg(args, 0);
    if next.is_undefined() {
        return Ok(Value::from_bool(IMAGE_SYSTEM_BACKEND.load(Ordering::Relaxed)));
    }
    IMAGE_SYSTEM_BACKEND.store(next == Value::TRUE, Ordering::Relaxed);
    Ok(Value::UNDEFINED)
}

// ---------------------------------------------------------------------------------------
// `internal:runtime`.
// ---------------------------------------------------------------------------------------

/// The bytes the heap's live objects occupy: used small-object slots, large objects and the
/// external memory they own (JSC's `heap.size()`).
pub(super) fn heap_size(rt: &Rt) -> usize {
    let usage = rt.heap().usage();
    usage.class_used_bytes.iter().sum::<usize>() + usage.large_bytes + rt.heap().stats().external_bytes
}

/// Runs a full (`full`) or young collection, then the weak callbacks and finalizers it
/// queued, and returns [`heap_size`]: `Bun.gc` and `gcAggressionLevel`.
///
/// A plain collection, not Python's `gc.collect()`: JavaScript has no use for CPython's
/// cyclic-garbage census, the finalizer fixpoint or `gc.callbacks`, and the census alone
/// made a full `Bun.gc(true)` 3–5× slower (it indexes every dead object).
///
/// # Errors
/// What the weak callbacks and finalizers raise.
pub(super) fn collect_garbage(vm: &mut VmThread, full: bool) -> PyResult<usize> {
    let floor = vm.untraced_driver_native_sp();
    if full {
        // SAFETY: as Python's `gc.collect()`: `floor` is the active driver's native stack
        // pointer, and the native call that got here keeps its values in VM frames.
        unsafe { vm.rt.heap_mut().collect_at_native_floor(floor) };
    } else {
        vm.rt.heap_mut().collect_young_with_native_floor(floor);
    }
    vm.service_collector_queues()?;
    Ok(heap_size(&vm.rt))
}

/// `gc(force)`: a full collection when `force`, else a young one; the heap size after it.
// No sig: the collection runs finalizers and weak-reference callbacks (guest code).
fn gc(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let size = collect_garbage(vm_of(rt), arg(args, 0) == Value::TRUE)?;
    Ok(int_value(size as i64))
}

extern "C" fn heap_size_entry(th: *mut abi::Thread) -> f64 {
    // SAFETY: compiled code calls typed entries with the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    heap_size(rt) as f64
}

/// `heapSize()`: [`heap_size`].
fn heap_size_native(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(super::number_value(heap_size(rt) as f64))
}

static HEAP_SIZE_SIG: NativeSig = NativeSig {
    entry: heap_size_entry as *const (),
    thread: true,
    args: &[],
    ret: SigRet::F64,
    effects: SigEffects::READS,
};

/// `sleepSync(ms)`: blocks the thread for `ms` (a number the caller validated) with the
/// GIL released.
fn sleep_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let ms = int_arg(rt, arg(args, 0), "ms")?;
    let ms = u64::try_from(ms).unwrap_or(0);
    vm_of(rt).allow_threads(move || std::thread::sleep(Duration::from_millis(ms)));
    Ok(Value::UNDEFINED)
}

value_entry!(sleep_sync_entry, sleep_sync, a);
static SLEEP_SYNC_SIG: NativeSig = value_sig(sleep_sync_entry as *const (), V1);

/// The 64-bit words of macOS's `task_vm_info_data_t` for this task, if the kernel answers.
#[cfg(target_os = "macos")]
fn task_vm_info() -> Option<[u64; 40]> {
    #[repr(C)]
    struct VmInfo {
        words: [u64; 40],
    }
    unsafe extern "C" {
        fn task_info(task: u32, flavor: i32, info: *mut VmInfo, count: *mut u32) -> i32;
        static mach_task_self_: u32;
    }
    const TASK_VM_INFO: i32 = 22;
    let mut info = VmInfo { words: [0; 40] };
    let mut count = (core::mem::size_of::<VmInfo>() / 4) as u32;
    // SAFETY: a live, large enough record and its size in natural words.
    let done = unsafe { task_info(mach_task_self_, TASK_VM_INFO, &raw mut info, &raw mut count) };
    (done == 0).then_some(info.words)
}

/// Linux's resident set size in bytes (`/proc/self/statm`), 0 when unreadable.
#[cfg(target_os = "linux")]
fn statm_resident() -> f64 {
    let Ok(text) = std::fs::read_to_string("/proc/self/statm") else { return 0.0 };
    let resident: f64 = text.split_whitespace().nth(1).and_then(|n| n.parse().ok()).unwrap_or(0.0);
    // SAFETY: plain query.
    resident * unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as f64
}

/// The process's memory footprint in bytes: macOS's `phys_footprint`, Linux's resident set.
extern "C" fn memory_footprint_entry() -> f64 {
    #[cfg(target_os = "macos")]
    {
        // `phys_footprint` is the 19th 64-bit field of `task_vm_info_data_t`.
        const PHYS_FOOTPRINT: usize = 18;
        task_vm_info().map_or(0.0, |words| words[PHYS_FOOTPRINT] as f64)
    }
    #[cfg(target_os = "linux")]
    {
        statm_resident()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        // No portable way to ask; `memoryFootprint()` reports `undefined`.
        0.0
    }
}

/// The process's current resident set size in bytes (what Node's `process.memoryUsage().rss`
/// reports, not the peak `getrusage` gives); 0 when the platform cannot tell.
fn resident_size() -> f64 {
    #[cfg(target_os = "macos")]
    {
        // `resident_size` is the third 64-bit field of `task_vm_info_data_t`, after
        // `virtual_size` and the `region_count`/`page_size` pair.
        const RESIDENT_SIZE: usize = 2;
        task_vm_info().map_or(0.0, |words| words[RESIDENT_SIZE] as f64)
    }
    #[cfg(target_os = "linux")]
    {
        statm_resident()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        0.0
    }
}

/// `memoryUsage()`: `[rss, heapTotal, heapUsed, external]` for `process.memoryUsage()`. The
/// heap figures are the collector's, as V8's are its heap's: `heapUsed` counts the allocated
/// small-object slots and large objects, garbage not swept yet included, `heapTotal` the
/// memory the heap has committed, and `external` the out-of-heap memory objects own. `rss`
/// is the current resident set size, 0 where the platform cannot tell.
fn memory_usage(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let usage = rt.heap().usage();
    let stats = rt.heap().stats();
    let used = usage.class_used_bytes.iter().sum::<usize>() + usage.large_bytes;
    let figures = [resident_size(), stats.committed_bytes.max(used) as f64, used as f64, stats.external_bytes as f64];
    let items = figures.map(super::number_value);
    objects::list::from_slice(rt, &items)
}

/// `memoryFootprint()`: the footprint, `undefined` when the platform cannot tell.
fn memory_footprint(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let bytes = memory_footprint_entry();
    Ok(if bytes == 0.0 { Value::UNDEFINED } else { super::number_value(bytes) })
}

value_entry!(memory_footprint_value_entry, memory_footprint,);
static MEMORY_FOOTPRINT_SIG: NativeSig = NativeSig {
    entry: memory_footprint_value_entry as *const (),
    thread: true,
    args: &[],
    ret: SigRet::Value,
    effects: SigEffects::READS,
};

/// `heapReport()`: the heap's usage and counters as text (`Bun.unsafe.mimallocDump`).
fn heap_report(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let usage = rt.heap().usage();
    let stats = rt.heap().stats();
    let mut text = String::from("heap stats:\n");
    let used: usize = usage.class_used_bytes.iter().sum();
    let arenas: usize = usage.class_arenas.iter().sum();
    text.push_str(&format!("  small objects: {used} bytes in {arenas} arenas\n"));
    text.push_str(&format!("  large objects: {} ({} bytes, {} cached)\n", usage.large_objects, usage.large_bytes, usage.large_cached_bytes));
    text.push_str(&format!("  side tables: {} bytes, collector: {} bytes\n", usage.side_bytes, usage.collector_bytes));
    text.push_str(&format!("  external: {} bytes\n", stats.external_bytes));
    text.push_str(&format!("  allocated: {} objects, {} bytes\n", stats.objects_allocated, stats.bytes_allocated));
    text.push_str(&format!(
        "  collections: {} ({} minor, {} major), {} objects freed\n",
        stats.collections, stats.minor_collections, stats.major_collections, stats.objects_collected
    ));
    super::new_str(rt, &text)
}

value_entry!(heap_report_entry, heap_report,);
static HEAP_REPORT_SIG: NativeSig = NativeSig {
    entry: heap_report_entry as *const (),
    thread: true,
    args: &[],
    ret: SigRet::Value,
    effects: SigEffects::READS.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};

/// `gcAggressionLevel(level)`: `level` is a number or `undefined`; the previous level.
fn gc_aggression_level(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let level = arg(args, 0);
    let level = if level.is_int() {
        i32::try_from(level.as_int()).ok()
    } else if level.is_float() && level.as_f64().is_finite() {
        Some(level.as_f64() as i32)
    } else {
        None
    };
    let previous = super::host::gc_aggression(vm_of(rt), level)?;
    Ok(int_value(i64::from(previous)))
}

value_entry!(gc_aggression_entry, gc_aggression_level, a);
static GC_AGGRESSION_SIG: NativeSig = value_sig(gc_aggression_entry as *const (), V1);

/// `setJitDeferral(scale)`: multiplies the hot thresholds counters are armed with from now
/// on (JSC's startup JIT deferral scale; the caller validated `scale >= 1`).
fn set_jit_deferral(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let scale = arg(args, 0);
    let scale = if scale.is_int() { scale.as_int() as f64 } else if scale.is_float() { scale.as_f64() } else { 1.0 };
    crate::hot::set_threshold_scale(vm_of(rt), scale);
    Ok(Value::UNDEFINED)
}

value_entry!(set_jit_deferral_entry, set_jit_deferral, a);
static SET_JIT_DEFERRAL_SIG: NativeSig = value_sig(set_jit_deferral_entry as *const (), V1);

pub(super) static RUNTIME_FUNCTIONS: &[MethodDef] = &[
    super::color::METHOD,
    super::deep_equals::METHOD,
    positional("deepEqualsWithStack", 4, super::deep_equals::with_stack),
    super::wyhash::METHOD,
    super::wyhash::BUN_METHOD,
    super::path_normalize::METHOD,
    super::yaml::PARSE,
    super::yaml::RESOLVE,
    positional("gc", 1, gc),
    positional("heapSize", 0, heap_size_native).with_sig(&HEAP_SIZE_SIG),
    positional("sleepSync", 1, sleep_sync).with_sig(&SLEEP_SYNC_SIG),
    positional("memoryFootprint", 0, memory_footprint).with_sig(&MEMORY_FOOTPRINT_SIG),
    positional("memoryUsage", 0, memory_usage),
    positional("heapReport", 0, heap_report).with_sig(&HEAP_REPORT_SIG),
    positional("gcAggressionLevel", 1, gc_aggression_level).with_sig(&GC_AGGRESSION_SIG),
    positional("setJitDeferral", 1, set_jit_deferral).with_sig(&SET_JIT_DEFERRAL_SIG),
    positional("imageSystemBackend", 1, image_system_backend),
    super::html::METHOD,
];

/// The `internal:runtime` module object, built once per interpreter.
///
/// # Errors
/// Allocation failures.
pub(super) fn runtime_module(vm: &mut VmThread) -> PyResult<Value> {
    natives_module(vm, &RUNTIME_MODULE, RUNTIME_FUNCTIONS)
}
