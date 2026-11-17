//! `ZstdDict` (CPython's `Modules/_zstd/zstddict.c`).

use core::cell::{Cell, RefCell};
use core::ffi::c_int;
use core::ptr;
use std::collections::HashMap;
use std::rc::Rc;

use abi::Value;
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, buffer, bytes, int, native, string, tuple};

use super::super::clinic::{self, Signature};
use super::super::release::{self, Detached, NativeMutex};
use super::{DictType, docs, ffi};

/// The content of a `ZstdDict` and the libzstd dictionaries digested from it. Compressors
/// and decompressors that loaded the dictionary share it, so libzstd's references into it
/// stay valid whatever order the collector frees the objects in.
pub(super) struct DictData {
    /// Held while a digested dictionary is created with the GIL released (CPython's
    /// per-object `lock`).
    lock: NativeMutex,
    /// The dictionary bytes.
    pub(super) content: Box<[u8]>,
    /// `ZSTD_getDictID_fromDict`; 0 for a raw content dictionary.
    id: u32,
    /// Digested compression dictionaries by compression level (CPython's `c_dicts`).
    cdicts: RefCell<HashMap<c_int, *mut ffi::CDict>>,
    /// The digested decompression dictionary, created on first use.
    ddict: Cell<*mut ffi::DDict>,
}

impl DictData {
    /// CPython's `_get_CDict`: the digested dictionary for `level`, created once per level
    /// with the GIL released; `None` when libzstd cannot digest the content.
    pub(super) fn cdict(&self, rt: &mut Rt, level: c_int) -> Option<*mut ffi::CDict> {
        let _guard = self.lock.lock(rt);
        let cached = self.cdicts.borrow().get(&level).copied();
        if cached.is_some() {
            return cached;
        }
        let content: &[u8] = &self.content;
        let cdict = release::released(rt, || {
            // SAFETY: the content is immutable and outlives the call; libzstd copies what it
            // needs.
            let cdict =
                unsafe { ffi::ZSTD_createCDict(content.as_ptr().cast(), content.len(), level) };
            // SAFETY: the new dictionary is not shared yet.
            unsafe { Detached::new(cdict) }
        })
        .into_inner();
        if cdict.is_null() {
            return None;
        }
        self.cdicts.borrow_mut().insert(level, cdict);
        Some(cdict)
    }

    /// CPython's `_get_DDict`: the digested decompression dictionary, created once with the
    /// GIL released; `None` when libzstd cannot digest the content.
    pub(super) fn ddict(&self, rt: &mut Rt) -> Option<*mut ffi::DDict> {
        let _guard = self.lock.lock(rt);
        if self.ddict.get().is_null() {
            let content: &[u8] = &self.content;
            let ddict = release::released(rt, || {
                // SAFETY: as in `cdict`.
                let ddict =
                    unsafe { ffi::ZSTD_createDDict(content.as_ptr().cast(), content.len()) };
                // SAFETY: the new dictionary is not shared yet.
                unsafe { Detached::new(ddict) }
            })
            .into_inner();
            self.ddict.set(ddict);
        }
        let ddict = self.ddict.get();
        (!ddict.is_null()).then_some(ddict)
    }
}

impl Drop for DictData {
    fn drop(&mut self) {
        let ddict = self.ddict.replace(ptr::null_mut());
        if !ddict.is_null() {
            // SAFETY: created by `ZSTD_createDDict` and freed once; no context uses it any more
            // (they hold this data alive).
            unsafe { ffi::ZSTD_freeDDict(ddict) };
        }
        for (_, cdict) in self.cdicts.get_mut().drain() {
            // SAFETY: as above, for `ZSTD_createCDict`.
            unsafe { ffi::ZSTD_freeCDict(cdict) };
        }
    }
}

/// The payload of a `ZstdDict`.
pub(super) struct ZstdDict {
    /// The shared dictionary.
    pub(super) data: Rc<DictData>,
}

// SAFETY: the payload owns only libzstd objects and Rust buffers; no GC references.
unsafe impl native::NativeObject for ZstdDict {
    fn external_bytes(&self) -> usize {
        self.data.content.len()
    }
}

static NEW: Signature = Signature {
    name: "ZstdDict",
    qualified: "ZstdDict",
    params: &["dict_content", "is_raw"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

/// `ZstdDict(dict_content, /, *, is_raw=False)`.
fn dict_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [content, is_raw] = clinic::bind(rt, &NEW, args, names)?;
    let content = buffer::to_vec(rt, content)?;
    let is_raw = clinic::flag(rt, is_raw, false)?;
    if content.len() < 8 {
        return Err(rt.raise(
            Exc::ValueError,
            "Zstandard dictionary content too short (must have at least eight bytes)",
        ));
    }
    // SAFETY: the content is live for the call.
    let id = unsafe { ffi::ZSTD_getDictID_fromDict(content.as_ptr().cast(), content.len()) };
    if !is_raw && id == 0 {
        return Err(rt.raise(Exc::ValueError, "invalid Zstandard dictionary"));
    }
    let data = Rc::new(DictData {
        lock: NativeMutex::new(),
        content: content.into_boxed_slice(),
        id,
        cdicts: RefCell::new(HashMap::new()),
        ddict: Cell::new(ptr::null_mut()),
    });
    let ty = Gc::<Type>::downcast(class).expect("constructor receives its class");
    native::alloc(rt, ty, ZstdDict { data })
}

fn data(value: &Value) -> &DictData {
    &native::get::<ZstdDict>(value)
        .expect("method descriptor validates the receiver")
        .data
}

fn dict_id(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, i64::from(data(&this).id))
}

fn dict_content(rt: &mut Rt, this: Value) -> PyResult<Value> {
    bytes::from_bytes(rt, &data(&this).content)
}

/// `(self, kind)`, the `zstd_dict` argument that loads the dictionary as `kind`.
fn loaded_as(rt: &mut Rt, this: Value, kind: DictType) -> PyResult<Value> {
    let kind = Value::int(kind as i64).expect("small constant");
    tuple::from_slice(rt, &[this, kind])
}

fn as_digested_dict(rt: &mut Rt, this: Value) -> PyResult<Value> {
    loaded_as(rt, this, DictType::Digested)
}

fn as_undigested_dict(rt: &mut Rt, this: Value) -> PyResult<Value> {
    loaded_as(rt, this, DictType::Undigested)
}

fn as_prefix(rt: &mut Rt, this: Value) -> PyResult<Value> {
    loaded_as(rt, this, DictType::Prefix)
}

fn length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, data(&this).content.len() as i64)
}

fn repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let data = data(&this);
    let text = format!(
        "<ZstdDict dict_id={} dict_size={}>",
        data.id,
        data.content.len()
    );
    string::from_str(rt, &text)
}

/// The namespace of `ZstdDict`.
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(dict_new)),
    MethodDef::getter("dict_id", dict_id)
        .as_member()
        .with_doc(docs::DICT_ID),
    MethodDef::getter("dict_content", dict_content).with_doc(docs::DICT_CONTENT),
    MethodDef::getter("as_digested_dict", as_digested_dict).with_doc(docs::AS_DIGESTED_DICT),
    MethodDef::getter("as_undigested_dict", as_undigested_dict)
        .with_doc(docs::AS_UNDIGESTED_DICT),
    MethodDef::getter("as_prefix", as_prefix).with_doc(docs::AS_PREFIX),
    MethodDef::method("__len__", NativeFn::NoArgs(length)),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr)),
];
