//! Heap images (ADR 0213): a copy of every live object of a heap, with the positions of the
//! words that hold heap addresses and of those that point into the executable, so that
//! another heap, in this process or a later one, can be rebuilt from it without running the
//! code that built the original.
//!
//! [`Heap::capture_image`](crate::Heap::capture_image) copies a heap that a full collection
//! just left with old objects only; [`Heap::restore_image`](crate::Heap::restore_image)
//! rebuilds one and returns the [`Relocation`] that moves the embedder's own references
//! (roots kept in Rust tables) the same way. The embedder classifies its objects through an
//! [`ImageClassifier`]: which objects may enter an image at all, which of their words point
//! into the executable, and which bytes are plain data.
//!
//! [`ImageWriter`] and [`ImageReader`] are the little-endian encoding every layer of an image
//! file uses; a reader never panics on malformed input, it returns `None`.

use core::fmt;
use core::ops::Range;
use core::ptr::NonNull;
use std::borrow::Cow;

use abi::{GcHeader, Value};

/// Why a heap could not be captured into an image: the reason and the object concerned (0
/// for the heap as a whole).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRefusal {
    /// What stops the capture.
    pub reason: String,
    /// The address of the object concerned, or 0.
    pub object: usize,
}

impl ImageRefusal {
    /// A refusal for `object` (0: the heap).
    pub fn new(reason: impl Into<String>, object: usize) -> Self {
        Self {
            reason: reason.into(),
            object,
        }
    }
}

impl fmt::Display for ImageRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.object == 0 {
            f.write_str(&self.reason)
        } else {
            write!(f, "{} (object {:#x})", self.reason, self.object)
        }
    }
}

/// What the embedder knows about the words of the objects it allocated, for
/// [`Heap::capture_image`](crate::Heap::capture_image).
pub trait ImageClassifier {
    /// Checks that `object` may enter an image: nothing it holds lives outside the heap or the
    /// executable (Rust or C allocations, descriptors, threads). The error says why not.
    fn admit(&self, object: NonNull<GcHeader>) -> Result<(), String>;

    /// Appends the byte offsets, from the object's start, of the words of `object` that hold
    /// pointers into the executable (functions, static tables, static text), null or not.
    fn statics(&self, object: NonNull<GcHeader>, offsets: &mut Vec<u32>);

    /// Appends the byte ranges of `object`, from its start, that hold plain data only (text,
    /// numbers, packed fields) and are never read as pointers.
    fn opaque(&self, object: NonNull<GcHeader>, ranges: &mut Vec<Range<usize>>);

    /// The bytes of `object`, from its start, that point outside the heap and the executable
    /// (to memory the object owns, which the embedder carries in its own tables): they are
    /// zero in the image, so a restored object owns nothing until the embedder fills them.
    fn scrub(&self, object: NonNull<GcHeader>) -> Option<Range<usize>>;

    /// Puts run-dependent fields of `object` in their canonical state in `copy` (the image's
    /// copy of the object, never the live object): cached hashes to "not computed" so a
    /// restore needs no pass over strings, bytes or weak references.
    fn canonicalize(&self, _object: NonNull<GcHeader>, _copy: &mut [u8]) {}

    /// The addresses the executable is mapped at: a word in this range that is neither a
    /// declared static pointer nor in an opaque range refuses the capture (a restore would
    /// not move it).
    fn executable(&self) -> Range<usize>;
}

/// A sequence of little-endian `u32` words: owned when captured, borrowed directly from the
/// image file when decoded so restoring allocates no per-chunk word vectors.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct U32Words<'a>(pub Cow<'a, [u8]>);

impl U32Words<'_> {
    /// Encodes `values` into an owned little-endian byte buffer.
    pub fn from_slice(values: &[u32]) -> U32Words<'static> {
        let mut bytes = Vec::with_capacity(values.len() * 4);
        for &value in values {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        U32Words(Cow::Owned(bytes))
    }

    /// Appends one word.
    pub fn push(&mut self, value: u32) {
        self.0.to_mut().extend_from_slice(&value.to_le_bytes());
    }

    /// Number of `u32` words.
    pub fn len(&self) -> usize {
        self.0.len() / 4
    }

    /// Whether there are no words.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Iterates the words in order.
    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.0
            .chunks_exact(4)
            .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }
}

/// A sequence of little-endian `u64` words: owned when captured, borrowed directly from the
/// image file when decoded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct U64Words<'a>(pub Cow<'a, [u8]>);

impl U64Words<'_> {
    /// Encodes `values` into an owned little-endian byte buffer.
    pub fn from_slice(values: &[u64]) -> U64Words<'static> {
        let mut bytes = Vec::with_capacity(values.len() * 8);
        for &value in values {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        U64Words(Cow::Owned(bytes))
    }

    /// Number of `u64` words.
    pub fn len(&self) -> usize {
        self.0.len() / 8
    }

    /// Whether there are no words.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Word `index` (below [`Self::len`]).
    pub fn get(&self, index: usize) -> u64 {
        let at = index * 8;
        u64::from_le_bytes([
            self.0[at],
            self.0[at + 1],
            self.0[at + 2],
            self.0[at + 3],
            self.0[at + 4],
            self.0[at + 5],
            self.0[at + 6],
            self.0[at + 7],
        ])
    }

    /// Whether bit `slot` is set.
    pub fn bit(&self, slot: usize) -> bool {
        self.get(slot / 64) & (1_u64 << (slot % 64)) != 0
    }

    /// Iterates the words in order.
    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.0.chunks_exact(8).map(|bytes| {
            u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ])
        })
    }
}

/// One active `256 KiB` chunk in an image: either a medium arena (`640..=8192 B`) or a Green
/// Tea chunk of `16 KiB` small-object spans (`16..=512 B`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArenaChunkImage<'a> {
    /// A medium `256 KiB` arena chunk.
    Medium(ChunkImage<'a>),
    /// A `256 KiB` Green Tea chunk holding one or more active `16 KiB` sub-spans.
    Gt(GtChunkImage<'a>),
}

impl ArenaChunkImage<'_> {
    /// The chunk's index in the arena reservation.
    pub const fn chunk(&self) -> u32 {
        match self {
            Self::Medium(chunk) => chunk.chunk,
            Self::Gt(chunk) => chunk.chunk,
        }
    }
}

/// One medium-object arena chunk of an image; its bytes and word lists are borrowed from an
/// image file when decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkImage<'a> {
    /// The chunk's index in the arena reservation; a restored heap puts it at the same index.
    pub chunk: u32,
    /// Its size class index (`GT_CLASS_COUNT..CLASS_COUNT`).
    pub class: u8,
    /// Its [`Space`](crate::arena::Space) discriminant.
    pub space: u8,
    /// The slots copied: every allocated slot lies below.
    pub slots: u32,
    /// The allocation bitmap, one bit per slot of the chunk.
    pub allocated: U64Words<'a>,
    /// The slots whose kind has a release function (the arena's release bitmap), or empty
    /// when none needs release.
    pub release: U64Words<'a>,
    /// The first `slots` slots; free slots and the bytes past each object's size are zero.
    pub bytes: Cow<'a, [u8]>,
    /// Indices of the words of `bytes` that hold heap addresses (raw or boxed).
    pub heap_words: U32Words<'a>,
    /// Indices of the words of `bytes` that point into the executable.
    pub static_words: U32Words<'a>,
}

/// One `256 KiB` Green Tea chunk of an image and its active `16 KiB` sub-spans.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GtChunkImage<'a> {
    /// The chunk's index in the arena reservation.
    pub chunk: u32,
    /// Active non-empty sub-spans in strictly increasing sub-span order.
    pub spans: Vec<SpanImage<'a>>,
}

/// One active `16 KiB` Green Tea sub-span inside a [`GtChunkImage`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanImage<'a> {
    /// Sub-span index `0..SPANS_PER_CHUNK`.
    pub sub: u8,
    /// Its size class index (`0..GT_CLASS_COUNT`).
    pub class: u8,
    /// Its [`Space`](crate::arena::Space) discriminant.
    pub space: u8,
    /// The slots copied: every allocated slot lies below.
    pub slots: u32,
    /// The allocation bitmap, one bit per slot of the span.
    pub allocated: U64Words<'a>,
    /// The release bitmap, or empty when no slot in this span needs a release function.
    pub release: U64Words<'a>,
    /// The first `slots` slots; free slots and the bytes past each object's size are zero.
    pub bytes: Cow<'a, [u8]>,
    /// Indices of the words of `bytes` that hold heap addresses (raw or boxed).
    pub heap_words: U32Words<'a>,
    /// Indices of the words of `bytes` that point into the executable.
    pub static_words: U32Words<'a>,
}

/// One large object of an image; its bytes are borrowed from an image file when decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LargeImage<'a> {
    /// Its address in the captured heap.
    pub address: usize,
    /// Its slot size in bytes (a multiple of 16).
    pub size: usize,
    /// Whether its kind holds no references (a byte string, a str, a big int).
    pub leaf: bool,
    /// Its bytes; past the object's size they are zero.
    pub bytes: Cow<'a, [u8]>,
    /// Indices of the words of `bytes` that hold heap addresses.
    pub heap_words: U32Words<'a>,
    /// Indices of the words of `bytes` that point into the executable.
    pub static_words: U32Words<'a>,
}

/// Every live object of a heap and what is needed to place them in another one. A captured
/// image owns its bytes (`'static`); a decoded one borrows them from the image file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeapImage<'a> {
    /// Start of the captured heap's arena reservation.
    pub arena_base: usize,
    /// Its size in bytes.
    pub arena_bytes: usize,
    /// The non-empty arena and Green Tea chunks, in strictly ascending chunk order.
    pub chunks: Vec<ArenaChunkImage<'a>>,
    /// The large objects, in address order.
    pub large: Vec<LargeImage<'a>>,
    /// The objects registered for finalization, by captured address.
    pub finalizers: Vec<usize>,
    /// Objects in the image.
    pub objects: usize,
    /// Bytes they occupy (slot sizes, whole pages for large objects).
    pub bytes: usize,
}

/// Version of [`HeapImage::encode`]'s layout; bump on any change.
const HEAP_IMAGE_FORMAT: u32 = 2;

/// Tag byte for [`ArenaChunkImage::Medium`].
const CHUNK_MEDIUM: u8 = 0;
/// Tag byte for [`ArenaChunkImage::Gt`].
const CHUNK_GT: u8 = 1;

impl<'a> HeapImage<'a> {
    /// Appends the image to `out`.
    pub fn encode(&self, out: &mut ImageWriter) {
        out.u32(HEAP_IMAGE_FORMAT);
        out.usize(self.arena_base);
        out.usize(self.arena_bytes);
        out.usize(self.objects);
        out.usize(self.bytes);
        out.usize(self.chunks.len());
        for chunk in &self.chunks {
            match chunk {
                ArenaChunkImage::Medium(chunk) => {
                    out.u8(CHUNK_MEDIUM);
                    out.u32(chunk.chunk);
                    out.u8(chunk.class);
                    out.u8(chunk.space);
                    out.u32(chunk.slots);
                    out.u64_words(&chunk.allocated);
                    out.u64_words(&chunk.release);
                    out.bytes(&chunk.bytes);
                    out.u32_words(&chunk.heap_words);
                    out.u32_words(&chunk.static_words);
                }
                ArenaChunkImage::Gt(chunk) => {
                    out.u8(CHUNK_GT);
                    out.u32(chunk.chunk);
                    out.usize(chunk.spans.len());
                    for span in &chunk.spans {
                        out.u8(span.sub);
                        out.u8(span.class);
                        out.u8(span.space);
                        out.u32(span.slots);
                        out.u64_words(&span.allocated);
                        out.u64_words(&span.release);
                        out.bytes(&span.bytes);
                        out.u32_words(&span.heap_words);
                        out.u32_words(&span.static_words);
                    }
                }
            }
        }
        out.usize(self.large.len());
        for large in &self.large {
            out.usize(large.address);
            out.usize(large.size);
            out.u8(u8::from(large.leaf));
            out.bytes(&large.bytes);
            out.u32_words(&large.heap_words);
            out.u32_words(&large.static_words);
        }
        out.usize(self.finalizers.len());
        for &object in &self.finalizers {
            out.usize(object);
        }
    }

    /// Decodes an image [`Self::encode`] wrote; `None` for malformed input. Every index the
    /// image holds is checked against the bytes it indexes, so a restore of a decoded image
    /// never writes outside the objects it copies.
    pub fn decode(input: &mut ImageReader<'a>) -> Option<Self> {
        if input.u32()? != HEAP_IMAGE_FORMAT {
            return None;
        }
        let arena_base = input.usize()?;
        let arena_bytes = input.usize()?;
        let objects = input.usize()?;
        let bytes = input.usize()?;
        let count = input.count(13)?;
        let mut chunks = Vec::with_capacity(count);
        let mut previous = None;
        for _ in 0..count {
            let tag = input.u8()?;
            let chunk = input.u32()?;
            if previous.is_some_and(|previous| chunk <= previous) {
                return None;
            }
            previous = Some(chunk);
            match tag {
                CHUNK_MEDIUM => {
                    let class = input.u8()?;
                    let space = input.u8()?;
                    let slots = input.u32()?;
                    if usize::from(class) < crate::size_class::GT_CLASS_COUNT
                        || usize::from(class) >= crate::size_class::CLASS_COUNT
                        || crate::arena::Space::from_u8(space).is_none()
                    {
                        return None;
                    }
                    let slot = crate::SizeClass::from_index(usize::from(class)).bytes();
                    let capacity = crate::arena::ARENA_SIZE / slot;
                    let words = capacity.div_ceil(64);
                    let allocated = input.u64_words()?;
                    let release = input.u64_words()?;
                    let copied = input.slice()?;
                    if slots as usize > capacity
                        || allocated.len() != words
                        || (!release.is_empty() && release.len() != words)
                        || copied.len() != slots as usize * slot
                        || !bits_below(&allocated, slots as usize)
                    {
                        return None;
                    }
                    let heap_words = input.u32_words()?;
                    let static_words = input.u32_words()?;
                    if !words_inside(&heap_words, copied.len())
                        || !words_inside(&static_words, copied.len())
                    {
                        return None;
                    }
                    chunks.push(ArenaChunkImage::Medium(ChunkImage {
                        chunk,
                        class,
                        space,
                        slots,
                        allocated,
                        release,
                        bytes: Cow::Borrowed(copied),
                        heap_words,
                        static_words,
                    }));
                }
                CHUNK_GT => {
                    let span_count = input.count(15)?;
                    if span_count == 0 || span_count > crate::span::SPANS_PER_CHUNK {
                        return None;
                    }
                    let mut spans = Vec::with_capacity(span_count);
                    let mut previous_sub = None;
                    for _ in 0..span_count {
                        let sub = input.u8()?;
                        let class = input.u8()?;
                        let space = input.u8()?;
                        let slots = input.u32()?;
                        if usize::from(sub) >= crate::span::SPANS_PER_CHUNK
                            || previous_sub.is_some_and(|prev| sub <= prev)
                            || usize::from(class) >= crate::size_class::GT_CLASS_COUNT
                            || crate::arena::Space::from_u8(space).is_none()
                        {
                            return None;
                        }
                        previous_sub = Some(sub);
                        let slot = crate::SizeClass::from_index(usize::from(class)).bytes();
                        let capacity = crate::span::SPAN_SIZE / slot;
                        let words = capacity.div_ceil(64);
                        let allocated = input.u64_words()?;
                        let release = input.u64_words()?;
                        let copied = input.slice()?;
                        if slots as usize > capacity
                            || allocated.len() != words
                            || (!release.is_empty() && release.len() != words)
                            || copied.len() != slots as usize * slot
                            || !bits_below(&allocated, slots as usize)
                        {
                            return None;
                        }
                        let heap_words = input.u32_words()?;
                        let static_words = input.u32_words()?;
                        if !words_inside(&heap_words, copied.len())
                            || !words_inside(&static_words, copied.len())
                        {
                            return None;
                        }
                        spans.push(SpanImage {
                            sub,
                            class,
                            space,
                            slots,
                            allocated,
                            release,
                            bytes: Cow::Borrowed(copied),
                            heap_words,
                            static_words,
                        });
                    }
                    chunks.push(ArenaChunkImage::Gt(GtChunkImage { chunk, spans }));
                }
                _ => return None,
            }
        }
        let count = input.count(25)?;
        let mut large = Vec::with_capacity(count);
        for _ in 0..count {
            let address = input.usize()?;
            let size = input.usize()?;
            let leaf = input.u8()? != 0;
            let copied = input.slice()?;
            if size == 0 || !size.is_multiple_of(16) || copied.len() != size {
                return None;
            }
            let heap_words = input.u32_words()?;
            let static_words = input.u32_words()?;
            if !words_inside(&heap_words, size) || !words_inside(&static_words, size) {
                return None;
            }
            large.push(LargeImage {
                address,
                size,
                leaf,
                bytes: Cow::Borrowed(copied),
                heap_words,
                static_words,
            });
        }
        let count = input.count(8)?;
        let mut finalizers = Vec::with_capacity(count);
        for _ in 0..count {
            finalizers.push(input.usize()?);
        }
        Some(Self {
            arena_base,
            arena_bytes,
            chunks,
            large,
            finalizers,
            objects,
            bytes,
        })
    }
}

/// Whether no bit at or past `slots` is set.
fn bits_below(bits: &U64Words<'_>, slots: usize) -> bool {
    bits.iter().enumerate().all(|(word, bits)| {
        let first = word * 64;
        if first >= slots {
            bits == 0
        } else if slots - first >= 64 {
            true
        } else {
            bits >> (slots - first) == 0
        }
    })
}

/// Whether every word index lies inside `len` bytes.
fn words_inside(words: &U32Words<'_>, len: usize) -> bool {
    words
        .iter()
        .all(|word| (word as usize + 1).checked_mul(8).is_some_and(|end| end <= len))
}

/// How the addresses of a captured heap map to a restored one, and how far the executable
/// moved between the capturing process and this one.
#[derive(Clone, Debug)]
pub struct Relocation {
    /// The captured arena reservation.
    arena: Range<usize>,
    /// Where it starts now.
    arena_target: usize,
    /// Captured large objects `(start, end, new start)`, sorted by start.
    large: Vec<(usize, usize, usize)>,
    /// Added to every pointer into the executable.
    slide: usize,
}

impl Relocation {
    /// The mapping of a captured arena reservation at `arena` onto one at `target`, with
    /// executable pointers moved by `slide` (wrapping).
    pub(crate) const fn new(arena: Range<usize>, target: usize, slide: usize) -> Self {
        Self {
            arena,
            arena_target: target,
            large: Vec::new(),
            slide,
        }
    }

    /// Records that the large object captured at `start..end` now starts at `target`.
    pub(crate) fn add_large(&mut self, start: usize, end: usize, target: usize) {
        self.large.push((start, end, target));
        self.large.sort_unstable_by_key(|&(start, _, _)| start);
    }

    /// Whether every heap address stays where it was (the restored arena reservation starts
    /// at the captured one and every large object kept its address): heap words need no
    /// relocation then.
    pub fn is_identity(&self) -> bool {
        self.arena.start == self.arena_target
            && self.large.iter().all(|&(start, _, target)| start == target)
    }

    /// Where the heap byte captured at `address` is now; `None` outside the captured heap.
    pub fn address(&self, address: usize) -> Option<usize> {
        if self.arena.contains(&address) {
            return Some(address - self.arena.start + self.arena_target);
        }
        let index = self.large.partition_point(|&(start, _, _)| start <= address);
        let &(start, end, target) = self.large.get(index.checked_sub(1)?)?;
        (address < end).then(|| address - start + target)
    }

    /// `value` with its heap address moved; immediates and floats unchanged. `None` for a
    /// heap value outside the captured heap.
    pub fn value(&self, value: Value) -> Option<Value> {
        if !value.is_heap() {
            return Some(value);
        }
        let bits = value.to_bits();
        let moved = self.address(value.addr())?;
        Some(Value::from_bits(
            (bits & !Value::PAYLOAD_MASK) | moved as u64,
        ))
    }

    /// A captured raw heap word (an address or a boxed value) moved; `None` outside the
    /// captured heap.
    pub fn word(&self, word: u64) -> Option<u64> {
        if word >= Value::HEAP_MIN {
            self.value(Value::from_bits(word)).map(Value::to_bits)
        } else {
            self.address(word as usize).map(|address| address as u64)
        }
    }

    /// The executable's slide: what to add to a captured pointer into the executable.
    pub const fn slide(&self) -> usize {
        self.slide
    }

    /// A captured pointer into the executable, moved.
    pub const fn static_address(&self, address: usize) -> usize {
        address.wrapping_add(self.slide)
    }
}

/// The little-endian encoder of image files.
#[derive(Default, Debug)]
pub struct ImageWriter {
    out: Vec<u8>,
}

impl ImageWriter {
    /// An empty encoder.
    pub const fn new() -> Self {
        Self { out: Vec::new() }
    }

    /// The bytes written so far.
    pub fn finish(self) -> Vec<u8> {
        self.out
    }

    /// Bytes written so far.
    pub const fn len(&self) -> usize {
        self.out.len()
    }

    /// Whether nothing was written.
    pub const fn is_empty(&self) -> bool {
        self.out.is_empty()
    }

    /// One byte.
    pub fn u8(&mut self, value: u8) {
        self.out.push(value);
    }

    /// A `u32`.
    pub fn u32(&mut self, value: u32) {
        self.out.extend_from_slice(&value.to_le_bytes());
    }

    /// A `u64`.
    pub fn u64(&mut self, value: u64) {
        self.out.extend_from_slice(&value.to_le_bytes());
    }

    /// A `usize`, as a `u64`.
    pub fn usize(&mut self, value: usize) {
        self.u64(value as u64);
    }

    /// Bytes as they are, without a length.
    pub fn raw(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }

    /// A length-prefixed byte string.
    pub fn bytes(&mut self, bytes: &[u8]) {
        self.usize(bytes.len());
        self.out.extend_from_slice(bytes);
    }

    /// A length-prefixed text.
    pub fn text(&mut self, text: &str) {
        self.bytes(text.as_bytes());
    }

    /// A length-prefixed sequence of `u32`s.
    pub fn u32s(&mut self, values: &[u32]) {
        self.usize(values.len());
        for &value in values {
            self.u32(value);
        }
    }

    /// A length-prefixed sequence of `u64`s.
    pub fn u64s(&mut self, values: &[u64]) {
        self.usize(values.len());
        for &value in values {
            self.u64(value);
        }
    }

    /// A length-prefixed [`U32Words`].
    pub fn u32_words(&mut self, words: &U32Words<'_>) {
        self.usize(words.len());
        self.out.extend_from_slice(&words.0);
    }

    /// A length-prefixed [`U64Words`].
    pub fn u64_words(&mut self, words: &U64Words<'_>) {
        self.usize(words.len());
        self.out.extend_from_slice(&words.0);
    }
}

/// The decoder of what an [`ImageWriter`] wrote; every read returns `None` past the end.
#[derive(Debug)]
pub struct ImageReader<'a> {
    input: &'a [u8],
}

impl<'a> ImageReader<'a> {
    /// A decoder of `input`.
    pub const fn new(input: &'a [u8]) -> Self {
        Self { input }
    }

    /// Bytes not read yet.
    pub const fn remaining(&self) -> usize {
        self.input.len()
    }

    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        if len > self.input.len() {
            return None;
        }
        let (head, tail) = self.input.split_at(len);
        self.input = tail;
        Some(head)
    }

    /// One byte.
    pub fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|bytes| bytes[0])
    }

    /// A `u32`.
    pub fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    /// A `u64`.
    pub fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    /// A `usize`.
    pub fn usize(&mut self) -> Option<usize> {
        usize::try_from(self.u64()?).ok()
    }

    /// A count of elements that each take at least `min` bytes: rejected when the input
    /// cannot hold them, so no reader allocates for a corrupt count.
    pub fn count(&mut self, min: usize) -> Option<usize> {
        let count = self.usize()?;
        (count.checked_mul(min.max(1))? <= self.input.len()).then_some(count)
    }

    /// The next `len` bytes, borrowed.
    pub fn raw(&mut self, len: usize) -> Option<&'a [u8]> {
        self.take(len)
    }

    /// A length-prefixed byte string, borrowed.
    pub fn slice(&mut self) -> Option<&'a [u8]> {
        let len = self.usize()?;
        self.take(len)
    }

    /// A length-prefixed byte string.
    pub fn bytes(&mut self) -> Option<Vec<u8>> {
        self.slice().map(<[u8]>::to_vec)
    }

    /// A length-prefixed UTF-8 text.
    pub fn text(&mut self) -> Option<&'a str> {
        core::str::from_utf8(self.slice()?).ok()
    }

    /// A length-prefixed sequence of `u32`s.
    pub fn u32s(&mut self) -> Option<Vec<u32>> {
        let count = self.count(4)?;
        (0..count).map(|_| self.u32()).collect()
    }

    /// A length-prefixed sequence of `u64`s.
    pub fn u64s(&mut self) -> Option<Vec<u64>> {
        let count = self.count(8)?;
        (0..count).map(|_| self.u64()).collect()
    }

    /// A borrowed length-prefixed sequence of little-endian `u32`s.
    pub fn u32_words(&mut self) -> Option<U32Words<'a>> {
        let count = self.count(4)?;
        let bytes = self.take(count * 4)?;
        Some(U32Words(Cow::Borrowed(bytes)))
    }

    /// A borrowed length-prefixed sequence of little-endian `u64`s.
    pub fn u64_words(&mut self) -> Option<U64Words<'a>> {
        let count = self.count(8)?;
        let bytes = self.take(count * 8)?;
        Some(U64Words(Cow::Borrowed(bytes)))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ArenaChunkImage, ChunkImage, GtChunkImage, HeapImage, ImageReader, ImageWriter, LargeImage,
        Relocation, SpanImage, U32Words, U64Words,
    };
    use abi::{Kind, Value};

    #[test]
    fn a_decoded_image_equals_the_encoded_one_and_truncations_are_rejected() {
        let gt_words = (crate::span::SPAN_SIZE / 16).div_ceil(64);
        let mut gt_alloc = vec![0_u64; gt_words];
        gt_alloc[0] = 0b11;
        let med_class = crate::size_class::GT_CLASS_COUNT;
        let med_slot = crate::SizeClass::from_index(med_class).bytes();
        let med_words = (crate::arena::ARENA_SIZE / med_slot).div_ceil(64);
        let mut med_alloc = vec![0_u64; med_words];
        med_alloc[0] = 0b1;
        let image = HeapImage {
            arena_base: 0x1000_0000_0000,
            arena_bytes: 1 << 30,
            chunks: vec![
                ArenaChunkImage::Gt(GtChunkImage {
                    chunk: 0,
                    spans: vec![SpanImage {
                        sub: 1,
                        class: 0,
                        space: 0,
                        slots: 2,
                        allocated: U64Words::from_slice(&gt_alloc),
                        release: U64Words::default(),
                        bytes: vec![7; 32].into(),
                        heap_words: U32Words::from_slice(&[0]),
                        static_words: U32Words::from_slice(&[3]),
                    }],
                }),
                ArenaChunkImage::Medium(ChunkImage {
                    chunk: 3,
                    class: med_class as u8,
                    space: 0,
                    slots: 1,
                    allocated: U64Words::from_slice(&med_alloc),
                    release: U64Words::from_slice(&vec![0_u64; med_words]),
                    bytes: vec![5; med_slot].into(),
                    heap_words: U32Words::from_slice(&[0]),
                    static_words: U32Words::from_slice(&[3]),
                }),
            ],
            large: vec![LargeImage {
                address: 0x2000_0000_0000,
                size: 16,
                leaf: true,
                bytes: vec![1; 16].into(),
                heap_words: U32Words::default(),
                static_words: U32Words::from_slice(&[1]),
            }],
            finalizers: vec![0x1000_0000_0010],
            objects: 4,
            bytes: 16 * 3 + med_slot,
        };
        let mut writer = ImageWriter::new();
        image.encode(&mut writer);
        let bytes = writer.finish();
        assert_eq!(HeapImage::decode(&mut ImageReader::new(&bytes)), Some(image));
        for len in 0..bytes.len() {
            assert_eq!(
                HeapImage::decode(&mut ImageReader::new(&bytes[..len])),
                None,
                "{len}"
            );
        }
    }

    #[test]
    fn relocation_moves_arena_and_large_addresses_and_keeps_tags() {
        let mut relocation = Relocation::new(0x1000..0x2000, 0x9000, 5);
        relocation.add_large(0x5000, 0x6000, 0x20_0000);
        assert_eq!(relocation.address(0x1010), Some(0x9010));
        assert_eq!(relocation.address(0x5ff0), Some(0x20_0ff0));
        assert_eq!(relocation.address(0x6000), None);
        let boxed = Value::heap(Kind::Str, core::ptr::without_provenance_mut::<u8>(0x1020));
        let moved = relocation.value(boxed).expect("inside the arena");
        assert_eq!(moved.addr(), 0x9020);
        assert_eq!(moved.kind(), Kind::Str);
        assert_eq!(relocation.value(Value::NONE), Some(Value::NONE));
        assert_eq!(relocation.static_address(10), 15);
    }
}
