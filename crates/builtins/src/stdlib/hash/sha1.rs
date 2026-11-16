//! Streaming FIPS 180-4 SHA-1.

/// A streaming SHA-1 digest.
#[derive(Clone)]
pub(crate) struct Sha1 {
    words: [u32; 5],
    buffer: [u8; 64],
    used: usize,
    bytes: u64,
}

impl Sha1 {
    /// Creates a SHA-1 state for an empty message.
    pub(crate) fn new() -> Self {
        Self {
            words: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0],
            buffer: [0; 64],
            used: 0,
            bytes: 0,
        }
    }

    /// Absorbs additional message bytes without retaining complete blocks.
    pub(crate) fn update(&mut self, mut input: &[u8]) {
        self.bytes = self.bytes.wrapping_add(input.len() as u64);
        if self.used != 0 {
            let take = (64 - self.used).min(input.len());
            self.buffer[self.used..self.used + take].copy_from_slice(&input[..take]);
            self.used += take;
            input = &input[take..];
            if self.used != 64 {
                return;
            }
            compress(&mut self.words, &self.buffer);
            self.used = 0;
        }
        let mut blocks = input.chunks_exact(64);
        for block in &mut blocks {
            compress(&mut self.words, block.try_into().expect("complete SHA-1 block"));
        }
        let tail = blocks.remainder();
        self.buffer[..tail.len()].copy_from_slice(tail);
        self.used = tail.len();
    }

    /// Writes the 20-byte digest without changing the streaming state.
    ///
    /// Panics unless `output` has exactly 20 bytes.
    pub(crate) fn finish(&self, output: &mut [u8]) {
        assert_eq!(output.len(), 20);
        let mut result = self.clone();
        let length = self.bytes.wrapping_mul(8).to_be_bytes();
        let padding_len = if self.used < 56 { 56 - self.used } else { 120 - self.used };
        let mut padding = [0; 64];
        padding[0] = 0x80;
        result.update(&padding[..padding_len]);
        result.update(&length);
        for (destination, word) in output.chunks_exact_mut(4).zip(result.words) {
            destination.copy_from_slice(&word.to_be_bytes());
        }
    }
}

fn compress(state: &mut [u32; 5], block: &[u8; 64]) {
    let mut schedule = [0u32; 80];
    for (word, bytes) in schedule.iter_mut().zip(block.chunks_exact(4)) {
        *word = u32::from_be_bytes(bytes.try_into().expect("SHA-1 word"));
    }
    for i in 16..80 {
        schedule[i] = (schedule[i - 3] ^ schedule[i - 8]
            ^ schedule[i - 14] ^ schedule[i - 16]).rotate_left(1);
    }
    let [mut a, mut b, mut c, mut d, mut e] = *state;
    for (i, word) in schedule.into_iter().enumerate() {
        let (function, constant) = match i {
            0..=19 => ((b & c) | (!b & d), 0x5a827999),
            20..=39 => (b ^ c ^ d, 0x6ed9eba1),
            40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
            _ => (b ^ c ^ d, 0xca62c1d6),
        };
        let next = a.rotate_left(5).wrapping_add(function).wrapping_add(e)
            .wrapping_add(constant).wrapping_add(word);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = next;
    }
    for (word, value) in state.iter_mut().zip([a, b, c, d, e]) {
        *word = word.wrapping_add(value);
    }
}
