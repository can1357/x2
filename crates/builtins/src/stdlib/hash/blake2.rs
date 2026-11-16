//! Streaming `BLAKE2b` and BLAKE2s, including RFC 7693 keyed hashing and tree parameters.

/// Validated BLAKE2 parameter-block values.
#[derive(Clone)]
pub struct Parameters {
    /// Requested digest length in bytes.
    pub(crate) digest_size: usize,
    /// Salt; BLAKE2s uses only the first eight bytes.
    pub(crate) salt: [u8; 16],
    /// Personalization; BLAKE2s uses only the first eight bytes.
    pub(crate) person: [u8; 16],
    /// Tree fanout (zero means unlimited).
    pub(crate) fanout: u8,
    /// Maximum tree depth.
    pub(crate) depth: u8,
    /// Maximum leaf length in bytes.
    pub(crate) leaf_size: u32,
    /// Node offset; BLAKE2s uses 48 bits.
    pub(crate) node_offset: u64,
    /// Depth of this node in the tree.
    pub(crate) node_depth: u8,
    /// Inner-node digest length.
    pub(crate) inner_size: u8,
    /// Whether this is the last node at its tree level.
    pub(crate) last_node: bool,
}

const IV_B: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];
const IV_S: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];
const SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

#[derive(Clone, Copy)]
enum Finalization {
    More,
    Last,
    LastNode,
}

#[derive(Clone)]
enum State {
    B([u64; 8]),
    S([u32; 8]),
}

/// Cloneable, fixed-storage BLAKE2 hash state.
#[derive(Clone)]
pub struct Blake2 {
    state: State,
    buffer: [u8; 128],
    buffered: usize,
    count: u128,
    digest_size: usize,
    last_node: bool,
}

impl Blake2 {
    /// Initialize `BLAKE2b` (`bits == 512`) or BLAKE2s (`bits == 256`).
    /// The caller validates all parameters and key lengths.
    pub(crate) fn new(bits: u16, params: &Parameters, key: &[u8]) -> Self {
        let mut block = [0u8; 64];
        block[0] = params.digest_size as u8;
        block[1] = key.len() as u8;
        block[2] = params.fanout;
        block[3] = params.depth;
        block[4..8].copy_from_slice(&params.leaf_size.to_le_bytes());
        let state = match bits {
            512 => {
                block[8..16].copy_from_slice(&params.node_offset.to_le_bytes());
                block[16] = params.node_depth;
                block[17] = params.inner_size;
                block[32..48].copy_from_slice(&params.salt);
                block[48..64].copy_from_slice(&params.person);
                let mut h = IV_B;
                for (word, bytes) in h.iter_mut().zip(block.as_chunks::<8>().0) {
                    *word ^= u64::from_le_bytes(*bytes);
                }
                State::B(h)
            }
            256 => {
                block[8..14].copy_from_slice(&params.node_offset.to_le_bytes()[..6]);
                block[14] = params.node_depth;
                block[15] = params.inner_size;
                block[16..24].copy_from_slice(&params.salt[..8]);
                block[24..32].copy_from_slice(&params.person[..8]);
                let mut h = IV_S;
                for (word, bytes) in h.iter_mut().zip(block[..32].as_chunks::<4>().0) {
                    *word ^= u32::from_le_bytes(*bytes);
                }
                State::S(h)
            }
            _ => unreachable!("validated BLAKE2 variant"),
        };
        let mut result = Self {
            state,
            buffer: [0; 128],
            buffered: 0,
            count: 0,
            digest_size: params.digest_size,
            last_node: params.last_node,
        };
        if !key.is_empty() {
            result.buffer[..key.len()].copy_from_slice(key);
            result.buffered = result.block_size();
        }
        result
    }

    const fn block_size(&self) -> usize {
        match self.state {
            State::B(_) => 128,
            State::S(_) => 64,
        }
    }

    /// Absorb bytes, retaining the final block until finalization.
    pub(crate) fn update(&mut self, mut input: &[u8]) {
        if input.is_empty() {
            return;
        }
        let size = self.block_size();
        if self.buffered != 0 {
            let available = size - self.buffered;
            let take = available.min(input.len());
            self.buffer[self.buffered..self.buffered + take].copy_from_slice(&input[..take]);
            self.buffered += take;
            input = &input[take..];
            if input.is_empty() {
                return;
            }
            self.count = self.count.wrapping_add(size as u128);
            compress(
                &mut self.state,
                &self.buffer[..size],
                self.count,
                Finalization::More,
            );
            self.buffered = 0;
        }
        while input.len() > size {
            self.count = self.count.wrapping_add(size as u128);
            compress(
                &mut self.state,
                &input[..size],
                self.count,
                Finalization::More,
            );
            input = &input[size..];
        }
        self.buffer[..input.len()].copy_from_slice(input);
        self.buffered = input.len();
    }

    /// Write the configured digest without changing this hash state.
    pub(crate) fn finish(&self, output: &mut [u8]) {
        assert_eq!(output.len(), self.digest_size);
        let mut state = self.state.clone();
        let mut block = self.buffer;
        let size = self.block_size();
        block[self.buffered..size].fill(0);
        let finalization = if self.last_node {
            Finalization::LastNode
        } else {
            Finalization::Last
        };
        compress(
            &mut state,
            &block[..size],
            self.count.wrapping_add(self.buffered as u128),
            finalization,
        );
        match state {
            State::B(h) => {
                for (index, byte) in output.iter_mut().enumerate() {
                    *byte = (h[index / 8] >> (8 * (index % 8))) as u8;
                }
            }
            State::S(h) => {
                for (index, byte) in output.iter_mut().enumerate() {
                    *byte = (h[index / 4] >> (8 * (index % 4))) as u8;
                }
            }
        }
    }
}

// Both variants share the schedule and mixing topology; word arithmetic and
// rotations remain native to the selected variant.
macro_rules! compression {
    ($name:ident, $word:ty, $iv:ident, $bytes:literal, $rounds:literal, $r0:literal, $r1:literal, $r2:literal, $r3:literal) => {
        fn $name(h: &mut [$word; 8], block: &[u8], count: u128, finalization: Finalization) {
            let mut m = [0 as $word; 16];
            for (word, bytes) in m.iter_mut().zip(block.chunks_exact($bytes)) {
                *word = <$word>::from_le_bytes(bytes.try_into().unwrap());
            }
            let mut v = [0 as $word; 16];
            v[..8].copy_from_slice(h);
            v[8..].copy_from_slice(&$iv);
            v[12] ^= count as $word;
            v[13] ^= (count >> ($bytes * 8)) as $word;
            if !matches!(finalization, Finalization::More) {
                v[14] = !v[14];
            }
            if matches!(finalization, Finalization::LastNode) {
                v[15] = !v[15];
            }
            #[inline]
            const fn g(
                v: &mut [$word; 16],
                a: usize,
                b: usize,
                c: usize,
                d: usize,
                x: $word,
                y: $word,
            ) {
                v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
                v[d] = (v[d] ^ v[a]).rotate_right($r0);
                v[c] = v[c].wrapping_add(v[d]);
                v[b] = (v[b] ^ v[c]).rotate_right($r1);
                v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
                v[d] = (v[d] ^ v[a]).rotate_right($r2);
                v[c] = v[c].wrapping_add(v[d]);
                v[b] = (v[b] ^ v[c]).rotate_right($r3);
            }
            for round in 0..$rounds {
                let s = &SIGMA[round % 10];
                g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
                g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
                g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
                g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
                g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
                g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
                g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
                g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
            }
            for i in 0..8 {
                h[i] ^= v[i] ^ v[i + 8];
            }
        }
    };
}
compression!(compress_b, u64, IV_B, 8, 12, 32, 24, 16, 63);
compression!(compress_s, u32, IV_S, 4, 10, 16, 12, 8, 7);

fn compress(state: &mut State, block: &[u8], count: u128, finalization: Finalization) {
    match state {
        State::B(h) => compress_b(h, block, count, finalization),
        State::S(h) => compress_s(h, block, count, finalization),
    }
}
