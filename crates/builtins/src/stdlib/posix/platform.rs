//! CPython 3.14 POSIX integer constants and configure-supported platform facilities.
//!
//! Native values come from libc. The few missing bindings below follow the platform
//! headers; spawn action identifiers are CPython enum values, not libc flags.

/// Native integer constants exported by the target POSIX module.
pub(super) static CONSTANTS: &[(&str, i64)] = &[
    #[cfg(target_os = "linux")]
    ("AT_NO_AUTOMOUNT", libc::AT_NO_AUTOMOUNT as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("CLD_CONTINUED", libc::CLD_CONTINUED as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("CLD_DUMPED", libc::CLD_DUMPED as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("CLD_EXITED", libc::CLD_EXITED as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("CLD_KILLED", libc::CLD_KILLED as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("CLD_STOPPED", libc::CLD_STOPPED as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("CLD_TRAPPED", libc::CLD_TRAPPED as i64),
    #[cfg(target_os = "linux")]
    ("CLONE_FILES", libc::CLONE_FILES as i64),
    #[cfg(target_os = "linux")]
    ("CLONE_FS", libc::CLONE_FS as i64),
    #[cfg(target_os = "linux")]
    ("CLONE_NEWCGROUP", libc::CLONE_NEWCGROUP as i64),
    #[cfg(target_os = "linux")]
    ("CLONE_NEWIPC", libc::CLONE_NEWIPC as i64),
    #[cfg(target_os = "linux")]
    ("CLONE_NEWNET", libc::CLONE_NEWNET as i64),
    #[cfg(target_os = "linux")]
    ("CLONE_NEWNS", libc::CLONE_NEWNS as i64),
    #[cfg(target_os = "linux")]
    ("CLONE_NEWPID", libc::CLONE_NEWPID as i64),
    #[cfg(target_os = "linux")]
    ("CLONE_NEWTIME", libc::CLONE_NEWTIME as i64),
    #[cfg(target_os = "linux")]
    ("CLONE_NEWUSER", libc::CLONE_NEWUSER as i64),
    #[cfg(target_os = "linux")]
    ("CLONE_NEWUTS", libc::CLONE_NEWUTS as i64),
    #[cfg(target_os = "linux")]
    ("CLONE_SIGHAND", libc::CLONE_SIGHAND as i64),
    #[cfg(target_os = "linux")]
    ("CLONE_SYSVSEM", libc::CLONE_SYSVSEM as i64),
    #[cfg(target_os = "linux")]
    ("CLONE_THREAD", libc::CLONE_THREAD as i64),
    #[cfg(target_os = "linux")]
    ("CLONE_VM", libc::CLONE_VM as i64),
    #[cfg(target_os = "linux")]
    ("EFD_CLOEXEC", libc::EFD_CLOEXEC as i64),
    #[cfg(target_os = "linux")]
    ("EFD_NONBLOCK", libc::EFD_NONBLOCK as i64),
    #[cfg(target_os = "linux")]
    ("EFD_SEMAPHORE", libc::EFD_SEMAPHORE as i64),
    ("EX_CANTCREAT", 73),
    ("EX_CONFIG", 78),
    ("EX_DATAERR", 65),
    ("EX_IOERR", 74),
    ("EX_NOHOST", 68),
    ("EX_NOINPUT", 66),
    ("EX_NOPERM", 77),
    ("EX_NOUSER", 67),
    ("EX_OK", 0),
    ("EX_OSERR", 71),
    ("EX_OSFILE", 72),
    ("EX_PROTOCOL", 76),
    ("EX_SOFTWARE", 70),
    ("EX_TEMPFAIL", 75),
    ("EX_UNAVAILABLE", 69),
    ("EX_USAGE", 64),
    // glibc's `NODEV`, `(dev_t) -1`, which CPython exports as -1.
    #[cfg(target_os = "linux")]
    ("NODEV", -1),
    ("F_LOCK", libc::F_LOCK as i64),
    ("F_OK", libc::F_OK as i64),
    ("F_TEST", libc::F_TEST as i64),
    ("F_TLOCK", libc::F_TLOCK as i64),
    ("F_ULOCK", libc::F_ULOCK as i64),
    #[cfg(target_os = "linux")]
    ("GRND_NONBLOCK", libc::GRND_NONBLOCK as i64),
    #[cfg(target_os = "linux")]
    ("GRND_RANDOM", libc::GRND_RANDOM as i64),
    #[cfg(target_os = "linux")]
    ("MFD_ALLOW_SEALING", libc::MFD_ALLOW_SEALING as i64),
    #[cfg(target_os = "linux")]
    ("MFD_CLOEXEC", libc::MFD_CLOEXEC as i64),
    #[cfg(target_os = "linux")]
    ("MFD_HUGETLB", libc::MFD_HUGETLB as i64),
    #[cfg(target_os = "linux")]
    ("MFD_HUGE_16GB", libc::MFD_HUGE_16GB as i64),
    #[cfg(target_os = "linux")]
    ("MFD_HUGE_16MB", libc::MFD_HUGE_16MB as i64),
    #[cfg(target_os = "linux")]
    ("MFD_HUGE_1GB", libc::MFD_HUGE_1GB as i64),
    #[cfg(target_os = "linux")]
    ("MFD_HUGE_1MB", libc::MFD_HUGE_1MB as i64),
    #[cfg(target_os = "linux")]
    ("MFD_HUGE_256MB", libc::MFD_HUGE_256MB as i64),
    #[cfg(target_os = "linux")]
    ("MFD_HUGE_2GB", libc::MFD_HUGE_2GB as i64),
    #[cfg(target_os = "linux")]
    ("MFD_HUGE_2MB", libc::MFD_HUGE_2MB as i64),
    #[cfg(target_os = "linux")]
    ("MFD_HUGE_32MB", libc::MFD_HUGE_32MB as i64),
    #[cfg(target_os = "linux")]
    ("MFD_HUGE_512KB", libc::MFD_HUGE_512KB as i64),
    #[cfg(target_os = "linux")]
    ("MFD_HUGE_512MB", libc::MFD_HUGE_512MB as i64),
    #[cfg(target_os = "linux")]
    ("MFD_HUGE_64KB", libc::MFD_HUGE_64KB as i64),
    #[cfg(target_os = "linux")]
    ("MFD_HUGE_8MB", libc::MFD_HUGE_8MB as i64),
    #[cfg(target_os = "linux")]
    ("MFD_HUGE_MASK", libc::MFD_HUGE_MASK as i64),
    #[cfg(target_os = "linux")]
    ("MFD_HUGE_SHIFT", libc::MFD_HUGE_SHIFT as i64),
    // NGROUPS_MAX is not bound by libc: Darwin sys/syslimits.h; Linux limits.h.
    #[cfg(target_os = "macos")]
    ("NGROUPS_MAX", 16),
    #[cfg(target_os = "linux")]
    ("NGROUPS_MAX", 65536),
    // Darwin sys/types.h: `NODEV` is `(dev_t)-1`, a signed 32-bit `dev_t`.
    #[cfg(target_os = "macos")]
    ("NODEV", -1),
    ("O_ACCMODE", libc::O_ACCMODE as i64),
    ("O_APPEND", libc::O_APPEND as i64),
    ("O_ASYNC", libc::O_ASYNC as i64),
    ("O_CLOEXEC", libc::O_CLOEXEC as i64),
    ("O_CREAT", libc::O_CREAT as i64),
    #[cfg(target_os = "linux")]
    ("O_DIRECT", libc::O_DIRECT as i64),
    ("O_DIRECTORY", libc::O_DIRECTORY as i64),
    ("O_DSYNC", libc::O_DSYNC as i64),
    #[cfg(target_os = "macos")]
    ("O_EVTONLY", libc::O_EVTONLY as i64),
    ("O_EXCL", libc::O_EXCL as i64),
    #[cfg(target_os = "macos")]
    ("O_EXEC", libc::O_EXEC as i64),
    #[cfg(target_os = "macos")]
    ("O_EXLOCK", libc::O_EXLOCK as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("O_FSYNC", libc::O_FSYNC as i64),
    #[cfg(target_os = "linux")]
    ("O_LARGEFILE", libc::O_LARGEFILE as i64),
    ("O_NDELAY", libc::O_NDELAY as i64),
    #[cfg(target_os = "linux")]
    ("O_NOATIME", libc::O_NOATIME as i64),
    ("O_NOCTTY", libc::O_NOCTTY as i64),
    ("O_NOFOLLOW", libc::O_NOFOLLOW as i64),
    #[cfg(target_os = "macos")]
    ("O_NOFOLLOW_ANY", libc::O_NOFOLLOW_ANY as i64),
    ("O_NONBLOCK", libc::O_NONBLOCK as i64),
    #[cfg(target_os = "linux")]
    ("O_PATH", libc::O_PATH as i64),
    ("O_RDONLY", libc::O_RDONLY as i64),
    ("O_RDWR", libc::O_RDWR as i64),
    #[cfg(target_os = "linux")]
    ("O_RSYNC", libc::O_RSYNC as i64),
    #[cfg(target_os = "macos")]
    ("O_SEARCH", libc::O_SEARCH as i64),
    #[cfg(target_os = "macos")]
    ("O_SHLOCK", libc::O_SHLOCK as i64),
    #[cfg(target_os = "macos")]
    ("O_SYMLINK", libc::O_SYMLINK as i64),
    ("O_SYNC", libc::O_SYNC as i64),
    #[cfg(target_os = "linux")]
    ("O_TMPFILE", libc::O_TMPFILE as i64),
    ("O_TRUNC", libc::O_TRUNC as i64),
    ("O_WRONLY", libc::O_WRONLY as i64),
    #[cfg(target_os = "linux")]
    ("PIDFD_NONBLOCK", libc::O_NONBLOCK as i64),
    #[cfg(target_os = "linux")]
    ("POSIX_FADV_DONTNEED", libc::POSIX_FADV_DONTNEED as i64),
    #[cfg(target_os = "linux")]
    ("POSIX_FADV_NOREUSE", libc::POSIX_FADV_NOREUSE as i64),
    #[cfg(target_os = "linux")]
    ("POSIX_FADV_NORMAL", libc::POSIX_FADV_NORMAL as i64),
    #[cfg(target_os = "linux")]
    ("POSIX_FADV_RANDOM", libc::POSIX_FADV_RANDOM as i64),
    #[cfg(target_os = "linux")]
    ("POSIX_FADV_SEQUENTIAL", libc::POSIX_FADV_SEQUENTIAL as i64),
    #[cfg(target_os = "linux")]
    ("POSIX_FADV_WILLNEED", libc::POSIX_FADV_WILLNEED as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("POSIX_SPAWN_CLOSE", 1),
    #[cfg(target_os = "linux")]
    ("POSIX_SPAWN_CLOSEFROM", 3),
    #[cfg(not(target_os = "emscripten"))]
    ("POSIX_SPAWN_DUP2", 2),
    #[cfg(not(target_os = "emscripten"))]
    ("POSIX_SPAWN_OPEN", 0),
    #[cfg(target_os = "macos")]
    ("PRIO_DARWIN_BG", libc::PRIO_DARWIN_BG as i64),
    #[cfg(target_os = "macos")]
    ("PRIO_DARWIN_NONUI", libc::PRIO_DARWIN_NONUI as i64),
    #[cfg(target_os = "macos")]
    ("PRIO_DARWIN_PROCESS", libc::PRIO_DARWIN_PROCESS as i64),
    #[cfg(target_os = "macos")]
    ("PRIO_DARWIN_THREAD", libc::PRIO_DARWIN_THREAD as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("PRIO_PGRP", libc::PRIO_PGRP as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("PRIO_PROCESS", libc::PRIO_PROCESS as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("PRIO_USER", libc::PRIO_USER as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("P_ALL", libc::P_ALL as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("P_PGID", libc::P_PGID as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("P_PID", libc::P_PID as i64),
    #[cfg(target_os = "linux")]
    ("P_PIDFD", libc::P_PIDFD as i64),
    #[cfg(target_os = "linux")]
    ("RTLD_DEEPBIND", libc::RTLD_DEEPBIND as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("RTLD_GLOBAL", libc::RTLD_GLOBAL as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("RTLD_LAZY", libc::RTLD_LAZY as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("RTLD_LOCAL", libc::RTLD_LOCAL as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("RTLD_NODELETE", libc::RTLD_NODELETE as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("RTLD_NOLOAD", libc::RTLD_NOLOAD as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("RTLD_NOW", libc::RTLD_NOW as i64),
    #[cfg(target_os = "linux")]
    ("RWF_APPEND", libc::RWF_APPEND as i64),
    #[cfg(target_os = "linux")]
    ("RWF_DSYNC", libc::RWF_DSYNC as i64),
    #[cfg(target_os = "linux")]
    ("RWF_HIPRI", libc::RWF_HIPRI as i64),
    #[cfg(target_os = "linux")]
    ("RWF_NOWAIT", libc::RWF_NOWAIT as i64),
    #[cfg(target_os = "linux")]
    ("RWF_SYNC", libc::RWF_SYNC as i64),
    ("R_OK", libc::R_OK as i64),
    #[cfg(target_os = "linux")]
    ("SCHED_BATCH", libc::SCHED_BATCH as i64),
    #[cfg(target_os = "linux")]
    ("SCHED_DEADLINE", libc::SCHED_DEADLINE as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("SCHED_FIFO", libc::SCHED_FIFO as i64),
    #[cfg(target_os = "linux")]
    ("SCHED_IDLE", libc::SCHED_IDLE as i64),
    #[cfg(target_os = "linux")]
    ("SCHED_NORMAL", libc::SCHED_NORMAL as i64),
    ("SCHED_OTHER", libc::SCHED_OTHER as i64),
    #[cfg(target_os = "linux")]
    ("SCHED_RESET_ON_FORK", libc::SCHED_RESET_ON_FORK as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("SCHED_RR", libc::SCHED_RR as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("SEEK_DATA", libc::SEEK_DATA as i64),
    #[cfg(not(target_os = "emscripten"))]
    ("SEEK_HOLE", libc::SEEK_HOLE as i64),
    #[cfg(target_os = "linux")]
    ("SPLICE_F_MORE", libc::SPLICE_F_MORE as i64),
    #[cfg(target_os = "linux")]
    ("SPLICE_F_MOVE", libc::SPLICE_F_MOVE as i64),
    #[cfg(target_os = "linux")]
    ("SPLICE_F_NONBLOCK", libc::SPLICE_F_NONBLOCK as i64),
    #[cfg(target_os = "linux")]
    ("ST_APPEND", libc::ST_APPEND as i64),
    #[cfg(target_os = "linux")]
    ("ST_MANDLOCK", libc::ST_MANDLOCK as i64),
    #[cfg(target_os = "linux")]
    ("ST_NOATIME", libc::ST_NOATIME as i64),
    #[cfg(target_os = "linux")]
    ("ST_NODEV", libc::ST_NODEV as i64),
    #[cfg(target_os = "linux")]
    ("ST_NODIRATIME", libc::ST_NODIRATIME as i64),
    #[cfg(target_os = "linux")]
    ("ST_NOEXEC", libc::ST_NOEXEC as i64),
    ("ST_NOSUID", libc::ST_NOSUID as i64),
    ("ST_RDONLY", libc::ST_RDONLY as i64),
    #[cfg(target_os = "linux")]
    ("ST_RELATIME", libc::ST_RELATIME as i64),
    #[cfg(target_os = "linux")]
    ("ST_SYNCHRONOUS", libc::ST_SYNCHRONOUS as i64),
    #[cfg(target_os = "linux")]
    ("ST_WRITE", libc::ST_WRITE as i64),
    #[cfg(target_os = "linux")]
    ("TFD_CLOEXEC", libc::TFD_CLOEXEC as i64),
    #[cfg(target_os = "linux")]
    ("TFD_NONBLOCK", libc::TFD_NONBLOCK as i64),
    #[cfg(target_os = "linux")]
    ("TFD_TIMER_ABSTIME", libc::TFD_TIMER_ABSTIME as i64),
    #[cfg(target_os = "linux")]
    (
        "TFD_TIMER_CANCEL_ON_SET",
        libc::TFD_TIMER_CANCEL_ON_SET as i64,
    ),
    ("TMP_MAX", libc::TMP_MAX as i64),
    ("WCONTINUED", libc::WCONTINUED as i64),
    ("WEXITED", libc::WEXITED as i64),
    ("WNOHANG", libc::WNOHANG as i64),
    ("WNOWAIT", libc::WNOWAIT as i64),
    ("WSTOPPED", libc::WSTOPPED as i64),
    ("WUNTRACED", libc::WUNTRACED as i64),
    ("W_OK", libc::W_OK as i64),
    #[cfg(target_os = "linux")]
    ("XATTR_CREATE", libc::XATTR_CREATE as i64),
    #[cfg(target_os = "linux")]
    ("XATTR_REPLACE", libc::XATTR_REPLACE as i64),
    #[cfg(target_os = "linux")]
    // Linux limits.h defines this maximum; libc has no binding.
    ("XATTR_SIZE_MAX", 65536),
    ("X_OK", libc::X_OK as i64),
    #[cfg(target_os = "macos")]
    ("_COPYFILE_ACL", libc::COPYFILE_ACL as i64),
    #[cfg(target_os = "macos")]
    ("_COPYFILE_DATA", libc::COPYFILE_DATA as i64),
    #[cfg(target_os = "macos")]
    ("_COPYFILE_STAT", libc::COPYFILE_STAT as i64),
    #[cfg(target_os = "macos")]
    ("_COPYFILE_XATTR", libc::COPYFILE_XATTR as i64),
];

/// CPython configure-supported facility labels, in CPython declaration order.
pub(super) static HAVE_FUNCTIONS: &[&str] = &[
    #[cfg(target_os = "linux")]
    "HAVE_EVENTFD",
    #[cfg(target_os = "linux")]
    "HAVE_TIMERFD_CREATE",
    "HAVE_FACCESSAT",
    "HAVE_FCHDIR",
    "HAVE_FCHMOD",
    "HAVE_FCHMODAT",
    #[cfg(not(target_os = "emscripten"))]
    "HAVE_FCHOWN",
    #[cfg(not(target_os = "emscripten"))]
    "HAVE_FCHOWNAT",
    #[cfg(target_os = "linux")]
    "HAVE_FEXECVE",
    "HAVE_FDOPENDIR",
    #[cfg(not(target_os = "emscripten"))]
    "HAVE_FPATHCONF",
    "HAVE_FSTATAT",
    #[cfg(not(target_os = "emscripten"))]
    "HAVE_FSTATVFS",
    "HAVE_FTRUNCATE",
    "HAVE_FUTIMENS",
    "HAVE_FUTIMES",
    #[cfg(target_os = "linux")]
    "HAVE_FUTIMESAT",
    "HAVE_LINKAT",
    #[cfg(target_os = "macos")]
    "HAVE_LCHFLAGS",
    #[cfg(target_os = "macos")]
    "HAVE_LCHMOD",
    #[cfg(not(target_os = "emscripten"))]
    "HAVE_LCHOWN",
    "HAVE_LSTAT",
    "HAVE_LUTIMES",
    #[cfg(target_os = "linux")]
    "HAVE_MEMFD_CREATE",
    "HAVE_MKDIRAT",
    #[cfg(not(target_os = "emscripten"))]
    "HAVE_MKFIFOAT",
    #[cfg(not(target_os = "emscripten"))]
    "HAVE_MKNODAT",
    "HAVE_OPENAT",
    "HAVE_READLINKAT",
    "HAVE_RENAMEAT",
    "HAVE_SYMLINKAT",
    "HAVE_UNLINKAT",
    "HAVE_UTIMENSAT",
    #[cfg(target_os = "linux")]
    "HAVE_PTSNAME_R",
];

/// CPython sysconf name table, limited to macros provided by the target headers.
pub(super) static SYSCONF_NAMES: &[(&str, i32)] = &[
    ("SC_2_CHAR_TERM", libc::_SC_2_CHAR_TERM),
    ("SC_2_C_BIND", libc::_SC_2_C_BIND),
    ("SC_2_C_DEV", libc::_SC_2_C_DEV),
    #[cfg(target_os = "linux")]
    ("SC_2_C_VERSION", libc::_SC_2_C_VERSION),
    ("SC_2_FORT_DEV", libc::_SC_2_FORT_DEV),
    ("SC_2_FORT_RUN", libc::_SC_2_FORT_RUN),
    ("SC_2_LOCALEDEF", libc::_SC_2_LOCALEDEF),
    ("SC_2_SW_DEV", libc::_SC_2_SW_DEV),
    ("SC_2_UPE", libc::_SC_2_UPE),
    ("SC_2_VERSION", libc::_SC_2_VERSION),
    ("SC_AIO_LISTIO_MAX", libc::_SC_AIO_LISTIO_MAX),
    ("SC_AIO_MAX", libc::_SC_AIO_MAX),
    ("SC_AIO_PRIO_DELTA_MAX", libc::_SC_AIO_PRIO_DELTA_MAX),
    ("SC_ARG_MAX", libc::_SC_ARG_MAX),
    ("SC_ASYNCHRONOUS_IO", libc::_SC_ASYNCHRONOUS_IO),
    ("SC_ATEXIT_MAX", libc::_SC_ATEXIT_MAX),
    #[cfg(target_os = "linux")]
    ("SC_AVPHYS_PAGES", libc::_SC_AVPHYS_PAGES),
    ("SC_BC_BASE_MAX", libc::_SC_BC_BASE_MAX),
    ("SC_BC_DIM_MAX", libc::_SC_BC_DIM_MAX),
    ("SC_BC_SCALE_MAX", libc::_SC_BC_SCALE_MAX),
    ("SC_BC_STRING_MAX", libc::_SC_BC_STRING_MAX),
    #[cfg(target_os = "linux")]
    ("SC_CHARCLASS_NAME_MAX", libc::_SC_CHARCLASS_NAME_MAX),
    #[cfg(target_os = "linux")]
    ("SC_CHAR_BIT", libc::_SC_CHAR_BIT),
    #[cfg(target_os = "linux")]
    ("SC_CHAR_MAX", libc::_SC_CHAR_MAX),
    #[cfg(target_os = "linux")]
    ("SC_CHAR_MIN", libc::_SC_CHAR_MIN),
    ("SC_CHILD_MAX", libc::_SC_CHILD_MAX),
    ("SC_CLK_TCK", libc::_SC_CLK_TCK),
    ("SC_COLL_WEIGHTS_MAX", libc::_SC_COLL_WEIGHTS_MAX),
    ("SC_DELAYTIMER_MAX", libc::_SC_DELAYTIMER_MAX),
    #[cfg(target_os = "linux")]
    ("SC_EQUIV_CLASS_MAX", libc::_SC_EQUIV_CLASS_MAX),
    ("SC_EXPR_NEST_MAX", libc::_SC_EXPR_NEST_MAX),
    ("SC_FSYNC", libc::_SC_FSYNC),
    ("SC_GETGR_R_SIZE_MAX", libc::_SC_GETGR_R_SIZE_MAX),
    ("SC_GETPW_R_SIZE_MAX", libc::_SC_GETPW_R_SIZE_MAX),
    #[cfg(target_os = "linux")]
    ("SC_INT_MAX", libc::_SC_INT_MAX),
    #[cfg(target_os = "linux")]
    ("SC_INT_MIN", libc::_SC_INT_MIN),
    ("SC_IOV_MAX", libc::_SC_IOV_MAX),
    ("SC_JOB_CONTROL", libc::_SC_JOB_CONTROL),
    ("SC_LINE_MAX", libc::_SC_LINE_MAX),
    ("SC_LOGIN_NAME_MAX", libc::_SC_LOGIN_NAME_MAX),
    #[cfg(target_os = "linux")]
    ("SC_LONG_BIT", libc::_SC_LONG_BIT),
    ("SC_MAPPED_FILES", libc::_SC_MAPPED_FILES),
    #[cfg(target_os = "linux")]
    ("SC_MB_LEN_MAX", libc::_SC_MB_LEN_MAX),
    ("SC_MEMLOCK", libc::_SC_MEMLOCK),
    ("SC_MEMLOCK_RANGE", libc::_SC_MEMLOCK_RANGE),
    ("SC_MEMORY_PROTECTION", libc::_SC_MEMORY_PROTECTION),
    ("SC_MESSAGE_PASSING", libc::_SC_MESSAGE_PASSING),
    #[cfg(target_os = "linux")]
    // glibc bits/confname.h: _SC_MINSIGSTKSZ follows value 248; no libc binding.
    ("SC_MINSIGSTKSZ", 249),
    ("SC_MQ_OPEN_MAX", libc::_SC_MQ_OPEN_MAX),
    ("SC_MQ_PRIO_MAX", libc::_SC_MQ_PRIO_MAX),
    ("SC_NGROUPS_MAX", libc::_SC_NGROUPS_MAX),
    #[cfg(target_os = "linux")]
    ("SC_NL_ARGMAX", libc::_SC_NL_ARGMAX),
    #[cfg(target_os = "linux")]
    ("SC_NL_LANGMAX", libc::_SC_NL_LANGMAX),
    #[cfg(target_os = "linux")]
    ("SC_NL_MSGMAX", libc::_SC_NL_MSGMAX),
    #[cfg(target_os = "linux")]
    ("SC_NL_NMAX", libc::_SC_NL_NMAX),
    #[cfg(target_os = "linux")]
    ("SC_NL_SETMAX", libc::_SC_NL_SETMAX),
    #[cfg(target_os = "linux")]
    ("SC_NL_TEXTMAX", libc::_SC_NL_TEXTMAX),
    ("SC_NPROCESSORS_CONF", libc::_SC_NPROCESSORS_CONF),
    ("SC_NPROCESSORS_ONLN", libc::_SC_NPROCESSORS_ONLN),
    #[cfg(target_os = "linux")]
    ("SC_NZERO", libc::_SC_NZERO),
    ("SC_OPEN_MAX", libc::_SC_OPEN_MAX),
    ("SC_PAGESIZE", libc::_SC_PAGESIZE),
    ("SC_PAGE_SIZE", libc::_SC_PAGE_SIZE),
    ("SC_PASS_MAX", libc::_SC_PASS_MAX),
    ("SC_PHYS_PAGES", libc::_SC_PHYS_PAGES),
    #[cfg(target_os = "linux")]
    ("SC_PII", libc::_SC_PII),
    #[cfg(target_os = "linux")]
    ("SC_PII_INTERNET", libc::_SC_PII_INTERNET),
    #[cfg(target_os = "linux")]
    ("SC_PII_INTERNET_DGRAM", libc::_SC_PII_INTERNET_DGRAM),
    #[cfg(target_os = "linux")]
    ("SC_PII_INTERNET_STREAM", libc::_SC_PII_INTERNET_STREAM),
    #[cfg(target_os = "linux")]
    ("SC_PII_OSI", libc::_SC_PII_OSI),
    #[cfg(target_os = "linux")]
    ("SC_PII_OSI_CLTS", libc::_SC_PII_OSI_CLTS),
    #[cfg(target_os = "linux")]
    ("SC_PII_OSI_COTS", libc::_SC_PII_OSI_COTS),
    #[cfg(target_os = "linux")]
    ("SC_PII_OSI_M", libc::_SC_PII_OSI_M),
    #[cfg(target_os = "linux")]
    ("SC_PII_SOCKET", libc::_SC_PII_SOCKET),
    #[cfg(target_os = "linux")]
    ("SC_PII_XTI", libc::_SC_PII_XTI),
    #[cfg(target_os = "linux")]
    ("SC_POLL", libc::_SC_POLL),
    ("SC_PRIORITIZED_IO", libc::_SC_PRIORITIZED_IO),
    ("SC_PRIORITY_SCHEDULING", libc::_SC_PRIORITY_SCHEDULING),
    ("SC_REALTIME_SIGNALS", libc::_SC_REALTIME_SIGNALS),
    ("SC_RE_DUP_MAX", libc::_SC_RE_DUP_MAX),
    ("SC_RTSIG_MAX", libc::_SC_RTSIG_MAX),
    ("SC_SAVED_IDS", libc::_SC_SAVED_IDS),
    #[cfg(target_os = "linux")]
    ("SC_SCHAR_MAX", libc::_SC_SCHAR_MAX),
    #[cfg(target_os = "linux")]
    ("SC_SCHAR_MIN", libc::_SC_SCHAR_MIN),
    #[cfg(target_os = "linux")]
    ("SC_SELECT", libc::_SC_SELECT),
    ("SC_SEMAPHORES", libc::_SC_SEMAPHORES),
    ("SC_SEM_NSEMS_MAX", libc::_SC_SEM_NSEMS_MAX),
    ("SC_SEM_VALUE_MAX", libc::_SC_SEM_VALUE_MAX),
    ("SC_SHARED_MEMORY_OBJECTS", libc::_SC_SHARED_MEMORY_OBJECTS),
    #[cfg(target_os = "linux")]
    ("SC_SHRT_MAX", libc::_SC_SHRT_MAX),
    #[cfg(target_os = "linux")]
    ("SC_SHRT_MIN", libc::_SC_SHRT_MIN),
    ("SC_SIGQUEUE_MAX", libc::_SC_SIGQUEUE_MAX),
    #[cfg(target_os = "linux")]
    ("SC_SSIZE_MAX", libc::_SC_SSIZE_MAX),
    ("SC_STREAM_MAX", libc::_SC_STREAM_MAX),
    ("SC_SYNCHRONIZED_IO", libc::_SC_SYNCHRONIZED_IO),
    ("SC_THREADS", libc::_SC_THREADS),
    ("SC_THREAD_ATTR_STACKADDR", libc::_SC_THREAD_ATTR_STACKADDR),
    ("SC_THREAD_ATTR_STACKSIZE", libc::_SC_THREAD_ATTR_STACKSIZE),
    (
        "SC_THREAD_DESTRUCTOR_ITERATIONS",
        libc::_SC_THREAD_DESTRUCTOR_ITERATIONS,
    ),
    ("SC_THREAD_KEYS_MAX", libc::_SC_THREAD_KEYS_MAX),
    (
        "SC_THREAD_PRIORITY_SCHEDULING",
        libc::_SC_THREAD_PRIORITY_SCHEDULING,
    ),
    ("SC_THREAD_PRIO_INHERIT", libc::_SC_THREAD_PRIO_INHERIT),
    ("SC_THREAD_PRIO_PROTECT", libc::_SC_THREAD_PRIO_PROTECT),
    ("SC_THREAD_PROCESS_SHARED", libc::_SC_THREAD_PROCESS_SHARED),
    ("SC_THREAD_SAFE_FUNCTIONS", libc::_SC_THREAD_SAFE_FUNCTIONS),
    ("SC_THREAD_STACK_MIN", libc::_SC_THREAD_STACK_MIN),
    ("SC_THREAD_THREADS_MAX", libc::_SC_THREAD_THREADS_MAX),
    ("SC_TIMERS", libc::_SC_TIMERS),
    ("SC_TIMER_MAX", libc::_SC_TIMER_MAX),
    ("SC_TTY_NAME_MAX", libc::_SC_TTY_NAME_MAX),
    ("SC_TZNAME_MAX", libc::_SC_TZNAME_MAX),
    #[cfg(target_os = "linux")]
    ("SC_T_IOV_MAX", libc::_SC_T_IOV_MAX),
    #[cfg(target_os = "linux")]
    ("SC_UCHAR_MAX", libc::_SC_UCHAR_MAX),
    #[cfg(target_os = "linux")]
    ("SC_UINT_MAX", libc::_SC_UINT_MAX),
    #[cfg(target_os = "linux")]
    ("SC_UIO_MAXIOV", libc::_SC_UIO_MAXIOV),
    #[cfg(target_os = "linux")]
    ("SC_ULONG_MAX", libc::_SC_ULONG_MAX),
    #[cfg(target_os = "linux")]
    ("SC_USHRT_MAX", libc::_SC_USHRT_MAX),
    ("SC_VERSION", libc::_SC_VERSION),
    #[cfg(target_os = "linux")]
    ("SC_WORD_BIT", libc::_SC_WORD_BIT),
    ("SC_XBS5_ILP32_OFF32", libc::_SC_XBS5_ILP32_OFF32),
    ("SC_XBS5_ILP32_OFFBIG", libc::_SC_XBS5_ILP32_OFFBIG),
    ("SC_XBS5_LP64_OFF64", libc::_SC_XBS5_LP64_OFF64),
    ("SC_XBS5_LPBIG_OFFBIG", libc::_SC_XBS5_LPBIG_OFFBIG),
    ("SC_XOPEN_CRYPT", libc::_SC_XOPEN_CRYPT),
    ("SC_XOPEN_ENH_I18N", libc::_SC_XOPEN_ENH_I18N),
    ("SC_XOPEN_LEGACY", libc::_SC_XOPEN_LEGACY),
    ("SC_XOPEN_REALTIME", libc::_SC_XOPEN_REALTIME),
    (
        "SC_XOPEN_REALTIME_THREADS",
        libc::_SC_XOPEN_REALTIME_THREADS,
    ),
    ("SC_XOPEN_SHM", libc::_SC_XOPEN_SHM),
    ("SC_XOPEN_UNIX", libc::_SC_XOPEN_UNIX),
    ("SC_XOPEN_VERSION", libc::_SC_XOPEN_VERSION),
    ("SC_XOPEN_XCU_VERSION", libc::_SC_XOPEN_XCU_VERSION),
    #[cfg(target_os = "linux")]
    ("SC_XOPEN_XPG2", libc::_SC_XOPEN_XPG2),
    #[cfg(target_os = "linux")]
    ("SC_XOPEN_XPG3", libc::_SC_XOPEN_XPG3),
    #[cfg(target_os = "linux")]
    ("SC_XOPEN_XPG4", libc::_SC_XOPEN_XPG4),
];
