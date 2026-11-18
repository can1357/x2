//! `_pickle.Pickler`, its memo proxy and the `dump`/`dumps` save machinery.

use core::cell::{Cell, RefCell};
use core::hash::{BuildHasherDefault, Hasher};
use std::collections::HashMap;

use abi::Value;
use objects::native::{self, NativeObject};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, Type, TypeFlags, attribute,
    buffer, bytes, container, descr, dict, float, instance, int, intern, list, number, string,
    tuple,
};
use vm::VmThread;

use super::{
    CODECS_ENCODE, DISPATCH_TABLE, EXTENSION_REGISTRY, GETATTR, HIGHEST_PROTOCOL,
    IMPORT_MAPPING_3TO2, NAME_MAPPING_3TO2, PARTIAL, PICKLE_BUFFER_TYPE, PICKLER_MEMO_PROXY_TYPE,
    PICKLER_TYPE, PICKLING_ERROR, bind, bool_argument, import_module, pickling_error,
    raise_with_context, registered, repr_text, state, state_dict, str_text, vm,
};
use crate::stdlib::json::{add_note, qualified_type_name};

const MARK: u8 = b'(';
const STOP: u8 = b'.';
const POP: u8 = b'0';
const POP_MARK: u8 = b'1';
const BINFLOAT: u8 = b'G';
const BININT: u8 = b'J';
const BININT1: u8 = b'K';
const BININT2: u8 = b'M';
const NONE: u8 = b'N';
const BINPERSID: u8 = b'Q';
const REDUCE: u8 = b'R';
const BINUNICODE: u8 = b'X';
const APPEND: u8 = b'a';
const BUILD: u8 = b'b';
const GLOBAL: u8 = b'c';
const DICT: u8 = b'd';
const EMPTY_DICT: u8 = b'}';
const APPENDS: u8 = b'e';
const BINGET: u8 = b'h';
const LONG_BINGET: u8 = b'j';
const LIST: u8 = b'l';
const EMPTY_LIST: u8 = b']';
const BINPUT: u8 = b'q';
const LONG_BINPUT: u8 = b'r';
const SETITEM: u8 = b's';
const TUPLE: u8 = b't';
const EMPTY_TUPLE: u8 = b')';
const SETITEMS: u8 = b'u';
const PROTO: u8 = 0x80;
const NEWOBJ: u8 = 0x81;
const EXT1: u8 = 0x82;
const EXT2: u8 = 0x83;
const EXT4: u8 = 0x84;
const TUPLE1: u8 = 0x85;
const TUPLE2: u8 = 0x86;
const TUPLE3: u8 = 0x87;
const NEWTRUE: u8 = 0x88;
const NEWFALSE: u8 = 0x89;
const LONG1: u8 = 0x8a;
const LONG4: u8 = 0x8b;
const BINBYTES: u8 = b'B';
const SHORT_BINBYTES: u8 = b'C';
const SHORT_BINUNICODE: u8 = 0x8c;
const BINUNICODE8: u8 = 0x8d;
const BINBYTES8: u8 = 0x8e;
const EMPTY_SET: u8 = 0x8f;
const ADDITEMS: u8 = 0x90;
const FROZENSET: u8 = 0x91;
const NEWOBJ_EX: u8 = 0x92;
const STACK_GLOBAL: u8 = 0x93;
const MEMOIZE: u8 = 0x94;
const FRAME: u8 = 0x95;
const BYTEARRAY8: u8 = 0x96;
const NEXT_BUFFER: u8 = 0x97;
const READONLY_BUFFER: u8 = 0x98;

const BATCHSIZE: usize = 1000;
const FAST_NESTING_LIMIT: i64 = 50;
const FRAME_SIZE_MIN: usize = 4;
const FRAME_SIZE_TARGET: usize = 64 * 1024;
const FRAME_HEADER_SIZE: usize = 9;
const RECURSION: &str = " while pickling an object";

// Pickler instance fields.
const WRITE: usize = 0;
const DISPATCH: usize = 1;
const BUFFER_CALLBACK: usize = 2;
const PERSISTENT_ID_ATTR: usize = 3;
const BIN: usize = 4;
const FAST: usize = 5;
const FIELDS: u16 = 6;

/// The pickler's identity-keyed memo: object id to (memo index, object).
#[derive(Default)]
struct Memo {
    entries: MemoMap,
}

type MemoMap = HashMap<u128, (usize, Value), BuildHasherDefault<IdHasher>>;

/// Hashes memo keys, object ids ([`Value::id`]), with one multiply as CPython's
/// `PyMemoTable` hashes pointers, instead of SipHash: the memo is probed for every container
/// a pickle saves, and ids are addresses, not caller-chosen data.
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn write_u128(&mut self, id: u128) {
        // Heap ids are 16-byte aligned addresses; immediates' ids exceed 64 bits.
        let folded = (id as u64 ^ (id >> 64) as u64).rotate_right(4);
        let mixed = folded.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        // Fold the well-mixed high bits down: the table indexes buckets with the low bits.
        self.0 = mixed ^ (mixed >> 29);
    }
}

/// The persistent state of a `Pickler` between `dump` calls.
#[derive(Default)]
struct PicklerObject {
    memo: RefCell<Memo>,
    proto: Cell<u8>,
    fix_imports: Cell<bool>,
    running: Cell<bool>,
}

// SAFETY: every memo value is reported to the tracer (keys are plain integers); stores run
// the owner's write barrier, and dropping the payload frees only Rust memory.
unsafe impl NativeObject for PicklerObject {
    fn trace(&self, tracer: &mut gc::Tracer) {
        for &(_, value) in self.memo.borrow().entries.values() {
            tracer.value(value);
        }
    }

    fn external_bytes(&self) -> usize {
        self.memo.borrow().entries.capacity() * 48
    }
}

fn payload(this: &Value) -> &PicklerObject {
    native::get::<PicklerObject>(this).expect("Pickler payload")
}

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("Pickler instance").get(index)
}

fn set_field(rt: &Rt, this: Value, index: usize, value: Value) {
    rt.fields(this)
        .expect("Pickler instance")
        .set(rt, index, value);
}

fn barrier(rt: &Rt, this: Value) {
    if let Some(object) = objects::object_of(this) {
        rt.barrier_object(object);
    }
}

fn callable(rt: &Rt, value: Value) -> bool {
    value.is_func() || rt.type_of(value).slot(Slot::Call).is_some()
}

fn is_iterator(rt: &Rt, value: Value) -> bool {
    rt.type_of(value).slot(Slot::Next).is_some()
}

fn new_tuple(rt: &mut Rt, items: &[Value]) -> PyResult<Value> {
    tuple::from_slice(rt, items)
}

/// One `dump` in progress: configuration, output buffer and framing state.
struct Save {
    pickler: Value,
    proto: u8,
    bin: bool,
    fast: bool,
    framing: bool,
    fix_imports: bool,
    write: Option<Value>,
    persistent_id: Option<Value>,
    reducer_override: Option<Value>,
    dispatch_table: Option<Value>,
    buffer_callback: Option<Value>,
    fast_nesting: i64,
    fast_memo: Option<Value>,
    out: Vec<u8>,
    frame_start: Option<usize>,
}

impl Save {
    fn memo_index(&self, object: Value) -> Option<usize> {
        payload(&self.pickler)
            .memo
            .borrow()
            .entries
            .get(&object.id())
            .map(|&(index, _)| index)
    }

    /// `_Pickler_Write`.
    fn write(&mut self, data: &[u8]) {
        if self.framing && self.frame_start.is_none() {
            self.frame_start = Some(self.out.len());
            self.out.extend_from_slice(&[0xfe; FRAME_HEADER_SIZE]);
        }
        self.out.extend_from_slice(data);
    }

    /// `_Pickler_CommitFrame`.
    fn commit_frame(&mut self) {
        if !self.framing {
            return;
        }
        let Some(start) = self.frame_start.take() else {
            return;
        };
        let length = self.out.len() - start - FRAME_HEADER_SIZE;
        if length >= FRAME_SIZE_MIN {
            self.out[start] = FRAME;
            self.out[start + 1..start + FRAME_HEADER_SIZE]
                .copy_from_slice(&(length as u64).to_le_bytes());
        } else {
            self.out.drain(start..start + FRAME_HEADER_SIZE);
        }
    }

    /// `_Pickler_FlushToFile`: commits the frame and hands the buffer to `write`.
    fn flush_to_file(&mut self, rt: &mut Rt) -> PyResult<()> {
        self.commit_frame();
        let data = bytes::from_bytes(rt, &self.out)?;
        self.out.clear();
        self.frame_start = None;
        let write = self.write.expect("file pickler");
        rt.call(write, &[data])?;
        Ok(())
    }

    /// `_Pickler_OpcodeBoundary`.
    fn boundary(&mut self, rt: &mut Rt) -> PyResult<()> {
        let Some(start) = self.frame_start.filter(|_| self.framing) else {
            return Ok(());
        };
        if self.out.len() - start - FRAME_HEADER_SIZE >= FRAME_SIZE_TARGET {
            self.commit_frame();
            if self.write.is_some() {
                self.flush_to_file(rt)?;
            }
        }
        Ok(())
    }

    /// `_Pickler_write_bytes`: large payloads bypass framing (and the buffer, for files).
    fn write_bytes(
        &mut self,
        rt: &mut Rt,
        header: &[u8],
        data: &[u8],
        payload: Option<Value>,
    ) -> PyResult<()> {
        let bypass = data.len() >= FRAME_SIZE_TARGET;
        let framing = self.framing;
        if bypass {
            self.commit_frame();
            self.framing = false;
        }
        self.write(header);
        if bypass && self.write.is_some() {
            self.flush_to_file(rt)?;
            let payload = match payload {
                Some(payload) => payload,
                None => bytes::from_bytes(rt, data)?,
            };
            let write = self.write.expect("file pickler");
            rt.call(write, &[payload])?;
        } else {
            self.write(data);
        }
        self.framing = framing;
        Ok(())
    }

    /// `memo_get`.
    fn memo_get(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        let Some(index) = self.memo_index(object) else {
            return Err(rt.raise(Exc::KeyError, object));
        };
        if !self.bin {
            self.write(format!("g{index}\n").as_bytes());
        } else if index < 256 {
            self.write(&[BINGET, index as u8]);
        } else if let Ok(index) = u32::try_from(index) {
            let mut data = [LONG_BINGET, 0, 0, 0, 0];
            data[1..].copy_from_slice(&index.to_le_bytes());
            self.write(&data);
        } else {
            return Err(pickling_error(rt, "memo id too large for LONG_BINGET"));
        }
        Ok(())
    }

    /// `memo_put`.
    fn memo_put(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        if self.fast {
            return Ok(());
        }
        let index = {
            let mut memo = payload(&self.pickler).memo.borrow_mut();
            let index = memo.entries.len();
            memo.entries.insert(object.id(), (index, object));
            index
        };
        barrier(rt, self.pickler);
        if self.proto >= 4 {
            self.write(&[MEMOIZE]);
        } else if !self.bin {
            self.write(format!("p{index}\n").as_bytes());
        } else if index < 256 {
            self.write(&[BINPUT, index as u8]);
        } else if let Ok(index) = u32::try_from(index) {
            let mut data = [LONG_BINPUT, 0, 0, 0, 0];
            data[1..].copy_from_slice(&index.to_le_bytes());
            self.write(&data);
        } else {
            return Err(pickling_error(rt, "memo id too large for LONG_BINPUT"));
        }
        Ok(())
    }

    /// `fast_save_enter`.
    fn fast_enter(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        self.fast_nesting += 1;
        if self.fast_nesting < FAST_NESTING_LIMIT {
            return Ok(());
        }
        let memo = if let Some(memo) = self.fast_memo {
            memo
        } else {
            let memo = dict::new(rt)?;
            self.fast_memo = Some(memo);
            memo
        };
        let memo = Gc::<dict::Dict>::downcast(memo).expect("fast memo");
        let key = int::from_i128(rt, object.id() as i128)?;
        if dict::contains(rt, memo, key)? {
            self.fast_nesting = -1;
            return Err(rt.raise(
                Exc::ValueError,
                format!(
                    "fast mode: can't pickle cyclic objects including object type {} at {:#x}",
                    rt.type_name(object),
                    object.id()
                ),
            ));
        }
        dict::setitem(rt, memo, key, Value::NONE)
    }

    /// `fast_save_leave`.
    fn fast_leave(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        let nesting = self.fast_nesting;
        self.fast_nesting -= 1;
        if nesting >= FAST_NESTING_LIMIT
            && let Some(memo) = self.fast_memo
        {
            let key = int::from_i128(rt, object.id() as i128)?;
            dict::delitem(
                rt,
                Gc::<dict::Dict>::downcast(memo).expect("fast memo"),
                key,
            )?;
        }
        Ok(())
    }

    fn save_bool(&mut self, object: Value) {
        let truth = object == Value::TRUE;
        if self.proto >= 2 {
            self.write(&[if truth { NEWTRUE } else { NEWFALSE }]);
        } else {
            self.write(if truth { b"I01\n" } else { b"I00\n" });
        }
    }

    /// `save_long`.
    fn save_long(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        if let Some(value) = int::to_i64(object)
            && let Ok(value) = i32::try_from(value)
        {
            if self.bin {
                let data = value.to_le_bytes();
                if data[2] != 0 || data[3] != 0 {
                    self.write(&[BININT, data[0], data[1], data[2], data[3]]);
                } else if data[1] != 0 {
                    self.write(&[BININT2, data[0], data[1]]);
                } else {
                    self.write(&[BININT1, data[0]]);
                }
            } else {
                self.write(format!("I{value}\n").as_bytes());
            }
            return Ok(());
        }
        if self.proto >= 2 {
            let data = int::to_big(object).to_signed_bytes_le();
            if data.len() > 0x7fff_ffff {
                return Err(rt.raise(Exc::OverflowError, "int too large to pickle"));
            }
            if data.len() < 256 {
                self.write(&[LONG1, data.len() as u8]);
            } else {
                let mut header = [LONG4, 0, 0, 0, 0];
                header[1..].copy_from_slice(&(data.len() as u32).to_le_bytes());
                self.write(&header);
            }
            self.write(&data);
        } else {
            let text = int::repr(rt, object)?;
            let text = Gc::<string::Str>::downcast(text)
                .expect("int repr")
                .to_string();
            self.write(b"L");
            self.write(text.as_bytes());
            self.write(b"L\n");
        }
        Ok(())
    }

    /// `save_float`.
    fn save_float(&mut self, object: Value) {
        let number = object.as_f64();
        if self.bin {
            let mut data = [BINFLOAT; 9];
            data[1..].copy_from_slice(&number.to_be_bytes());
            self.write(&data);
        } else {
            self.write(b"F");
            self.write(float::repr_text(number).as_bytes());
            self.write(b"\n");
        }
    }

    /// `_save_bytes_data`.
    fn save_bytes_data(
        &mut self,
        rt: &mut Rt,
        object: Value,
        data: &[u8],
        payload: Option<Value>,
    ) -> PyResult<()> {
        let size = data.len();
        let mut header = [0u8; 9];
        let length = if size <= 0xff {
            header[0] = SHORT_BINBYTES;
            header[1] = size as u8;
            2
        } else if let Ok(size) = u32::try_from(size) {
            header[0] = BINBYTES;
            header[1..5].copy_from_slice(&size.to_le_bytes());
            5
        } else if self.proto >= 4 {
            header[0] = BINBYTES8;
            header[1..9].copy_from_slice(&(size as u64).to_le_bytes());
            9
        } else {
            return Err(rt.raise(
                Exc::OverflowError,
                "serializing a bytes object larger than 4 GiB requires pickle protocol 4 or higher",
            ));
        };
        self.write_bytes(rt, &header[..length], data, payload)?;
        self.memo_put(rt, object)
    }

    /// `save_bytes`.
    fn save_bytes(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        let data = bytes::as_bytes(&Gc::<bytes::Bytes>::downcast(object).expect("bytes")).to_vec();
        if self.proto >= 3 {
            return self.save_bytes_data(rt, object, &data, Some(object));
        }
        let reduce_value = if data.is_empty() {
            let bytes_type = rt.ty(BuiltinType::Bytes).value(rt);
            let empty = new_tuple(rt, &[])?;
            new_tuple(rt, &[bytes_type, empty])?
        } else {
            let points: Vec<u32> = data.iter().map(|&byte| u32::from(byte)).collect();
            let text = string::from_code_points(rt, &points)?;
            let latin1 = intern::intern_static(rt, "latin1")?;
            let arguments = new_tuple(rt, &[text, latin1])?;
            let encode = state(rt, &CODECS_ENCODE);
            new_tuple(rt, &[encode, arguments])?
        };
        self.save_reduce(rt, reduce_value, Some(object))
    }

    /// `_save_bytearray_data`.
    fn save_bytearray_data(
        &mut self,
        rt: &mut Rt,
        object: Value,
        data: &[u8],
        payload: Option<Value>,
    ) -> PyResult<()> {
        let mut header = [BYTEARRAY8; 9];
        header[1..].copy_from_slice(&(data.len() as u64).to_le_bytes());
        self.write_bytes(rt, &header, data, payload)?;
        self.memo_put(rt, object)
    }

    fn buffer_bytes(rt: &mut Rt, object: Value) -> PyResult<(Vec<u8>, bool, bool)> {
        let mut view = buffer::get(rt, object, buffer::BufferFlags::FULL_RO)?;
        let contiguous = view.c_contiguous() || view.f_contiguous();
        let readonly = view.readonly();
        let data = match view.as_slice() {
            Some(data) => data.to_vec(),
            None => view.to_vec()?,
        };
        Ok((data, readonly, contiguous))
    }

    /// `save_bytearray`.
    fn save_bytearray(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        let (data, _, _) = Self::buffer_bytes(rt, object)?;
        if self.proto >= 5 {
            return self.save_bytearray_data(rt, object, &data, Some(object));
        }
        let bytearray_type = rt.ty(BuiltinType::ByteArray).value(rt);
        let arguments = if data.is_empty() {
            new_tuple(rt, &[])?
        } else {
            let contents = bytes::from_bytes(rt, &data)?;
            new_tuple(rt, &[contents])?
        };
        let reduce_value = new_tuple(rt, &[bytearray_type, arguments])?;
        self.save_reduce(rt, reduce_value, Some(object))
    }

    /// `save_picklebuffer`.
    fn save_picklebuffer(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        if self.proto < 5 {
            return Err(pickling_error(
                rt,
                "PickleBuffer can only be pickled with protocol >= 5",
            ));
        }
        let (data, readonly, contiguous) = Self::buffer_bytes(rt, object)?;
        if !contiguous {
            return Err(pickling_error(
                rt,
                "PickleBuffer can not be pickled when pointing to a non-contiguous buffer",
            ));
        }
        let in_band = match self.buffer_callback {
            Some(callback) => {
                let result = rt.call(callback, &[object])?;
                number::truthy(rt, result)?
            }
            None => true,
        };
        if in_band {
            if readonly {
                self.save_bytes_data(rt, object, &data, None)
            } else {
                self.save_bytearray_data(rt, object, &data, None)
            }
        } else {
            self.write(&[NEXT_BUFFER]);
            if readonly {
                self.write(&[READONLY_BUFFER]);
            }
            Ok(())
        }
    }

    /// `save_unicode`.
    fn save_unicode(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        let text = Gc::<string::Str>::downcast(object).expect("str");
        if self.bin {
            // UTF-8 with surrogatepass: lone surrogates encode as three bytes.
            let mut data = Vec::with_capacity(string::len(text));
            for point in string::code_points(text) {
                push_utf8(&mut data, point);
            }
            let size = data.len();
            let mut header = [0u8; 9];
            let length = if size <= 0xff && self.proto >= 4 {
                header[0] = SHORT_BINUNICODE;
                header[1] = size as u8;
                2
            } else if let Ok(size) = u32::try_from(size) {
                header[0] = BINUNICODE;
                header[1..5].copy_from_slice(&size.to_le_bytes());
                5
            } else if self.proto >= 4 {
                header[0] = BINUNICODE8;
                header[1..9].copy_from_slice(&(size as u64).to_le_bytes());
                9
            } else {
                return Err(rt.raise(
                    Exc::OverflowError,
                    "serializing a string larger than 4 GiB requires pickle protocol 4 or higher",
                ));
            };
            self.write_bytes(rt, &header[..length], &data, None)?;
        } else {
            let data = raw_unicode_escape(text);
            self.write(b"V");
            self.write(&data);
            self.write(b"\n");
        }
        self.memo_put(rt, object)
    }

    /// `store_tuple_elements`.
    fn store_tuple_elements(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        let items = Gc::<tuple::Tuple>::downcast(object).expect("tuple");
        for index in 0..tuple::len(items) {
            let item = tuple::item(items, index);
            if self.save(rt, item, false).is_err() {
                return Err(add_note(rt, |rt| {
                    Ok(format!(
                        "when serializing {} item {index}",
                        qualified_type_name(rt, object)?
                    ))
                }));
            }
        }
        Ok(())
    }

    /// `save_tuple`.
    fn save_tuple(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        let length = tuple::len(Gc::<tuple::Tuple>::downcast(object).expect("tuple"));
        if length == 0 {
            if self.proto > 0 {
                self.write(&[EMPTY_TUPLE]);
            } else {
                self.write(&[MARK, TUPLE]);
            }
            return Ok(());
        }
        if length <= 3 && self.proto >= 2 {
            self.store_tuple_elements(rt, object)?;
            if self.memo_index(object).is_some() {
                for _ in 0..length {
                    self.write(&[POP]);
                }
                return self.memo_get(rt, object);
            }
            self.write(&[[EMPTY_TUPLE, TUPLE1, TUPLE2, TUPLE3][length]]);
            return self.memo_put(rt, object);
        }
        self.write(&[MARK]);
        self.store_tuple_elements(rt, object)?;
        if self.memo_index(object).is_some() {
            if self.bin {
                self.write(&[POP_MARK]);
            } else {
                for _ in 0..=length {
                    self.write(&[POP]);
                }
            }
            return self.memo_get(rt, object);
        }
        self.write(&[TUPLE]);
        self.memo_put(rt, object)
    }

    /// The note added when saving item `index` of `container` fails.
    fn item_note(rt: &mut Rt, container: Value, index: usize) -> objects::Raised {
        add_note(rt, |rt| {
            Ok(format!(
                "when serializing {} item {index}",
                qualified_type_name(rt, container)?
            ))
        })
    }

    /// The note added when saving the value of `key` in `container` fails.
    fn key_note(rt: &mut Rt, container: Value, key: Value) -> objects::Raised {
        add_note(rt, |rt| {
            Ok(format!(
                "when serializing {} item {}",
                qualified_type_name(rt, container)?,
                repr_text(rt, key)?
            ))
        })
    }

    /// `batch_list` over an iterator.
    fn batch_list(&mut self, rt: &mut Rt, iterator: Value, origin: Value) -> PyResult<()> {
        let mut total = 0;
        if self.proto == 0 {
            while let Some(item) = container::next(rt, iterator)? {
                if self.save(rt, item, false).is_err() {
                    return Err(Self::item_note(rt, origin, total));
                }
                self.write(&[APPEND]);
                total += 1;
            }
            return Ok(());
        }
        while let Some(first) = container::next(rt, iterator)? {
            let Some(mut item) = container::next(rt, iterator)? else {
                if self.save(rt, first, false).is_err() {
                    return Err(Self::item_note(rt, origin, total));
                }
                self.write(&[APPEND]);
                break;
            };
            self.write(&[MARK]);
            if self.save(rt, first, false).is_err() {
                return Err(Self::item_note(rt, origin, total));
            }
            total += 1;
            let mut count = 1;
            loop {
                if self.save(rt, item, false).is_err() {
                    return Err(Self::item_note(rt, origin, total));
                }
                total += 1;
                count += 1;
                if count == BATCHSIZE {
                    break;
                }
                match container::next(rt, iterator)? {
                    Some(next) => item = next,
                    None => break,
                }
            }
            self.write(&[APPENDS]);
            if count != BATCHSIZE {
                break;
            }
        }
        Ok(())
    }

    /// `batch_list_exact`.
    fn batch_list_exact(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        let items = Gc::<list::List>::downcast(object).expect("list");
        if list::len(items) == 1 {
            let item = list::item_at(items, 0).expect("one item");
            if self.save(rt, item, false).is_err() {
                return Err(Self::item_note(rt, object, 0));
            }
            self.write(&[APPEND]);
            return Ok(());
        }
        let mut total = 0;
        loop {
            let mut batch = 0;
            self.write(&[MARK]);
            while let Some(item) = list::item_at(items, total) {
                if self.save(rt, item, false).is_err() {
                    return Err(Self::item_note(rt, object, total));
                }
                total += 1;
                batch += 1;
                if batch == BATCHSIZE {
                    break;
                }
            }
            self.write(&[APPENDS]);
            if total >= list::len(items) {
                break;
            }
        }
        Ok(())
    }

    /// `save_list`.
    fn save_list(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        if self.fast {
            self.fast_enter(rt, object)?;
        }
        let result = self.save_list_body(rt, object);
        if self.fast {
            self.fast_leave(rt, object)?;
        }
        result
    }

    fn save_list_body(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        if self.bin {
            self.write(&[EMPTY_LIST]);
        } else {
            self.write(&[MARK, LIST]);
        }
        let length = list::len(Gc::<list::List>::downcast(object).expect("list"));
        self.memo_put(rt, object)?;
        if length == 0 {
            return Ok(());
        }
        rt.check_native_stack(RECURSION)?;
        if self.proto > 0 {
            self.batch_list_exact(rt, object)
        } else {
            let iterator = container::iter(rt, object)?;
            self.batch_list(rt, iterator, object)
        }
    }

    /// The `(key, value)` 2-tuple an items iterator produced.
    fn pair(rt: &mut Rt, item: Value) -> PyResult<(Value, Value)> {
        match Gc::<tuple::Tuple>::downcast(item).filter(|pair| tuple::len(*pair) == 2) {
            Some(pair) => Ok((tuple::item(pair, 0), tuple::item(pair, 1))),
            None => Err(rt.raise(Exc::TypeError, "dict items iterator must return 2-tuples")),
        }
    }

    fn save_pair(&mut self, rt: &mut Rt, origin: Value, key: Value, value: Value) -> PyResult<()> {
        self.save(rt, key, false)?;
        if self.save(rt, value, false).is_err() {
            return Err(Self::key_note(rt, origin, key));
        }
        Ok(())
    }

    /// `batch_dict` over an items iterator.
    fn batch_dict(&mut self, rt: &mut Rt, iterator: Value, origin: Value) -> PyResult<()> {
        if self.proto == 0 {
            while let Some(item) = container::next(rt, iterator)? {
                let (key, value) = Self::pair(rt, item)?;
                self.save_pair(rt, origin, key, value)?;
                self.write(&[SETITEM]);
            }
            return Ok(());
        }
        while let Some(first) = container::next(rt, iterator)? {
            let (first_key, first_value) = Self::pair(rt, first)?;
            let Some(mut item) = container::next(rt, iterator)? else {
                self.save_pair(rt, origin, first_key, first_value)?;
                self.write(&[SETITEM]);
                break;
            };
            self.write(&[MARK]);
            self.save_pair(rt, origin, first_key, first_value)?;
            let mut count = 1;
            loop {
                let (key, value) = Self::pair(rt, item)?;
                self.save_pair(rt, origin, key, value)?;
                count += 1;
                if count == BATCHSIZE {
                    break;
                }
                match container::next(rt, iterator)? {
                    Some(next) => item = next,
                    None => break,
                }
            }
            self.write(&[SETITEMS]);
            if count != BATCHSIZE {
                break;
            }
        }
        Ok(())
    }

    /// `batch_dict_exact`.
    fn batch_dict_exact(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        let mapping = Gc::<dict::Dict>::downcast(object).expect("dict");
        let size = dict::len(mapping);
        let mut cursor = 0;
        if size == 1 {
            let (key, value) = dict::next_item(mapping, &mut cursor).expect("one item");
            self.save_pair(rt, object, key, value)?;
            self.write(&[SETITEM]);
            return Ok(());
        }
        loop {
            let mut batch = 0;
            self.write(&[MARK]);
            while let Some((key, value)) = dict::next_item(mapping, &mut cursor) {
                self.save_pair(rt, object, key, value)?;
                batch += 1;
                if batch == BATCHSIZE {
                    break;
                }
            }
            self.write(&[SETITEMS]);
            if dict::len(mapping) != size {
                return Err(rt.raise(
                    Exc::RuntimeError,
                    "dictionary changed size during iteration",
                ));
            }
            if batch != BATCHSIZE {
                break;
            }
        }
        Ok(())
    }

    /// `save_dict` (exact dicts; subclasses go through `__reduce_ex__`).
    fn save_dict(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        if self.fast {
            self.fast_enter(rt, object)?;
        }
        let result = self.save_dict_body(rt, object);
        if self.fast {
            self.fast_leave(rt, object)?;
        }
        result
    }

    fn save_dict_body(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        if self.bin {
            self.write(&[EMPTY_DICT]);
        } else {
            self.write(&[MARK, DICT]);
        }
        self.memo_put(rt, object)?;
        if dict::len(Gc::<dict::Dict>::downcast(object).expect("dict")) == 0 {
            return Ok(());
        }
        rt.check_native_stack(RECURSION)?;
        if self.proto > 0 {
            self.batch_dict_exact(rt, object)
        } else {
            let items = super::call_method_named(rt, object, "items", &[])?;
            let iterator = container::iter(rt, items)?;
            self.batch_dict(rt, iterator, object)
        }
    }

    /// The items of a set or frozenset, as a fresh list (`PySequence_List`).
    fn set_items(rt: &mut Rt, object: Value) -> PyResult<Value> {
        let result = list::from_slice(rt, &[])?;
        list::extend(
            rt,
            Gc::<list::List>::downcast(result).expect("list"),
            object,
        )?;
        Ok(result)
    }

    /// `save_set`.
    fn save_set(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        if self.proto < 4 {
            let items = Self::set_items(rt, object)?;
            let set_type = rt.ty(BuiltinType::Set).value(rt);
            let arguments = new_tuple(rt, &[items])?;
            let reduce_value = new_tuple(rt, &[set_type, arguments])?;
            return self.save_reduce(rt, reduce_value, Some(object));
        }
        self.write(&[EMPTY_SET]);
        self.memo_put(rt, object)?;
        let items = Self::set_items(rt, object)?;
        let items = Gc::<list::List>::downcast(items).expect("list");
        let size = list::len(items);
        if size == 0 {
            return Ok(());
        }
        let mut index = 0;
        loop {
            let mut batch = 0;
            self.write(&[MARK]);
            while let Some(item) = list::item_at(items, index) {
                if self.save(rt, item, false).is_err() {
                    return Err(add_note(rt, |rt| {
                        Ok(format!(
                            "when serializing {} element",
                            qualified_type_name(rt, object)?
                        ))
                    }));
                }
                index += 1;
                batch += 1;
                if batch == BATCHSIZE {
                    break;
                }
            }
            self.write(&[ADDITEMS]);
            let current = container::len(rt, object)?;
            if current != size {
                return Err(rt.raise(Exc::RuntimeError, "set changed size during iteration"));
            }
            if batch != BATCHSIZE {
                break;
            }
        }
        Ok(())
    }

    /// `save_frozenset`.
    fn save_frozenset(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        if self.fast {
            self.fast_enter(rt, object)?;
        }
        let result = self.save_frozenset_body(rt, object);
        if self.fast {
            self.fast_leave(rt, object)?;
        }
        result
    }

    fn save_frozenset_body(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        if self.proto < 4 {
            let items = Self::set_items(rt, object)?;
            let frozenset_type = rt.ty(BuiltinType::FrozenSet).value(rt);
            let arguments = new_tuple(rt, &[items])?;
            let reduce_value = new_tuple(rt, &[frozenset_type, arguments])?;
            return self.save_reduce(rt, reduce_value, Some(object));
        }
        self.write(&[MARK]);
        let iterator = container::iter(rt, object)?;
        while let Some(item) = container::next(rt, iterator)? {
            if self.save(rt, item, false).is_err() {
                return Err(add_note(rt, |rt| {
                    Ok(format!(
                        "when serializing {} element",
                        qualified_type_name(rt, object)?
                    ))
                }));
            }
        }
        if self.memo_index(object).is_some() {
            self.write(&[POP_MARK]);
            return self.memo_get(rt, object);
        }
        self.write(&[FROZENSET]);
        self.memo_put(rt, object)
    }

    /// `fix_imports`: maps a Python 3 (module, name) to its Python 2 spelling.
    fn fix_imports(rt: &mut Rt, module_name: &mut Value, global_name: &mut Value) -> PyResult<()> {
        let key = new_tuple(rt, &[*module_name, *global_name])?;
        let names = state_dict(rt, &NAME_MAPPING_3TO2);
        if let Some(item) = dict::lookup(rt, names, key)? {
            let pair = Gc::<tuple::Tuple>::downcast(item).filter(|pair| tuple::len(*pair) == 2);
            let Some(pair) = pair else {
                return Err(rt.raise(
                    Exc::RuntimeError,
                    format!(
                        "_compat_pickle.REVERSE_NAME_MAPPING values should be 2-tuples, not {}",
                        rt.type_name(item)
                    ),
                ));
            };
            let (module, name) = (tuple::item(pair, 0), tuple::item(pair, 1));
            if Gc::<string::Str>::downcast(module).is_none()
                || Gc::<string::Str>::downcast(name).is_none()
            {
                return Err(rt.raise(
                    Exc::RuntimeError,
                    format!(
                        "_compat_pickle.REVERSE_NAME_MAPPING values should be pairs of str, not ({}, {})",
                        rt.type_name(module),
                        rt.type_name(name)
                    ),
                ));
            }
            *module_name = module;
            *global_name = name;
            return Ok(());
        }
        let imports = state_dict(rt, &IMPORT_MAPPING_3TO2);
        if let Some(item) = dict::lookup(rt, imports, *module_name)? {
            if Gc::<string::Str>::downcast(item).is_none() {
                return Err(rt.raise(
                    Exc::RuntimeError,
                    format!(
                        "_compat_pickle.REVERSE_IMPORT_MAPPING values should be strings, not {}",
                        rt.type_name(item)
                    ),
                ));
            }
            *module_name = item;
        }
        Ok(())
    }

    /// Encodes a module or global identifier for the `GLOBAL` opcode.
    fn identifier(&self, rt: &mut Rt, name: Value, kind: &str) -> PyResult<Vec<u8>> {
        let text = Gc::<string::Str>::downcast(name).expect("str identifier");
        if self.proto == 3 {
            let mut data = Vec::with_capacity(string::len(text));
            for point in string::code_points(text) {
                if (0xd800..=0xdfff).contains(&point) {
                    return self.identifier_error(rt, name, kind, "utf-8");
                }
                push_utf8(&mut data, point);
            }
            return Ok(data);
        }
        if string::is_ascii(text) {
            return Ok(string::code_points(text).map(|point| point as u8).collect());
        }
        self.identifier_error(rt, name, kind, "ascii")
    }

    fn identifier_error(
        &self,
        rt: &mut Rt,
        name: Value,
        kind: &str,
        encoding: &'static str,
    ) -> PyResult<Vec<u8>> {
        let text = Gc::<string::Str>::downcast(name).expect("str identifier");
        let encoding = intern::intern_static(rt, encoding)?;
        let Err(_) = string::encode(rt, text, encoding, Value::MISSING) else {
            unreachable!("identifier failed to encode");
        };
        let context = rt.take_exception();
        let message = format!(
            "can't pickle {kind} identifier {} using pickle protocol {}",
            repr_text(rt, name)?,
            self.proto
        );
        let class = state(rt, &PICKLING_ERROR);
        Err(raise_with_context(rt, class, &message, context))
    }

    /// `save_global`.
    fn save_global(&mut self, rt: &mut Rt, object: Value, name: Option<Value>) -> PyResult<()> {
        let mut global_name = if let Some(name) = name {
            name
        } else {
            let qualname = intern::intern_static(rt, "__qualname__")?;
            if let Some(name) = attribute::getattr_opt(rt, object, qualname)? {
                name
            } else {
                let key = intern::intern_static(rt, "__name__")?;
                attribute::getattr(rt, object, key)?
            }
        };
        let dotted_path = dotted_path(rt, global_name)?;
        if mangle_dotted_path(rt, dotted_path)? {
            global_name = join_dotted_path(rt, dotted_path)?;
        }
        let mut module_name = whichmodule(rt, object, global_name, dotted_path)?;
        if self.proto >= 2 {
            let key = new_tuple(rt, &[module_name, global_name])?;
            let registry = state_dict(rt, &EXTENSION_REGISTRY);
            if let Some(code_object) = dict::lookup(rt, registry, key)? {
                let code = number::index(rt, code_object)?;
                let code = int::to_i64(code).ok_or_else(|| {
                    rt.raise(
                        Exc::OverflowError,
                        "Python int too large to convert to C long",
                    )
                })?;
                if code <= 0 || code > 0x7fff_ffff {
                    return Err(rt.raise(
                        Exc::RuntimeError,
                        format!("extension code {code} is out of range"),
                    ));
                }
                let data = (code as u32).to_le_bytes();
                if code <= 0xff {
                    self.write(&[EXT1, data[0]]);
                } else if code <= 0xffff {
                    self.write(&[EXT2, data[0], data[1]]);
                } else {
                    self.write(&[EXT4, data[0], data[1], data[2], data[3]]);
                }
                return Ok(());
            }
        }
        if self.proto >= 4 {
            self.save(rt, module_name, false)?;
            self.save(rt, global_name, false)?;
            self.write(&[STACK_GLOBAL]);
        } else {
            let parts = Gc::<list::List>::downcast(dotted_path).expect("dotted path");
            let depth = list::len(parts);
            if depth > 1 {
                global_name = list::item_at(parts, 0).expect("first part");
            }
            let getattr = state(rt, &GETATTR);
            for _ in 1..depth {
                self.save(rt, getattr, false)?;
                if self.proto < 2 {
                    self.write(&[MARK]);
                }
            }
            self.write(&[GLOBAL]);
            if self.proto < 3 && self.fix_imports {
                Self::fix_imports(rt, &mut module_name, &mut global_name)?;
            }
            let module_data = self.identifier(rt, module_name, "module")?;
            self.write(&module_data);
            self.write(b"\n");
            let global_data = self.identifier(rt, global_name, "global")?;
            self.write(&global_data);
            self.write(b"\n");
            let pair_op = if self.proto < 2 { TUPLE } else { TUPLE2 };
            for index in 1..depth {
                let part = list::item_at(parts, index).expect("path part");
                self.save(rt, part, false)?;
                self.write(&[pair_op, REDUCE]);
            }
        }
        self.memo_put(rt, object)
    }

    /// `save_type`.
    fn save_type(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        let singleton = if object == rt.ty(BuiltinType::NoneType).value(rt) {
            Some(Value::NONE)
        } else if object == rt.ty(BuiltinType::Ellipsis).value(rt) {
            Some(Value::ELLIPSIS)
        } else if object == rt.ty(BuiltinType::NotImplementedType).value(rt) {
            Some(Value::NOT_IMPLEMENTED)
        } else {
            None
        };
        let Some(singleton) = singleton else {
            return self.save_global(rt, object, None);
        };
        let type_type = rt.ty(BuiltinType::Type).value(rt);
        let arguments = new_tuple(rt, &[singleton])?;
        let reduce_value = new_tuple(rt, &[type_type, arguments])?;
        self.save_reduce(rt, reduce_value, Some(object))
    }

    /// `save_pers`: true when a persistent id was written.
    fn save_pers(&mut self, rt: &mut Rt, object: Value, function: Value) -> PyResult<bool> {
        let pid = rt.call(function, &[object])?;
        if pid.is_none() {
            return Ok(false);
        }
        if self.bin {
            self.save(rt, pid, true)?;
            self.write(&[BINPERSID]);
        } else {
            let text = str_text(rt, pid)?;
            if !text.is_ascii() {
                return Err(pickling_error(
                    rt,
                    "persistent IDs in protocol 0 must be ASCII strings",
                ));
            }
            self.write(b"P");
            self.write(text.as_bytes());
            self.write(b"\n");
        }
        Ok(true)
    }

    /// The note context for a reduce failure: `when serializing T <what>`.
    fn reduce_note(rt: &mut Rt, object: Option<Value>, what: &'static str) -> objects::Raised {
        let object = object.unwrap_or(Value::NONE);
        add_note(rt, |rt| {
            Ok(format!(
                "when serializing {} {what}",
                qualified_type_name(rt, object)?
            ))
        })
    }

    fn reduce_type_error(
        rt: &mut Rt,
        position: &str,
        expected: &str,
        value: Value,
    ) -> objects::Raised {
        let message = match qualified_type_name(rt, value) {
            Ok(type_name) => format!(
                "{position} item of the tuple returned by __reduce__ must be {expected}, not {type_name}"
            ),
            Err(raised) => return raised,
        };
        pickling_error(rt, &message)
    }

    /// `save_reduce`.
    fn save_reduce(&mut self, rt: &mut Rt, args: Value, object: Option<Value>) -> PyResult<()> {
        let arguments = Gc::<tuple::Tuple>::downcast(args).expect("reduce tuple");
        let size = tuple::len(arguments);
        if !(2..=6).contains(&size) {
            return Err(pickling_error(
                rt,
                "tuple returned by __reduce__ must contain 2 through 6 elements",
            ));
        }
        let get = |index: usize| {
            if index < size {
                tuple::item(arguments, index)
            } else {
                Value::NONE
            }
        };
        let mut callable_value = get(0);
        let argtup = get(1);
        let state_value = get(2);
        let listitems = get(3);
        let dictitems = get(4);
        let state_setter = get(5);
        if !callable(rt, callable_value) {
            return Err(Self::reduce_type_error(
                rt,
                "first",
                "callable",
                callable_value,
            ));
        }
        if Gc::<tuple::Tuple>::downcast(argtup).is_none() {
            return Err(Self::reduce_type_error(rt, "second", "a tuple", argtup));
        }
        if !listitems.is_none() && !is_iterator(rt, listitems) {
            return Err(Self::reduce_type_error(
                rt,
                "fourth",
                "an iterator",
                listitems,
            ));
        }
        if !dictitems.is_none() && !is_iterator(rt, dictitems) {
            return Err(Self::reduce_type_error(
                rt,
                "fifth",
                "an iterator",
                dictitems,
            ));
        }
        if !state_setter.is_none() && !callable(rt, state_setter) {
            return Err(Self::reduce_type_error(
                rt,
                "sixth",
                "callable",
                state_setter,
            ));
        }
        let (mut use_newobj, mut use_newobj_ex) = (false, false);
        if self.proto >= 2 {
            let key = intern::intern_static(rt, "__name__")?;
            if let Some(name) = attribute::getattr_opt(rt, callable_value, key)?
                && let Some(name) = Gc::<string::Str>::downcast(name)
            {
                let name = name.to_string();
                use_newobj_ex = name == "__newobj_ex__";
                use_newobj = !use_newobj_ex && name == "__newobj__";
            }
        }
        let argtup_tuple = Gc::<tuple::Tuple>::downcast(argtup).expect("checked tuple");
        if use_newobj_ex {
            if tuple::len(argtup_tuple) != 3 {
                return Err(pickling_error(
                    rt,
                    &format!(
                        "__newobj_ex__ expected 3 arguments, got {}",
                        tuple::len(argtup_tuple)
                    ),
                ));
            }
            let class = tuple::item(argtup_tuple, 0);
            let class_args = tuple::item(argtup_tuple, 1);
            let class_kwargs = tuple::item(argtup_tuple, 2);
            for (value, ok, ordinal, expected) in [
                (
                    class,
                    Gc::<Type>::downcast(class).is_some(),
                    "first",
                    "a class",
                ),
                (
                    class_args,
                    Gc::<tuple::Tuple>::downcast(class_args).is_some(),
                    "second",
                    "a tuple",
                ),
                (
                    class_kwargs,
                    Gc::<dict::Dict>::downcast(class_kwargs).is_some(),
                    "third",
                    "a dict",
                ),
            ] {
                if !ok {
                    let type_name = qualified_type_name(rt, value)?;
                    return Err(pickling_error(
                        rt,
                        &format!(
                            "{ordinal} argument to __newobj_ex__() must be {expected}, not {type_name}"
                        ),
                    ));
                }
            }
            if self.proto >= 4 {
                if self.save(rt, class, false).is_err() {
                    return Err(Self::reduce_note(rt, object, "class"));
                }
                if self.save(rt, class_args, false).is_err()
                    || self.save(rt, class_kwargs, false).is_err()
                {
                    return Err(Self::reduce_note(rt, object, "__new__ arguments"));
                }
                self.write(&[NEWOBJ_EX]);
            } else {
                let new_key = intern::intern_static(rt, "__new__")?;
                let class_new = attribute::getattr(rt, class, new_key)?;
                let positional = Gc::<tuple::Tuple>::downcast(class_args).expect("tuple");
                let keywords = Gc::<dict::Dict>::downcast(class_kwargs).expect("dict");
                let mut call_args = vec![class_new, class];
                call_args.extend_from_slice(tuple::as_slice(&positional));
                let mut names = Vec::new();
                let mut cursor = 0;
                while let Some((key, value)) = dict::next_item(keywords, &mut cursor) {
                    names.push(key);
                    call_args.push(value);
                }
                let kwnames = if names.is_empty() {
                    Value::NONE
                } else {
                    new_tuple(rt, &names)?
                };
                let call_args = new_tuple(rt, &call_args)?;
                let partial = state(rt, &PARTIAL);
                let call_tuple = Gc::<tuple::Tuple>::downcast(call_args).expect("tuple");
                callable_value = rt.call_kw(partial, tuple::as_slice(&call_tuple), kwnames)?;
                let empty = new_tuple(rt, &[])?;
                if self.save(rt, callable_value, false).is_err()
                    || self.save(rt, empty, false).is_err()
                {
                    return Err(Self::reduce_note(rt, object, "reconstructor"));
                }
                self.write(&[REDUCE]);
            }
        } else if use_newobj {
            if tuple::len(argtup_tuple) < 1 {
                return Err(pickling_error(
                    rt,
                    &format!(
                        "__newobj__ expected at least 1 argument, got {}",
                        tuple::len(argtup_tuple)
                    ),
                ));
            }
            let class = tuple::item(argtup_tuple, 0);
            if Gc::<Type>::downcast(class).is_none() {
                let type_name = qualified_type_name(rt, class)?;
                return Err(pickling_error(
                    rt,
                    &format!("first argument to __newobj__() must be a class, not {type_name}"),
                ));
            }
            if let Some(object) = object {
                let class_key = intern::intern_static(rt, "__class__")?;
                let object_class = match attribute::getattr_opt(rt, object, class_key)? {
                    Some(class) => class,
                    None => rt.type_of(object).value(rt),
                };
                if object_class != class {
                    let message = format!(
                        "first argument to __newobj__() must be {}, not {}",
                        repr_text(rt, object_class)?,
                        repr_text(rt, class)?
                    );
                    return Err(pickling_error(rt, &message));
                }
            }
            if self.save(rt, class, false).is_err() {
                return Err(Self::reduce_note(rt, object, "class"));
            }
            let rest = tuple::as_slice(&argtup_tuple)[1..].to_vec();
            let rest = new_tuple(rt, &rest)?;
            if self.save(rt, rest, false).is_err() {
                return Err(Self::reduce_note(rt, object, "__new__ arguments"));
            }
            self.write(&[NEWOBJ]);
        } else {
            if self.save(rt, callable_value, false).is_err() {
                return Err(Self::reduce_note(rt, object, "reconstructor"));
            }
            if self.save(rt, argtup, false).is_err() {
                return Err(Self::reduce_note(rt, object, "reconstructor arguments"));
            }
            self.write(&[REDUCE]);
        }
        if let Some(object) = object {
            if self.memo_index(object).is_some() {
                self.write(&[POP]);
                return self.memo_get(rt, object);
            }
            self.memo_put(rt, object)?;
        }
        let origin = object.unwrap_or(Value::NONE);
        if !listitems.is_none() {
            self.batch_list(rt, listitems, origin)?;
        }
        if !dictitems.is_none() {
            self.batch_dict(rt, dictitems, origin)?;
        }
        if !state_value.is_none() {
            if state_setter.is_none() {
                if self.save(rt, state_value, false).is_err() {
                    return Err(Self::reduce_note(rt, object, "state"));
                }
                self.write(&[BUILD]);
            } else {
                if self.save(rt, state_setter, false).is_err() {
                    return Err(Self::reduce_note(rt, object, "state setter"));
                }
                self.save(rt, origin, false)?;
                if self.save(rt, state_value, false).is_err() {
                    return Err(Self::reduce_note(rt, object, "state"));
                }
                self.write(&[TUPLE2, REDUCE, POP]);
            }
        }
        Ok(())
    }

    /// `save`.
    fn save(&mut self, rt: &mut Rt, object: Value, pers_save: bool) -> PyResult<()> {
        self.boundary(rt)?;
        if !pers_save
            && let Some(function) = self.persistent_id
            && self.save_pers(rt, object, function)?
        {
            return Ok(());
        }
        if object.is_none() {
            self.write(&[NONE]);
            return Ok(());
        }
        if object == Value::TRUE || object == Value::FALSE {
            self.save_bool(object);
            return Ok(());
        }
        if rt.is_exact(object, BuiltinType::Int) {
            return self.save_long(rt, object);
        }
        if object.is_float() {
            self.save_float(object);
            return Ok(());
        }
        if self.memo_index(object).is_some() {
            return self.memo_get(rt, object);
        }
        if rt.is_exact(object, BuiltinType::Bytes) {
            return self.save_bytes(rt, object);
        }
        if rt.is_exact(object, BuiltinType::Str) {
            return self.save_unicode(rt, object);
        }
        rt.check_native_stack(RECURSION)?;
        let ty = rt.type_of(object);
        for (builtin, saver) in [
            (
                BuiltinType::Dict,
                Self::save_dict as fn(&mut Self, &mut Rt, Value) -> PyResult<()>,
            ),
            (BuiltinType::Set, Self::save_set),
            (BuiltinType::FrozenSet, Self::save_frozenset),
            (BuiltinType::List, Self::save_list),
            (BuiltinType::Tuple, Self::save_tuple),
            (BuiltinType::ByteArray, Self::save_bytearray),
        ] {
            if ty == rt.ty(builtin) {
                return saver(self, rt, object);
            }
        }
        if ty == registered(rt, &PICKLE_BUFFER_TYPE) {
            return self.save_picklebuffer(rt, object);
        }
        let mut reduce_value = None;
        if let Some(reducer) = self.reducer_override {
            let value = rt.call(reducer, &[object])?;
            if !value.is_not_implemented() {
                reduce_value = Some(value);
            }
        }
        let reduce_value = if let Some(value) = reduce_value {
            value
        } else {
            if ty == rt.ty(BuiltinType::Type) {
                return self.save_type(rt, object);
            }
            if ty == rt.ty(BuiltinType::Function) {
                return self.save_global(rt, object, None);
            }
            let type_value = ty.value(rt);
            let reduce_function = match self.dispatch_table {
                None => {
                    let table = state_dict(rt, &DISPATCH_TABLE);
                    dict::lookup(rt, table, type_value)?
                }
                Some(table) => match container::getitem(rt, table, type_value) {
                    Ok(function) => Some(function),
                    Err(_) if rt.catch(Exc::KeyError) => None,
                    Err(raised) => return Err(raised),
                },
            };
            if let Some(function) = reduce_function {
                rt.call(function, &[object])?
            } else if Gc::<Type>::downcast(object).is_some() {
                return self.save_global(rt, object, None);
            } else {
                let reduce_ex = intern::intern_static(rt, "__reduce_ex__")?;
                if let Some(method) = attribute::getattr_opt(rt, object, reduce_ex)? {
                    let protocol = Value::int(i64::from(self.proto)).expect("small int");
                    rt.call(method, &[protocol])?
                } else {
                    let reduce = intern::intern_static(rt, "__reduce__")?;
                    let Some(method) = attribute::getattr_opt(rt, object, reduce)? else {
                        let type_name = qualified_type_name(rt, object)?;
                        return Err(pickling_error(
                            rt,
                            &format!("Can't pickle {type_name} object"),
                        ));
                    };
                    rt.call(method, &[])?
                }
            }
        };
        if Gc::<string::Str>::downcast(reduce_value).is_some() {
            return self.save_global(rt, object, Some(reduce_value));
        }
        if Gc::<tuple::Tuple>::downcast(reduce_value).is_none() {
            let type_name = qualified_type_name(rt, reduce_value)?;
            let _pending = pickling_error(
                rt,
                &format!("__reduce__ must return a string or tuple, not {type_name}"),
            );
            return Err(Self::reduce_note(rt, Some(object), "object"));
        }
        if self.save_reduce(rt, reduce_value, Some(object)).is_err() {
            return Err(Self::reduce_note(rt, Some(object), "object"));
        }
        Ok(())
    }

    /// `dump`: header, the object, `STOP` and the final frame.
    fn dump(&mut self, rt: &mut Rt, object: Value) -> PyResult<()> {
        if self.proto >= 2 {
            self.write(&[PROTO, self.proto]);
            if self.proto >= 4 {
                self.framing = true;
            }
        }
        let result = self.save(rt, object, false).map(|()| {
            self.write(&[STOP]);
            self.commit_frame();
        });
        self.framing = false;
        result
    }
}

/// Appends the generalised UTF-8 encoding of `point` (surrogates included).
fn push_utf8(out: &mut Vec<u8>, point: u32) {
    match point {
        0..=0x7f => out.push(point as u8),
        0x80..=0x7ff => out.extend([0xc0 | (point >> 6) as u8, 0x80 | (point & 0x3f) as u8]),
        0x800..=0xffff => out.extend([
            0xe0 | (point >> 12) as u8,
            0x80 | ((point >> 6) & 0x3f) as u8,
            0x80 | (point & 0x3f) as u8,
        ]),
        _ => out.extend([
            0xf0 | (point >> 18) as u8,
            0x80 | ((point >> 12) & 0x3f) as u8,
            0x80 | ((point >> 6) & 0x3f) as u8,
            0x80 | (point & 0x3f) as u8,
        ]),
    }
}

/// `raw_unicode_escape`, which also escapes backslash, NUL, CR, LF and 0x1a.
fn raw_unicode_escape(text: Gc<string::Str>) -> Vec<u8> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = Vec::with_capacity(string::len(text));
    for point in string::code_points(text) {
        if point >= 0x1_0000 {
            out.extend_from_slice(b"\\U");
            for shift in (0..8).rev() {
                out.push(HEX[((point >> (shift * 4)) & 0xf) as usize]);
            }
        } else if point >= 256 || matches!(point, 0x5c | 0 | 0x0a | 0x0d | 0x1a) {
            out.extend_from_slice(b"\\u");
            for shift in (0..4).rev() {
                out.push(HEX[((point >> (shift * 4)) & 0xf) as usize]);
            }
        } else {
            out.push(point as u8);
        }
    }
    out
}

/// `get_dotted_path`: `name.split('.')` as a list of strings.
fn dotted_path(rt: &mut Rt, name: Value) -> PyResult<Value> {
    let result = list::from_slice(rt, &[])?;
    let parts = Gc::<list::List>::downcast(result).expect("list");
    let text = Gc::<string::Str>::downcast(name).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!(
                "descriptor 'split' for 'str' objects doesn't apply to a '{}' object",
                rt.type_name(name)
            ),
        )
    })?;
    let points: Vec<u32> = string::code_points(text).collect();
    for part in points.split(|&point| point == u32::from(b'.')) {
        let part = string::from_code_points(rt, part)?;
        list::append(rt, parts, part)?;
    }
    Ok(result)
}

/// `_Py_Mangle(parent, name)` for a private `name` (`__x`, not `__x__`, no dot): the
/// parent's name without leading underscores, prefixed by `_`; `None` when unchanged.
fn mangled(parent: &[u32], name: &[u32]) -> Option<Vec<u32>> {
    let underscore = u32::from(b'_');
    let private = name.len() > 2
        && name[0] == underscore
        && name[1] == underscore
        && !(name[name.len() - 1] == underscore && name[name.len() - 2] == underscore)
        && !name.contains(&u32::from(b'.'));
    if !private {
        return None;
    }
    let stripped: &[u32] = {
        let start = parent.iter().position(|&point| point != underscore)?;
        &parent[start..]
    };
    let mut result = Vec::with_capacity(1 + stripped.len() + name.len());
    result.push(underscore);
    result.extend_from_slice(stripped);
    result.extend_from_slice(name);
    Some(result)
}

/// `mangle_dotted_path` (CPython 3.15): mangles private components by their parents;
/// true when something changed.
fn mangle_dotted_path(rt: &mut Rt, path: Value) -> PyResult<bool> {
    let parts = Gc::<list::List>::downcast(path).expect("dotted path");
    let mut changed = false;
    for index in (1..list::len(parts)).rev() {
        let name = list::item_at(parts, index);
        let parent = list::item_at(parts, index - 1);
        let (Some(name), Some(parent)) = (name, parent) else {
            continue;
        };
        let name_points: Vec<u32> =
            string::code_points(Gc::<string::Str>::downcast(name).expect("str part")).collect();
        let parent_points: Vec<u32> =
            string::code_points(Gc::<string::Str>::downcast(parent).expect("str part")).collect();
        if let Some(points) = mangled(&parent_points, &name_points) {
            let value = string::from_code_points(rt, &points)?;
            let position = Value::int(index as i64).expect("path index");
            list::setitem(rt, parts, position, value)?;
            changed = true;
        }
    }
    Ok(changed)
}

/// `'.'.join(path)`.
fn join_dotted_path(rt: &mut Rt, path: Value) -> PyResult<Value> {
    let parts = Gc::<list::List>::downcast(path).expect("dotted path");
    let mut points = Vec::new();
    for index in 0..list::len(parts) {
        if index > 0 {
            points.push(u32::from(b'.'));
        }
        let part = list::item_at(parts, index).expect("path part");
        points.extend(string::code_points(
            Gc::<string::Str>::downcast(part).expect("str part"),
        ));
    }
    string::from_code_points(rt, &points)
}

/// `getattribute`: follows `path`, returning `None` on a missing attribute unless `raises`.
fn get_attribute(
    rt: &mut Rt,
    mut object: Value,
    path: Value,
    raises: bool,
) -> PyResult<Option<Value>> {
    let parts = Gc::<list::List>::downcast(path).expect("dotted path");
    let mut index = 0;
    while let Some(name) = list::item_at(parts, index) {
        if raises {
            object = attribute::getattr(rt, object, name)?;
        } else {
            match attribute::getattr_opt(rt, object, name)? {
                Some(next) => object = next,
                None => return Ok(None),
            }
        }
        index += 1;
    }
    Ok(Some(object))
}

/// `_checkmodule`: whether `module` (named `module_name`) holds `global` at `path`.
fn check_module(
    rt: &mut Rt,
    module_name: Value,
    module: Value,
    global: Value,
    path: Value,
) -> PyResult<bool> {
    if module.is_none() {
        return Ok(false);
    }
    if Gc::<string::Str>::downcast(module_name).is_some_and(|name| name.to_string() == "__main__") {
        return Ok(false);
    }
    Ok(get_attribute(rt, module, path, false)? == Some(global))
}

/// `whichmodule`: the name of the module `global` is importable from.
fn whichmodule(rt: &mut Rt, global: Value, global_name: Value, path: Value) -> PyResult<Value> {
    let parts = Gc::<list::List>::downcast(path).expect("dotted path");
    let mut index = 0;
    while let Some(part) = list::item_at(parts, index) {
        if Gc::<string::Str>::downcast(part).is_some_and(|part| part.to_string() == "<locals>") {
            let message = format!("Can't pickle local object {}", repr_text(rt, global)?);
            return Err(pickling_error(rt, &message));
        }
        index += 1;
    }
    let module_key = intern::intern_static(rt, "__module__")?;
    let mut module_name = attribute::getattr_opt(rt, global, module_key)?.unwrap_or(Value::NONE);
    if module_name.is_none() {
        let modules = vm(rt).modules();
        let mut found = None;
        if let Some(modules) = Gc::<dict::Dict>::exact(modules) {
            let mut cursor = 0;
            while let Some((name, module)) = dict::next_item(modules, &mut cursor) {
                if check_module(rt, name, module, global, path)? {
                    found = Some(name);
                    break;
                }
            }
        } else {
            let iterator = container::iter(rt, modules)?;
            while let Some(name) = container::next(rt, iterator)? {
                let module = container::getitem(rt, modules, name)?;
                if check_module(rt, name, module, global, path)? {
                    found = Some(name);
                    break;
                }
            }
        }
        module_name = match found {
            Some(name) => name,
            None => intern::intern_static(rt, "__main__")?,
        };
    }
    let module = match import_module(rt, module_name) {
        Ok(module) => module,
        Err(raised) => {
            if rt.pending_matches(Exc::ImportError) || rt.pending_matches(Exc::ValueError) {
                let context = rt.take_exception();
                let message = format!(
                    "Can't pickle {}: {}",
                    repr_text(rt, global)?,
                    str_text(rt, context)?
                );
                let class = state(rt, &PICKLING_ERROR);
                return Err(raise_with_context(rt, class, &message, context));
            }
            return Err(raised);
        }
    };
    let actual = match get_attribute(rt, module, path, true) {
        Ok(actual) => actual.expect("raising lookup"),
        Err(raised) => {
            if rt.pending_matches(Exc::AttributeError) {
                let context = rt.take_exception();
                let message = format!(
                    "Can't pickle {}: it's not found as {}.{}",
                    repr_text(rt, global)?,
                    str_text(rt, module_name)?,
                    str_text(rt, global_name)?
                );
                let class = state(rt, &PICKLING_ERROR);
                return Err(raise_with_context(rt, class, &message, context));
            }
            return Err(raised);
        }
    };
    if actual != global {
        let message = format!(
            "Can't pickle {}: it's not the same object as {}.{}",
            repr_text(rt, global)?,
            str_text(rt, module_name)?,
            str_text(rt, global_name)?
        );
        return Err(pickling_error(rt, &message));
    }
    Ok(module_name)
}

/// `_Pickler_SetProtocol`: the protocol number for a `protocol` argument.
fn protocol_number(rt: &mut Rt, protocol: Value) -> PyResult<u8> {
    if protocol.is_missing() || protocol.is_none() {
        return Ok(HIGHEST_PROTOCOL as u8);
    }
    let value = number::index(rt, protocol)?;
    let value = int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })?;
    if value < 0 {
        return Ok(HIGHEST_PROTOCOL as u8);
    }
    if value > HIGHEST_PROTOCOL {
        return Err(rt.raise(
            Exc::ValueError,
            format!("pickle protocol must be <= {HIGHEST_PROTOCOL}"),
        ));
    }
    Ok(value as u8)
}

/// `_Pickler_SetBufferCallback`.
fn buffer_callback(rt: &mut Rt, callback: Value, proto: u8) -> PyResult<Option<Value>> {
    if callback.is_missing() || callback.is_none() {
        return Ok(None);
    }
    if proto < 5 {
        return Err(rt.raise(Exc::ValueError, "buffer_callback needs protocol >= 5"));
    }
    Ok(Some(callback))
}

/// `_Pickler_SetOutputStream`.
fn output_stream(rt: &mut Rt, file: Value) -> PyResult<Value> {
    let key = intern::intern_static(rt, "write")?;
    attribute::getattr_opt(rt, file, key)?
        .ok_or_else(|| rt.raise(Exc::TypeError, "file must have a 'write' attribute"))
}

static PERSISTENT_ID: MethodDef =
    MethodDef::method("persistent_id", NativeFn::OneArg(default_persistent_id))
        .with_doc("persistent_id($self, obj, /)\n--\n\n");

const fn default_persistent_id(_: &mut Rt, _: Value, _: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}

/// The `persistent_id` a dump uses: an assigned attribute, else the (possibly overridden)
/// method, with the default method treated as absent.
fn resolve_persistent_id(rt: &mut Rt, pickler: Value) -> PyResult<Option<Value>> {
    let assigned = field(rt, pickler, PERSISTENT_ID_ATTR);
    if !assigned.is_missing() {
        return Ok(Some(assigned));
    }
    let key = intern::intern_static(rt, "persistent_id")?;
    let function = attribute::getattr(rt, pickler, key)?;
    if descr::native_def(function).is_some_and(|def| core::ptr::eq(def, &PERSISTENT_ID)) {
        return Ok(None);
    }
    Ok(Some(function))
}

fn new_save(rt: &mut Rt, pickler: Value, write: Option<Value>) -> PyResult<Save> {
    let data = payload(&pickler);
    let proto = data.proto.get();
    let fix_imports = data.fix_imports.get();
    let bin = field(rt, pickler, BIN);
    let fast = field(rt, pickler, FAST);
    let dispatch = field(rt, pickler, DISPATCH);
    let callback = field(rt, pickler, BUFFER_CALLBACK);
    let persistent_id = resolve_persistent_id(rt, pickler)?;
    let key = intern::intern_static(rt, "reducer_override")?;
    let reducer_override = attribute::getattr_opt(rt, pickler, key)?;
    Ok(Save {
        pickler,
        proto,
        bin: bin.as_int() != 0,
        fast: fast.as_int() != 0,
        framing: false,
        fix_imports,
        write,
        persistent_id,
        reducer_override,
        dispatch_table: (!dispatch.is_missing()).then_some(dispatch),
        buffer_callback: (!callback.is_none()).then_some(callback),
        fast_nesting: 0,
        fast_memo: None,
        out: Vec::with_capacity(4096),
        frame_start: None,
    })
}

/// Allocates a `Pickler` (or subclass) instance with an empty memo.
fn allocate(rt: &mut Rt, class: Gc<Type>) -> PyResult<Value> {
    let pickler = native::alloc(rt, class, PicklerObject::default())?;
    for (index, value) in [
        (WRITE, Value::MISSING),
        (DISPATCH, Value::MISSING),
        (BUFFER_CALLBACK, Value::NONE),
        (PERSISTENT_ID_ATTR, Value::MISSING),
        (BIN, Value::int(0).expect("zero")),
        (FAST, Value::int(0).expect("zero")),
    ] {
        set_field(rt, pickler, index, value);
    }
    Ok(pickler)
}

/// Sets the protocol, `bin` and `fix_imports` of a pickler.
fn configure(rt: &mut Rt, pickler: Value, protocol: Value, fix_imports: bool) -> PyResult<u8> {
    let proto = protocol_number(rt, protocol)?;
    let data = payload(&pickler);
    data.proto.set(proto);
    data.fix_imports.set(fix_imports && proto < 3);
    set_field(
        rt,
        pickler,
        BIN,
        Value::int(i64::from(proto > 0)).expect("small int"),
    );
    Ok(proto)
}

/// `_pickle.dump` (with `file`) and `_pickle.dumps` (without).
pub(super) fn dump_function(
    rt: &mut Rt,
    object: Value,
    file: Option<Value>,
    protocol: Value,
    fix_imports: bool,
    callback: Value,
) -> PyResult<Value> {
    let class = registered(rt, &PICKLER_TYPE);
    let pickler = allocate(rt, class)?;
    let proto = configure(rt, pickler, protocol, fix_imports)?;
    let write = match file {
        Some(file) => Some(output_stream(rt, file)?),
        None => None,
    };
    if let Some(callback) = buffer_callback(rt, callback, proto)? {
        set_field(rt, pickler, BUFFER_CALLBACK, callback);
    }
    let mut save = new_save(rt, pickler, write)?;
    save.dump(rt, object)?;
    if write.is_some() {
        save.flush_to_file(rt)?;
        return Ok(Value::NONE);
    }
    bytes::from_bytes(rt, &save.out)
}

fn pickler_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("__new__ class");
    allocate(rt, class)
}

fn pickler_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [file, protocol, fix_imports, callback] = bind(
        rt,
        "Pickler",
        ["file", "protocol", "fix_imports", "buffer_callback"],
        0,
        4,
        1,
        args,
        kwnames,
    )?;
    let fix_imports = bool_argument(rt, fix_imports, true)?;
    let data = payload(&this);
    if data.running.get() {
        return Err(rt.raise(Exc::RuntimeError, "Pickler object is already used"));
    }
    if !field(rt, this, WRITE).is_missing() {
        data.memo.borrow_mut().entries.clear();
        for (index, value) in [
            (WRITE, Value::MISSING),
            (DISPATCH, Value::MISSING),
            (BUFFER_CALLBACK, Value::NONE),
            (PERSISTENT_ID_ATTR, Value::MISSING),
        ] {
            set_field(rt, this, index, value);
        }
    }
    let proto = configure(rt, this, protocol, fix_imports)?;
    let write = output_stream(rt, file)?;
    set_field(rt, this, WRITE, write);
    if let Some(callback) = buffer_callback(rt, callback, proto)? {
        set_field(rt, this, BUFFER_CALLBACK, callback);
    }
    set_field(rt, this, FAST, Value::int(0).expect("zero"));
    if field(rt, this, DISPATCH).is_missing() {
        let key = intern::intern_static(rt, "dispatch_table")?;
        if let Some(table) = attribute::getattr_opt(rt, this, key)? {
            set_field(rt, this, DISPATCH, table);
        }
    }
    Ok(Value::NONE)
}

fn pickler_dump(rt: &mut Rt, this: Value, object: Value) -> PyResult<Value> {
    let write = field(rt, this, WRITE);
    if write.is_missing() {
        let message = format!(
            "Pickler.__init__() was not called by {}.__init__()",
            rt.type_name(this)
        );
        return Err(pickling_error(rt, &message));
    }
    let data = payload(&this);
    if data.running.get() {
        return Err(rt.raise(Exc::RuntimeError, "Pickler object is already used"));
    }
    data.running.set(true);
    let result = new_save(rt, this, Some(write)).and_then(|mut save| {
        save.dump(rt, object)?;
        save.flush_to_file(rt)
    });
    payload(&this).running.set(false);
    result.map(|()| Value::NONE)
}

fn pickler_clear_memo(_: &mut Rt, this: Value) -> PyResult<Value> {
    payload(&this).memo.borrow_mut().entries.clear();
    Ok(Value::NONE)
}

fn pickler_sizeof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let entries = payload(&this).memo.borrow().entries.capacity();
    let size = 136 + entries * 16 + 4096 + 33;
    int::from_i64(rt, size as i64)
}

fn get_persistent_id(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let assigned = field(rt, this, PERSISTENT_ID_ATTR);
    if !assigned.is_missing() {
        return Ok(assigned);
    }
    descr::new_native_function(rt, &PERSISTENT_ID, this)
}

fn set_persistent_id(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    set_field(
        rt,
        this,
        PERSISTENT_ID_ATTR,
        value.unwrap_or(Value::MISSING),
    );
    Ok(())
}

fn int_member(rt: &mut Rt, this: Value, index: usize, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "can't delete numeric/char attribute"));
    };
    let value = number::index(rt, value)?;
    let value = int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })?;
    let stored = if let Ok(value) = i32::try_from(value) {
        value
    } else {
        rt.warn(Exc::RuntimeWarning, "Truncation of value to int", 1)?;
        value as i32
    };
    set_field(
        rt,
        this,
        index,
        Value::int(i64::from(stored)).expect("small int"),
    );
    Ok(())
}

fn get_bin(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, BIN))
}

fn set_bin(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    int_member(rt, this, BIN, value)
}

fn get_fast(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, FAST))
}

fn set_fast(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    int_member(rt, this, FAST, value)
}

fn get_dispatch_table(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let table = field(rt, this, DISPATCH);
    if table.is_missing() {
        return Err(rt.raise(
            Exc::AttributeError,
            format!(
                "'{}' object has no attribute 'dispatch_table'",
                rt.type_name(this)
            ),
        ));
    }
    Ok(table)
}

fn set_dispatch_table(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    if let Some(value) = value {
        set_field(rt, this, DISPATCH, value);
    } else {
        if field(rt, this, DISPATCH).is_missing() {
            return Err(rt.raise(Exc::AttributeError, "dispatch_table"));
        }
        set_field(rt, this, DISPATCH, Value::MISSING);
    }
    Ok(())
}

fn get_memo(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = registered(rt, &PICKLER_MEMO_PROXY_TYPE);
    let proxy = instance::new(rt, class)?;
    rt.fields(proxy).expect("memo proxy").set(rt, 0, this);
    Ok(proxy)
}

fn set_memo(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "attribute deletion is not supported"));
    };
    let mut entries = MemoMap::default();
    if rt.type_of(value) == registered(rt, &PICKLER_MEMO_PROXY_TYPE) {
        let source = rt.fields(value).expect("memo proxy").get(0);
        entries.clone_from(&payload(&source).memo.borrow().entries);
    } else if let Some(mapping) = Gc::<dict::Dict>::downcast(value) {
        let mut cursor = 0;
        while let Some((_, item)) = dict::next_item(mapping, &mut cursor) {
            let pair = Gc::<tuple::Tuple>::downcast(item).filter(|pair| tuple::len(*pair) == 2);
            let Some(pair) = pair else {
                return Err(rt.raise(Exc::TypeError, "'memo' values must be 2-item tuples"));
            };
            let index = number::index_isize(rt, tuple::item(pair, 0), Some(Exc::OverflowError))?;
            let object = tuple::item(pair, 1);
            entries.insert(object.id(), (index as usize, object));
        }
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "'memo' attribute must be a PicklerMemoProxy object or dict, not {}",
                rt.type_name(value)
            ),
        ));
    }
    payload(&this).memo.borrow_mut().entries = entries;
    barrier(rt, this);
    Ok(())
}

fn proxy_pickler(rt: &Rt, this: Value) -> Value {
    rt.fields(this).expect("memo proxy").get(0)
}

fn proxy_clear(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let pickler = proxy_pickler(rt, this);
    payload(&pickler).memo.borrow_mut().entries.clear();
    Ok(Value::NONE)
}

fn proxy_copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let pickler = proxy_pickler(rt, this);
    let snapshot: Vec<(usize, Value)> = payload(&pickler)
        .memo
        .borrow()
        .entries
        .values()
        .copied()
        .collect();
    let result = dict::new(rt)?;
    let mapping = Gc::<dict::Dict>::downcast(result).expect("dict");
    // The snapshot's objects stay alive through the pickler's traced memo.
    for (index, object) in snapshot {
        let key = int::from_i128(rt, object.id() as i128)?;
        let index = int::from_i64(rt, index as i64)?;
        let value = new_tuple(rt, &[index, object])?;
        dict::setitem(rt, mapping, key, value)?;
    }
    Ok(result)
}

fn proxy_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let contents = proxy_copy(rt, this)?;
    let dict_type = rt.ty(BuiltinType::Dict).value(rt);
    let arguments = new_tuple(rt, &[contents])?;
    new_tuple(rt, &[dict_type, arguments])
}

static PICKLER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(pickler_new)),
    MethodDef::method("__init__", NativeFn::Keywords(pickler_init))
        .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
    MethodDef::method("dump", NativeFn::OneArg(pickler_dump)).with_doc(
        "dump($self, obj, /)\n--\n\nWrite a pickled representation of the given object to the open file.",
    ),
    MethodDef::method("clear_memo", NativeFn::NoArgs(pickler_clear_memo)).with_doc(
        "clear_memo($self, /)\n--\n\nClears the pickler's \"memo\".\n\nThe memo is the data structure that remembers which objects the\npickler has already seen, so that shared or recursive objects are\npickled by reference and not by value.  This method is useful when\nre-using picklers.",
    ),
    MethodDef::method("__sizeof__", NativeFn::NoArgs(pickler_sizeof))
        .with_doc("__sizeof__($self, /)\n--\n\nReturns size in memory, in bytes."),
    MethodDef::getset("persistent_id", get_persistent_id, set_persistent_id),
    MethodDef::getset("bin", get_bin, set_bin),
    MethodDef::getset("fast", get_fast, set_fast),
    MethodDef::getset("dispatch_table", get_dispatch_table, set_dispatch_table),
    MethodDef::getset("memo", get_memo, set_memo),
];

static PROXY_METHODS: &[MethodDef] = &[
    MethodDef::method("clear", NativeFn::NoArgs(proxy_clear))
        .with_doc("clear($self, /)\n--\n\nRemove all items from memo."),
    MethodDef::method("copy", NativeFn::NoArgs(proxy_copy))
        .with_doc("copy($self, /)\n--\n\nCopy the memo to a new object."),
    MethodDef::method("__reduce__", NativeFn::NoArgs(proxy_reduce))
        .with_doc("__reduce__($self, /)\n--\n\nImplement pickle support."),
    MethodDef::none("__hash__"),
];

/// Creates `_pickle.Pickler` and `_pickle.PicklerMemoProxy`.
pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    let proxy = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "PicklerMemoProxy",
            module: "_pickle",
            doc: None,
            layout: instance::layout(1),
            flags: TypeFlags::BASE_TYPE,
            methods: PROXY_METHODS,
        },
        &[],
    )?;
    vm.register_type(&PICKLER_MEMO_PROXY_TYPE, proxy);
    let pickler = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "Pickler",
            module: "_pickle",
            doc: Some(PICKLER_DOC),
            layout: native::layout(FIELDS),
            flags: TypeFlags::BASE_TYPE,
            methods: PICKLER_METHODS,
        },
        &[],
    )?;
    vm.register_type(&PICKLER_TYPE, pickler);
    Ok(())
}

const PICKLER_DOC: &str = "Pickler(file, protocol=None, fix_imports=True, buffer_callback=None)\n--\n\nThis takes a binary file for writing a pickle data stream.\n\nThe optional *protocol* argument tells the pickler to use the given\nprotocol; supported protocols are 0, 1, 2, 3, 4 and 5.  The default\nprotocol is 5. It was introduced in Python 3.8, and is incompatible\nwith previous versions.\n\nSpecifying a negative protocol version selects the highest protocol\nversion supported.  The higher the protocol used, the more recent the\nversion of Python needed to read the pickle produced.\n\nThe *file* argument must have a write() method that accepts a single\nbytes argument. It can thus be a file object opened for binary\nwriting, an io.BytesIO instance, or any other custom object that meets\nthis interface.\n\nIf *fix_imports* is True and protocol is less than 3, pickle will try\nto map the new Python 3 names to the old module names used in Python\n2, so that the pickle data stream is readable with Python 2.\n\nIf *buffer_callback* is None (the default), buffer views are\nserialized into *file* as part of the pickle stream.\n\nIf *buffer_callback* is not None, then it can be called any number\nof times with a buffer view.  If the callback returns a false value\n(such as None), the given buffer is out-of-band; otherwise the\nbuffer is serialized in-band, i.e. inside the pickle stream.\n\nIt is an error if *buffer_callback* is not None and *protocol*\nis None or smaller than 5.";
