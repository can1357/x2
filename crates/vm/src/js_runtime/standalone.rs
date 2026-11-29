//! Internal bindings for the standalone-image writer and the running image's virtual files.

use abi::Value;
use objects::{MethodDef, NativeSig, PyResult, Rt, SigArg};
use super::native_entry::{V3, natives_module, positional, value_entry, value_sig};
use crate::{VmThread, registry::StateKey};

value_entry!(write_entry, write, path, name, meta, parts, flags);
value_entry!(metadata_entry, metadata, );
value_entry!(asset_entry, asset, index, offset, length);
static WRITE: NativeSig = value_sig(write_entry as *const (), &[SigArg::Value; 5]);
static META: NativeSig = value_sig(metadata_entry as *const (), &[]);
static ASSET: NativeSig = value_sig(asset_entry as *const (), V3);
static MODULE: StateKey = StateKey::new("js.standalone");
static METHODS: &[MethodDef] = &[
    positional("writeExecutable", 5, write).with_sig(&WRITE),
    positional("metadata", 0, metadata).with_sig(&META),
    positional("readAsset", 3, asset).with_sig(&ASSET),
];
pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> { natives_module(vm, &MODULE, METHODS) }

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn write(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    use std::{io::{self, Write}, path::Path};
    use objects::{Gc, list, string::Str};
    let text = |v| Gc::<Str>::exact(v).map(|s| s.to_string());
    let (Some(path), Some(name), Some(metadata), Some(parts)) = (text(args[0]), text(args[1]), text(args[2]), super::arguments::array_items(rt, args[3])) else {
        return Err(super::type_error(rt, "Invalid standalone executable arguments"));
    };
    let flags = text(args[4]).ok_or_else(|| super::type_error(rt, "Invalid standalone flags"))?;
    let count = list::len(parts);
    if count == 0 { return Err(super::type_error(rt, "Missing standalone entry")); }
    let mut pending = None;
    let result = crate::standalone::write(Path::new(&path), |f| {
        fn field(f: &mut std::fs::File, bytes: &[u8]) -> io::Result<()> {
            f.write_all(&(bytes.len() as u64).to_le_bytes())?;
            f.write_all(bytes)
        }
        field(f, name.as_bytes())?;
        field(f, flags.as_bytes())?;
        field(f, metadata.as_bytes())?;
        for index in 0..count {
            let value = list::item_at(parts, index).ok_or_else(|| io::Error::other("missing standalone bytes"))?;
            super::buffers::with_stable_byte_source(rt, value, |bytes| field(f, bytes)).map_err(|raised| {
                pending = Some(raised);
                io::Error::other("invalid standalone bytes")
            })??;
            if index == 0 { f.write_all(&((count - 1) as u64).to_le_bytes())?; }
        }
        Ok(())
    });
    if let Err(error) = result {
        if let Some(raised) = pending { return Err(raised); }
        return Err(super::type_error(rt, format_args!("Could not compile {path}: {error}")));
    }
    Ok(Value::UNDEFINED)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn write(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> { Err(super::type_error(rt, "Standalone compilation is unavailable on this platform")) }

fn metadata(_rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(text) = crate::standalone::metadata() { return super::new_str(_rt, text); }
    Ok(Value::UNDEFINED)
}

fn asset(rt: &mut Rt, _: Value, _args: &[Value]) -> PyResult<Value> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let [index, offset, length] = _args && [index, offset, length].iter().all(|v| v.is_int() && v.as_int() >= 0) {
        let bytes = crate::standalone::asset(index.as_int() as usize, offset.as_int() as u64, length.as_int() as u64)
            .map_err(|err| super::type_error(rt, err))?;
        return super::buffers::uint8_from_vec(rt, bytes);
    }
    Err(super::type_error(rt, "Invalid embedded asset range"))
}
