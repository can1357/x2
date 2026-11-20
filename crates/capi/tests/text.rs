//! The text and buffer API (W12): str creation, access and mutation of fresh strings, the
//! writers, bytes and bytearray, the buffer protocol, memoryviews and capsules, and the
//! survival of string payloads under GC stress. Expected values and messages come from CPython
//! 3.15.2 (`capi/tests/w12_text.c` checks the full matrix byte for byte through the harness).

use core::ffi::{c_char, c_int, c_void};
use core::ptr::null_mut;
use std::sync::Mutex;

use capi::buffer::{
    PyBuffer_FillInfo, PyBuffer_IsContiguous, PyBuffer_Release, PyObject_CheckBuffer,
    PyObject_CopyData, PyObject_GetBuffer,
};
use capi::bytearray::{PyByteArray_FromStringAndSize, PyByteArray_Resize, PyByteArray_Size};
use capi::bytes::{
    _PyBytes_Resize, _PyX2_BytesData, PyBytes_AsString, PyBytes_FromStringAndSize, PyBytes_Size,
    PyBytesWriter_Create, PyBytesWriter_Finish, PyBytesWriter_GetData, PyBytesWriter_WriteBytes,
};
use capi::capsule::{PyCapsule_GetPointer, PyCapsule_IsValid, PyCapsule_New, PyCapsule_SetName};
use capi::ffi::{Py_buffer, Py_ssize_t, PyBUF_FULL_RO, PyBUF_SIMPLE, PyBUF_WRITABLE, PyObject};
use capi::memoryview::{_PyX2_MemoryViewBuffer, PyMemoryView_FromMemory};
use capi::unicode::{
    PyUnicode_AsUTF8AndSize, PyUnicode_Concat, PyUnicode_CopyCharacters, PyUnicode_DATA,
    PyUnicode_Fill, PyUnicode_FromString, PyUnicode_FromStringAndSize, PyUnicode_GetLength,
    PyUnicode_Join, PyUnicode_KIND, PyUnicode_New, PyUnicode_ReadChar, PyUnicode_WriteChar,
    PyUnicodeWriter_Create, PyUnicodeWriter_Finish, PyUnicodeWriter_WriteChar,
    PyUnicodeWriter_WriteStr, PyUnicodeWriter_WriteUTF8,
};
use capi::{mirror, refcnt};
use objects::string::{self, Str};
use objects::{Gc, Rt, bytes, repr};
use vm::{Interpreter, VmConfig};

/// One C API interpreter per process: tests take turns.
static SERIAL: Mutex<()> = Mutex::new(());

fn interpreter(gc_stress: bool) -> Box<Interpreter> {
    let mut interp = Interpreter::new(VmConfig {
        hash_seed: Some(0),
        native_stack_bytes: 1 << 20,
        stack_bytes: 1 << 20,
        gc_stress,
        ..VmConfig::default()
    })
    .expect("interpreter starts");
    capi::init(interp.main_context_mut()).expect("the C API binds");
    interp
}

/// `repr()` of a new reference, which is released.
///
/// # Safety
/// C API bound on this thread; `op` is a new reference.
unsafe fn repr_of(rt: &mut Rt, op: *mut PyObject) -> String {
    assert!(!op.is_null(), "unexpected error: {}", take_message(rt));
    // SAFETY: caller contract.
    let value = unsafe { mirror::steal(rt, op) }.expect("a value");
    let text = repr::repr(rt, value).expect("repr");
    Gc::<Str>::downcast(text).expect("a str").to_string()
}

/// `"<type>: <message>"` of the pending exception, cleared.
fn take_message(rt: &mut Rt) -> String {
    let exc = rt.take_exception();
    assert!(!exc.is_none(), "an exception is pending");
    let name = rt.type_name(exc).to_string();
    let text = repr::to_str(rt, exc).expect("str of the exception");
    format!("{name}: {}", *Gc::<Str>::downcast(text).expect("a str"))
}

/// A new C reference to a fresh str.
///
/// # Safety
/// C API bound on this thread.
unsafe fn new_str(rt: &mut Rt, text: &str) -> *mut PyObject {
    let value = string::from_str(rt, text).expect("str");
    // SAFETY: caller contract.
    unsafe { mirror::new_ref(rt, value) }
}

/// A new C reference to fresh bytes.
///
/// # Safety
/// C API bound on this thread.
unsafe fn new_bytes(rt: &mut Rt, data: &[u8]) -> *mut PyObject {
    let value = bytes::from_bytes(rt, data).expect("bytes");
    // SAFETY: caller contract.
    unsafe { mirror::new_ref(rt, value) }
}

#[test]
fn strings_are_created_read_and_filled_in_place() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let made = PyUnicode_FromStringAndSize(c"hello".as_ptr(), 3);
        assert_eq!(repr_of(rt, made), "'hel'");
        let made = PyUnicode_FromStringAndSize(c"x".as_ptr(), -1);
        assert!(made.is_null());
        assert_eq!(
            take_message(rt),
            "SystemError: Negative size passed to PyUnicode_FromStringAndSize"
        );
        let wide = new_str(rt, "\u{20ac}\u{4e2d}");
        assert_eq!(PyUnicode_GetLength(wide), 2);
        assert_eq!(PyUnicode_KIND(wide), 2);
        assert_eq!(*PyUnicode_DATA(wide).cast::<u16>().add(1), 0x4e2d);
        assert_eq!(PyUnicode_ReadChar(wide, 0), 0x20ac);
        let mut size: Py_ssize_t = 0;
        let utf8 = PyUnicode_AsUTF8AndSize(wide, &raw mut size);
        assert_eq!(
            core::slice::from_raw_parts(utf8.cast::<u8>(), 7),
            b"\xe2\x82\xac\xe4\xb8\xad\0"
        );
        assert_eq!(size, 6);
        refcnt::decref(wide);

        let fresh = PyUnicode_New(3, 0xffff);
        assert_eq!(PyUnicode_Fill(fresh, 0, 3, 0x20ac), 3);
        assert_eq!(PyUnicode_WriteChar(fresh, 1, u32::from('x')), 0);
        assert_eq!(PyUnicode_WriteChar(fresh, 3, u32::from('x')), -1);
        assert_eq!(take_message(rt), "IndexError: string index out of range");
        assert_eq!(repr_of(rt, fresh), "'\u{20ac}x\u{20ac}'");

        let ascii = PyUnicode_New(3, 127);
        PyUnicode_Fill(ascii, 0, 3, u32::from('.'));
        let source = new_str(rt, "\u{20ac}");
        assert_eq!(PyUnicode_CopyCharacters(ascii, 0, source, 0, 1), -1);
        assert_eq!(
            take_message(rt),
            "SystemError: Cannot copy UCS2 characters into a string of ascii characters"
        );
        refcnt::decref(source);
        let source = new_str(rt, "abcdef");
        assert_eq!(PyUnicode_CopyCharacters(ascii, 0, source, 0, 6), -1);
        assert_eq!(
            take_message(rt),
            "SystemError: Cannot write 6 characters at 0 in a string of 3 characters"
        );
        assert_eq!(PyUnicode_CopyCharacters(ascii, 1, source, 2, 2), 2);
        refcnt::decref(source);
        assert_eq!(repr_of(rt, ascii), "'.cd'");

        let shared = PyUnicode_FromString(c"shared".as_ptr());
        refcnt::incref(shared);
        assert_eq!(PyUnicode_WriteChar(shared, 0, u32::from('z')), -1);
        assert_eq!(
            take_message(rt),
            "SystemError: Cannot modify a string currently used"
        );
        refcnt::decref(shared);
        refcnt::decref(shared);
    }
}

#[test]
fn string_operations_and_writers_match_cpython() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let left = new_str(rt, "ab");
        let right = new_str(rt, "cd");
        assert_eq!(repr_of(rt, PyUnicode_Concat(left, right)), "'abcd'");
        let number = mirror::new_ref(rt, abi::Value::int(5).expect("small"));
        assert!(PyUnicode_Concat(left, number).is_null());
        assert_eq!(
            take_message(rt),
            "TypeError: can only concatenate str (not \"int\") to str"
        );
        let first = mirror::value(rt, left).expect("a value");
        let second = mirror::value(rt, right).expect("a value");
        let list = objects::list::from_slice(rt, &[first, second]).expect("list");
        let items = mirror::new_ref(rt, list);
        assert_eq!(repr_of(rt, PyUnicode_Join(null_mut(), items)), "'ab cd'");
        refcnt::decref(items);
        refcnt::decref(number);
        refcnt::decref(left);
        refcnt::decref(right);

        let text = new_str(rt, "caf\u{e9}");
        let writer = PyUnicodeWriter_Create(0);
        assert_eq!(PyUnicodeWriter_WriteChar(writer, u32::from('A')), 0);
        assert_eq!(PyUnicodeWriter_WriteStr(writer, text), 0);
        assert_eq!(
            PyUnicodeWriter_WriteUTF8(writer, c"\xe2\x82\xac".as_ptr(), -1),
            0
        );
        assert_eq!(PyUnicodeWriter_WriteChar(writer, 0x110000), -1);
        assert_eq!(
            take_message(rt),
            "ValueError: character must be in range(0x110000)"
        );
        assert_eq!(
            repr_of(rt, PyUnicodeWriter_Finish(writer)),
            "'Acaf\u{e9}\u{20ac}'"
        );
        refcnt::decref(text);
    }
}

#[test]
fn bytes_bytearray_and_writers_expose_their_payloads() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let fresh = PyBytes_FromStringAndSize(null_mut(), 4);
        core::ptr::write_bytes(PyBytes_AsString(fresh), b'q', 4);
        assert_eq!(*_PyX2_BytesData(fresh).add(4), 0);
        assert_eq!(PyBytes_Size(fresh), 4);
        let mut resized = fresh;
        assert_eq!(_PyBytes_Resize(&raw mut resized, 2), 0);
        assert_eq!(repr_of(rt, resized), "b'qq'");
        assert!(PyBytes_FromStringAndSize(null_mut(), -1).is_null());
        assert_eq!(
            take_message(rt),
            "SystemError: Negative size passed to PyBytes_FromStringAndSize"
        );

        let array = PyByteArray_FromStringAndSize(c"hello".as_ptr(), 5);
        assert_eq!(PyByteArray_Resize(array, 7), 0);
        assert_eq!(PyByteArray_Size(array), 7);
        assert_eq!(PyByteArray_Resize(array, -1), -1);
        assert_eq!(
            take_message(rt),
            "ValueError: Can only resize to positive sizes, got -1"
        );
        assert_eq!(PyByteArray_Resize(array, 2), 0);
        assert_eq!(repr_of(rt, array), "bytearray(b'he')");

        let writer = PyBytesWriter_Create(3);
        core::ptr::write_bytes(PyBytesWriter_GetData(writer).cast::<u8>(), b'-', 3);
        assert_eq!(
            PyBytesWriter_WriteBytes(writer, c"xy".as_ptr().cast::<c_void>(), 2),
            0
        );
        assert_eq!(repr_of(rt, PyBytesWriter_Finish(writer)), "b'---xy'");
    }
}

#[test]
fn buffers_memoryviews_and_capsules_follow_the_protocol() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let data = new_bytes(rt, b"abc");
        assert_eq!(PyObject_CheckBuffer(data), 1);
        let mut view = core::mem::zeroed::<Py_buffer>();
        assert_eq!(PyObject_GetBuffer(data, &raw mut view, PyBUF_FULL_RO), 0);
        assert_eq!(
            (view.len, view.itemsize, view.readonly, view.ndim),
            (3, 1, 1, 1)
        );
        assert_eq!(*view.shape, 3);
        assert_eq!(*view.strides, 1);
        assert_eq!(core::ffi::CStr::from_ptr(view.format), c"B");
        assert_eq!(
            core::slice::from_raw_parts(view.buf.cast::<u8>(), 3),
            b"abc"
        );
        assert_eq!(PyBuffer_IsContiguous(&raw const view, b'A' as c_char), 1);
        assert_eq!(view.obj, data);
        PyBuffer_Release(&raw mut view);
        assert!(view.obj.is_null());
        assert_eq!(PyObject_GetBuffer(data, &raw mut view, PyBUF_WRITABLE), -1);
        assert_eq!(take_message(rt), "BufferError: Object is not writable.");

        let target = PyByteArray_FromStringAndSize(c"xxxxx".as_ptr(), 5);
        assert_eq!(PyObject_CopyData(target, data), 0);
        assert_eq!(
            repr_of(rt, {
                refcnt::incref(target);
                target
            }),
            "bytearray(b'abcxx')"
        );
        assert_eq!(PyObject_CopyData(data, target), -1);
        assert_eq!(take_message(rt), "BufferError: Object is not writable.");
        refcnt::decref(target);
        let number = mirror::new_ref(rt, abi::Value::int(5).expect("small"));
        assert_eq!(PyObject_GetBuffer(number, &raw mut view, PyBUF_SIMPLE), -1);
        assert_eq!(
            take_message(rt),
            "TypeError: a bytes-like object is required, not 'int'"
        );
        refcnt::decref(number);
        refcnt::decref(data);

        let mut storage = *b"abc";
        assert_eq!(
            PyBuffer_FillInfo(
                &raw mut view,
                null_mut(),
                storage.as_mut_ptr().cast(),
                3,
                1,
                PyBUF_WRITABLE
            ),
            -1
        );
        assert_eq!(take_message(rt), "BufferError: Object is not writable.");

        let memory = PyMemoryView_FromMemory(storage.as_mut_ptr().cast(), 3, 0x200);
        let inner = _PyX2_MemoryViewBuffer(memory);
        assert_eq!(((*inner).len, (*inner).readonly), (3, 0));
        assert!((*inner).obj.is_null());
        *(*inner).buf.cast::<u8>() = b'Z';
        assert_eq!(&storage, b"Zbc");
        refcnt::decref(memory);

        static mut PAYLOAD: c_int = 42;
        let capsule = PyCapsule_New((&raw mut PAYLOAD).cast(), c"w12.cap".as_ptr(), None);
        assert_eq!(
            PyCapsule_GetPointer(capsule, c"w12.cap".as_ptr()),
            (&raw mut PAYLOAD).cast()
        );
        assert!(PyCapsule_GetPointer(capsule, c"other".as_ptr()).is_null());
        assert_eq!(
            take_message(rt),
            "ValueError: PyCapsule_GetPointer called with incorrect name"
        );
        assert_eq!(PyCapsule_IsValid(capsule, c"w12.cap".as_ptr()), 1);
        assert_eq!(PyCapsule_SetName(capsule, null_mut()), 0);
        assert_eq!(PyCapsule_IsValid(capsule, null_mut()), 1);
        let shown = {
            refcnt::incref(capsule);
            repr_of(rt, capsule)
        };
        assert!(shown.starts_with("<capsule object NULL at 0x"), "{shown}");
        refcnt::decref(capsule);
    }
}

#[test]
fn exported_prefix_stays_terminated_after_concatenation() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(true);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound here and `prefix` owns the exported views until decref.
    unsafe {
        let part = new_str(rt, "0123456789abcdef");
        let mut prefix = new_str(rt, "");
        for _ in 0..16 {
            let next = PyUnicode_Concat(prefix, part);
            assert!(!next.is_null());
            refcnt::decref(prefix);
            prefix = next;
        }
        let mut n = 0;
        let utf8 = PyUnicode_AsUTF8AndSize(prefix, &raw mut n);
        let data = PyUnicode_DATA(prefix).cast::<u8>();
        assert!(!utf8.is_null() && !data.is_null());
        assert_eq!(n, 256);
        let tail = PyUnicode_Concat(prefix, part);
        assert!(!tail.is_null());
        assert_eq!(PyUnicode_GetLength(tail), 272);
        refcnt::decref(tail);
        rt.collect();
        let expected = "0123456789abcdef".repeat(16);
        for view in [utf8.cast::<u8>(), data.cast_const()] {
            assert_eq!(core::slice::from_raw_parts(view, 256), expected.as_bytes());
            assert_eq!(*view.add(256), 0);
        }
        refcnt::decref(prefix);
        refcnt::decref(part);
    }
}

#[test]
fn string_payloads_survive_gc_stress() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(true);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let mut kept = Vec::new();
        for index in 0..40 {
            let fresh = PyUnicode_New(4, 0xff);
            PyUnicode_Fill(fresh, 0, 4, 0xe0 + index % 32);
            let writer = PyUnicodeWriter_Create(0);
            PyUnicodeWriter_WriteStr(writer, fresh);
            PyUnicodeWriter_WriteChar(writer, 0x1f600);
            kept.push(PyUnicodeWriter_Finish(writer));
            refcnt::decref(fresh);
            let raw = PyBytes_FromStringAndSize(null_mut(), 3);
            core::ptr::write_bytes(PyBytes_AsString(raw), b'a' + index as u8 % 26, 3);
            kept.push(raw);
        }
        for (index, pair) in kept.chunks(2).enumerate() {
            let ch = char::from_u32(0xe0 + index as u32 % 32).expect("latin-1");
            let expected = format!("'{}\u{1f600}'", ch.to_string().repeat(4));
            assert_eq!(repr_of(rt, pair[0]), expected);
            let letter = char::from(b'a' + index as u8 % 26).to_string().repeat(3);
            assert_eq!(repr_of(rt, pair[1]), format!("b'{letter}'"));
        }
    }
}
