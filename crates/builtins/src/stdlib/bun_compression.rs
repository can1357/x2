//! Native one-shot compressors exposed only to the self-hosted Bun module.

#[cfg(x2_libdeflate)]
mod libdeflate;

use abi::{Value, rooted};
use objects::{ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, dict, string};
use vm::VmThread;
use vm::js_runtime::buffers::{owned_byte_source, uint8_from_vec, with_stable_byte_source};
use vm::js_runtime::{add_natives, enqueue_blocking};

/// The codec's JavaScript error message, or `None` for out of memory.
type CodecResult = Result<Vec<u8>, Option<String>>;

const fn method(name: &'static str, arity: u16, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: arity, max: arity, f })
}

static METHODS: &[MethodDef] = &[
    method("encodeZlib", 6, encode_zlib),
    method("decodeZlib", 4, decode_zlib),
    method("runZstdSync", 2, run_zstd_sync),
    method("runZstdAsync", 2, run_zstd_async),
];

pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    rooted(&mut vm.rt, 1, |rt, roots| {
        let namespace = dict::new(rt)?;
        roots.set(0, namespace);
        add_natives(rt, Gc::<dict::Dict>::exact(namespace).expect("a dict"), METHODS)?;
        Ok(namespace)
    })
}

// Validation and all observable coercion take place in the TypeScript front end.
fn number(value: Value) -> i32 {
    if value.is_int() { value.as_int() as i32 } else { value.as_f64() as i32 }
}

fn finish(rt: &mut Rt, result: CodecResult) -> PyResult<Value> {
    match result {
        Ok(output) => uint8_from_vec(rt, output),
        Err(Some(message)) => string::from_str(rt, &message),
        Err(None) => Err(rt.raise(Exc::MemoryError, ErrArg::Empty)),
    }
}

fn encode_zlib(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let gzip = args[1] == Value::from_bool(true);
    let level = number(args[3]);
    let result = with_stable_byte_source(rt, args[0], |input| {
        if args[2] == Value::from_bool(true) {
            #[cfg(x2_libdeflate)]
            { libdeflate::compress(input, gzip, level) }
            #[cfg(not(x2_libdeflate))]
            { Err(Some("libdeflate was not found at build time".to_owned())) }
        } else {
            super::zlib::bun_compress(input, gzip, level, number(args[4]), number(args[5]))
        }
    })?;
    finish(rt, result)
}

fn decode_zlib(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let result = with_stable_byte_source(rt, args[0], |input| {
        if args[2] == Value::from_bool(true) {
            #[cfg(x2_libdeflate)]
            { libdeflate::decompress(input, args[1] == Value::from_bool(true)) }
            #[cfg(not(x2_libdeflate))]
            { Err(Some("libdeflate was not found at build time".to_owned())) }
        } else {
            super::zlib::bun_decompress(input, number(args[3]))
        }
    })?;
    finish(rt, result)
}

fn run_zstd(input: &[u8], level: i32) -> CodecResult {
    #[cfg(x2_zstd)]
    { super::zstd::bun::run(input, level) }
    #[cfg(not(x2_zstd))]
    {
        let _ = (input, level);
        Err(Some("libzstd was not found at build time".to_owned()))
    }
}

fn run_zstd_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let level = number(args[1]);
    let result = with_stable_byte_source(rt, args[0], |input| run_zstd(input, level))?;
    finish(rt, result)
}

fn run_zstd_async(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let level = number(args[1]);
    let input = owned_byte_source(rt, args[0])?;
    enqueue_blocking(rt, move || run_zstd(&input, level), finish)
}
