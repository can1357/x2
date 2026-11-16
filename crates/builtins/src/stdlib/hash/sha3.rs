//! Allocation-free FIPS 202 SHA-3 and SHAKE sponge implementation.

/// A streaming SHA-3 or SHAKE sponge backed by Keccak-f[1600].
#[derive(Clone)]
pub(crate) struct Sha3 {
    state: [u64; 25],
    rate: usize,
    position: usize,
    suffix: u8,
}

impl Sha3 {
    /// Creates SHA3-224, SHA3-256, SHA3-384, or SHA3-512.
    ///
    /// Panics if `bits` is not one of the supported digest sizes.
    pub(crate) fn new(bits: u16) -> Self {
        let rate = match bits {
            224 => 144,
            256 => 136,
            384 => 104,
            512 => 72,
            _ => panic!("unsupported SHA-3 digest size"),
        };
        Self {
            state: [0; 25],
            rate,
            position: 0,
            suffix: 0x06,
        }
    }

    /// Creates SHAKE128 or SHAKE256 with the specified security strength.
    ///
    /// Panics if `bits` is neither 128 nor 256.
    pub(crate) fn new_shake(bits: u16) -> Self {
        let rate = match bits {
            128 => 168,
            256 => 136,
            _ => panic!("unsupported SHAKE security strength"),
        };
        Self {
            state: [0; 25],
            rate,
            position: 0,
            suffix: 0x1f,
        }
    }

    /// Absorbs more message bytes without retaining the input.
    pub(crate) fn update(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            let take = input.len().min(self.rate - self.position);
            let (block, rest) = input.split_at(take);
            let mut offset = 0;

            // Finish a lane left incomplete by an earlier update.
            while offset < block.len() && self.position % 8 != 0 {
                self.state[self.position / 8] ^=
                    u64::from(block[offset]) << (8 * (self.position % 8));
                self.position += 1;
                offset += 1;
            }

            let mut lanes = block[offset..].chunks_exact(8);
            for lane in &mut lanes {
                self.state[self.position / 8] ^=
                    u64::from_le_bytes(lane.try_into().expect("eight-byte lane"));
                self.position += 8;
            }
            for &byte in lanes.remainder() {
                self.state[self.position / 8] ^=
                    u64::from(byte) << (8 * (self.position % 8));
                self.position += 1;
            }

            if self.position == self.rate {
                keccak_f1600(&mut self.state);
                self.position = 0;
            }
            input = rest;
        }
    }

    /// Writes the digest without changing the state used by subsequent updates.
    ///
    /// SHA-3 callers supply the selected digest's byte length. SHAKE supports
    /// any output length, including zero, and repeated calls start at byte zero.
    pub(crate) fn finish(&self, mut output: &mut [u8]) {
        if output.is_empty() {
            return;
        }
        let mut state = self.state;
        state[self.position / 8] ^=
            u64::from(self.suffix) << (8 * (self.position % 8));
        let last = self.rate - 1;
        state[last / 8] ^= 0x80_u64 << (8 * (last % 8));
        keccak_f1600(&mut state);

        while !output.is_empty() {
            let take = output.len().min(self.rate);
            let (block, rest) = output.split_at_mut(take);
            let mut lanes = block.chunks_exact_mut(8);
            let mut index = 0;
            for lane in &mut lanes {
                lane.copy_from_slice(&state[index].to_le_bytes());
                index += 1;
            }
            let tail = lanes.into_remainder();
            if !tail.is_empty() {
                tail.copy_from_slice(&state[index].to_le_bytes()[..tail.len()]);
            }
            output = rest;
            if !output.is_empty() {
                keccak_f1600(&mut state);
            }
        }
    }
}

fn keccak_f1600(state: &mut [u64; 25]) {
    const ROUND_CONSTANTS: [u64; 24] = [
        0x0000_0000_0000_0001,
        0x0000_0000_0000_8082,
        0x8000_0000_0000_808a,
        0x8000_0000_8000_8000,
        0x0000_0000_0000_808b,
        0x0000_0000_8000_0001,
        0x8000_0000_8000_8081,
        0x8000_0000_0000_8009,
        0x0000_0000_0000_008a,
        0x0000_0000_0000_0088,
        0x0000_0000_8000_8009,
        0x0000_0000_8000_000a,
        0x0000_0000_8000_808b,
        0x8000_0000_0000_008b,
        0x8000_0000_0000_8089,
        0x8000_0000_0000_8003,
        0x8000_0000_0000_8002,
        0x8000_0000_0000_0080,
        0x0000_0000_0000_800a,
        0x8000_0000_8000_000a,
        0x8000_0000_8000_8081,
        0x8000_0000_0000_8080,
        0x0000_0000_8000_0001,
        0x8000_0000_8000_8008,
    ];
    // The nonzero lanes form one cycle under the rho/pi mapping.
    const ROTATIONS: [u32; 24] = [
        1, 3, 6, 10, 15, 21, 28, 36, 45, 55, 2, 14, 27, 41, 56, 8, 25, 43, 62, 18, 39, 61, 20, 44,
    ];
    const DESTINATIONS: [usize; 24] = [
        10, 7, 11, 17, 18, 3, 5, 16, 8, 21, 24, 4, 15, 23, 19, 13, 12, 2, 20, 14, 22, 9, 6, 1,
    ];

    for constant in ROUND_CONSTANTS {
        // Theta: mix each column's parity into its adjacent columns.
        let mut parity = [0_u64; 5];
        for x in 0..5 {
            parity[x] = state[x]
                ^ state[x + 5]
                ^ state[x + 10]
                ^ state[x + 15]
                ^ state[x + 20];
        }
        for x in 0..5 {
            let delta = parity[(x + 4) % 5] ^ parity[(x + 1) % 5].rotate_left(1);
            for y in (0..25).step_by(5) {
                state[y + x] ^= delta;
            }
        }

        // Rho and pi: rotate and permute in place along the lane cycle.
        let mut previous = state[1];
        for index in 0..24 {
            let destination = DESTINATIONS[index];
            let next = state[destination];
            state[destination] = previous.rotate_left(ROTATIONS[index]);
            previous = next;
        }

        // Chi: each row depends on its original five lanes.
        for y in (0..25).step_by(5) {
            let row = [
                state[y],
                state[y + 1],
                state[y + 2],
                state[y + 3],
                state[y + 4],
            ];
            for x in 0..5 {
                state[y + x] = row[x] ^ ((!row[(x + 1) % 5]) & row[(x + 2) % 5]);
            }
        }

        // Iota breaks symmetry with the round-dependent constant.
        state[0] ^= constant;
    }
}
