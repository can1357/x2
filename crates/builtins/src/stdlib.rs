//! Native standard-library modules.
//!
//! Each submodule reimplements one of CPython's native (C) modules and exposes
//! `init(vm) -> PyResult<Value>`, which builds the module object. [`register`] enters every
//! initialiser in the interpreter's native-module table; a module is created the first time
//! Python code imports it, so none of them costs anything at start-up. Native library modules
//! (ports of the pinned library's Python modules, [`port`]) are entered here too, with
//! [`vm::import::register_port`].
//! Emscripten omits modules requiring host processes, native extensions, or host libraries.

use vm::VmThread;
use vm::import::register_native;

pub mod abc;
pub mod array;
pub mod ast;
pub mod asyncio;
pub mod asyncio_;
pub mod atexit;
pub mod base64_;
pub mod binascii;
pub mod abc_;
pub mod bisect;
pub mod blake2;
#[cfg(not(target_os = "emscripten"))]
pub mod bz2;
pub mod cjk;
pub mod clinic;
pub mod cmath;
pub mod codecs;
pub mod collections;
pub mod collections_;
pub mod collections_abc;
mod compression;
pub mod contextlib_;
pub mod contextvars;
pub mod copyreg_;
pub mod csv;
pub mod encodings_aliases;
pub mod enum_;
#[cfg(not(target_os = "emscripten"))]
pub mod ctypes;
#[cfg(not(target_os = "emscripten"))]
pub mod datetime;
#[cfg(any(target_os = "macos", x2_ndbm_bdb))]
pub mod dbm;
pub mod errno;
#[cfg(not(target_os = "emscripten"))]
pub mod faulthandler;
#[cfg(not(target_os = "emscripten"))]
pub mod fcntl;
pub mod genericpath_;
pub mod functools;
pub mod functools_;
pub mod gc;
#[cfg(not(target_os = "emscripten"))]
pub mod grp;
pub mod hash;
pub mod hashlib;
pub mod heapq;
pub mod hmac;
pub mod html_entities;
pub mod http_client;
pub mod http_server;
pub mod imp;
#[cfg(not(target_os = "emscripten"))]
pub mod interpchannels;
#[cfg(not(target_os = "emscripten"))]
pub mod interpqueues;
#[cfg(not(target_os = "emscripten"))]
pub mod interpreters;
pub mod io;
pub mod io_;
pub mod itertools;
pub mod json;
pub mod keyword_;
pub mod locale;
pub mod x2_introspect;
pub mod lsprof;
#[cfg(not(target_os = "emscripten"))]
pub mod lzma;
pub mod marshal;
pub mod math;
pub mod math_integer;
pub mod md5;
#[cfg(not(target_os = "emscripten"))]
pub mod mmap;
#[cfg(not(target_os = "emscripten"))]
pub mod multiprocessing;
pub mod opcode;
pub mod operator;
pub mod operator_;
pub mod os_;
pub mod pickle;
pub mod port;
pub mod posix;
#[cfg(not(target_os = "emscripten"))]
pub mod posixshmem;
#[cfg(not(target_os = "emscripten"))]
pub mod posixpath_;
pub mod reprlib_;
#[cfg(not(target_os = "emscripten"))]
pub mod posixsubprocess;
#[cfg(not(target_os = "emscripten"))]
pub mod pwd;
pub mod pyexpat;
pub mod queue;
pub mod random;
pub mod release;
#[cfg(not(target_os = "emscripten"))]
pub mod remote_debugging;
#[cfg(not(target_os = "emscripten"))]
pub mod resource;
#[cfg(target_os = "macos")]
pub mod scproxy;
#[cfg(not(target_os = "emscripten"))]
pub mod select;
pub mod selectors_;
pub mod sha1;
pub mod sha2;
pub mod sha3;
pub mod shutil_;
pub mod signal;
pub mod site_;
#[cfg(not(target_os = "emscripten"))]
pub mod socket;
pub mod socketserver_;
#[cfg(not(target_os = "emscripten"))]
pub mod sqlite3;
pub mod sre;
pub mod stat;
pub mod stat_;
pub mod statistics;
pub mod string;
pub mod subprocess_;
pub mod r#struct;
pub mod suggestions;
pub mod symtable;
pub mod sysconfig;
#[cfg(not(target_os = "emscripten"))]
pub mod syslog;
pub mod system_library;
#[cfg(not(target_os = "emscripten"))]
pub mod tempfile_;
#[cfg(not(target_os = "emscripten"))]
pub mod termios;
pub mod thread;
pub mod threading;
pub mod time;
pub mod tokenize;
pub mod tracemalloc;
pub mod types_;
pub mod unicodedata;
pub mod urllib_request;
#[cfg(any(target_os = "macos", x2_uuid))]
pub mod uuid;
pub mod warnings;
pub mod weakrefset;
#[cfg(not(target_os = "emscripten"))]
pub mod wasm;
pub mod weakref;
pub mod weakref_;
pub mod zlib;
#[cfg(x2_zstd)]
pub mod zstd;

pub mod annotationlib_;
pub mod ast_;
pub mod dataclasses_;
pub mod dis_;
pub mod inspect_;
pub mod logging_;
pub mod opcode_;
pub mod opcode_metadata;
pub mod py_warnings_;
pub mod signal_;
pub mod token_;
pub mod tokenize_;
pub mod typing_;
pub mod warnings_;

mod bun_compression;
mod node_crypto;

/// Registers every native standard-library module for lazy import.
///
/// Called once by [`crate::install_with_options`] before the builtin module names are
/// frozen into `sys.builtin_module_names`. With `leaves_off` (`-X x2_leaves=off`) the leaf
/// accelerators ([`register_leaf`]) are left out.
pub fn register(vm: &mut VmThread, leaves_off: bool) {
    vm::import::register_port(vm, &abc_::PORT);
    vm::import::register_port(vm, &base64_::PORT);
    vm::import::register_port(vm, &collections_::PORT);
    vm::import::register_port(vm, &collections_abc::PORT);
    vm::import::register_port(vm, &encodings_aliases::PORT);
    vm::import::register_port(vm, &contextlib_::PORT);
    vm::import::register_port(vm, &copyreg_::PORT);
    vm::import::register_port(vm, &enum_::PORT);
    vm::import::register_port(vm, &functools_::PORT);
    vm::import::register_port(vm, &genericpath_::PORT);
    vm::import::register_port(vm, &html_entities::PORT);
    vm::import::register_port(vm, &http_client::PORT);
    vm::import::register_port(vm, &http_server::PORT);
    vm::import::register_port(vm, &io_::PORT);
    vm::import::register_port(vm, &keyword_::PORT);
    vm::import::register_port(vm, &operator_::PORT);
    vm::import::register_port(vm, &os_::PORT);
    #[cfg(not(target_os = "emscripten"))]
    vm::import::register_port(vm, &posixpath_::PORT);
    vm::import::register_port(vm, &reprlib_::PORT);
    vm::import::register_port(vm, &selectors_::PORT);
    vm::import::register_port(vm, &shutil_::PORT);
    vm::import::register_port(vm, &socketserver_::PORT);
    vm::import::register_port(vm, &site_::PORT);
    vm::import::register_port(vm, &stat_::PORT);
    vm::import::register_port(vm, &subprocess_::PORT);
    #[cfg(not(target_os = "emscripten"))]
    vm::import::register_port(vm, &tempfile_::PORT);
    vm::import::register_port(vm, &types_::PORT);
    vm::import::register_port(vm, &urllib_request::PORT);
    vm::import::register_port(vm, &weakref_::PORT);
    vm::import::register_port(vm, &annotationlib_::PORT);
    vm::import::register_port(vm, &ast_::PORT);
    vm::import::register_port(vm, &dataclasses_::PORT);
    vm::import::register_port(vm, &dis_::PORT);
    vm::import::register_port(vm, &inspect_::PORT);
    vm::import::register_port(vm, &logging_::PORT);
    vm::import::register_port(vm, &opcode_::PORT);
    vm::import::register_port(vm, &opcode_metadata::PORT);
    vm::import::register_port(vm, &py_warnings_::PORT);
    vm::import::register_port(vm, &signal_::PORT);
    vm::import::register_port(vm, &token_::PORT);
    vm::import::register_port(vm, &tokenize_::PORT);
    vm::import::register_port(vm, &typing_::PORT);
    vm::import::register_port(vm, &warnings_::PORT);
    register_native(vm, "_abc", abc::init);
    register_native(vm, "_bisect", bisect::init);
    register_native(vm, "_blake2", blake2::init);
    register_native(vm, "_ast", ast::init);
    register_native(vm, "_asyncio", asyncio::init);
    register_native(vm, "_codecs", codecs::init);
    register_native(vm, "_multibytecodec", cjk::init);
    register_native(vm, "_codecs_jp", cjk::init_jp);
    register_native(vm, "_codecs_kr", cjk::init_kr);
    register_native(vm, "_codecs_cn", cjk::init_cn);
    register_native(vm, "_codecs_tw", cjk::init_tw);
    register_native(vm, "_codecs_hk", cjk::init_hk);
    register_native(vm, "_codecs_iso2022", cjk::init_iso2022);
    register_native(vm, "_suggestions", suggestions::init);
    register_native(vm, "_symtable", symtable::init);
    register_native(vm, "_sysconfig", sysconfig::init);
    register_native(vm, "_locale", locale::init);
    register_native(vm, "_lsprof", lsprof::init);
    register_native(vm, "_pickle", pickle::init);
    register_native(vm, "_hmac", hmac::init);
    register_native(vm, "_hashlib", hashlib::init);
    #[cfg(any(target_os = "macos", x2_uuid))]
    register_native(vm, "_uuid", uuid::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "syslog", syslog::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "_multiprocessing", multiprocessing::init);
    register_native(vm, "pyexpat", pyexpat::init);
    #[cfg(target_os = "macos")]
    register_native(vm, "_scproxy", scproxy::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "_posixshmem", posixshmem::init);
    register_native(vm, "_statistics", statistics::init);
    register_native(vm, "_queue", queue::init);
    vm::import::register_port(vm, &threading::PORT);
    vm::import::register_port(vm, &queue::port::PORT);
    vm::import::register_port(vm, &weakrefset::PORT);
    vm::import::register_port(vm, &asyncio_::events::PORT);
    vm::import::register_port(vm, &asyncio_::base_events::PORT);
    vm::import::register_port(vm, &asyncio_::runners::PORT);
    vm::import::register_port(vm, &asyncio_::selector_events::PORT);
    vm::import::register_port(vm, &asyncio_::unix_events::PORT);
    vm::import::register_port(vm, &asyncio_::mixins::PORT);
    vm::import::register_port(vm, &asyncio_::locks::PORT);
    vm::import::register_port(vm, &asyncio_::queues::PORT);
    vm::import::register_port(vm, &asyncio_::timeouts::PORT);
    vm::import::register_port(vm, &asyncio_::taskgroups::PORT);
    vm::import::register_port(vm, &asyncio_::log::PORT);
    vm::import::register_port(vm, &asyncio_::constants::PORT);
    vm::import::register_port(vm, &asyncio_::exceptions::PORT);
    vm::import::register_port(vm, &asyncio_::base_futures::PORT);
    vm::import::register_port(vm, &asyncio_::coroutines::PORT);
    vm::import::register_port(vm, &asyncio_::futures::PORT);
    vm::import::register_port(vm, &asyncio_::tasks::PORT);
    vm::import::register_port(vm, &asyncio_::package::PORT);
    #[cfg(not(target_os = "emscripten"))]
    {
        vm::import::register_port(vm, &multiprocessing::pool::PORT);
        vm::import::register_port(vm, &multiprocessing::popen_fork::PORT);
        vm::import::register_port(vm, &multiprocessing::util::PORT);
    }
    register_native(vm, "zlib", zlib::init);
    register_native(vm, "unicodedata", unicodedata::init);
    register_native(vm, "_tracemalloc", tracemalloc::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "termios", termios::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "_remote_debugging", remote_debugging::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "resource", resource::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "pwd", pwd::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "_posixsubprocess", posixsubprocess::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "mmap", mmap::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "wasm", wasm::init);
    register_native(vm, "_json", json::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "grp", grp::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "fcntl", fcntl::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "faulthandler", faulthandler::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "_bz2", bz2::init);
    #[cfg(any(target_os = "macos", x2_ndbm_bdb))]
    register_native(vm, "_dbm", dbm::init);
    #[cfg(x2_zstd)]
    register_native(vm, "_zstd", zstd::init);
    register_native(vm, "_csv", csv::init);
    #[cfg(not(target_os = "emscripten"))]
    {
        register_native(vm, "_sqlite3", sqlite3::init);
        register_native(vm, "_x2_sqlite3", sqlite3::init_bun);
    }
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "_lzma", lzma::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "_ctypes", ctypes::init);
    register_native(vm, "cmath", cmath::init);
    register_native(vm, "binascii", binascii::init);
    register_native(vm, "array", array::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "select", select::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "_socket", socket::init);
    register_native(vm, "_x2", x2_introspect::init);
    vm::js_runtime::register_internal(vm, "internal:x2", x2_introspect::js_module);
    vm::js_runtime::register_internal(vm, "internal:bun-compression", bun_compression::module);
    vm::js_runtime::register_internal(vm, "internal:crypto/native", node_crypto::module);
    register_leaf(vm, leaves_off, "_x2_re", sre::init_leaf);
    register_native(vm, "_collections", collections::init);
    register_native(vm, "_contextvars", contextvars::init);
    register_native(vm, "_functools", functools::init);
    register_native(vm, "_heapq", heapq::init);
    register_native(vm, "_imp", imp::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "_interpreters", interpreters::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "_interpqueues", interpqueues::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "_interpchannels", interpchannels::init);
    register_native(vm, "_md5", md5::init);
    register_native(vm, "_io", io::init);
    register_native(vm, "_operator", operator::init);
    register_native(vm, "_random", random::init);
    register_native(vm, "_opcode", opcode::init);
    register_native(vm, "_signal", signal::init);
    register_native(vm, "_sha1", sha1::init);
    register_native(vm, "_sha2", sha2::init);
    register_native(vm, "_sha3", sha3::init);
    register_native(vm, "_sre", sre::init);
    register_native(vm, "_stat", stat::init);
    register_native(vm, "_string", string::init);
    register_native(vm, "_struct", r#struct::init);
    register_native(vm, "_thread", thread::init);
    register_native(vm, "_warnings", warnings::init);
    register_native(vm, "_tokenize", tokenize::init);
    register_native(vm, "_weakref", weakref::init);
    register_native(vm, "atexit", atexit::init);
    register_native(vm, "errno", errno::init);
    register_native(vm, "gc", gc::init);
    register_native(vm, "itertools", itertools::init);
    register_native(vm, "marshal", marshal::init);
    register_native(vm, "math", math::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, capi::sysconfig::MODULE_NAME, capi::sysconfig::init);
    #[cfg(not(target_os = "emscripten"))]
    register_native(vm, "_datetime", datetime::init);
    register_native(vm, "_math_integer", math_integer::init);
    register_native(vm, "posix", posix::init);
    register_native(vm, "time", time::init);
}

/// Registers a leaf accelerator: a private `_x2_<module>` native that an owned library module
/// imports inside `try`/`except ImportError`, binding its names to `None` when it fails, and
/// whose functions answer the common case of a public Python function or decline
/// (`docs/contracts/builtins.md`, "Leaf accelerators"). Under `leaves_off`
/// (`-X x2_leaves=off`) it stays out of the table: importing it raises
/// `ModuleNotFoundError`, it is absent from `sys.builtin_module_names`, and the owned module
/// runs its Python reference code. Natives that other code needs unconditionally, such as
/// `_x2_sqlite3` behind `bun:sqlite`, are not leaves.
fn register_leaf(
    vm: &mut VmThread,
    leaves_off: bool,
    name: &'static str,
    init: vm::native::NativeInit,
) {
    if !leaves_off {
        register_native(vm, name, init);
    }
}
