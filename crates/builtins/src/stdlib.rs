//! Native standard-library modules.
//!
//! Each submodule reimplements one of CPython's native (C) modules and exposes
//! `init(vm) -> PyResult<Value>`, which builds the module object. [`register`] enters every
//! initialiser in the interpreter's native-module table; a module is created the first time
//! Python code imports it, so none of them costs anything at start-up.

use vm::VmThread;
use vm::import::register_native;

pub mod abc;
pub mod ast;
pub mod atexit;
pub mod bisect;
pub mod blake2;
pub mod cjk;
pub mod codecs;
pub mod collections;
pub mod contextvars;
pub mod errno;
pub mod functools;
pub mod gc;
pub mod hash;
pub mod heapq;
pub mod imp;
pub mod io;
pub mod itertools;
pub mod marshal;
pub mod math;
pub mod md5;
pub mod opcode;
pub mod operator;
pub mod posix;
pub mod random;
pub mod sha1;
pub mod sha2;
pub mod sha3;
pub mod signal;
pub mod sre;
pub mod stat;
pub mod string;
pub mod r#struct;
pub mod thread;
pub mod time;
pub mod tokenize;
pub mod warnings;
pub mod weakref;

/// Registers every native standard-library module for lazy import.
///
/// Called once by [`crate::install_with_options`] before the builtin module names are
/// frozen into `sys.builtin_module_names`.
pub fn register(vm: &mut VmThread) {
    register_native(vm, "_abc", abc::init);
    register_native(vm, "_bisect", bisect::init);
    register_native(vm, "_blake2", blake2::init);
    register_native(vm, "_ast", ast::init);
    register_native(vm, "_codecs", codecs::init);
    register_native(vm, "_multibytecodec", cjk::init);
    register_native(vm, "_codecs_jp", cjk::init_jp);
    register_native(vm, "_codecs_kr", cjk::init_kr);
    register_native(vm, "_codecs_cn", cjk::init_cn);
    register_native(vm, "_codecs_tw", cjk::init_tw);
    register_native(vm, "_codecs_hk", cjk::init_hk);
    register_native(vm, "_codecs_iso2022", cjk::init_iso2022);
    register_native(vm, "_collections", collections::init);
    register_native(vm, "_contextvars", contextvars::init);
    register_native(vm, "_functools", functools::init);
    register_native(vm, "_heapq", heapq::init);
    register_native(vm, "_imp", imp::init);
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
    register_native(vm, "posix", posix::init);
    register_native(vm, "time", time::init);
}
