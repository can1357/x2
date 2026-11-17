//! A resumable DEFLATE decoder (RFC 1950/1951/1952) with zlib's acceptance rules and error
//! messages.
//!
//! The decoder works transactionally: each item (header, block header, symbol with its
//! extra bits and distance, trailer) is decoded from a checkpoint and rolled back when the
//! input runs out, so input can arrive in pieces of any size, down to one byte. Bytes that
//! were handed in but belong to an unfinished item stay in `pending`. Huffman codes are
//! decoded bit by bit from canonical counts (as in zlib's `puff`), so the decoder never
//! reads past the bits an item needs.

use super::{adler32, crc32};

/// zlib's `Z_DATA_ERROR` messages and friends; `Err` of [`Inflater::run`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InflateError {
    /// `Z_DATA_ERROR` (`-3`) with zlib's message.
    Data(&'static str),
    /// `Z_NEED_DICT` (`2`): the stream needs a preset dictionary that was not given.
    NeedDict,
    /// The given preset dictionary does not match the stream's dictionary id.
    BadDict,
}

/// Why [`Inflater::run`] stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// The stream (header, blocks and trailer) is complete.
    StreamEnd,
    /// Every input byte was used; more input is needed.
    NeedInput,
    /// The output limit was reached before the stream ended.
    OutputFull,
}

/// The container around the DEFLATE data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wrap {
    /// Raw DEFLATE (`wbits` -8..-15).
    Raw,
    /// zlib header and Adler-32 trailer (`wbits` 0, 8..15).
    Zlib,
    /// gzip header and CRC-32/length trailer (`wbits` 16, 24..31).
    Gzip,
    /// gzip or zlib, decided by the first two bytes (`wbits` 32, 40..47).
    Auto,
}

/// The container and window size of `wbits` (zlib's `inflateReset2`), `None` when zlib
/// rejects it.
pub fn parse_wbits(wbits: i32) -> Option<(Wrap, u32)> {
    let (wrap, bits) = if wbits < 0 {
        if wbits < -15 {
            return None;
        }
        (Wrap::Raw, -wbits)
    } else {
        let wrap = match (wbits >> 4) + 5 {
            5 => Wrap::Zlib,
            6 => Wrap::Gzip,
            7 => Wrap::Auto,
            _ => return None,
        };
        (wrap, if wbits < 48 { wbits & 15 } else { wbits })
    };
    if bits != 0 && !(8..=15).contains(&bits) {
        return None;
    }
    Some((wrap, bits as u32))
}

/// A canonical Huffman code: code counts per length and symbols in code order.
#[derive(Clone, Debug)]
struct Huffman {
    count: [u16; 16],
    symbol: Vec<u16>,
}

/// What a lengths set is, for zlib's message when it is invalid.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Set {
    Codes,
    Lengths,
    Distances,
}

impl Huffman {
    /// Builds the code of `lengths`; `None` for an over-subscribed set or an incomplete one
    /// that zlib rejects (incomplete sets are allowed only for a single code of length 1,
    /// and never for code-length codes).
    fn new(lengths: &[u8], set: Set) -> Option<Self> {
        let mut count = [0u16; 16];
        for &length in lengths {
            count[usize::from(length)] += 1;
        }
        let max = (1..16).rev().find(|&len| count[len] != 0).unwrap_or(0);
        let mut left: i32 = 1;
        for &entries in &count[1..] {
            left = (left << 1) - i32::from(entries);
            if left < 0 {
                return None;
            }
        }
        if max != 0 && left > 0 && (set == Set::Codes || max != 1) {
            return None;
        }
        let mut offsets = [0u16; 16];
        for len in 1..15 {
            offsets[len + 1] = offsets[len] + count[len];
        }
        let mut symbol = vec![0u16; lengths.len()];
        for (index, &length) in lengths.iter().enumerate() {
            if length != 0 {
                symbol[usize::from(offsets[usize::from(length)])] = index as u16;
                offsets[usize::from(length)] += 1;
            }
        }
        count[0] = 0;
        Some(Self { count, symbol })
    }

    fn fixed() -> (Self, Self) {
        let mut lengths = [0u8; 288];
        lengths[..144].fill(8);
        lengths[144..256].fill(9);
        lengths[256..280].fill(7);
        lengths[280..].fill(8);
        let literal = Self::new(&lengths, Set::Lengths).expect("fixed literal code");
        let distance = Self::new(&[5; 32], Set::Distances).expect("fixed distance code");
        (literal, distance)
    }
}

/// One Huffman decoding result: a symbol, or a bit pattern no symbol of the code has.
#[derive(Clone, Copy)]
enum Decoded {
    Symbol(u16),
    Invalid,
}

impl Decoded {
    const fn symbol(self) -> Option<u16> {
        match self {
            Self::Symbol(symbol) => Some(symbol),
            Self::Invalid => None,
        }
    }
}

/// The input of one run: previously pending bytes and the new data, with a bit cursor.
struct Bits<'a> {
    data: &'a [u8],
    position: usize,
    buffer: u64,
    count: u32,
}

#[derive(Clone, Copy)]
struct Mark {
    position: usize,
    buffer: u64,
    count: u32,
}

impl Bits<'_> {
    const fn mark(&self) -> Mark {
        Mark {
            position: self.position,
            buffer: self.buffer,
            count: self.count,
        }
    }

    const fn reset(&mut self, mark: Mark) {
        self.position = mark.position;
        self.buffer = mark.buffer;
        self.count = mark.count;
    }

    /// `n` bits (n <= 32), least significant first; `None` when the input runs out.
    fn take(&mut self, n: u32) -> Option<u32> {
        while self.count < n {
            let byte = *self.data.get(self.position)?;
            self.position += 1;
            self.buffer |= u64::from(byte) << self.count;
            self.count += 8;
        }
        let value = (self.buffer & ((1u64 << n) - 1)) as u32;
        self.buffer >>= n;
        self.count -= n;
        Some(value)
    }

    /// Drops the bits up to the next byte boundary.
    const fn align(&mut self) {
        let drop = self.count % 8;
        self.buffer >>= drop;
        self.count -= drop;
    }

    /// One whole byte at a byte boundary.
    fn byte(&mut self) -> Option<u8> {
        self.take(8).map(|value| value as u8)
    }

    /// Decodes one symbol of `code`; `None` when the input runs out.
    fn decode(&mut self, code: &Huffman) -> Option<Decoded> {
        let mut value: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for len in 1..16 {
            value |= self.take(1)? as i32;
            let count = i32::from(code.count[len]);
            if value - count < first {
                return Some(Decoded::Symbol(
                    code.symbol[(index + (value - first)) as usize],
                ));
            }
            index += count;
            first += count;
            first <<= 1;
            value <<= 1;
        }
        Some(Decoded::Invalid)
    }

    /// The unread bytes (whole bytes in the bit buffer included).
    fn rest(&self) -> Vec<u8> {
        debug_assert!(self.count < 8 || self.count.is_multiple_of(8));
        let mut rest = Vec::new();
        let mut buffer = self.buffer;
        for _ in 0..self.count / 8 {
            rest.push(buffer as u8);
            buffer >>= 8;
        }
        rest.extend_from_slice(&self.data[self.position..]);
        rest
    }
}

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

#[derive(Clone, Debug)]
enum State {
    Header,
    BlockHeader,
    Stored {
        remaining: usize,
        last: bool,
    },
    Codes {
        literal: Huffman,
        distance: Huffman,
        last: bool,
        copy: Option<(usize, usize)>,
    },
    Trailer,
    Done,
}

/// The running check of the decoded data.
#[derive(Clone, Copy, Debug)]
enum Check {
    None,
    Adler(u32),
    Crc(u32),
}

/// A resumable inflater; see the module docs.
#[derive(Clone, Debug)]
pub struct Inflater {
    wrap: Wrap,
    window_bits: u32,
    state: State,
    buffer: u64,
    count: u32,
    pending: Vec<u8>,
    history: Vec<u8>,
    available: usize,
    check: Check,
    length: u32,
    unchecked: usize,
    dictionary: Option<Vec<u8>>,
    error: Option<InflateError>,
}

/// Outcome of decoding one item.
enum Step {
    Continue,
    Stop(Status),
}

impl Inflater {
    /// A decoder for `wbits` (already validated by [`parse_wbits`]) and an optional preset
    /// dictionary (installed at once for raw streams, on request for zlib streams).
    pub fn new(wrap: Wrap, window_bits: u32, dictionary: Option<Vec<u8>>) -> Self {
        let mut inflater = Self {
            wrap,
            window_bits,
            state: if wrap == Wrap::Raw {
                State::BlockHeader
            } else {
                State::Header
            },
            buffer: 0,
            count: 0,
            pending: Vec::new(),
            history: Vec::new(),
            available: 0,
            check: Check::None,
            length: 0,
            unchecked: 0,
            dictionary: None,
            error: None,
        };
        if wrap == Wrap::Raw {
            if let Some(dictionary) = dictionary {
                inflater.prime(&dictionary);
            }
        } else {
            inflater.dictionary = dictionary;
        }
        inflater
    }

    const fn window_size(&self) -> usize {
        1usize
            << if self.window_bits == 0 {
                15
            } else {
                self.window_bits
            }
    }

    fn prime(&mut self, dictionary: &[u8]) {
        let size = self.window_size();
        let keep = &dictionary[dictionary.len().saturating_sub(size)..];
        self.history.extend_from_slice(keep);
        self.available = keep.len();
    }

    /// Whether the stream ended.
    pub const fn finished(&self) -> bool {
        matches!(self.state, State::Done)
    }

    fn emit(&mut self, out: &mut Vec<u8>, byte: u8) {
        out.push(byte);
        self.history.push(byte);
        self.available += 1;
        self.length = self.length.wrapping_add(1);
    }

    /// Decodes from the pending bytes then `input`, appending at most `limit - out.len()`
    /// bytes to `out` (no limit when `None`).
    ///
    /// Returns the status and the bytes not used: after `StreamEnd`, what follows the stream;
    /// after `OutputFull`, the rest of the input (the pending bytes cleared); after
    /// `NeedInput`, nothing (everything is kept for the next call). An error is sticky.
    pub fn run(
        &mut self,
        input: &[u8],
        out: &mut Vec<u8>,
        limit: Option<usize>,
    ) -> Result<(Status, Vec<u8>), InflateError> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        if self.finished() {
            return Ok((Status::StreamEnd, input.to_vec()));
        }
        self.unchecked = out.len();
        let data: Vec<u8> = if self.pending.is_empty() {
            input.to_vec()
        } else {
            let mut data = core::mem::take(&mut self.pending);
            data.extend_from_slice(input);
            data
        };
        let mut bits = Bits {
            data: &data,
            position: 0,
            buffer: self.buffer,
            count: self.count,
        };
        let result = loop {
            match self.step(&mut bits, out, limit) {
                Ok(Step::Continue) => {}
                Ok(Step::Stop(status)) => break Ok(status),
                Err(error) => break Err(error),
            }
        };
        self.update_check(out);
        self.trim_history();
        let status = match result {
            Ok(status) => status,
            Err(error) => {
                self.error = Some(error.clone());
                return Err(error);
            }
        };
        let rest = match status {
            Status::NeedInput => {
                self.buffer = bits.buffer;
                self.count = bits.count;
                self.pending = data[bits.position..].to_vec();
                Vec::new()
            }
            Status::OutputFull => {
                self.buffer = bits.buffer;
                self.count = bits.count;
                data[bits.position..].to_vec()
            }
            Status::StreamEnd => {
                self.buffer = 0;
                self.count = 0;
                bits.rest()
            }
        };
        Ok((status, rest))
    }

    /// Folds the output produced since the last update into the running check.
    fn update_check(&mut self, out: &[u8]) {
        let produced = &out[self.unchecked.min(out.len())..];
        self.unchecked = out.len();
        self.check = match self.check {
            Check::None => Check::None,
            Check::Adler(value) => Check::Adler(adler32(produced, value)),
            Check::Crc(value) => Check::Crc(crc32(produced, value)),
        };
    }

    fn trim_history(&mut self) {
        let size = self.window_size();
        if self.history.len() > 2 * size {
            let drop = self.history.len() - size;
            self.history.drain(..drop);
        }
    }

    fn step(
        &mut self,
        bits: &mut Bits<'_>,
        out: &mut Vec<u8>,
        limit: Option<usize>,
    ) -> Result<Step, InflateError> {
        let mark = bits.mark();
        let need_input = |bits: &mut Bits<'_>| {
            bits.reset(mark);
            Ok(Step::Stop(Status::NeedInput))
        };
        match &mut self.state {
            State::Header => match self.header(bits)? {
                Some(()) => Ok(Step::Continue),
                None => need_input(bits),
            },
            State::BlockHeader => {
                let Some(last) = bits.take(1) else {
                    return need_input(bits);
                };
                let Some(kind) = bits.take(2) else {
                    return need_input(bits);
                };
                let last = last == 1;
                match kind {
                    0 => {
                        bits.align();
                        let (Some(length), Some(inverse)) = (bits.take(16), bits.take(16)) else {
                            return need_input(bits);
                        };
                        if length != !inverse & 0xffff {
                            return Err(InflateError::Data("invalid stored block lengths"));
                        }
                        self.state = State::Stored {
                            remaining: length as usize,
                            last,
                        };
                    }
                    1 => {
                        let (literal, distance) = Huffman::fixed();
                        self.state = State::Codes {
                            literal,
                            distance,
                            last,
                            copy: None,
                        };
                    }
                    2 => {
                        let Some((literal, distance)) = dynamic(bits)? else {
                            return need_input(bits);
                        };
                        self.state = State::Codes {
                            literal,
                            distance,
                            last,
                            copy: None,
                        };
                    }
                    _ => return Err(InflateError::Data("invalid block type")),
                }
                Ok(Step::Continue)
            }
            State::Stored { remaining, last } => {
                let last = *last;
                while *remaining > 0 {
                    if limit.is_some_and(|limit| out.len() >= limit) {
                        return Ok(Step::Stop(Status::OutputFull));
                    }
                    let Some(byte) = bits.byte() else {
                        return Ok(Step::Stop(Status::NeedInput));
                    };
                    *remaining -= 1;
                    out.push(byte);
                    self.history.push(byte);
                    self.available += 1;
                    self.length = self.length.wrapping_add(1);
                }
                self.end_block(last);
                Ok(Step::Continue)
            }
            State::Codes { .. } => self.codes(bits, out, limit),
            State::Trailer => {
                self.update_check(out);
                let trailer = self.trailer(bits)?;
                match trailer {
                    Some(()) => {
                        self.state = State::Done;
                        Ok(Step::Stop(Status::StreamEnd))
                    }
                    None => need_input(bits),
                }
            }
            State::Done => Ok(Step::Stop(Status::StreamEnd)),
        }
    }

    fn end_block(&mut self, last: bool) {
        self.state = if !last {
            State::BlockHeader
        } else if self.wrap == Wrap::Raw {
            State::Done
        } else {
            State::Trailer
        };
    }

    fn codes(
        &mut self,
        bits: &mut Bits<'_>,
        out: &mut Vec<u8>,
        limit: Option<usize>,
    ) -> Result<Step, InflateError> {
        let window = self.window_size();
        loop {
            let State::Codes {
                literal,
                distance,
                last,
                copy,
            } = &mut self.state
            else {
                unreachable!("codes runs in the Codes state");
            };
            if let Some((length, dist)) = copy {
                while *length > 0 {
                    if limit.is_some_and(|limit| out.len() >= limit) {
                        return Ok(Step::Stop(Status::OutputFull));
                    }
                    let byte = self.history[self.history.len() - *dist];
                    *length -= 1;
                    out.push(byte);
                    self.history.push(byte);
                    self.available += 1;
                    self.length = self.length.wrapping_add(1);
                }
                *copy = None;
                continue;
            }
            let mark = bits.mark();
            let Some(symbol) = bits.decode(literal) else {
                bits.reset(mark);
                return Ok(Step::Stop(Status::NeedInput));
            };
            let Some(symbol) = symbol.symbol().filter(|&symbol| symbol <= 285) else {
                return Err(InflateError::Data("invalid literal/length code"));
            };
            if symbol < 256 {
                if limit.is_some_and(|limit| out.len() >= limit) {
                    bits.reset(mark);
                    return Ok(Step::Stop(Status::OutputFull));
                }
                let byte = symbol as u8;
                self.emit(out, byte);
                continue;
            }
            if symbol == 256 {
                let last = *last;
                self.end_block(last);
                return Ok(Step::Continue);
            }
            let index = usize::from(symbol - 257);
            let Some(extra) = bits.take(u32::from(LENGTH_EXTRA[index])) else {
                bits.reset(mark);
                return Ok(Step::Stop(Status::NeedInput));
            };
            let length = usize::from(LENGTH_BASE[index]) + extra as usize;
            let Some(symbol) = bits.decode(distance) else {
                bits.reset(mark);
                return Ok(Step::Stop(Status::NeedInput));
            };
            let Some(symbol) = symbol.symbol().filter(|&symbol| symbol < 30) else {
                return Err(InflateError::Data("invalid distance code"));
            };
            let index = usize::from(symbol);
            let Some(extra) = bits.take(u32::from(DIST_EXTRA[index])) else {
                bits.reset(mark);
                return Ok(Step::Stop(Status::NeedInput));
            };
            let dist = usize::from(DIST_BASE[index]) + extra as usize;
            if dist > self.available.min(window) {
                return Err(InflateError::Data("invalid distance too far back"));
            }
            *copy = Some((length, dist));
        }
    }

    /// The zlib or gzip header; `Ok(None)` when it is incomplete.
    fn header(&mut self, bits: &mut Bits<'_>) -> Result<Option<()>, InflateError> {
        let Some(first) = bits.byte() else {
            return Ok(None);
        };
        let Some(second) = bits.byte() else {
            return Ok(None);
        };
        let gzip = match self.wrap {
            Wrap::Gzip => true,
            Wrap::Auto => first == 0x1f && second == 0x8b,
            _ => false,
        };
        if gzip {
            return self.gzip_header(bits, first, second);
        }
        let word = u32::from(first) << 8 | u32::from(second);
        if !word.is_multiple_of(31) {
            return Err(InflateError::Data("incorrect header check"));
        }
        if first & 0x0f != 8 {
            return Err(InflateError::Data("unknown compression method"));
        }
        let size = u32::from(first >> 4) + 8;
        if self.window_bits == 0 {
            self.window_bits = size;
        }
        if size > 15 || size > self.window_bits {
            return Err(InflateError::Data("invalid window size"));
        }
        self.window_bits = size;
        if second & 0x20 != 0 {
            let mut id = 0u32;
            for _ in 0..4 {
                let Some(byte) = bits.byte() else {
                    return Ok(None);
                };
                id = id << 8 | u32::from(byte);
            }
            let Some(dictionary) = self.dictionary.take() else {
                return Err(InflateError::NeedDict);
            };
            if adler32(&dictionary, 1) != id {
                return Err(InflateError::BadDict);
            }
            self.prime(&dictionary);
        }
        self.check = Check::Adler(1);
        self.state = State::BlockHeader;
        Ok(Some(()))
    }

    fn gzip_header(
        &mut self,
        bits: &mut Bits<'_>,
        first: u8,
        second: u8,
    ) -> Result<Option<()>, InflateError> {
        if first != 0x1f || second != 0x8b {
            return Err(InflateError::Data("incorrect header check"));
        }
        let mut header = vec![first, second];
        let next = |bits: &mut Bits<'_>, header: &mut Vec<u8>| {
            let byte = bits.byte()?;
            header.push(byte);
            Some(byte)
        };
        let Some(method) = next(bits, &mut header) else {
            return Ok(None);
        };
        if method != 8 {
            return Err(InflateError::Data("unknown compression method"));
        }
        let Some(flags) = next(bits, &mut header) else {
            return Ok(None);
        };
        if flags & 0xe0 != 0 {
            return Err(InflateError::Data("unknown header flags set"));
        }
        for _ in 0..6 {
            if next(bits, &mut header).is_none() {
                return Ok(None);
            }
        }
        if flags & 0x04 != 0 {
            let (Some(low), Some(high)) = (next(bits, &mut header), next(bits, &mut header)) else {
                return Ok(None);
            };
            for _ in 0..(usize::from(low) | usize::from(high) << 8) {
                if next(bits, &mut header).is_none() {
                    return Ok(None);
                }
            }
        }
        for flag in [0x08, 0x10] {
            if flags & flag != 0 {
                loop {
                    match next(bits, &mut header) {
                        None => return Ok(None),
                        Some(0) => break,
                        Some(_) => {}
                    }
                }
            }
        }
        if flags & 0x02 != 0 {
            let expected = crc32(&header, 0) & 0xffff;
            let (Some(low), Some(high)) = (bits.byte(), bits.byte()) else {
                return Ok(None);
            };
            if u32::from(low) | u32::from(high) << 8 != expected {
                return Err(InflateError::Data("header crc mismatch"));
            }
        }
        if self.window_bits == 0 {
            self.window_bits = 15;
        }
        self.wrap = Wrap::Gzip;
        self.check = Check::Crc(0);
        self.state = State::BlockHeader;
        Ok(Some(()))
    }

    /// The trailer; `Ok(None)` when it is incomplete.
    fn trailer(&self, bits: &mut Bits<'_>) -> Result<Option<()>, InflateError> {
        bits.align();
        let mut bytes = [0u8; 8];
        let size = if self.wrap == Wrap::Gzip { 8 } else { 4 };
        for byte in &mut bytes[..size] {
            let Some(value) = bits.byte() else {
                return Ok(None);
            };
            *byte = value;
        }
        match self.check {
            Check::Adler(value) => {
                if u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) != value {
                    return Err(InflateError::Data("incorrect data check"));
                }
            }
            Check::Crc(value) => {
                if u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) != value {
                    return Err(InflateError::Data("incorrect data check"));
                }
                if u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) != self.length {
                    return Err(InflateError::Data("incorrect length check"));
                }
            }
            Check::None => {}
        }
        Ok(Some(()))
    }
}

/// The dynamic block header; `Ok(None)` when it is incomplete.
fn dynamic(bits: &mut Bits<'_>) -> Result<Option<(Huffman, Huffman)>, InflateError> {
    let (Some(nlen), Some(ndist), Some(ncode)) = (bits.take(5), bits.take(5), bits.take(4)) else {
        return Ok(None);
    };
    let nlen = nlen as usize + 257;
    let ndist = ndist as usize + 1;
    let ncode = ncode as usize + 4;
    if nlen > 286 || ndist > 30 {
        return Err(InflateError::Data("too many length or distance symbols"));
    }
    let mut code_lengths = [0u8; 19];
    for &index in &CODE_ORDER[..ncode] {
        let Some(length) = bits.take(3) else {
            return Ok(None);
        };
        code_lengths[index] = length as u8;
    }
    let Some(codes) = Huffman::new(&code_lengths, Set::Codes) else {
        return Err(InflateError::Data("invalid code lengths set"));
    };
    let mut lengths = vec![0u8; nlen + ndist];
    let mut index = 0;
    while index < nlen + ndist {
        let Some(symbol) = bits.decode(&codes) else {
            return Ok(None);
        };
        let Decoded::Symbol(symbol) = symbol else {
            return Err(InflateError::Data("invalid code lengths set"));
        };
        if symbol < 16 {
            lengths[index] = symbol as u8;
            index += 1;
            continue;
        }
        let (value, repeat) = match symbol {
            16 => {
                if index == 0 {
                    return Err(InflateError::Data("invalid bit length repeat"));
                }
                let Some(extra) = bits.take(2) else {
                    return Ok(None);
                };
                (lengths[index - 1], 3 + extra as usize)
            }
            17 => {
                let Some(extra) = bits.take(3) else {
                    return Ok(None);
                };
                (0, 3 + extra as usize)
            }
            _ => {
                let Some(extra) = bits.take(7) else {
                    return Ok(None);
                };
                (0, 11 + extra as usize)
            }
        };
        if index + repeat > nlen + ndist {
            return Err(InflateError::Data("invalid bit length repeat"));
        }
        lengths[index..index + repeat].fill(value);
        index += repeat;
    }
    if lengths[256] == 0 {
        return Err(InflateError::Data("invalid code -- missing end-of-block"));
    }
    let Some(literal) = Huffman::new(&lengths[..nlen], Set::Lengths) else {
        return Err(InflateError::Data("invalid literal/lengths set"));
    };
    let Some(distance) = Huffman::new(&lengths[nlen..], Set::Distances) else {
        return Err(InflateError::Data("invalid distances set"));
    };
    Ok(Some((literal, distance)))
}
