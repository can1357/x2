//! The object runtime's tables in a heap image (ADR 0213): [`RtShared::image_save`] writes
//! every table that holds heap references or functions after the heap's image, and
//! [`RtShared::image_restore`] rebuilds a runtime from both. Tables keyed by this runtime's
//! hashes or addresses are rebuilt rather than copied, and [`Rt::finish_restore`] does what
//! needs the hash key and a thread (the rehash of every hashed container, the interned
//! strings).
//!
//! Every table is named in an exhaustive pattern, so a field added to [`RtShared`] or
//! [`Singletons`] does not compile until it is given a place in the image.

use core::ptr::NonNull;

use abi::{GcHeader, Kind, ObjKind, Value};
use gc::{Heap, HeapImage, ImageReader, ImageRefusal, ImageWriter, KindOps, Relocation, SizeFn};

use super::{Hooks, NO_METHODS, Rt, RtConfig, RtShared, Singletons};
use crate::codec_registry::CodecState;
use crate::dict::{FrozenDict, ShapeImage};
use crate::error::PyResult;
use crate::image::{AdmittedKinds, static_word, word_static};
use crate::intern;
use crate::layout::Gc;
use crate::typeobj::{MethodDef, Type};
use crate::weakref::{WeakEntry, WeakImage, WeakRef};

/// Version of the table layout; bump on any change.
const TABLES_FORMAT: u32 = 2;

/// What [`RtShared::image_restore`] leaves for [`Rt::finish_restore`]: the objects needing
/// rehash (`Dict`, `FrozenDict`, `Set`, `FrozenSet`, `Type`) and the interned strings, which
/// enter the table under the new hash key.
pub struct PendingRuntime {
    rehash: Vec<NonNull<GcHeader>>,
    strings: Vec<Value>,
    statics: Vec<(usize, usize, Value)>,
}

/// Writes the values, object addresses and executable addresses of the tables.
struct Out<'a>(&'a mut ImageWriter);

impl Out<'_> {
    fn value(&mut self, value: Value) {
        self.0.u64(value.to_bits());
    }

    fn values(&mut self, values: &[Value]) {
        for &value in values {
            self.value(value);
        }
    }

    fn object<T: crate::layout::HeapObject>(&mut self, object: Option<Gc<T>>) {
        self.0.usize(object.map_or(0, |object| object.as_ptr().addr()));
    }

    fn statik<T: Copy>(&mut self, value: Option<T>) {
        self.0.u64(static_word(value));
    }
}

/// Reads what [`Out`] wrote, moving heap references by the relocation and executable
/// addresses by its slide.
struct In<'a, 'b> {
    input: &'a mut ImageReader<'b>,
    relocation: &'a Relocation,
}

/// The error of a malformed or mismatched image.
fn malformed() -> String {
    "the heap image's runtime tables are malformed".to_owned()
}

impl In<'_, '_> {
    fn u64(&mut self) -> Result<u64, String> {
        self.input.u64().ok_or_else(malformed)
    }

    fn usize(&mut self) -> Result<usize, String> {
        self.input.usize().ok_or_else(malformed)
    }

    fn value(&mut self) -> Result<Value, String> {
        let value = Value::from_bits(self.u64()?);
        self.relocation.value(value).ok_or_else(malformed)
    }

    fn values<const N: usize>(&mut self, values: &mut [Value; N]) -> Result<(), String> {
        for value in values {
            *value = self.value()?;
        }
        Ok(())
    }

    fn address(&mut self) -> Result<Option<NonNull<GcHeader>>, String> {
        match self.usize()? {
            0 => Ok(None),
            address => {
                let moved = self.relocation.address(address).ok_or_else(malformed)?;
                Ok(NonNull::new(core::ptr::with_exposed_provenance_mut(moved)))
            }
        }
    }

    fn object<T: crate::layout::HeapObject>(&mut self) -> Result<Option<Gc<T>>, String> {
        // SAFETY: the address names an object of `T`'s family in the restored heap: it was
        // one when captured, and the relocation moved it with its object.
        Ok(self.address()?.map(|object| unsafe { Gc::<T>::from_header(object) }))
    }

    /// # Safety
    /// The word was written by [`Out::statik`] for a `T` of this build.
    unsafe fn statik<T: Copy>(&mut self) -> Result<Option<T>, String> {
        let word = self.u64()?;
        // SAFETY: the caller's contract.
        Ok(unsafe { word_static::<T>(word, self.relocation.slide()) })
    }
}

impl RtShared {
    /// Writes the runtime's tables for a heap image whose heap part was captured right
    /// before, with nothing changed since (ADR 0213).
    ///
    /// # Errors
    /// Tables an image cannot carry yet: registered weak references, members of weak
    /// lists, literal layouts and shapes, a bound C API, a JIT dependency hook.
    pub fn image_save(&self, out: &mut ImageWriter, rehash: &[usize]) -> Result<(), ImageRefusal> {
        let Self {
            consts,
            interned,
            hash_key: _,
            hash_salt: _,
            int_max_str_digits,
            cpu_count,
            heap,
            hooks: _,
            types: _,
            traceback_type,
            lazy_import_type,
            names,
            weak,
            subclasses,
            weak_lists,
            method_cache: _,
            codecs,
            text_scratch: _,
            import_hook,
            generator_next_hook,
            generator_consume_hook,
            module_getattr_opt,
            call_window_floor,
            generic_alias_hook,
            caller_globals_hook,
            foreign_doc_hook,
            c_sequence_hook,
            dict_watch_hook,
            unraisable_hook,
            warning_hook,
            bytes_warning,
            builtin_methods,
            content_sizes,
            tail_sizes,
            next_type_version,
            capi,
            capi_releases: _,
            capi_cyclic: _,
            jit_dep_hook,
            literal_shapes,
            js_random_state: _,
            js_random_seed: _,
            image_kinds,
        } = self;
        let refuse = |reason: &str| Err(ImageRefusal::new(reason, 0));
        if capi.is_some() {
            return refuse("the C API is bound");
        }
        if jit_dep_hook.is_some() {
            return refuse("the JIT is installed");
        }
        let Some(weak_image) = weak.image_entries() else {
            return refuse("weak reference callbacks are queued");
        };
        let Some(lists) = weak_lists.image_lists() else {
            return refuse("a weak list has members");
        };
        let Some(shapes) = literal_shapes.image_contents() else {
            return refuse("plain layouts or JavaScript object templates are recorded");
        };
        let mut out = Out(out);
        out.0.u32(TABLES_FORMAT);
        let Singletons {
            empty_str,
            empty_bytes,
            empty_tuple,
            latin1_chars,
            single_bytes,
            small_js_bigints,
            small_int_strs,
            memory_error,
            print_file_keyword,
            write_name,
            stdout_entry: _,
        } = consts;
        out.values(&[
            *empty_str,
            *empty_bytes,
            *empty_tuple,
            *memory_error,
            *print_file_keyword,
            *write_name,
        ]);
        out.values(latin1_chars);
        out.values(single_bytes);
        out.values(small_js_bigints);
        out.values(small_int_strs);
        let (strings, statics) = interned.image_contents();
        out.0.usize(strings.len());
        out.values(&strings);
        out.0.usize(statics.len());
        for (address, length, value) in statics {
            out.0.usize(address);
            out.0.usize(length);
            out.value(value);
        }
        out.0.usize(*int_max_str_digits);
        out.0.u32(*cpu_count as u32);
        for kind in ObjKind::ALL {
            match heap.kind_ops(kind) {
                Some(ops) => {
                    out.0.u8(1);
                    out.statik(ops.trace);
                    out.statik(Some(ops.size));
                    out.statik(ops.release);
                    out.0.u8(u8::from(heap.is_kind_parallel_safe(kind)));
                }
                None => out.0.u8(0),
            }
        }
        for slot in self.types.slots() {
            out.object(*slot);
        }
        out.object(*traceback_type);
        out.object(*lazy_import_type);
        out.values(names);
        out.statik(weak.hook());
        out.0.usize(weak_image.entries.len());
        out.0.usize(weak_image.references);
        out.0.usize(weak_image.with_callback);
        out.0.u64(weak_image.next_seq);
        for entry in &weak_image.entries {
            out.0.usize(entry.referent.addr().get());
            out.0.u64(entry.seq);
            out.object(entry.basic_ref);
            out.object(entry.basic_proxy);
            out.0.usize(entry.others.len());
            for &other in &entry.others {
                out.object(Some(other));
            }
        }
        let rows = subclasses.image_rows();
        out.0.usize(rows.len());
        for (base, row) in rows {
            out.0.usize(base.addr().get());
            out.0.usize(row.len());
            for subclass in row {
                out.0.usize(subclass.addr().get());
            }
        }
        out.0.usize(lists.len());
        for (next, prev) in lists {
            out.0.usize(next);
            out.0.usize(prev);
        }
        for word in codecs.image_words() {
            out.0.u64(word);
        }
        out.statik(*import_hook);
        out.statik(*generator_next_hook);
        out.statik(*generator_consume_hook);
        out.statik(*module_getattr_opt);
        out.statik(*call_window_floor);
        out.statik(*generic_alias_hook);
        out.statik(*caller_globals_hook);
        out.statik(*foreign_doc_hook);
        out.statik(*c_sequence_hook);
        out.statik(*dict_watch_hook);
        out.statik(*unraisable_hook);
        out.statik(*warning_hook);
        out.0.u8(*bytes_warning);
        for methods in builtin_methods {
            out.0
                .u64(if methods.is_empty() { 0 } else { methods.as_ptr().addr() as u64 });
            out.0.usize(methods.len());
        }
        for size in content_sizes {
            out.statik(*size);
        }
        for size in tail_sizes {
            out.statik(*size);
        }
        out.0.u32(*next_type_version);
        out.object(shapes.empty);
        out.object(shapes.symbol_type);
        out.0.usize(shapes.words);
        out.0.usize(shapes.ids.len());
        for (layout, id) in &shapes.ids {
            out.0.u32s(layout);
            out.0.u32(u32::from(*id));
        }
        out.0.usize(shapes.spellings.len());
        for (text, id) in &shapes.spellings {
            out.0.u32s(text);
            out.0.u32(*id);
        }
        out.0.usize(shapes.transitions.len());
        for &((shape, key), template) in &shapes.transitions {
            out.0.u32(u32::from(shape));
            out.0.usize(key);
            out.object(Some(template));
        }
        out.0.usize(shapes.deletions.len());
        for &((shape, entry), template) in &shapes.deletions {
            out.0.u32(u32::from(shape));
            out.0.u8(entry);
            out.object(Some(template));
        }
        image_kinds.encode(out.0);
        out.0.usize(rehash.len());
        for &address in rehash {
            out.0.usize(address);
        }
        Ok(())
    }

    /// Rebuilds a runtime from a heap image and the tables [`Self::image_save`] wrote after
    /// it, with `slide` the executable's slide since the capture. The hash key is this
    /// process's (`config.hash_seed`); the hash-dependent state waits for
    /// [`Rt::finish_restore`], which must run before anything else uses the runtime.
    ///
    /// # Errors
    /// A heap that cannot be mapped, an image that does not fit, malformed tables.
    pub fn image_restore(
        config: RtConfig,
        hooks: Hooks,
        image: &HeapImage<'_>,
        slide: usize,
        input: &mut ImageReader<'_>,
    ) -> Result<(Self, Relocation, PendingRuntime), String> {
        let (heap, relocation) =
            Heap::restore_image(config.heap, image, slide).map_err(|error| error.to_string())?;
        let mut shared = Self::with_heap(config.hash_seed, hooks, heap);
        let mut input = In {
            input,
            relocation: &relocation,
        };
        if input.input.u32() != Some(TABLES_FORMAT) {
            return Err(malformed());
        }
        let pending = shared.load_tables(&mut input)?;
        Ok((shared, relocation, pending))
    }

    /// [`Self::image_restore`]'s reading of the tables, in [`Self::image_save`]'s order.
    fn load_tables(&mut self, input: &mut In<'_, '_>) -> Result<PendingRuntime, String> {
        let consts = &mut self.consts;
        let mut first = [Value::UNBOUND; 6];
        input.values(&mut first)?;
        [
            consts.empty_str,
            consts.empty_bytes,
            consts.empty_tuple,
            consts.memory_error,
            consts.print_file_keyword,
            consts.write_name,
        ] = first;
        input.values(&mut consts.latin1_chars)?;
        input.values(&mut consts.single_bytes)?;
        input.values(&mut consts.small_js_bigints)?;
        input.values(&mut consts.small_int_strs)?;
        let count = input.input.count(8).ok_or_else(malformed)?;
        let strings = (0..count)
            .map(|_| input.value())
            .collect::<Result<Vec<_>, _>>()?;
        let count = input.input.count(24).ok_or_else(malformed)?;
        let mut statics = Vec::with_capacity(count);
        for _ in 0..count {
            let address = input.relocation.static_address(input.usize()?);
            let length = input.usize()?;
            statics.push((address, length, input.value()?));
        }
        self.int_max_str_digits = input.usize()?;
        self.cpu_count = input.input.u32().ok_or_else(malformed)? as i32;
        for kind in ObjKind::ALL {
            match input.input.u8().ok_or_else(malformed)? {
                0 => {}
                1 => {
                    // SAFETY: the words are this build's kind operations, of these types.
                    let ops = unsafe {
                        KindOps {
                            trace: input.statik()?,
                            size: input.statik::<SizeFn>()?.ok_or_else(malformed)?,
                            release: input.statik()?,
                        }
                    };
                    let parallel_safe = input.input.u8().ok_or_else(malformed)? != 0;
                    // The heap registers its own buffer kind.
                    if self.heap.kind_ops(kind).is_none() {
                        self.heap.register_kind(kind, ops);
                    }
                    self.heap.set_kind_parallel_safe(kind, parallel_safe);
                }
                _ => return Err(malformed()),
            }
        }
        for slot in self.types.image_slots() {
            *slot = input.object::<Type>()?;
        }
        self.traceback_type = input.object::<Type>()?;
        self.lazy_import_type = input.object::<Type>()?;
        input.values(&mut self.names)?;
        // SAFETY: the word is this build's weak-reference callback hook.
        self.weak.set_hook(unsafe { input.statik()? });
        let count = input.input.count(32).ok_or_else(malformed)?;
        let references = input.usize()?;
        let with_callback = input.usize()?;
        let next_seq = input.u64()?;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let referent = input.address()?.ok_or_else(malformed)?;
            let seq = input.u64()?;
            let basic_ref = input.object::<WeakRef>()?;
            let basic_proxy = input.object::<WeakRef>()?;
            let others = input.input.count(8).ok_or_else(malformed)?;
            let others = (0..others)
                .map(|_| input.object::<WeakRef>()?.ok_or_else(malformed))
                .collect::<Result<Vec<_>, _>>()?;
            entries.push(WeakEntry {
                referent,
                seq,
                basic_ref,
                basic_proxy,
                others,
            });
        }
        self.weak.image_restore(WeakImage {
            entries,
            references,
            with_callback,
            next_seq,
        });
        let count = input.input.count(16).ok_or_else(malformed)?;
        let mut rows = Vec::with_capacity(count);
        for _ in 0..count {
            let base = input.address()?.ok_or_else(malformed)?;
            let length = input.input.count(8).ok_or_else(malformed)?;
            let row = (0..length)
                .map(|_| input.address()?.ok_or_else(malformed))
                .collect::<Result<Vec<_>, _>>()?;
            rows.push((base, row));
        }
        self.subclasses.image_restore(rows);
        let count = input.input.count(16).ok_or_else(malformed)?;
        let lists = (0..count)
            .map(|_| Ok((input.usize()?, input.usize()?)))
            .collect::<Result<Vec<_>, String>>()?;
        self.weak_lists.image_restore(&lists);
        let mut words = [0; 6];
        for word in &mut words {
            *word = input.u64()?;
        }
        // SAFETY: the words are this build's codec hooks, captured by `image_words`.
        self.codecs = unsafe { CodecState::from_image_words(words, input.relocation.slide()) };
        // SAFETY: each word is this build's hook of the field's type, in `image_save`'s order.
        unsafe {
            self.import_hook = input.statik()?;
            self.generator_next_hook = input.statik()?;
            self.generator_consume_hook = input.statik()?;
            self.module_getattr_opt = input.statik()?;
            self.call_window_floor = input.statik()?;
            self.generic_alias_hook = input.statik()?;
            self.caller_globals_hook = input.statik()?;
            self.foreign_doc_hook = input.statik()?;
            self.c_sequence_hook = input.statik()?;
            self.dict_watch_hook = input.statik()?;
            self.unraisable_hook = input.statik()?;
            self.warning_hook = input.statik()?;
        }
        self.bytes_warning = input.input.u8().ok_or_else(malformed)?;
        for methods in &mut self.builtin_methods {
            let address = input.u64()?;
            let length = input.usize()?;
            *methods = if length == 0 {
                NO_METHODS
            } else {
                let start = core::ptr::with_exposed_provenance::<MethodDef>(
                    (address as usize).wrapping_add(input.relocation.slide()),
                );
                // SAFETY: the address and length are a static method table of this build,
                // moved by the executable's slide.
                unsafe { core::slice::from_raw_parts(start, length) }
            };
        }
        for size in &mut self.content_sizes {
            // SAFETY: the word is this build's content-size function.
            *size = unsafe { input.statik::<SizeFn>()? };
        }
        for size in &mut self.tail_sizes {
            // SAFETY: the word is this build's tail-size function.
            *size = unsafe { input.statik::<SizeFn>()? };
        }
        self.next_type_version = input.input.u32().ok_or_else(malformed)?;
        let empty = input.object()?;
        let symbol_type = input.object::<Type>()?;
        let words = input.usize()?;
        let mut tables = [Vec::new(), Vec::new()];
        for table in &mut tables {
            let count = input.input.count(8).ok_or_else(malformed)?;
            for _ in 0..count {
                let layout = input.input.u32s().ok_or_else(malformed)?.into_boxed_slice();
                table.push((layout, input.input.u32().ok_or_else(malformed)?));
            }
        }
        let [ids, spellings] = tables;
        let ids = ids
            .into_iter()
            .map(|(layout, id)| Ok((layout, u16::try_from(id).map_err(|_| malformed())?)))
            .collect::<Result<Vec<_>, String>>()?;
        let count = input.input.count(16).ok_or_else(malformed)?;
        let mut transitions = Vec::with_capacity(count);
        for _ in 0..count {
            let shape = u16::try_from(input.input.u32().ok_or_else(malformed)?)
                .map_err(|_| malformed())?;
            let key = input.relocation.address(input.usize()?).ok_or_else(malformed)?;
            let template = input.object::<FrozenDict>()?.ok_or_else(malformed)?;
            transitions.push(((shape, key), template));
        }
        let count = input.input.count(13).ok_or_else(malformed)?;
        let mut deletions = Vec::with_capacity(count);
        for _ in 0..count {
            let shape = u16::try_from(input.input.u32().ok_or_else(malformed)?)
                .map_err(|_| malformed())?;
            let entry = input.input.u8().ok_or_else(malformed)?;
            let template = input.object::<FrozenDict>()?.ok_or_else(malformed)?;
            deletions.push(((shape, entry), template));
        }
        self.literal_shapes.image_restore(ShapeImage {
            ids,
            spellings,
            words,
            transitions,
            deletions,
            empty,
            symbol_type,
        });
        self.image_kinds = AdmittedKinds::decode(input.input).ok_or_else(malformed)?;
        let count = input.input.count(8).ok_or_else(malformed)?;
        let mut rehash = Vec::with_capacity(count);
        for _ in 0..count {
            rehash.push(input.address()?.ok_or_else(malformed)?);
        }
        Ok(PendingRuntime {
            rehash,
            strings,
            statics,
        })
    }
}

impl Rt {
    /// Completes [`RtShared::image_restore`] on the restored runtime's first thread: rebuilds
    /// every hashed container under this process's hash key ([`crate::image::rehash_listed`])
    /// and the interned-string table.
    ///
    /// # Errors
    /// `MemoryError`, or the exception of a hash (which a captured image never raises).
    pub fn finish_restore(&mut self, pending: PendingRuntime) -> PyResult<()> {
        crate::image::rehash_listed(self, &pending.rehash)?;
        intern::image_restore(self, &pending.strings, &pending.statics)
    }

    /// The runtime's roots in a fixed order, named, for [`crate::image::compare`]: the
    /// singletons, the builtin types, the identifiers and the cached static spellings.
    pub fn image_roots(&self) -> Vec<(String, Value)> {
        let shared = self.shared.get();
        let consts = &shared.consts;
        let mut roots = vec![
            ("''".to_owned(), consts.empty_str),
            ("b''".to_owned(), consts.empty_bytes),
            ("()".to_owned(), consts.empty_tuple),
            ("the MemoryError instance".to_owned(), consts.memory_error),
            (
                "print's file keyword".to_owned(),
                consts.print_file_keyword,
            ),
            ("print's write name".to_owned(), consts.write_name),
        ];
        for (index, &value) in consts.latin1_chars.iter().enumerate() {
            roots.push((format!("chr({index})"), value));
        }
        for (index, &value) in consts.single_bytes.iter().enumerate() {
            roots.push((format!("bytes([{index}])"), value));
        }
        for (index, &value) in consts.small_js_bigints.iter().enumerate() {
            roots.push((format!("JS BigInt {index}"), value));
        }
        for (index, &value) in consts.small_int_strs.iter().enumerate() {
            roots.push((format!("str({})", index + 10), value));
        }
        for (index, slot) in shared.types.slots().iter().enumerate() {
            let value = slot.map_or(Value::NONE, |ty| Value::heap(Kind::Obj, ty.as_ptr()));
            roots.push((format!("builtin type {index}"), value));
        }
        for (name, ty) in [
            ("the traceback type", shared.traceback_type),
            ("the lazy-import type", shared.lazy_import_type),
        ] {
            roots.push((
                name.to_owned(),
                ty.map_or(Value::NONE, |ty| Value::heap(Kind::Obj, ty.as_ptr())),
            ));
        }
        for (index, &value) in shared.names.iter().enumerate() {
            roots.push((format!("identifier {index}"), value));
        }
        let (_, mut statics) = shared.interned.image_contents();
        statics.sort_unstable_by_key(|&(address, _, _)| address);
        for (address, _, value) in statics {
            roots.push((format!("static spelling at {address:#x}"), value));
        }
        roots
    }
}
