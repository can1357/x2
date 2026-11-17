//! `resource`: process resource limits and usage (CPython's `Modules/resource.c`).

use core::ffi::c_int;

use abi::Value;
use objects::structseq::{self, StructSeqField, StructSeqSpec};
use objects::{BuiltinType, Exc, MethodDef, NativeFn, PyResult, Rt, int, number};
use vm::{TypeKey, VmThread};

use super::clinic::{self, Signature};

/// Registry identity of `resource.struct_rusage`.
pub static STRUCT_RUSAGE: TypeKey = TypeKey::new("resource.struct_rusage");

static FIELDS: &[StructSeqField] = &[
    StructSeqField::named("ru_utime", Some("user time used")),
    StructSeqField::named("ru_stime", Some("system time used")),
    StructSeqField::named("ru_maxrss", Some("max. resident set size")),
    StructSeqField::named("ru_ixrss", Some("shared memory size")),
    StructSeqField::named("ru_idrss", Some("unshared data size")),
    StructSeqField::named("ru_isrss", Some("unshared stack size")),
    StructSeqField::named("ru_minflt", Some("page faults not requiring I/O")),
    StructSeqField::named("ru_majflt", Some("page faults requiring I/O")),
    StructSeqField::named("ru_nswap", Some("number of swap outs")),
    StructSeqField::named("ru_inblock", Some("block input operations")),
    StructSeqField::named("ru_oublock", Some("block output operations")),
    StructSeqField::named("ru_msgsnd", Some("IPC messages sent")),
    StructSeqField::named("ru_msgrcv", Some("IPC messages received")),
    StructSeqField::named("ru_nsignals", Some("signals received")),
    StructSeqField::named("ru_nvcsw", Some("voluntary context switches")),
    StructSeqField::named("ru_nivcsw", Some("involuntary context switches")),
];

/// `RLIM_NLIMITS`: resources at or above it are invalid.
#[cfg(target_os = "macos")]
const RLIM_NLIMITS: c_int = 9;
/// `RLIM_NLIMITS`: resources at or above it are invalid.
#[cfg(target_os = "linux")]
const RLIM_NLIMITS: c_int = 16;

/// The resource type the platform's `getrlimit` takes.
#[cfg(target_os = "linux")]
type Resource = libc::__rlimit_resource_t;
/// The resource type the platform's `getrlimit` takes.
#[cfg(not(target_os = "linux"))]
type Resource = c_int;

/// Module constants, in `dir(resource)` order on the oracle (values from `libc`).
#[cfg(target_os = "macos")]
static CONSTANTS: &[(&str, i64)] = &[
    ("RLIMIT_AS", libc::RLIMIT_AS as i64),
    ("RLIMIT_CORE", libc::RLIMIT_CORE as i64),
    ("RLIMIT_CPU", libc::RLIMIT_CPU as i64),
    ("RLIMIT_DATA", libc::RLIMIT_DATA as i64),
    ("RLIMIT_FSIZE", libc::RLIMIT_FSIZE as i64),
    ("RLIMIT_MEMLOCK", libc::RLIMIT_MEMLOCK as i64),
    ("RLIMIT_NOFILE", libc::RLIMIT_NOFILE as i64),
    ("RLIMIT_NPROC", libc::RLIMIT_NPROC as i64),
    ("RLIMIT_RSS", libc::RLIMIT_RSS as i64),
    ("RLIMIT_STACK", libc::RLIMIT_STACK as i64),
    ("RUSAGE_CHILDREN", libc::RUSAGE_CHILDREN as i64),
    ("RUSAGE_SELF", libc::RUSAGE_SELF as i64),
];
/// Module constants, as CPython's `resource.c` defines them on glibc (values from `libc`;
/// `RLIMIT_OFILE` is glibc's alias of `RLIMIT_NOFILE`).
#[cfg(target_os = "linux")]
static CONSTANTS: &[(&str, i64)] = &[
    ("RLIMIT_AS", libc::RLIMIT_AS as i64),
    ("RLIMIT_CORE", libc::RLIMIT_CORE as i64),
    ("RLIMIT_CPU", libc::RLIMIT_CPU as i64),
    ("RLIMIT_DATA", libc::RLIMIT_DATA as i64),
    ("RLIMIT_FSIZE", libc::RLIMIT_FSIZE as i64),
    ("RLIMIT_MEMLOCK", libc::RLIMIT_MEMLOCK as i64),
    ("RLIMIT_MSGQUEUE", libc::RLIMIT_MSGQUEUE as i64),
    ("RLIMIT_NICE", libc::RLIMIT_NICE as i64),
    ("RLIMIT_NOFILE", libc::RLIMIT_NOFILE as i64),
    ("RLIMIT_NPROC", libc::RLIMIT_NPROC as i64),
    ("RLIMIT_OFILE", libc::RLIMIT_NOFILE as i64),
    ("RLIMIT_RSS", libc::RLIMIT_RSS as i64),
    ("RLIMIT_RTPRIO", libc::RLIMIT_RTPRIO as i64),
    ("RLIMIT_RTTIME", libc::RLIMIT_RTTIME as i64),
    ("RLIMIT_SIGPENDING", libc::RLIMIT_SIGPENDING as i64),
    ("RLIMIT_STACK", libc::RLIMIT_STACK as i64),
    ("RUSAGE_CHILDREN", libc::RUSAGE_CHILDREN as i64),
    ("RUSAGE_SELF", libc::RUSAGE_SELF as i64),
    ("RUSAGE_THREAD", libc::RUSAGE_THREAD as i64),
];

static METHODS: &[MethodDef] = &[
    MethodDef::method("getrusage", NativeFn::OneArg(getrusage))
        .with_doc("getrusage($module, who, /)\n--\n\n"),
    MethodDef::method("getrlimit", NativeFn::OneArg(getrlimit))
        .with_doc("getrlimit($module, resource, /)\n--\n\n"),
    MethodDef::method("setrlimit", NativeFn::Keywords(setrlimit))
        .with_doc("setrlimit($module, resource, limits, /)\n--\n\n"),
    MethodDef::method("getpagesize", NativeFn::NoArgs(getpagesize))
        .with_doc("getpagesize($module, /)\n--\n\n"),
    #[cfg(target_os = "linux")]
    MethodDef::method("prlimit", NativeFn::Keywords(prlimit))
        .with_doc("prlimit($module, pid, resource, limits=None, /)\n--\n\n"),
];

static SETRLIMIT_SIGNATURE: Signature = Signature {
    name: "setrlimit",
    qualified: "resource.setrlimit",
    params: &["resource", "limits"],
    positional_only: 2,
    positional: 2,
    required: 2,
};
#[cfg(target_os = "linux")]
static PRLIMIT_SIGNATURE: Signature = Signature {
    name: "prlimit",
    qualified: "resource.prlimit",
    params: &["pid", "resource", "limits"],
    positional_only: 3,
    positional: 3,
    required: 2,
};

/// Creates `resource`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "resource")?;
    let error = vm.rt.ty(BuiltinType::OSError).value(&vm.rt);
    crate::module::add(vm, module, "error", error)?;
    for &(name, number) in CONSTANTS {
        let value = int::from_i64(&mut vm.rt, number)?;
        crate::module::add(vm, module, name, value)?;
    }
    // The platform headers define both saved limits as `RLIM_INFINITY`; all three are
    // reported unsigned (CPython 3.15's `rlim2py`).
    for name in ["RLIM_INFINITY", "RLIM_SAVED_CUR", "RLIM_SAVED_MAX"] {
        let value = limit_value(&mut vm.rt, libc::RLIM_INFINITY)?;
        crate::module::add(vm, module, name, value)?;
    }
    let ty = if let Some(ty) = vm.registered_type(&STRUCT_RUSAGE) {
        ty
    } else {
        let ty = structseq::new_type(
            &mut vm.rt,
            &StructSeqSpec {
                name: "struct_rusage",
                module: "resource",
                doc: Some(
                    "struct_rusage: Result from getrusage.\n\nThis object may be accessed either as a tuple of\n    (utime,stime,maxrss,ixrss,idrss,isrss,minflt,majflt,\n    nswap,inblock,oublock,msgsnd,msgrcv,nsignals,nvcsw,nivcsw)\nor via the attributes ru_utime, ru_stime, ru_maxrss, and so on.",
                ),
                fields: FIELDS,
                n_in_sequence: FIELDS.len(),
                constructible: true,
            },
        )?;
        vm.register_type(&STRUCT_RUSAGE, ty);
        ty
    };
    let value = ty.value(&vm.rt);
    crate::module::add(vm, module, "struct_rusage", value)?;
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(module)
}

/// A valid resource number.
fn resource(rt: &mut Rt, value: Value) -> PyResult<Resource> {
    let resource = clinic::c_int(rt, value, 0)?;
    if !(0..RLIM_NLIMITS).contains(&resource) {
        return Err(rt.raise(Exc::ValueError, "invalid resource specified"));
    }
    Ok(resource as Resource)
}

/// `OSError` from the current `errno`.
fn os_error(rt: &mut Rt) -> objects::Raised {
    let errno = std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO);
    crate::stdlib::posix::fd::raise_errno(rt, errno, Value::NONE)
}

/// `rlim2py`: limits are reported as unsigned integers (glibc's infinity is `2**64 - 1`).
fn limit_value(rt: &mut Rt, limit: libc::rlim_t) -> PyResult<Value> {
    int::from_i128(rt, i128::from(limit))
}

/// `py2rlim`: any non-negative int up to the width of `rlim_t`; a negative one whose
/// two's complement is `RLIM_INFINITY` (glibc's `-1`) is accepted with a
/// `DeprecationWarning`.
fn limit_arg(rt: &mut Rt, value: Value) -> PyResult<libc::rlim_t> {
    let value = number::index(rt, value)?;
    if int::is_negative(value) {
        let infinity = int::to_i64(value)
            .is_some_and(|number| number as libc::rlim_t == libc::RLIM_INFINITY);
        if infinity {
            rt.warn(
                Exc::DeprecationWarning,
                "Use RLIM_INFINITY instead of negative limit value.",
                1,
            )?;
            return Ok(libc::RLIM_INFINITY);
        }
        return Err(rt.raise(Exc::ValueError, "Cannot convert negative int"));
    }
    libc::rlim_t::try_from(int::to_big(value))
        .ok()
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C rlim_t",
            )
        })
}

/// The `(soft, hard)` pair of a `limits` argument (`PySequence_Tuple`, two items).
fn limits_arg(rt: &mut Rt, limits: Value) -> PyResult<libc::rlimit> {
    let items = objects::typeops::sequence_tuple(rt, limits)?;
    let items = objects::Gc::<objects::tuple::Tuple>::downcast(items)
        .ok_or_else(|| super::posixsubprocess::internal(rt, "limits tuple"))?;
    if objects::tuple::len(items) != 2 {
        return Err(rt.raise(Exc::ValueError, "expected a tuple of 2 integers"));
    }
    let soft = limit_arg(rt, objects::tuple::item(items, 0))?;
    let hard = limit_arg(rt, objects::tuple::item(items, 1))?;
    Ok(libc::rlimit {
        rlim_cur: soft,
        rlim_max: hard,
    })
}

fn rlimit_tuple(rt: &mut Rt, limit: &libc::rlimit) -> PyResult<Value> {
    let soft = limit_value(rt, limit.rlim_cur)?;
    let hard = limit_value(rt, limit.rlim_max)?;
    objects::tuple::from_slice(rt, &[soft, hard])
}

fn getrusage(rt: &mut Rt, _: Value, who: Value) -> PyResult<Value> {
    let who = clinic::c_int(rt, who, 0)?;
    // SAFETY: an all-zero rusage is valid output storage.
    let mut usage: libc::rusage = unsafe { core::mem::zeroed() };
    // SAFETY: `usage` is writable.
    if unsafe { libc::getrusage(who, &raw mut usage) } == -1 {
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
            return Err(rt.raise(Exc::ValueError, "invalid who parameter"));
        }
        return Err(os_error(rt));
    }
    rusage_value(rt, &usage)
}

/// `resource.struct_rusage` for `usage` (also the third item of `os.wait3`/`os.wait4`).
///
/// The caller has imported `resource`, which registers the type.
pub(crate) fn rusage_value(rt: &mut Rt, usage: &libc::rusage) -> PyResult<Value> {
    let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 * 0.000_001;
    let mut values = [Value::NONE; 16];
    values[0] = Value::from_f64(seconds(usage.ru_utime));
    values[1] = Value::from_f64(seconds(usage.ru_stime));
    let counters = [
        usage.ru_maxrss,
        usage.ru_ixrss,
        usage.ru_idrss,
        usage.ru_isrss,
        usage.ru_minflt,
        usage.ru_majflt,
        usage.ru_nswap,
        usage.ru_inblock,
        usage.ru_oublock,
        usage.ru_msgsnd,
        usage.ru_msgrcv,
        usage.ru_nsignals,
        usage.ru_nvcsw,
        usage.ru_nivcsw,
    ];
    for (slot, counter) in values[2..].iter_mut().zip(counters) {
        *slot = int::from_i64(rt, counter)?;
    }
    // SAFETY: native module calls receive their VmThread's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm
        .registered_type(&STRUCT_RUSAGE)
        .ok_or_else(|| super::posixsubprocess::internal(&mut vm.rt, "struct_rusage"))?;
    structseq::new(&mut vm.rt, ty, &values)
}

fn getrlimit(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let resource = resource(rt, value)?;
    // SAFETY: an all-zero rlimit is valid output storage.
    let mut limit: libc::rlimit = unsafe { core::mem::zeroed() };
    // SAFETY: `limit` is writable.
    if unsafe { libc::getrlimit(resource, &raw mut limit) } == -1 {
        return Err(os_error(rt));
    }
    rlimit_tuple(rt, &limit)
}

/// Raises the `sys.audit` event `event` with `args`.
fn audit(rt: &mut Rt, event: &str, args: &[Value]) -> PyResult<()> {
    // SAFETY: native module calls receive their VmThread's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    crate::sys::audit(vm, event, args)
}

fn setrlimit(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [resource_value, limits] = clinic::bind(rt, &SETRLIMIT_SIGNATURE, args, names)?;
    let resource = resource(rt, resource_value)?;
    let number = int::from_i64(rt, i64::from(resource))?;
    audit(rt, "resource.setrlimit", &[number, limits])?;
    let limit = limits_arg(rt, limits)?;
    // SAFETY: `limit` is a valid rlimit.
    if unsafe { libc::setrlimit(resource, &raw const limit) } == -1 {
        return Err(set_error(rt, "not allowed to raise maximum limit"));
    }
    Ok(Value::NONE)
}

/// The error of a failed limit change: `EINVAL` and `EPERM` are `ValueError`s.
fn set_error(rt: &mut Rt, permission: &str) -> objects::Raised {
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::EINVAL) => rt.raise(Exc::ValueError, "current limit exceeds maximum limit"),
        Some(libc::EPERM) => rt.raise(Exc::ValueError, permission.to_owned()),
        _ => os_error(rt),
    }
}

fn getpagesize(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: sysconf only reads a configuration value.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    int::from_i64(rt, size)
}

/// `prlimit(pid, resource, [limits])`: reads and optionally sets another process's limit,
/// returning the previous one.
#[cfg(target_os = "linux")]
fn prlimit(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [pid, resource_value, limits] = clinic::bind(rt, &PRLIMIT_SIGNATURE, args, names)?;
    let pid = clinic::c_int(rt, pid, 0)?;
    let resource = resource(rt, resource_value)?;
    let limits = if limits.is_missing() {
        Value::NONE
    } else {
        limits
    };
    let pid_value = int::from_i64(rt, i64::from(pid))?;
    let resource_value = int::from_i64(rt, i64::from(resource))?;
    audit(rt, "resource.prlimit", &[pid_value, resource_value, limits])?;
    let new = if limits.is_none() {
        None
    } else {
        Some(limits_arg(rt, limits)?)
    };
    // SAFETY: an all-zero rlimit is valid output storage.
    let mut old: libc::rlimit = unsafe { core::mem::zeroed() };
    let new_pointer = new
        .as_ref()
        .map_or(core::ptr::null(), |limit| core::ptr::from_ref(limit));
    // SAFETY: `new_pointer` is null or a valid rlimit; `old` is writable.
    if unsafe { libc::prlimit(pid, resource, new_pointer, &raw mut old) } == -1 {
        return Err(match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EINVAL) => rt.raise(Exc::ValueError, "current limit exceeds maximum limit"),
            _ => os_error(rt),
        });
    }
    rlimit_tuple(rt, &old)
}
