//! Heap images of the object runtime (ADR 0213): which objects may enter an image and which
//! of their words point into the executable ([`Classifier`]), the capture checks of the
//! runtime's own tables, the rehash a restored image needs under a new hash key
//! ([`rehash_listed`]), and the object-by-object comparison of a restored runtime with the one
//! it was captured from ([`compare`]).
//!
//! The capture and restore of [`RtShared`](crate::RtShared)'s tables live with it
//! (`runtime/image.rs`); the heap's are the `gc` crate's ([`gc::HeapImage`]).

use core::mem::{offset_of, size_of, transmute_copy};
use core::ops::Range;
use core::ptr::NonNull;
use std::collections::HashMap;

use abi::{GcHeader, ObjKind, Value};
use gc::{ImageClassifier, ImageRefusal};

use crate::bytes::Bytes;
use crate::descr::{self, NativeFunction};
use crate::dict::{self, Dict, FrozenDict};
use crate::error::PyResult;
use crate::int::{self, BigInt};
use crate::layout::{Gc, HeapObject};
use crate::names::Slot;
use crate::native::{Native, NativeImage};
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::set::{self, FrozenSet};
use crate::string::{self, Str};
use crate::typeobj::Type;
use crate::weakref::WeakRef;
use crate::{attrs, tuple};

/// A function pointer or static reference as a word, 0 for `None` (heap images record
/// such words as offsets of the executable).
pub fn static_word<T: Copy>(value: Option<T>) -> u64 {
    const { assert!(size_of::<T>() == size_of::<usize>()) };
    // SAFETY: `T` is a pointer-sized function pointer or reference (checked above), whose
    // bits are its address.
    value.map_or(0, |value| unsafe { transmute_copy::<T, usize>(&value) as u64 })
}

/// The function pointer or static reference [`static_word`] made, moved by `slide`; `None`
/// for 0.
///
/// # Safety
/// `word` is 0 or a `T` of this executable's build captured by [`static_word`] in a process
/// whose executable lay `slide` bytes away (wrapping).
pub unsafe fn word_static<T: Copy>(word: u64, slide: usize) -> Option<T> {
    const { assert!(size_of::<T>() == size_of::<usize>()) };
    let moved = (word as usize).wrapping_add(slide);
    // SAFETY: the caller guarantees the moved word is the address of a `T`.
    (word != 0).then(|| unsafe { transmute_copy::<usize, T>(&moved) })
}

/// What [`Classifier`] knows of the object kinds defined above this crate (the vm's
/// modules, functions, code): the kinds a heap image admits, by kind byte, and the bytes of
/// each that point to memory the object owns outside the heap ([`ImageClassifier::scrub`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdmittedKinds {
    bits: [u64; 4],
    /// `(kind, start, end)` of the admitted kinds with owned memory; kind 0 marks a free entry.
    owned: [(u8, u16, u16); 4],
}

impl AdmittedKinds {
    /// Whether `kind` was admitted.
    pub const fn contains(&self, kind: ObjKind) -> bool {
        let bit = kind as usize;
        self.bits[bit / 64] & (1 << (bit % 64)) != 0
    }

    /// Admits `kind`, whose bytes `owned` (empty for none) point to memory the object owns.
    ///
    /// # Panics
    /// When a fifth kind with owned memory is admitted, or `owned` lies past 64 KiB.
    pub fn insert(&mut self, kind: ObjKind, owned: Range<usize>) {
        let bit = kind as usize;
        self.bits[bit / 64] |= 1 << (bit % 64);
        if owned.is_empty() {
            return;
        }
        let entry = self
            .owned
            .iter_mut()
            .find(|entry| entry.0 == 0 || entry.0 == kind as u8)
            .expect("at most four image kinds own memory");
        let range = (
            u16::try_from(owned.start).expect("a small object"),
            u16::try_from(owned.end).expect("a small object"),
        );
        *entry = (kind as u8, range.0, range.1);
    }

    /// The bytes of `kind`'s objects that point to memory they own, if any.
    pub fn owned(&self, kind: ObjKind) -> Option<Range<usize>> {
        self.owned
            .iter()
            .find(|entry| entry.0 != 0 && entry.0 == kind as u8)
            .map(|&(_, start, end)| usize::from(start)..usize::from(end))
    }

    /// Appends the set to an image.
    pub(crate) fn encode(&self, out: &mut gc::ImageWriter) {
        for word in self.bits {
            out.u64(word);
        }
        for (kind, start, end) in self.owned {
            out.u8(kind);
            out.u32(u32::from(start));
            out.u32(u32::from(end));
        }
    }

    /// Reads what [`Self::encode`] wrote.
    pub(crate) fn decode(input: &mut gc::ImageReader<'_>) -> Option<Self> {
        let mut kinds = Self::default();
        for word in &mut kinds.bits {
            *word = input.u64()?;
        }
        for entry in &mut kinds.owned {
            *entry = (
                input.u8()?,
                u16::try_from(input.u32()?).ok()?,
                u16::try_from(input.u32()?).ok()?,
            );
        }
        Some(kinds)
    }
}

impl Rt {
    /// Admits the objects of `kind`, defined by a crate above this one, into heap images: the
    /// caller vouches that they hold only `Value`s, object pointers of this heap, plain data
    /// and, at the bytes `owned` (empty for none), pointers to memory the object owns, which
    /// the image leaves zero and the caller carries in its own tables (ADR 0213).
    pub fn admit_image_kind(&mut self, kind: ObjKind, owned: Range<usize>) {
        self.shared.get_mut().image_kinds.insert(kind, owned);
    }
}

/// The object runtime's [`ImageClassifier`].
pub struct Classifier {
    kinds: AdmittedKinds,
    executable: Range<usize>,
}

impl Classifier {
    /// The classifier of a heap whose runtime admitted `kinds`, for an executable mapped at
    /// `executable`.
    pub const fn new(kinds: AdmittedKinds, executable: Range<usize>) -> Self {
        Self { kinds, executable }
    }
}

/// Captures `rt`'s heap into an image and writes the runtime's tables to `out` (ADR 0213):
/// run right after a full collection, with nothing allocated since. `executable` is where
/// the executable is mapped.
///
/// # Errors
/// Why the runtime cannot be captured.
pub fn capture(
    rt: &mut Rt,
    executable: Range<usize>,
    out: &mut gc::ImageWriter,
) -> Result<gc::HeapImage<'static>, ImageRefusal> {
    let rehash = check_hashing_and_collect_rehash(rt)?;
    let classifier = Classifier::new(rt.shared().image_kinds, executable);
    let image = rt.heap_mut().capture_image(&classifier)?;
    rt.shared().image_save(out, &rehash)?;
    Ok(image)
}

/// Offsets of the [`Type`] words that point into the executable. `buffer` is a trait object
/// reference: its data and vtable words.
const TYPE_STATICS: [usize; 7] = [
    offset_of!(Type, buffer),
    offset_of!(Type, buffer) + 8,
    offset_of!(Type, iternext),
    offset_of!(Type, iternext_into),
    offset_of!(Type, iternext_fast),
    offset_of!(Type, lock_enter),
    offset_of!(Type, census_fields),
];

/// The byte ranges of [`Type`] that hold packed scalars (version, flags, instance layout,
/// shape hints, C sizes, JS private field count): data, whatever their bits look like.
const TYPE_DATA: [Range<usize>; 6] = [
    offset_of!(Type, version)..offset_of!(Type, base),
    offset_of!(Type, inline_capacity)..offset_of!(Type, iternext),
    offset_of!(Type, c_sizes)..offset_of!(Type, c_base),
    offset_of!(Type, c_number_absent)..offset_of!(Type, iternext_into),
    offset_of!(Type, native_heap)..offset_of!(Type, slots),
    offset_of!(Type, js_private_fields)..size_of::<Type>(),
];

const _: () = assert!(
    size_of::<Option<&'static crate::typeobj::BufferOps>>() == 2 * size_of::<usize>(),
    "a type's buffer table is a two-word trait object reference"
);

impl ImageClassifier for Classifier {
    fn admit(&self, object: NonNull<GcHeader>) -> Result<(), String> {
        // SAFETY: the heap passes allocated objects, whose headers are initialised.
        let kind = unsafe { object.as_ref() }.kind();
        match kind {
            ObjKind::Str
            | ObjKind::Bytes
            | ObjKind::List
            | ObjKind::Tuple
            | ObjKind::Dict
            | ObjKind::Set
            | ObjKind::FrozenSet
            | ObjKind::Range
            | ObjKind::Slice
            | ObjKind::SeqIter
            | ObjKind::RangeIter
            | ObjKind::DictIter
            | ObjKind::SetIter
            | ObjKind::NativeFunction
            | ObjKind::BoundMethod
            | ObjKind::Type
            | ObjKind::Instance
            | ObjKind::Exception
            | ObjKind::WeakRef
            | ObjKind::FrozenDict
            | ObjKind::Buffer => Ok(()),
            ObjKind::BigInt => {
                // SAFETY: as above.
                if unsafe { object.as_ref() }.aux() == int::WIDE {
                    Err("an int whose digits live outside the heap".to_owned())
                } else {
                    Ok(())
                }
            }
            ObjKind::Native => {
                // SAFETY: an allocated object of the Native family.
                let native = unsafe { Gc::<Native>::from_header(object) };
                if native.image() == Some(NativeImage::Plain) {
                    Ok(())
                } else {
                    // SAFETY: as above; a native object's type is a live type object.
                    let ty = unsafe {
                        Gc::<Type>::from_header(NonNull::new_unchecked(object.as_ref().ty().cast()))
                    };
                    Err(format!(
                        "a native {} object that owns resources",
                        ty.display_name()
                    ))
                }
            }
            _ if self.kinds.contains(kind) => Ok(()),
            _ => Err(format!(
                "an object of kind {kind:?}, which heap images do not hold"
            )),
        }
    }

    fn statics(&self, object: NonNull<GcHeader>, offsets: &mut Vec<u32>) {
        // SAFETY: as in `admit`.
        match unsafe { object.as_ref() }.kind() {
            ObjKind::NativeFunction => offsets.push(NativeFunction::DEF_OFFSET as u32),
            ObjKind::Type => offsets.extend(TYPE_STATICS.iter().map(|&offset| offset as u32)),
            ObjKind::Native => offsets.push(Native::OPERATIONS_OFFSET as u32),
            _ => {}
        }
    }

    fn opaque(&self, object: NonNull<GcHeader>, ranges: &mut Vec<Range<usize>>) {
        // SAFETY: as in `admit`; each family's content size is its own `size`.
        unsafe {
            match object.as_ref().kind() {
                ObjKind::Str => {
                    let text = object.cast::<Str>().as_ref();
                    ranges.push(Str::HASH_OFFSET..size_of::<Str>());
                    if text.has_inline_units() {
                        ranges.push(size_of::<Str>()..HeapObject::size(text));
                    }
                }
                ObjKind::Bytes => {
                    let bytes = object.cast::<Bytes>().as_ref();
                    ranges.push(GcHeader::SIZE..HeapObject::size(bytes));
                }
                ObjKind::BigInt => {
                    let number = object.cast::<BigInt>().as_ref();
                    ranges.push(size_of::<BigInt>()..HeapObject::size(number));
                }
                ObjKind::Type => ranges.extend(TYPE_DATA),
                _ => {}
            }
        }
    }

    fn scrub(&self, object: NonNull<GcHeader>) -> Option<Range<usize>> {
        // SAFETY: as in `admit`.
        self.kinds.owned(unsafe { object.as_ref() }.kind())
    }

    fn canonicalize(&self, object: NonNull<GcHeader>, copy: &mut [u8]) {
        // Clear cached hashes in the image copy so restoring needs no pass over strings,
        // byte strings, weak references or frozenset hash caches.
        let uncached = (-1_i64).to_le_bytes();
        // SAFETY: as in `admit`.
        match unsafe { object.as_ref() }.kind() {
            ObjKind::Str => {
                if let Some(slot) = copy.get_mut(Str::HASH_OFFSET..Str::HASH_OFFSET + 8) {
                    slot.copy_from_slice(&uncached);
                }
            }
            ObjKind::Bytes => {
                // `Bytes` is `repr(C)` with its cached hash right after the header.
                if let Some(slot) = copy.get_mut(GcHeader::SIZE..GcHeader::SIZE + 8) {
                    slot.copy_from_slice(&uncached);
                }
            }
            ObjKind::WeakRef => {
                let at = offset_of!(WeakRef, hash);
                if let Some(slot) = copy.get_mut(at..at + 8) {
                    slot.copy_from_slice(&uncached);
                }
            }
            ObjKind::FrozenSet => {
                if let Some(flag) = copy.get_mut(FrozenSet::HASHED_OFFSET) {
                    *flag = 0;
                }
            }
            _ => {}
        }
    }

    fn executable(&self) -> Range<usize> {
        self.executable.clone()
    }
}

/// Checks that every key of every dict and element of every set hashes natively, so that
/// [`rehash_listed`] runs no Python code; returns the captured addresses of every object
/// needing rehash (`Dict`, `FrozenDict`, `Set`, `FrozenSet`, `Type`).
fn check_hashing_and_collect_rehash(rt: &Rt) -> Result<Vec<usize>, ImageRefusal> {
    let mut failure = None;
    let mut rehash = Vec::new();
    rt.heap().visit_objects(|object| {
        if failure.is_some() {
            return;
        }
        // SAFETY: the heap visits allocated objects, whose headers are initialised; dicts
        // and sets have a type, so they box.
        let kind = unsafe { object.as_ref() }.kind();
        match kind {
            ObjKind::Dict | ObjKind::FrozenDict => {
                rehash.push(object.addr().get());
                let Some(table) = dict::storage(unsafe { rt.box_object(object) }) else {
                    return;
                };
                let mut cursor = 0;
                let keys: Vec<Value> =
                    core::iter::from_fn(|| dict::next_item(table, &mut cursor).map(|(key, _)| key))
                        .collect();
                if let Some(key) = keys.into_iter().find(|&key| !hashes_natively(rt, key, 0)) {
                    failure = Some(ImageRefusal::new(
                        format!(
                            "a {} key hashed by Python code",
                            rt.type_of(key).display_name()
                        ),
                        object.addr().get(),
                    ));
                }
            }
            ObjKind::Set | ObjKind::FrozenSet => {
                rehash.push(object.addr().get());
                let value = unsafe { rt.box_object(object) };
                let mut cursor = 0;
                let keys: Vec<Value> =
                    core::iter::from_fn(|| set::next_entry(value, &mut cursor).map(|(key, _)| key))
                        .collect();
                if let Some(key) = keys.into_iter().find(|&key| !hashes_natively(rt, key, 0)) {
                    failure = Some(ImageRefusal::new(
                        format!(
                            "a {} key hashed by Python code",
                            rt.type_of(key).display_name()
                        ),
                        object.addr().get(),
                    ));
                }
            }
            ObjKind::Type => {
                rehash.push(object.addr().get());
            }
            _ => {}
        }
    });
    match failure {
        Some(err) => Err(err),
        None => Ok(rehash),
    }
}

/// Checks that every key of every dict and element of every set hashes natively.
///
/// # Errors
/// The refusal.
pub fn check_hashing(rt: &Rt) -> Result<(), ImageRefusal> {
    check_hashing_and_collect_rehash(rt).map(drop)
}

/// Whether `value` hashes without running Python code: immediates, floats, instances of
/// builtin types, tuples and frozensets of such values, and objects whose class's
/// `__hash__` is native (the identity hash of `object` and `type`, among others).
fn hashes_natively(rt: &Rt, value: Value, depth: u32) -> bool {
    if !value.is_heap() {
        return true;
    }
    if depth > 32 {
        return false;
    }
    let ty = rt.type_of(value);
    match ty.builtin.get() {
        Some(BuiltinType::Tuple) => Gc::<tuple::Tuple>::exact(value).is_some_and(|items| {
            (0..tuple::len(items))
                .all(|index| hashes_natively(rt, tuple::item(items, index), depth + 1))
        }),
        Some(BuiltinType::FrozenSet) => {
            let mut cursor = 0;
            core::iter::from_fn(|| set::next_entry(value, &mut cursor))
                .all(|(key, _)| hashes_natively(rt, key, depth + 1))
        }
        Some(_) => true,
        None => ty
            .slot(Slot::Hash)
            .is_some_and(|hash| descr::native_def(hash).is_some()),
    }
}

/// Rebuilds the hash-dependent structures listed in `objects` (`Dict`, `FrozenDict`, `Set`,
/// `FrozenSet`, `Type`) under this runtime's hash key, assuming cached leaf hashes were
/// canonicalized at capture (ADR 0213).
///
/// # Errors
/// The exception of a hash, which a captured image never raises.
pub(crate) fn rehash_listed(rt: &mut Rt, objects: &[NonNull<GcHeader>]) -> PyResult<()> {
    for &object in objects {
        // SAFETY: `object` is a live restored object in this heap; hashing allocates nothing.
        unsafe {
            match object.as_ref().kind() {
                ObjKind::Dict => dict::image_rehash(rt, Gc::<Dict>::from_header(object))?,
                ObjKind::FrozenDict => {
                    dict::frozen_image_rehash(rt, Gc::<FrozenDict>::from_header(object))?;
                }
                ObjKind::Set | ObjKind::FrozenSet => set::image_rehash(rt, object)?,
                ObjKind::Type => attrs::image_rebloom(rt, Gc::<Type>::from_header(object)),
                _ => {}
            }
        }
    }
    Ok(())
}

/// Puts the hash-dependent state of a restored heap in order under the runtime's hash key
/// by walking the whole heap (ADR 0213).
///
/// # Errors
/// The exception of a hash, which a captured image never raises.
pub fn rehash(rt: &mut Rt) -> PyResult<()> {
    let mut objects = Vec::new();
    rt.heap().visit_objects(|object| objects.push(object));
    for &object in &objects {
        // SAFETY: the heap visited allocated objects, and nothing allocated since.
        unsafe {
            match object.as_ref().kind() {
                ObjKind::Str => object
                    .cast::<u8>()
                    .add(Str::HASH_OFFSET)
                    .cast::<i64>()
                    .write(-1),
                ObjKind::Bytes => object.cast::<u8>().add(GcHeader::SIZE).cast::<i64>().write(-1),
                ObjKind::WeakRef => {
                    Gc::<WeakRef>::from_header(object).hash.set(-1);
                }
                ObjKind::FrozenSet => {
                    object
                        .cast::<u8>()
                        .add(FrozenSet::HASHED_OFFSET)
                        .write(0);
                }
                _ => {}
            }
        }
    }
    rehash_listed(rt, &objects)
}

/// Compares the contents of a pair of objects of a kind defined above this crate (see
/// [`compare`]).
pub type CompareAbove<'a> =
    dyn Fn(ObjKind, NonNull<GcHeader>, NonNull<GcHeader>) -> Result<(), String> + 'a;

/// The state of an object-by-object comparison of two runtimes ([`compare`]).
struct Comparison<'a> {
    a: &'a Rt,
    above: &'a CompareAbove<'a>,
    /// Paired objects: an address of `a`'s heap to one of `b`'s, and back.
    pairs: HashMap<usize, usize>,
    reverse: HashMap<usize, usize>,
    /// Pairs whose contents are still to compare, with where they were reached from.
    work: Vec<(NonNull<GcHeader>, NonNull<GcHeader>, u32)>,
    /// Descriptions of the paths, by index (the root's name, then each step).
    paths: Vec<String>,
}

impl Comparison<'_> {
    fn pair_objects(&mut self, x: usize, y: usize, path: u32) -> Result<(), String> {
        match (self.pairs.get(&x), self.reverse.get(&y)) {
            (Some(&known), _) if known == y => Ok(()),
            (None, None) => {
                self.pairs.insert(x, y);
                self.reverse.insert(y, x);
                let (Some(x), Some(y)) = (
                    NonNull::new(core::ptr::with_exposed_provenance_mut::<GcHeader>(x)),
                    NonNull::new(core::ptr::with_exposed_provenance_mut::<GcHeader>(y)),
                ) else {
                    return Err(format!("{}: a null object", self.paths[path as usize]));
                };
                self.work.push((x, y, path));
                Ok(())
            }
            (known, back) => {
                let object = |address: usize| {
                    NonNull::new(core::ptr::with_exposed_provenance_mut::<GcHeader>(address))
                };
                let (Some(xo), Some(yo)) = (object(x), object(y)) else {
                    return Err(format!("{}: a null object", self.paths[path as usize]));
                };
                // SAFETY: paired addresses are allocated objects of their heaps.
                let (kx, ky) = unsafe { (xo.as_ref().kind(), yo.as_ref().kind()) };
                // Two start-ups may share an equal string or byte string differently (which
                // equal key a dict kept first follows the hash key): those pair by content.
                if kx == ky && matches!(kx, ObjKind::Str | ObjKind::Bytes) {
                    // SAFETY: both are live objects of `kx`.
                    return unsafe { self.equal_leaves(kx, xo, yo, path) };
                }
                Err(format!(
                    "{}: {x:#x} ({kx:?}) and {y:#x} ({ky:?}) pair objects already paired otherwise (with {known:#x?} and {back:#x?})",
                    self.paths[path as usize],
                ))
            }
        }
    }

    /// Whether two strings or two byte strings hold the same content.
    ///
    /// # Safety
    /// `x` and `y` are live objects of `kind`, `Str` or `Bytes`.
    unsafe fn equal_leaves(
        &self,
        kind: ObjKind,
        x: NonNull<GcHeader>,
        y: NonNull<GcHeader>,
        path: u32,
    ) -> Result<(), String> {
        // SAFETY: the caller's contract.
        let equal = unsafe {
            if kind == ObjKind::Str {
                // By content: the cached hashes belong to two hash keys.
                let (sx, sy) = (Gc::<Str>::from_header(x), Gc::<Str>::from_header(y));
                string::len(sx) == string::len(sy)
                    && string::code_points(sx).eq(string::code_points(sy))
            } else {
                let (bx, by) = (Gc::<Bytes>::from_header(x), Gc::<Bytes>::from_header(y));
                crate::bytes::as_bytes(&bx) == crate::bytes::as_bytes(&by)
            }
        };
        if equal {
            return Ok(());
        }
        if kind == ObjKind::Bytes {
            return Err(format!(
                "{}: byte strings differ",
                self.paths[path as usize]
            ));
        }
        let shown = |object: NonNull<GcHeader>| {
            // SAFETY: the caller's contract.
            let text = unsafe { Gc::<Str>::from_header(object) };
            string::code_points(text)
                .take(80)
                .filter_map(char::from_u32)
                .collect::<String>()
        };
        Err(format!(
            "{}: strings differ ({:?} and {:?})",
            self.paths[path as usize],
            shown(x),
            shown(y)
        ))
    }

    fn pair_values(&mut self, x: Value, y: Value, path: u32) -> Result<(), String> {
        if x.is_heap() != y.is_heap() || (!x.is_heap() && x.to_bits() != y.to_bits()) {
            return Err(format!(
                "{}: {:#x} differs from {:#x}",
                self.paths[path as usize],
                x.to_bits(),
                y.to_bits()
            ));
        }
        if !x.is_heap() {
            return Ok(());
        }
        if x.kind() != y.kind() {
            return Err(format!("{}: value kinds differ", self.paths[path as usize]));
        }
        self.pair_objects(x.addr(), y.addr(), path)
    }

    fn step(&mut self, path: u32, what: impl FnOnce() -> String) -> u32 {
        let text = format!("{} > {}", self.paths[path as usize], what());
        self.paths.push(text);
        (self.paths.len() - 1) as u32
    }

    /// Compares one pair: header, type, referents in report order (except sets, whose
    /// bucket order follows the hash key) and, per family, contents.
    fn compare_pair(
        &mut self,
        b: &mut Rt,
        x: NonNull<GcHeader>,
        y: NonNull<GcHeader>,
        path: u32,
    ) -> Result<(), String> {
        // SAFETY: paired objects are allocated in their heaps; only `b` is mutated, through
        // its own lookups.
        let (hx, hy) = unsafe { (x.as_ref(), y.as_ref()) };
        let kind = hx.kind();
        if kind != hy.kind() || hx.aux() != hy.aux() || hx.layout() != hy.layout() {
            return Err(format!(
                "{}: headers differ ({kind:?} and {:?})",
                self.paths[path as usize],
                hy.kind()
            ));
        }
        if hx.ty().is_null() != hy.ty().is_null() {
            return Err(format!(
                "{}: one object has no type",
                self.paths[path as usize]
            ));
        }
        if !hx.ty().is_null() {
            let step = self.step(path, || "__class__".to_owned());
            self.pair_objects(hx.ty().addr(), hy.ty().addr(), step)?;
        }
        if self.a.heap().allocated_size(x) != b.heap().allocated_size(y) {
            return Err(format!("{}: sizes differ", self.paths[path as usize]));
        }
        if !matches!(kind, ObjKind::Set | ObjKind::FrozenSet) {
            let (mut rx, mut ry) = (Vec::new(), Vec::new());
            self.a
                .heap()
                .visit_referents(x, |object| rx.push(object.addr().get()));
            b.heap()
                .visit_referents(y, |object| ry.push(object.addr().get()));
            if rx.len() != ry.len() {
                return Err(format!(
                    "{}: {} referents against {}",
                    self.paths[path as usize],
                    rx.len(),
                    ry.len()
                ));
            }
            for (index, (rx, ry)) in rx.into_iter().zip(ry).enumerate() {
                let step = self.step(path, || format!("referent {index}"));
                self.pair_objects(rx, ry, step)?;
            }
        }
        // SAFETY: `x` and `y` are live objects of `kind`, paired by structure.
        unsafe { self.compare_contents(b, kind, x, y, path) }
    }

    /// The family-specific comparison: text, byte strings, dict entries (and that `b`'s
    /// index finds each key), set sizes and memberships.
    ///
    /// # Safety
    /// `x` (of `a`) and `y` (of `b`) are live objects of `kind`.
    unsafe fn compare_contents(
        &mut self,
        b: &mut Rt,
        kind: ObjKind,
        x: NonNull<GcHeader>,
        y: NonNull<GcHeader>,
        path: u32,
    ) -> Result<(), String> {
        let differ = |what: &str| format!("{}: {what} differ", self.paths[path as usize]);
        // SAFETY: the caller's contract.
        unsafe {
            match kind {
                ObjKind::Str | ObjKind::Bytes => self.equal_leaves(kind, x, y, path)?,
                ObjKind::Dict | ObjKind::FrozenDict => {
                    let tx = Gc::<Dict>::from_header(x);
                    let ty = Gc::<Dict>::from_header(y);
                    if dict::len(tx) != dict::len(ty) {
                        return Err(differ("dict sizes"));
                    }
                    let (mut cx, mut cy) = (0, 0);
                    while let Some((key, value)) = dict::next_item(ty, &mut cy) {
                        if kind == ObjKind::Dict
                            && dict::lookup(b, ty, key).map_err(|_| differ("dict lookups"))?
                                != Some(value)
                        {
                            return Err(differ("dict lookups"));
                        }
                        if dict::next_item(tx, &mut cx).is_none() {
                            return Err(differ("dict sizes"));
                        }
                    }
                }
                ObjKind::Set | ObjKind::FrozenSet => {
                    let (vx, vy) = (self.a.box_object(x), b.box_object(y));
                    if set::len_any(vx) != set::len_any(vy) {
                        return Err(differ("set sizes"));
                    }
                    let mut cursor = 0;
                    let mut elements = Vec::new();
                    while let Some((key, _)) = set::next_entry(vy, &mut cursor) {
                        elements.push(key);
                    }
                    for key in elements {
                        if !set::contains_any(b, vy, key).map_err(|_| differ("set lookups"))? {
                            return Err(differ("set lookups"));
                        }
                    }
                }
                _ => (self.above)(kind, x, y)
                    .map_err(|difference| format!("{}: {difference}", self.paths[path as usize]))?,
            }
        }
        Ok(())
    }
}

/// Compares runtime `b`, restored from a heap image of runtime `a`, with `a` object by object
/// (`X2_HEAP_IMAGE=verify`, ADR 0213): starting from the paired `roots`, every pair of
/// objects must have the same kind, header data, size and paired type, and their referents,
/// in report order, must pair one to one throughout both graphs (equal strings and byte
/// strings may be shared differently: they pair by content); strings and byte strings must be
/// equal, and each dict and set of `b` must find its own keys; `above` compares the
/// contents of the kinds the crates above define. Returns the number of paired objects.
///
/// `b` must be the running runtime: its lookups run there. `a` is only read.
///
/// # Errors
/// The first difference, with the path from its root.
pub fn compare(
    a: &Rt,
    b: &mut Rt,
    roots: &[(String, Value, Value)],
    above: &CompareAbove<'_>,
) -> Result<usize, String> {
    let mut comparison = Comparison {
        a,
        above,
        pairs: HashMap::new(),
        reverse: HashMap::new(),
        work: Vec::new(),
        paths: Vec::new(),
    };
    for (name, x, y) in roots {
        comparison.paths.push(name.clone());
        let path = (comparison.paths.len() - 1) as u32;
        comparison.pair_values(*x, *y, path)?;
    }
    while let Some((x, y, path)) = comparison.work.pop() {
        comparison.compare_pair(b, x, y, path)?;
    }
    Ok(comparison.pairs.len())
}
