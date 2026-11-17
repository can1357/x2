//! The digest algorithms OpenSSL provides to `_hashlib`, over the shared hash engines.

use super::extra::{Ripemd160, Sha512t, Sm3};
use crate::stdlib::hash::blake2::{Blake2, Parameters};
use crate::stdlib::hash::md5::Md5;
use crate::stdlib::hash::sha1::Sha1;
use crate::stdlib::hash::sha2::Sha2;
use crate::stdlib::hash::sha3::Sha3;

/// A digest algorithm by its Python name.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Algorithm {
    Md5,
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
    Sha512_224,
    Sha512_256,
    Sha3_224,
    Sha3_256,
    Sha3_384,
    Sha3_512,
    Shake128,
    Shake256,
    Blake2b,
    Blake2s,
    Ripemd160,
    Md5Sha1,
    Sm3,
}

/// `(algorithm, Python name, digest size, block size, OpenSSL aliases)`.
const TABLE: [(Algorithm, &str, usize, usize, &[&str]); 19] = [
    (Algorithm::Md5, "md5", 16, 64, &["MD5", "SSL3-MD5"]),
    (
        Algorithm::Sha1,
        "sha1",
        20,
        64,
        &["SHA1", "SHA-1", "SSL3-SHA1"],
    ),
    (
        Algorithm::Sha224,
        "sha224",
        28,
        64,
        &["SHA2-224", "SHA-224", "SHA224"],
    ),
    (
        Algorithm::Sha256,
        "sha256",
        32,
        64,
        &["SHA2-256", "SHA-256", "SHA256"],
    ),
    (
        Algorithm::Sha384,
        "sha384",
        48,
        128,
        &["SHA2-384", "SHA-384", "SHA384"],
    ),
    (
        Algorithm::Sha512,
        "sha512",
        64,
        128,
        &["SHA2-512", "SHA-512", "SHA512"],
    ),
    (
        Algorithm::Sha512_224,
        "sha512_224",
        28,
        128,
        &["SHA2-512/224", "SHA-512/224", "SHA512-224"],
    ),
    (
        Algorithm::Sha512_256,
        "sha512_256",
        32,
        128,
        &["SHA2-512/256", "SHA-512/256", "SHA512-256"],
    ),
    (Algorithm::Sha3_224, "sha3_224", 28, 144, &["SHA3-224"]),
    (Algorithm::Sha3_256, "sha3_256", 32, 136, &["SHA3-256"]),
    (Algorithm::Sha3_384, "sha3_384", 48, 104, &["SHA3-384"]),
    (Algorithm::Sha3_512, "sha3_512", 64, 72, &["SHA3-512"]),
    (
        Algorithm::Shake128,
        "shake_128",
        0,
        168,
        &["SHAKE-128", "SHAKE128"],
    ),
    (
        Algorithm::Shake256,
        "shake_256",
        0,
        136,
        &["SHAKE-256", "SHAKE256"],
    ),
    (
        Algorithm::Blake2b,
        "blake2b",
        64,
        128,
        &["BLAKE2B-512", "BLAKE2B512"],
    ),
    (
        Algorithm::Blake2s,
        "blake2s",
        32,
        64,
        &["BLAKE2S-256", "BLAKE2S256"],
    ),
    (
        Algorithm::Ripemd160,
        "ripemd160",
        20,
        64,
        &["RIPEMD-160", "RIPEMD160", "RIPEMD", "RMD160"],
    ),
    (Algorithm::Md5Sha1, "md5-sha1", 36, 64, &["MD5-SHA1"]),
    (Algorithm::Sm3, "sm3", 32, 64, &["SM3"]),
];

impl Algorithm {
    /// Every algorithm, in table order.
    pub(crate) fn all() -> impl Iterator<Item = Self> {
        TABLE.iter().map(|entry| entry.0)
    }

    fn entry(self) -> &'static (Self, &'static str, usize, usize, &'static [&'static str]) {
        TABLE
            .iter()
            .find(|entry| entry.0 == self)
            .expect("algorithm entry")
    }

    /// The Python name (`hash.name`).
    pub(crate) fn name(self) -> &'static str {
        self.entry().1
    }

    /// `digest_size` (zero for SHAKE).
    pub(crate) fn digest_size(self) -> usize {
        self.entry().2
    }

    /// `block_size`.
    pub(crate) fn block_size(self) -> usize {
        self.entry().3
    }

    /// Whether this is an extendable-output function.
    pub(crate) const fn is_xof(self) -> bool {
        matches!(self, Self::Shake128 | Self::Shake256)
    }

    /// Looks a name up as `_hashlib` does: exact Python names, then OpenSSL names
    /// case-insensitively (surrounding white space ignored).
    pub(crate) fn lookup(name: &str) -> Option<Self> {
        if let Some(entry) = TABLE.iter().find(|entry| entry.1 == name) {
            return Some(entry.0);
        }
        let upper = name.trim().to_ascii_uppercase();
        TABLE
            .iter()
            .find(|entry| entry.4.contains(&upper.as_str()))
            .map(|entry| entry.0)
    }

    /// A fresh hashing state.
    pub(crate) fn start(self) -> Digest {
        let blake = |bits: u16, size: usize| {
            let parameters = Parameters {
                digest_size: size,
                salt: [0; 16],
                person: [0; 16],
                fanout: 1,
                depth: 1,
                leaf_size: 0,
                node_offset: 0,
                node_depth: 0,
                inner_size: 0,
                last_node: false,
            };
            Box::new(Blake2::new(bits, &parameters, &[]))
        };
        match self {
            Self::Md5 => Digest::Md5(Md5::new()),
            Self::Sha1 => Digest::Sha1(Sha1::new()),
            Self::Sha224 => Digest::Sha2(Sha2::new(224)),
            Self::Sha256 => Digest::Sha2(Sha2::new(256)),
            Self::Sha384 => Digest::Sha2(Sha2::new(384)),
            Self::Sha512 => Digest::Sha2(Sha2::new(512)),
            Self::Sha512_224 => Digest::Sha512t(Sha512t::new(224)),
            Self::Sha512_256 => Digest::Sha512t(Sha512t::new(256)),
            Self::Sha3_224 => Digest::Sha3(Sha3::new(224)),
            Self::Sha3_256 => Digest::Sha3(Sha3::new(256)),
            Self::Sha3_384 => Digest::Sha3(Sha3::new(384)),
            Self::Sha3_512 => Digest::Sha3(Sha3::new(512)),
            Self::Shake128 => Digest::Sha3(Sha3::new_shake(128)),
            Self::Shake256 => Digest::Sha3(Sha3::new_shake(256)),
            Self::Blake2b => Digest::Blake2(blake(512, 64)),
            Self::Blake2s => Digest::Blake2(blake(256, 32)),
            Self::Ripemd160 => Digest::Ripemd160(Ripemd160::new()),
            Self::Md5Sha1 => Digest::Md5Sha1(Md5::new(), Sha1::new()),
            Self::Sm3 => Digest::Sm3(Sm3::new()),
        }
    }
}

/// A hashing state.
#[derive(Clone)]
pub enum Digest {
    Md5(Md5),
    Sha1(Sha1),
    Sha2(Sha2),
    Sha512t(Sha512t),
    Sha3(Sha3),
    Blake2(Box<Blake2>),
    Ripemd160(Ripemd160),
    Md5Sha1(Md5, Sha1),
    Sm3(Sm3),
}

impl Digest {
    pub(crate) fn update(&mut self, data: &[u8]) {
        match self {
            Self::Md5(state) => state.update(data),
            Self::Sha1(state) => state.update(data),
            Self::Sha2(state) => state.update(data),
            Self::Sha512t(state) => state.update(data),
            Self::Sha3(state) => state.update(data),
            Self::Blake2(state) => state.update(data),
            Self::Ripemd160(state) => state.update(data),
            Self::Md5Sha1(md5, sha1) => {
                md5.update(data);
                sha1.update(data);
            }
            Self::Sm3(state) => state.update(data),
        }
    }

    /// The digest of `length` bytes: the algorithm's digest size, or any length for SHAKE.
    pub(crate) fn finish(&self, length: usize) -> Vec<u8> {
        let fixed = |size: usize, write: &dyn Fn(&mut [u8])| {
            let mut output = vec![0; size];
            write(&mut output);
            output
        };
        match self {
            Self::Md5(state) => fixed(16, &|out| state.finish(out)),
            Self::Sha1(state) => fixed(20, &|out| state.finish(out)),
            Self::Sha2(state) => fixed(length, &|out| state.finish(out)),
            Self::Sha512t(state) => state.finish(),
            Self::Sha3(state) => fixed(length, &|out| state.finish(out)),
            Self::Blake2(state) => fixed(length, &|out| state.finish(out)),
            Self::Ripemd160(state) => state.finish(),
            Self::Md5Sha1(md5, sha1) => {
                let mut output = fixed(16, &|out| md5.finish(out));
                output.extend(fixed(20, &|out| sha1.finish(out)));
                output
            }
            Self::Sm3(state) => state.finish(),
        }
    }
}
