//! A DEFLATE encoder (RFC 1950/1951/1952): hash-chain LZ77 with zlib's per-level search
//! parameters, then per block the cheapest of stored, fixed-Huffman and dynamic-Huffman
//! coding, with streaming flushes.
//!
//! The output is a valid stream that zlib (and [`super::inflate`]) decodes to the input; it
//! is not byte-identical to zlib's (ADR 0034).

use super::{adler32, crc32};

/// zlib's flush modes.
pub const Z_NO_FLUSH: i32 = 0;
/// `Z_PARTIAL_FLUSH`.
pub const Z_PARTIAL_FLUSH: i32 = 1;
/// `Z_SYNC_FLUSH`.
pub const Z_SYNC_FLUSH: i32 = 2;
/// `Z_FULL_FLUSH`.
pub const Z_FULL_FLUSH: i32 = 3;
/// `Z_FINISH`.
pub const Z_FINISH: i32 = 4;
/// `Z_BLOCK`.
pub const Z_BLOCK: i32 = 5;

/// `Z_HUFFMAN_ONLY`.
pub const Z_HUFFMAN_ONLY: i32 = 2;
/// `Z_RLE`.
pub const Z_RLE: i32 = 3;
/// `Z_FIXED`.
pub const Z_FIXED: i32 = 4;
/// `Z_FILTERED`.
pub const Z_FILTERED: i32 = 1;

/// Input buffered before a block is emitted without a flush.
const BLOCK_INPUT: usize = 1 << 16;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const HASH_BITS: u32 = 15;

/// zlib's `configuration_table`: (good, lazy, nice, chain) per level.
const CONFIG: [(usize, usize, usize, usize); 10] = [
    (0, 0, 0, 0),
    (4, 4, 8, 4),
    (4, 5, 16, 8),
    (4, 6, 32, 32),
    (4, 4, 16, 16),
    (8, 16, 32, 32),
    (8, 16, 128, 128),
    (8, 32, 128, 256),
    (32, 128, 258, 1024),
    (32, 258, 258, 4096),
];

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const CODE_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// The container written around the DEFLATE data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    /// Raw DEFLATE.
    Raw,
    /// zlib header and Adler-32 trailer.
    Zlib,
    /// gzip header and CRC-32/length trailer.
    Gzip,
}

/// The container and window bits of a `wbits` zlib's `deflateInit2` accepts.
pub fn parse_wbits(wbits: i32) -> Option<(Container, u32)> {
    let (container, bits) = if wbits < 0 {
        if wbits < -15 {
            return None;
        }
        (Container::Raw, -wbits)
    } else if wbits > 15 {
        (Container::Gzip, wbits - 16)
    } else {
        (Container::Zlib, wbits)
    };
    if !(8..=15).contains(&bits) || (bits == 8 && container != Container::Zlib) {
        return None;
    }
    Some((container, bits.max(9) as u32))
}

/// One LZ77 token.
#[derive(Clone, Copy)]
enum Token {
    Literal(u8),
    Match { length: u16, distance: u16 },
}

/// LSB-first bit output.
#[derive(Clone, Debug, Default)]
struct BitWriter {
    out: Vec<u8>,
    buffer: u64,
    count: u32,
}

impl BitWriter {
    fn put(&mut self, value: u32, bits: u32) {
        self.buffer |= u64::from(value) << self.count;
        self.count += bits;
        while self.count >= 8 {
            self.out.push(self.buffer as u8);
            self.buffer >>= 8;
            self.count -= 8;
        }
    }

    /// Writes a Huffman code (stored MSB-first in the stream).
    fn code(&mut self, code: u16, length: u8) {
        let reversed = code.reverse_bits() >> (16 - u32::from(length));
        self.put(u32::from(reversed), u32::from(length));
    }

    fn align(&mut self) {
        if self.count > 0 {
            self.out.push(self.buffer as u8);
            self.buffer = 0;
            self.count = 0;
        }
    }

    fn take(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.out)
    }
}

/// Code lengths for `freqs` limited to `limit` bits; unused symbols get 0. A set with fewer
/// than two used symbols is padded so every code is complete.
fn code_lengths(freqs: &[u32], limit: u8) -> Vec<u8> {
    let mut freqs: Vec<u32> = freqs.to_vec();
    let used = freqs.iter().filter(|&&freq| freq > 0).count();
    let mut missing = 2usize.saturating_sub(used);
    for freq in &mut freqs {
        if missing == 0 {
            break;
        }
        if *freq == 0 {
            *freq = 1;
            missing -= 1;
        }
    }
    loop {
        let lengths = huffman_lengths(&freqs);
        if lengths.iter().all(|&length| length <= limit) {
            return lengths;
        }
        for freq in &mut freqs {
            if *freq > 0 {
                *freq = (*freq >> 1).max(1);
            }
        }
    }
}

/// Unlimited Huffman code lengths (two-queue construction over sorted leaves).
fn huffman_lengths(freqs: &[u32]) -> Vec<u8> {
    let mut leaves: Vec<(u64, usize)> = freqs
        .iter()
        .enumerate()
        .filter(|&(_, &freq)| freq > 0)
        .map(|(index, &freq)| (u64::from(freq), index))
        .collect();
    let mut lengths = vec![0u8; freqs.len()];
    if leaves.len() == 1 {
        lengths[leaves[0].1] = 1;
        return lengths;
    }
    leaves.sort_unstable();
    // Nodes: leaves first, then internal nodes; parent links give depths.
    let count = leaves.len();
    let mut weight: Vec<u64> = leaves.iter().map(|&(freq, _)| freq).collect();
    let mut parent = vec![usize::MAX; 2 * count - 1];
    let mut leaf = 0;
    let mut internal = count;
    let mut next_internal = count;
    weight.resize(2 * count - 1, 0);
    let pick = |weight: &[u64], leaf: &mut usize, internal: &mut usize, next: usize| {
        if *leaf < count && (*internal >= next || weight[*leaf] <= weight[*internal]) {
            *leaf += 1;
            *leaf - 1
        } else {
            *internal += 1;
            *internal - 1
        }
    };
    while next_internal < 2 * count - 1 {
        let a = pick(&weight, &mut leaf, &mut internal, next_internal);
        let b = pick(&weight, &mut leaf, &mut internal, next_internal);
        weight[next_internal] = weight[a] + weight[b];
        parent[a] = next_internal;
        parent[b] = next_internal;
        next_internal += 1;
    }
    let mut depth = vec![0u8; 2 * count - 1];
    for node in (0..2 * count - 2).rev() {
        depth[node] = depth[parent[node]].saturating_add(1);
    }
    for (position, &(_, symbol)) in leaves.iter().enumerate() {
        lengths[symbol] = depth[position];
    }
    lengths
}

/// Canonical codes for `lengths` (RFC 1951 §3.2.2).
fn canonical(lengths: &[u8]) -> Vec<u16> {
    let mut count = [0u16; 16];
    for &length in lengths {
        count[usize::from(length)] += 1;
    }
    count[0] = 0;
    let mut next = [0u16; 16];
    let mut code = 0u16;
    for bits in 1..16 {
        code = (code + count[bits - 1]) << 1;
        next[bits] = code;
    }
    lengths
        .iter()
        .map(|&length| {
            if length == 0 {
                0
            } else {
                let value = next[usize::from(length)];
                next[usize::from(length)] += 1;
                value
            }
        })
        .collect()
}

fn length_symbol(length: usize) -> usize {
    LENGTH_BASE.partition_point(|&base| usize::from(base) <= length) - 1
}

fn distance_symbol(distance: usize) -> usize {
    DIST_BASE.partition_point(|&base| usize::from(base) <= distance) - 1
}

fn fixed_lengths() -> (Vec<u8>, Vec<u8>) {
    let mut literal = vec![0u8; 288];
    literal[..144].fill(8);
    literal[144..256].fill(9);
    literal[256..280].fill(7);
    literal[280..].fill(8);
    (literal, vec![5u8; 30])
}

/// A streaming compressor; see the module docs.
#[derive(Clone, Debug)]
pub struct Deflater {
    level: usize,
    strategy: i32,
    container: Container,
    window: usize,
    header_written: bool,
    finished: bool,
    pending: Vec<u8>,
    history: Vec<u8>,
    bits: BitWriter,
    check: u32,
    total: u32,
    dictionary_id: Option<u32>,
}

impl Deflater {
    /// A compressor at `level` (0-9, already resolved from -1) with `strategy`, for
    /// `container` with `window_bits`, primed with `dictionary` (zlib and raw only).
    pub fn new(
        level: usize,
        strategy: i32,
        container: Container,
        window_bits: u32,
        dictionary: Option<&[u8]>,
    ) -> Self {
        let window = 1usize << window_bits;
        let mut deflater = Self {
            level,
            strategy,
            container,
            window,
            header_written: false,
            finished: false,
            pending: Vec::new(),
            history: Vec::new(),
            bits: BitWriter::default(),
            check: u32::from(container != Container::Gzip),
            total: 0,
            dictionary_id: None,
        };
        if let Some(dictionary) = dictionary {
            let keep = &dictionary[dictionary.len().saturating_sub(window)..];
            deflater.history.extend_from_slice(keep);
            if container == Container::Zlib {
                deflater.dictionary_id = Some(adler32(dictionary, 1));
            }
        }
        deflater
    }

    /// Whether `Z_FINISH` ended the stream.
    pub const fn finished(&self) -> bool {
        self.finished
    }

    fn header(&mut self) {
        if self.header_written {
            return;
        }
        self.header_written = true;
        match self.container {
            Container::Raw => {}
            Container::Zlib => {
                let info = (self.window.trailing_zeros() - 8) as u8;
                let cmf = (info << 4) | 8;
                let level_bits: u8 = match self.level {
                    0 | 1 => 0,
                    2..=5 => 1,
                    6 => 2,
                    _ => 3,
                };
                let mut flg = level_bits << 6;
                if self.dictionary_id.is_some() {
                    flg |= 0x20;
                }
                flg += (31 - ((u16::from(cmf) << 8 | u16::from(flg)) % 31) as u8) % 31;
                self.bits.out.extend_from_slice(&[cmf, flg]);
                if let Some(id) = self.dictionary_id {
                    self.bits.out.extend_from_slice(&id.to_be_bytes());
                }
            }
            Container::Gzip => {
                let xfl = match self.level {
                    9 => 2,
                    1 => 4,
                    _ => 0,
                };
                self.bits
                    .out
                    .extend_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, xfl, 3]);
            }
        }
    }

    fn absorb(&mut self, data: &[u8]) {
        self.check = if self.container == Container::Gzip {
            crc32(data, self.check)
        } else {
            adler32(data, self.check)
        };
        self.total = self.total.wrapping_add(data.len() as u32);
        self.pending.extend_from_slice(data);
    }

    /// Takes `data` (no flush); returns the compressed bytes completed so far.
    pub fn compress(&mut self, data: &[u8]) -> Vec<u8> {
        self.header();
        self.absorb(data);
        while self.pending.len() >= 2 * BLOCK_INPUT {
            let block: Vec<u8> = self.pending.drain(..BLOCK_INPUT).collect();
            self.block(&block, false);
        }
        self.bits.take()
    }

    /// Flushes with `mode` (`Z_NO_FLUSH` .. `Z_BLOCK`); returns the compressed bytes.
    pub fn flush(&mut self, mode: i32) -> Vec<u8> {
        self.header();
        if mode == Z_NO_FLUSH {
            return self.bits.take();
        }
        let block = core::mem::take(&mut self.pending);
        if mode == Z_FINISH {
            let mut chunks = block.chunks(BLOCK_INPUT).peekable();
            if chunks.peek().is_none() {
                self.fixed_empty(true);
            }
            while let Some(chunk) = chunks.next() {
                let last = chunks.peek().is_none();
                self.block(chunk, last);
            }
            self.bits.align();
            match self.container {
                Container::Raw => {}
                Container::Zlib => self.bits.out.extend_from_slice(&self.check.to_be_bytes()),
                Container::Gzip => {
                    self.bits.out.extend_from_slice(&self.check.to_le_bytes());
                    self.bits.out.extend_from_slice(&self.total.to_le_bytes());
                }
            }
            self.finished = true;
            return self.bits.take();
        }
        for chunk in block.chunks(BLOCK_INPUT) {
            self.block(chunk, false);
        }
        match mode {
            Z_PARTIAL_FLUSH => self.fixed_empty(false),
            Z_SYNC_FLUSH | Z_FULL_FLUSH => {
                self.bits.put(0, 3);
                self.bits.align();
                self.bits.out.extend_from_slice(&[0, 0, 0xff, 0xff]);
                if mode == Z_FULL_FLUSH {
                    self.history.clear();
                }
            }
            _ => {}
        }
        self.bits.take()
    }

    fn fixed_empty(&mut self, last: bool) {
        self.bits.put(u32::from(last), 1);
        self.bits.put(1, 2);
        self.bits.put(0, 7);
    }

    /// Emits `data` as one block (or several stored blocks), continuing the history.
    fn block(&mut self, data: &[u8], last: bool) {
        if data.is_empty() && !last {
            return;
        }
        let tokens = if self.level == 0 {
            Vec::new()
        } else {
            self.tokens(data)
        };
        let stored_cost = stored_bits(data.len(), self.bits.count);
        if self.level == 0 {
            self.stored(data, last);
        } else {
            let mut literal_freqs = vec![0u32; 286];
            let mut distance_freqs = vec![0u32; 30];
            for token in &tokens {
                match *token {
                    Token::Literal(byte) => literal_freqs[usize::from(byte)] += 1,
                    Token::Match { length, distance } => {
                        literal_freqs[257 + length_symbol(usize::from(length))] += 1;
                        distance_freqs[distance_symbol(usize::from(distance))] += 1;
                    }
                }
            }
            literal_freqs[256] = 1;
            let (fixed_literal, fixed_distance) = fixed_lengths();
            let fixed_cost = 3 + data_bits(
                &literal_freqs,
                &distance_freqs,
                &fixed_literal,
                &fixed_distance,
            );
            let literal_lengths = code_lengths(&literal_freqs, 15);
            let distance_lengths = code_lengths(&distance_freqs, 15);
            let header = DynamicHeader::new(&literal_lengths, &distance_lengths);
            let dynamic_cost = 3
                + header.bits()
                + data_bits(
                    &literal_freqs,
                    &distance_freqs,
                    &literal_lengths,
                    &distance_lengths,
                );
            if self.strategy != Z_FIXED && stored_cost <= fixed_cost.min(dynamic_cost) {
                self.stored(data, last);
            } else if self.strategy == Z_FIXED || fixed_cost <= dynamic_cost {
                self.bits.put(u32::from(last), 1);
                self.bits.put(1, 2);
                self.huffman(&tokens, &fixed_literal, &fixed_distance);
            } else {
                self.bits.put(u32::from(last), 1);
                self.bits.put(2, 2);
                header.write(&mut self.bits);
                self.huffman(&tokens, &literal_lengths, &distance_lengths);
            }
        }
        self.history.extend_from_slice(data);
        if self.history.len() > 2 * self.window {
            let drop = self.history.len() - self.window;
            self.history.drain(..drop);
        }
    }

    fn stored(&mut self, data: &[u8], last: bool) {
        let mut chunks = data.chunks(65535).peekable();
        if chunks.peek().is_none() {
            self.stored_one(&[], last);
        }
        while let Some(chunk) = chunks.next() {
            let final_chunk = last && chunks.peek().is_none();
            self.stored_one(chunk, final_chunk);
        }
    }

    fn stored_one(&mut self, chunk: &[u8], last: bool) {
        self.bits.put(u32::from(last), 1);
        self.bits.put(0, 2);
        self.bits.align();
        let length = chunk.len() as u16;
        self.bits.out.extend_from_slice(&length.to_le_bytes());
        self.bits.out.extend_from_slice(&(!length).to_le_bytes());
        self.bits.out.extend_from_slice(chunk);
    }

    fn huffman(&mut self, tokens: &[Token], literal: &[u8], distance: &[u8]) {
        let literal_codes = canonical(literal);
        let distance_codes = canonical(distance);
        for token in tokens {
            match *token {
                Token::Literal(byte) => {
                    let symbol = usize::from(byte);
                    self.bits.code(literal_codes[symbol], literal[symbol]);
                }
                Token::Match {
                    length,
                    distance: dist,
                } => {
                    let length = usize::from(length);
                    let index = length_symbol(length);
                    self.bits
                        .code(literal_codes[257 + index], literal[257 + index]);
                    self.bits.put(
                        (length - usize::from(LENGTH_BASE[index])) as u32,
                        u32::from(LENGTH_EXTRA[index]),
                    );
                    let dist = usize::from(dist);
                    let index = distance_symbol(dist);
                    self.bits.code(distance_codes[index], distance[index]);
                    self.bits.put(
                        (dist - usize::from(DIST_BASE[index])) as u32,
                        u32::from(DIST_EXTRA[index]),
                    );
                }
            }
        }
        self.bits.code(literal_codes[256], literal[256]);
    }

    /// LZ77 over `data`, matching into the history as well.
    fn tokens(&self, data: &[u8]) -> Vec<Token> {
        let (good, lazy, nice, chain) = CONFIG[self.level];
        let base = self.history.len().min(self.window);
        let mut buffer = Vec::with_capacity(base + data.len());
        buffer.extend_from_slice(&self.history[self.history.len() - base..]);
        buffer.extend_from_slice(data);
        let mut tokens = Vec::with_capacity(data.len() / 2);
        let huffman_only = self.strategy == Z_HUFFMAN_ONLY;
        let rle = self.strategy == Z_RLE;
        let filtered = self.strategy == Z_FILTERED;
        let size = 1usize << HASH_BITS;
        let mut head = vec![usize::MAX; size];
        let mut prev = vec![usize::MAX; buffer.len()];
        let hash = |at: usize| -> usize {
            let value = u32::from(buffer[at]) << 16
                | u32::from(buffer[at + 1]) << 8
                | u32::from(buffer[at + 2]);
            (value.wrapping_mul(0x9e37_79b1) >> (32 - HASH_BITS)) as usize
        };
        let insert = |at: usize, head: &mut Vec<usize>, prev: &mut Vec<usize>| {
            if at + MIN_MATCH <= buffer.len() {
                let key = hash(at);
                prev[at] = head[key];
                head[key] = at;
            }
        };
        for at in 0..base {
            insert(at, &mut head, &mut prev);
        }
        let longest = |at: usize, head: &[usize], prev: &[usize], previous: usize| {
            let end = buffer.len().min(at + MAX_MATCH);
            if end - at < MIN_MATCH {
                return (0, 0);
            }
            let mut best = (0usize, 0usize);
            if rle {
                if at > 0 {
                    let length = (at..end)
                        .take_while(|&index| buffer[index] == buffer[at - 1])
                        .count();
                    if length >= MIN_MATCH {
                        best = (length, 1);
                    }
                }
                return best;
            }
            let mut candidate = head[hash(at)];
            let mut chain = if previous >= good { chain >> 2 } else { chain };
            while candidate != usize::MAX && candidate < at && chain > 0 {
                let distance = at - candidate;
                if distance > self.window - 262 {
                    break;
                }
                if buffer[candidate + best.0.min(end - at - 1)]
                    == buffer[at + best.0.min(end - at - 1)]
                {
                    let length = (0..end - at)
                        .take_while(|&offset| buffer[candidate + offset] == buffer[at + offset])
                        .count();
                    if length > best.0 {
                        best = (length, distance);
                        if length >= nice || at + length == end {
                            break;
                        }
                    }
                }
                candidate = prev[candidate];
                chain -= 1;
            }
            if filtered && best.0 < 6 {
                return (0, 0);
            }
            if best.0 == MIN_MATCH && best.1 > 4096 {
                return (0, 0);
            }
            best
        };
        let mut at = base;
        while at < buffer.len() {
            if huffman_only {
                tokens.push(Token::Literal(buffer[at]));
                at += 1;
                continue;
            }
            let (mut length, mut distance) = longest(at, &head[..], &prev[..], 0);
            insert(at, &mut head, &mut prev);
            if length >= MIN_MATCH && self.level >= 4 && length < lazy && at + 1 < buffer.len() {
                let (next_length, next_distance) = longest(at + 1, &head[..], &prev[..], length);
                if next_length > length {
                    tokens.push(Token::Literal(buffer[at]));
                    at += 1;
                    insert(at, &mut head, &mut prev);
                    length = next_length;
                    distance = next_distance;
                }
            }
            if length >= MIN_MATCH {
                tokens.push(Token::Match {
                    length: length as u16,
                    distance: distance as u16,
                });
                for offset in 1..length {
                    insert(at + offset, &mut head, &mut prev);
                }
                at += length;
            } else {
                tokens.push(Token::Literal(buffer[at]));
                at += 1;
            }
        }
        tokens
    }
}

/// Bits of a stored encoding of `len` bytes after `pending_bits` bits.
fn stored_bits(len: usize, pending_bits: u32) -> usize {
    let blocks = len.div_ceil(65535).max(1);
    let align = (8 - ((pending_bits as usize + 3) % 8)) % 8;
    blocks * (3 + 32) + align + 7 * (blocks - 1) + len * 8
}

/// Bits of the symbols counted in the frequency tables (end-of-block included) under the given code lengths;
/// `usize::MAX / 4` when a needed symbol has no code.
fn data_bits(
    literal_freqs: &[u32],
    distance_freqs: &[u32],
    literal: &[u8],
    distance: &[u8],
) -> usize {
    let mut total = 0usize;
    for (symbol, &freq) in literal_freqs.iter().enumerate() {
        if freq == 0 {
            continue;
        }
        if literal[symbol] == 0 {
            return usize::MAX / 4;
        }
        let extra = if symbol > 256 {
            usize::from(LENGTH_EXTRA[symbol - 257])
        } else {
            0
        };
        total += freq as usize * (usize::from(literal[symbol]) + extra);
    }
    for (symbol, &freq) in distance_freqs.iter().enumerate() {
        if freq == 0 {
            continue;
        }
        if distance[symbol] == 0 {
            return usize::MAX / 4;
        }
        total += freq as usize * (usize::from(distance[symbol]) + usize::from(DIST_EXTRA[symbol]));
    }
    total
}

/// The dynamic block header: run-length coded code lengths and their code.
struct DynamicHeader {
    nlen: usize,
    ndist: usize,
    ncode: usize,
    runs: Vec<(u8, u8)>,
    code_lengths: Vec<u8>,
    codes: Vec<u16>,
}

impl DynamicHeader {
    fn new(literal: &[u8], distance: &[u8]) -> Self {
        let nlen = (257..=literal.len())
            .rev()
            .find(|&count| literal[count - 1] != 0)
            .unwrap_or(257)
            .max(257);
        let ndist = (1..=distance.len())
            .rev()
            .find(|&count| distance[count - 1] != 0)
            .unwrap_or(1);
        let mut all = literal[..nlen].to_vec();
        all.extend_from_slice(&distance[..ndist]);
        let mut runs: Vec<(u8, u8)> = Vec::new();
        let mut index = 0;
        while index < all.len() {
            let value = all[index];
            let run = all[index..]
                .iter()
                .take_while(|&&length| length == value)
                .count();
            let mut left = run;
            if value == 0 {
                while left >= 11 {
                    let take = left.min(138);
                    runs.push((18, (take - 11) as u8));
                    left -= take;
                }
                if left >= 3 {
                    runs.push((17, (left - 3) as u8));
                    left = 0;
                }
            } else {
                runs.push((value, 0));
                left -= 1;
                while left >= 3 {
                    let take = left.min(6);
                    runs.push((16, (take - 3) as u8));
                    left -= take;
                }
            }
            for _ in 0..left {
                runs.push((value, 0));
            }
            index += run;
        }
        let mut freqs = vec![0u32; 19];
        for &(symbol, _) in &runs {
            freqs[usize::from(symbol)] += 1;
        }
        let code_lengths = code_lengths(&freqs, 7);
        let ncode = (4..=19)
            .rev()
            .find(|&count| code_lengths[CODE_ORDER[count - 1]] != 0)
            .unwrap_or(4)
            .max(4);
        let codes = canonical(&code_lengths);
        Self {
            nlen,
            ndist,
            ncode,
            runs,
            code_lengths,
            codes,
        }
    }

    fn bits(&self) -> usize {
        let mut total = 14 + 3 * self.ncode;
        for &(symbol, _) in &self.runs {
            total += usize::from(self.code_lengths[usize::from(symbol)])
                + match symbol {
                    16 => 2,
                    17 => 3,
                    18 => 7,
                    _ => 0,
                };
        }
        total
    }

    fn write(&self, bits: &mut BitWriter) {
        bits.put((self.nlen - 257) as u32, 5);
        bits.put((self.ndist - 1) as u32, 5);
        bits.put((self.ncode - 4) as u32, 4);
        for &index in &CODE_ORDER[..self.ncode] {
            bits.put(u32::from(self.code_lengths[index]), 3);
        }
        for &(symbol, extra) in &self.runs {
            let index = usize::from(symbol);
            bits.code(self.codes[index], self.code_lengths[index]);
            match symbol {
                16 => bits.put(u32::from(extra), 2),
                17 => bits.put(u32::from(extra), 3),
                18 => bits.put(u32::from(extra), 7),
                _ => {}
            }
        }
    }
}
