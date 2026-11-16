//! Resize rejection while an export exists.

mod support;

use abi::Value;
use objects::buffer::BufferFlags;
use objects::{BuiltinType, Exc, attribute, bytes, call, container, string, typeops};

#[test]
fn exports_block_resize_but_allow_same_size_writes() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let source = bytes::from_bytes(rt, b"abc").expect("bytes");
    let array = typeops::call_type(rt, rt.ty(BuiltinType::ByteArray), &[source], Value::NONE)
        .expect("array");
    // SAFETY: array remains rooted until export is dropped.
    let export = unsafe { bytes::buffer_export(rt, array, BufferFlags::SIMPLE) }.expect("export");
    let name = string::from_str(rt, "append").expect("name");
    let append = attribute::getattr(rt, array, name).expect("append");
    assert!(call::call(rt, append, &[Value::int(65).unwrap()], Value::NONE).is_err());
    assert!(rt.pending_matches(Exc::BufferError));
    rt.clear_exception();
    container::setitem(rt, array, Value::int(0).unwrap(), Value::int(90).unwrap())
        .expect("same size");
    assert_eq!(bytes::as_vec(array), Some(b"Zbc".to_vec()));
    drop(export);
    call::call(rt, append, &[Value::int(65).unwrap()], Value::NONE).expect("unlocked");
    assert_eq!(bytes::as_vec(array), Some(b"ZbcA".to_vec()));
}
