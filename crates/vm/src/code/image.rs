//! Code objects in heap images (ADR 0213).
//!
//! A code object owns memory outside the heap: its load block (the K block, the execution
//! copy and the immutable tables), its cache block, its analyses, and while deferred a
//! reference to its compiled unit or blob. An image holds code in one state, the one
//! [`prepare`] puts every code object in: prepared (its load block built, nothing deferred)
//! and not yet run (no cache block, the execution copy equal to the canonical words and
//! entered through [`LAZY_ENTRY`](super::LAZY_ENTRY)), with only the intrinsic constants
//! kept of its analyses. The heap's copy of a code object leaves the pointers to owned
//! memory zero ([`OWNED`]); [`save`] writes each load block to the image's code table, and
//! [`load`] gives every restored code object a fresh load block, its K values and the
//! pointers into the block moved, then links (or unlinks) every function.

use core::mem::{offset_of, size_of};
use core::ops::Range;
use core::ptr::{self, NonNull, null_mut};

use abi::{GcHeader, Ins, ObjKind, Op, Value};
use compiler::cache::INTRINSICS;
use gc::{ImageReader, ImageRefusal, ImageWriter, Relocation};
use objects::{Gc, Rt};

use super::{
    Code, JsBinSite, KBLOCK_HEADER_WORDS, KBlockHeader, LAZY_ENTRY, LAZY_HAS_UNIT_STEPS,
    unlinked_kbase,
};
use crate::function::Function;
use crate::state::VmThread;

/// The bytes of a code object that point to memory it owns: `kbase` and everything after
/// it (the execution copy, the cache block, the JIT's entries, the analyses, the deferred
/// unit). A heap image leaves them zero.
pub(crate) const OWNED: Range<usize> = offset_of!(Code, kbase)..size_of::<Code>();

/// The code objects of `rt`'s heap that `keep` selects.
fn codes(rt: &Rt, mut keep: impl FnMut(&Code) -> bool) -> Vec<Gc<Code>> {
    let mut codes = Vec::new();
    rt.heap().visit_objects(|object| {
        // SAFETY: the heap visits allocated objects; one of the Code family is a code object.
        unsafe {
            if object.as_ref().kind() == ObjKind::Code {
                let code = Gc::<Code>::from_header(object);
                if keep(&code) {
                    codes.push(code);
                }
            }
        }
    });
    codes
}

/// Puts every code object of `vm`'s heap in the state a heap image holds (module docs),
/// after a full collection: prepares the deferred ones (which may defer their children, so
/// until none is left) and turns the ones that ran back into code that has not run. What
/// the code does is unchanged; it materialises its caches again when it next runs.
///
/// # Errors
/// A code object an image cannot hold: one with JIT entries or baseline code, one rebuilt
/// through the code API (a twin, a supplied line table or cell order, a retained source),
/// a JavaScript function whose source stayed in its blob, or one whose unit fails to load.
pub(crate) fn prepare(vm: &mut VmThread) -> Result<(), ImageRefusal> {
    vm.rt.heap_mut().collect();
    loop {
        // Every code object listed is reachable (the collection kept it), and preparing one
        // unlinks nothing, so the list stays valid across the collections it may cause.
        let deferred = codes(&vm.rt, |code| !code.is_prepared());
        if deferred.is_empty() {
            break;
        }
        for code in deferred {
            if super::prepare(vm, code).is_err() {
                vm.rt.clear_exception();
                return Err(ImageRefusal::new(
                    "a code object whose unit fails to load",
                    code.as_ptr().addr(),
                ));
            }
        }
    }
    for code in codes(&vm.rt, |_| true) {
        dematerialise(&mut vm.rt, code)?;
    }
    Ok(())
}

/// Whether the canonical words hold a constant-step candidate (`IADDVK`, `ISUBVK`), as
/// `build_block` notes it in the lazy entry word.
fn has_unit_steps(canon: &[Ins]) -> bool {
    let mut words = canon.iter();
    while let Some(first) = words.next() {
        let prefix = first.prefix_words();
        let core = if prefix != 0 {
            match words.nth(prefix - 1) {
                Some(core) => core,
                None => return false,
            }
        } else {
            first
        };
        let Some(op) = core.op() else {
            return false;
        };
        if matches!(op, Op::IADDVK | Op::ISUBVK) {
            return true;
        }
        if op.info().x.is_some() {
            words.next();
        }
    }
    false
}

/// Puts one prepared code object in the not-yet-run state of an image (see [`prepare`]).
fn dematerialise(rt: &mut Rt, code: Gc<Code>) -> Result<(), ImageRefusal> {
    let refuse = |reason: &str| Err(ImageRefusal::new(reason, code.as_ptr().addr()));
    if !code.jit_entry.get().is_null() || !code.jit_loops.get().is_null() {
        return refuse("a code object with JIT entries");
    }
    if code.source_blob().is_some() {
        return refuse("a JavaScript function whose source stayed in its blob");
    }
    let header = code.kblock_header();
    // SAFETY: a non-null load block starts with its K block header.
    if !code.block().is_null() && unsafe { !(*header).baseline.is_null() } {
        return refuse("a code object with baseline code");
    }
    if !code.sites.get().is_null() {
        if code.is_materialised() {
            let canon = code.canon();
            let words = code.words.get();
            let flags = if has_unit_steps(canon) {
                LAZY_HAS_UNIT_STEPS
            } else {
                0
            };
            // SAFETY: the execution copy holds `canon.len()` words, distinct from the canonical
            // ones in the cache block; the K block header is live; no frame runs this code at
            // a capture point, and nothing else reads the cache pointers before the next run.
            unsafe {
                for (pc, &word) in canon.iter().enumerate() {
                    words.add(pc).write(word);
                }
                if !canon.is_empty() {
                    words.write(Ins::from_bits(flags | u32::from(LAZY_ENTRY)));
                }
                (*header).attr = null_mut();
                (*header).global = null_mut();
                (*header).call = null_mut();
                (*header).item = null_mut();
                (*header).iter = null_mut();
            }
        }
        // SAFETY: the cache block is released once, here; the tables over it are emptied
        // and the pointer cleared right after.
        let freed = unsafe { code.release_sites() };
        rt.heap_mut().note_external_free(freed);
        code.sites.set(null_mut());
        code.sites_words.set(0);
        code.attr.clear();
        code.global.clear();
        code.call.clear();
        code.item.clear();
        code.iter.clear();
    }
    // SAFETY: a non-null `analyses` is this code's live box.
    if let Some(analyses) = unsafe { code.analyses.get().as_ref() } {
        if !analyses.twin.get().is_none()
            || !analyses.name_source.get().is_none()
            || !analyses.wire_linetable.get().is_none()
            || analyses.wire_cellvars.get().is_some()
            || analyses.source.get().is_some()
        {
            return refuse("a code object rebuilt through the code API");
        }
        let intrinsics = analyses.intrinsics.get().cloned();
        // SAFETY: made by `Box::into_raw` in `Code::analyses`; replaced once, here.
        drop(unsafe { Box::from_raw(code.analyses.replace(null_mut())) });
        if let Some(intrinsics) = intrinsics {
            code.set_intrinsic_constants(intrinsics);
        }
    }
    Ok(())
}

/// Writes the code table of a heap image (after the interpreter's tables): for each code
/// object, its address, its load block and the address of its execution copy in it, and its
/// intrinsic constants; then the functions (linked and unlinked). [`prepare`] ran since the
/// capture's collection.
///
/// # Errors
/// A code object [`prepare`] did not put in the image's state.
pub(crate) fn save(rt: &Rt, out: &mut ImageWriter) -> Result<(), ImageRefusal> {
    let unlinked_sentinel = unlinked_kbase();
    let mut linked = Vec::new();
    let mut unlinked = Vec::new();
    rt.heap().visit_objects(|object| {
        // SAFETY: the heap visits allocated objects; one of the Function family is a function.
        unsafe {
            if object.as_ref().kind() == ObjKind::Function {
                let kbase = Gc::<Function>::from_header(object).kbase();
                if !kbase.is_null() && !ptr::eq(kbase, unlinked_sentinel) {
                    linked.push(object.addr().get());
                } else {
                    unlinked.push(object.addr().get());
                }
            }
        }
    });
    let codes = codes(rt, |_| true);
    out.usize(codes.len());
    for code in codes {
        let address = code.as_ptr().addr();
        if !code.is_prepared()
            || !code.sites.get().is_null()
            || !code.jit_entry.get().is_null()
            || !code.jit_loops.get().is_null()
            || !code.pending_data.get().is_null()
        {
            return Err(ImageRefusal::new(
                "a code object not prepared for an image",
                address,
            ));
        }
        out.usize(address);
        let block = code.block();
        out.usize(block.addr());
        if !block.is_null() {
            out.usize(code.words.get().addr());
            // SAFETY: the load block holds `block_words` initialised words.
            let words = unsafe {
                core::slice::from_raw_parts(block.cast::<u64>(), code.block_words.get() as usize)
            };
            out.u64s(words);
        }
        let intrinsics = code.intrinsic_constants();
        out.usize(intrinsics.len());
        for &(index, intrinsic) in intrinsics {
            out.usize(index);
            out.u8(intrinsic as u8);
        }
    }
    out.usize(linked.len());
    for address in linked {
        out.usize(address);
    }
    out.usize(unlinked.len());
    for address in unlinked {
        out.usize(address);
    }
    Ok(())
}

/// The restored object of `kind` that `relocation` moves the captured `address` to.
fn restored<T: objects::HeapObject>(
    rt: &Rt,
    relocation: &Relocation,
    address: usize,
    kind: ObjKind,
) -> Option<Gc<T>> {
    let address = relocation.address(address)?;
    let object = rt.heap().object_containing(address)?;
    // SAFETY: the heap returned an allocated object; its kind says which family it is.
    (object.addr().get() == address && unsafe { object.as_ref() }.kind() == kind)
        .then(|| unsafe { Gc::<T>::from_header(object) })
}

/// Reads the code table [`save`] wrote into the restored heap (whose code objects own
/// nothing yet): gives each code object its load block, its K values and the pointers into
/// the block moved, and its intrinsic constants, then links or unlinks every function.
/// A failure leaves every code object owning a whole block or nothing, so the heap can be
/// dropped.
///
/// # Errors
/// A malformed table, or no memory for a block.
pub(crate) fn load(
    rt: &mut Rt,
    input: &mut ImageReader<'_>,
    relocation: &Relocation,
) -> Result<(), String> {
    let malformed = || "the heap image's code table is malformed".to_owned();
    let count = input.usize().ok_or_else(malformed)?;
    for _ in 0..count {
        let address = input.usize().ok_or_else(malformed)?;
        let code = restored::<Code>(rt, relocation, address, ObjKind::Code).ok_or_else(malformed)?;
        let old_block = input.usize().ok_or_else(malformed)?;
        if old_block != 0 {
            let old_words = input.usize().ok_or_else(malformed)?;
            let word_bytes = input.u64_words().ok_or_else(malformed)?;
            let word_count = word_bytes.len();
            let header_words = KBLOCK_HEADER_WORDS + code.nconsts.get() as usize;
            let entry = old_words.wrapping_sub(old_block);
            if word_count != code.block_words.get() as usize
                || word_count < header_words
                || entry % size_of::<Ins>() != 0
                || entry + code.canon_len() * size_of::<Ins>() > word_count * size_of::<u64>()
            {
                return Err(malformed());
            }
            let Ok(block) = rt.buffer_alloc::<Value>(word_count) else {
                rt.clear_exception();
                return Err("no memory for a code block".to_owned());
            };
            let block = block.as_ptr();
            let base = block.cast::<u8>();
            // SAFETY: the fresh block holds `word_count` 8-byte words; the K block header and
            // the constants start it (checked above); the pointers it holds into itself move
            // with it, retaining `block`'s provenance, and its values move with the heap.
            unsafe {
                base.copy_from_nonoverlapping(word_bytes.0.as_ptr(), word_bytes.0.len());
                let new_words = base.add(entry).cast::<Ins>();
                let header = block.cast::<KBlockHeader>();
                (*header).entry = new_words;
                if !(*header).hot.is_null() {
                    let hot_off = (*header).hot.addr().wrapping_sub(old_block);
                    (*header).hot = base.wrapping_add(hot_off).cast::<u16>();
                }
                if !(*header).js_bin.is_null() {
                    // `js_bin` is biased by `-(words.addr() / 4 + binary_first)` elements of
                    // `JsBinSite`; unbias with `old_words`, rebase to `block`, rebias with
                    // `new_words`.
                    let old_unbiased = (*header)
                        .js_bin
                        .addr()
                        .wrapping_add((old_words / size_of::<Ins>()).wrapping_mul(size_of::<JsBinSite>()));
                    let bin_off = old_unbiased.wrapping_sub(old_block);
                    let new_unbiased = base.wrapping_add(bin_off).cast::<JsBinSite>();
                    (*header).js_bin = new_unbiased.wrapping_sub(new_words.addr() / size_of::<Ins>());
                }
                (*header).code = relocation.value((*header).code).ok_or_else(malformed)?;
                let constants = block.add(KBLOCK_HEADER_WORDS);
                for index in 0..code.nconsts.get() as usize {
                    let slot = constants.add(index);
                    slot.write(relocation.value(slot.read()).ok_or_else(malformed)?);
                }
                code.words.set(new_words);
                code.kbase.set(constants);
            }
        }
        let intrinsics = input.usize().ok_or_else(malformed)?;
        if intrinsics != 0 {
            let mut entries = Vec::with_capacity(intrinsics.min(input.remaining()));
            for _ in 0..intrinsics {
                let index = input.usize().ok_or_else(malformed)?;
                let intrinsic = *INTRINSICS
                    .get(usize::from(input.u8().ok_or_else(malformed)?))
                    .ok_or_else(malformed)?;
                entries.push((index, intrinsic));
            }
            code.set_intrinsic_constants(entries.into_boxed_slice());
        }
    }
    let linked = input.usize().ok_or_else(malformed)?;
    for _ in 0..linked {
        let address = input.usize().ok_or_else(malformed)?;
        let function =
            restored::<Function>(rt, relocation, address, ObjKind::Function).ok_or_else(malformed)?;
        function.image_link();
    }
    let unlinked = input.usize().ok_or_else(malformed)?;
    for _ in 0..unlinked {
        let address = input.usize().ok_or_else(malformed)?;
        let function =
            restored::<Function>(rt, relocation, address, ObjKind::Function).ok_or_else(malformed)?;
        function.image_unlink();
    }
    Ok(())
}

/// Checks a code object of a restored interpreter against its original, for the
/// object-by-object comparison (`X2_HEAP_IMAGE=verify`): the same block size, constants count,
/// execution copy, loop headers and intrinsic constants (the K values pair through the
/// objects' referents). The hot counters and binary-site states in the block are left out:
/// they count what the start-up ran, which the hash key steers. Both are in the state
/// [`prepare`] leaves.
pub(crate) fn compare(x: NonNull<GcHeader>, y: NonNull<GcHeader>) -> Result<(), String> {
    // SAFETY: the comparison passes paired live objects of the Code family.
    let (x, y) = unsafe { (Gc::<Code>::from_header(x), Gc::<Code>::from_header(y)) };
    let execution = |code: &Code| {
        if code.block().is_null() || code.canon_len() == 0 {
            return Vec::new();
        }
        // SAFETY: the execution copy holds `canon_len` words inside the live load block.
        unsafe { core::slice::from_raw_parts(code.words.get().cast::<u32>(), code.canon_len()) }
            .to_vec()
    };
    if x.block_words.get() != y.block_words.get()
        || x.nconsts.get() != y.nconsts.get()
        || execution(&x) != execution(&y)
        || x.loops() != y.loops()
        || x.intrinsic_constants() != y.intrinsic_constants()
    {
        return Err("code objects differ".to_owned());
    }
    Ok(())
}
