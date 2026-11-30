//! `internal:openssl`: AES (GCM, CBC, CTR, KW) and RSA (PKCS#1 v1.5, PSS, OAEP) over the
//! system libcrypto, the primitives behind Web Crypto's `crypto.subtle` (ADR 0189's
//! system-library pattern, as `internal:brotli` uses libbrotli).
//!
//! | Function | Result |
//! |---|---|
//! | `aesGcmEncrypt(key, iv, data, aad, tagLength)` | `data`'s ciphertext with the `tagLength`-bit tag appended |
//! | `aesGcmDecrypt(key, iv, data, aad, tagLength)` | the plaintext, or an error when the `tagLength`-bit tag does not verify |
//! | `aesCbcEncrypt(key, iv, data)` / `aesCbcDecrypt(key, iv, data)` | PKCS#7-padded ciphertext / plaintext |
//! | `aesCtr(key, counter, data)` | the counter-mode keystream applied to `data` |
//! | `aesKwWrap(key, data)` / `aesKwUnwrap(key, wrapped)` | RFC 3394 key wrap / unwrap |
//! | `rsaGenerate(modulusLength, publicExponent)` | `{ privateKey, publicKey }`, PKCS#8 and SPKI DER |
//! | `rsaExport(der, isPrivate)` | the big-endian `n`, `e`, `d`, `p`, `q`, `dp`, `dq`, `qi` (empty when absent) |
//! | `rsaImportJwk(isPrivate, n, e, d, p, q, dp, dq, qi)` | the DER of a key built from those components |
//! | `rsaSign(der, hash, padding, saltLength, data)` | a signature over `data` |
//! | `rsaVerify(der, hash, padding, saltLength, signature, data)` | whether the signature verifies |
//! | `rsaEncrypt(der, hash, label, data)` / `rsaDecrypt(der, hash, label, data)` | RSA-OAEP ciphertext / plaintext |
//!
//! node:crypto's streaming ciphers (`cipherNew`, `cipherUpdate`, …, `cipherNames`,
//! `cipherInfo`, `errorInfo`) are the `cipher` submodule's; they report failures as status
//! numbers rather than raising.
//!
//! Sources are any `ArrayBuffer`, typed array, `DataView` or C-contiguous Python buffer,
//! lent without a copy for the call. No call runs guest code. Every failure raises a
//! `RuntimeError` carrying libcrypto's error string, which `crypto.subtle` turns into the
//! `DOMException` Web Crypto requires (`OperationError`, `DataError`). Without a usable
//! libcrypto at build time (`cfg(x2_openssl)` unset) every function raises a `RuntimeError`.

#![cfg_attr(not(x2_openssl), allow(dead_code, reason = "the codec paths need libcrypto"))]

use abi::Value;
use objects::dict::{self, Dict};
use objects::{Exc, Gc, MethodDef, NativeSig, PyResult, Rt, SigArg};
#[cfg(x2_openssl)]
use objects::string::Str;

#[cfg(x2_openssl)]
use super::buffers::{uint8_from_vec, with_source};
use super::native_entry::{natives_module, positional, value_entry, value_sig, V1, V2, V3};
use super::put;
#[cfg(x2_openssl)]
use super::{arg, rust_text, type_error};
use crate::registry::{StateKey, TypeKey};
use crate::VmThread;

static MODULE: StateKey = StateKey::new("js.library.openssl");
/// The class of `cipherNew`'s handles.
static CIPHER_TYPE: TypeKey = TypeKey::new("js.OpenSSLCipher");

#[cfg(x2_openssl)]
mod cipher;

#[cfg(x2_openssl)]
mod ffi {
    //! The libcrypto entry points used here (EVP ciphers and keys, ASN.1, BIGNUM, the error
    //! queue), declared by hand without a crates.io binding. Where x2 does not link libcrypto
    //! (`cfg(x2_openssl_dlopen)`, the shared library), they are resolved from it
    //! ([`crate::openssl_image`]) the first time an operation needs them ([`ensure`]), so a
    //! process that never uses Web Crypto's AES or RSA or node:crypto's ciphers never loads it.

    use core::ffi::{c_char, c_int, c_long, c_void};
    #[cfg(x2_openssl_dlopen)]
    use std::sync::OnceLock;

    #[cfg(x2_openssl_dlopen)]
    use objects::Exc;
    use objects::{PyResult, Rt};

    /// Declares the libcrypto entry points. With `cfg(x2_openssl_dlopen)`, a table of function
    /// pointers resolved from the shared libcrypto when [`ensure`] loads it, and for each entry
    /// a function of the same name and signature that calls through it; otherwise the linked
    /// functions themselves.
    macro_rules! entry_points {
        ($(pub fn $name:ident($($arg:ident: $ty:ty),* $(,)?) $(-> $ret:ty)?;)*) => {
            #[cfg(not(x2_openssl_dlopen))]
            unsafe extern "C" {
                $(pub fn $name($($arg: $ty),*) $(-> $ret)?;)*
            }

            /// The resolved entry points of the shared libcrypto.
            #[cfg(x2_openssl_dlopen)]
            #[allow(non_snake_case, reason = "the fields are named after the C functions")]
            struct Table {
                $($name: unsafe extern "C" fn($($ty),*) $(-> $ret)?,)*
            }

            #[cfg(x2_openssl_dlopen)]
            impl Table {
                /// Resolves every entry point in the loaded `image`.
                ///
                /// # Safety
                /// `image` is a live `dlopen` handle of libcrypto.
                unsafe fn resolve(image: *mut c_void) -> Result<Self, String> {
                    Ok(Self {
                        $($name: {
                            let found = symbol(image, concat!(stringify!($name), "\0"))?;
                            // SAFETY: libcrypto's `$name` has this C signature.
                            unsafe {
                                core::mem::transmute::<*mut c_void, unsafe extern "C" fn($($ty),*) $(-> $ret)?>(found)
                            }
                        },)*
                    })
                }
            }

            $(
                #[cfg(x2_openssl_dlopen)]
                #[allow(non_snake_case, reason = "named after the C function")]
                #[allow(clippy::missing_safety_doc, reason = "the C function's contract")]
                pub unsafe fn $name($($arg: $ty),*) $(-> $ret)? {
                    // SAFETY: the caller's contract is the C function's; `ensure` ran first.
                    unsafe { (table().$name)($($arg),*) }
                }
            )*
        };
    }

    /// `EVP_CIPHER`, opaque.
    #[repr(C)]
    pub struct EVP_CIPHER {
        _private: [u8; 0],
    }
    /// `EVP_CIPHER_CTX`, opaque.
    #[repr(C)]
    pub struct EVP_CIPHER_CTX {
        _private: [u8; 0],
    }
    /// `EVP_MD`, opaque.
    #[repr(C)]
    pub struct EVP_MD {
        _private: [u8; 0],
    }
    /// `EVP_MD_CTX`, opaque.
    #[repr(C)]
    pub struct EVP_MD_CTX {
        _private: [u8; 0],
    }
    /// `EVP_PKEY`, opaque.
    #[repr(C)]
    pub struct EVP_PKEY {
        _private: [u8; 0],
    }
    /// `EVP_PKEY_CTX`, opaque.
    #[repr(C)]
    pub struct EVP_PKEY_CTX {
        _private: [u8; 0],
    }
    /// `BIGNUM`, opaque.
    #[repr(C)]
    pub struct BIGNUM {
        _private: [u8; 0],
    }
    /// `PKCS8_PRIV_KEY_INFO`, opaque.
    #[repr(C)]
    pub struct PKCS8_PRIV_KEY_INFO {
        _private: [u8; 0],
    }

    /// `EVP_PKEY_RSA` (`NID_rsaEncryption`).
    pub const EVP_PKEY_RSA: c_int = 6;
    pub const RSA_PKCS1_OAEP_PADDING: c_int = 4;
    pub const RSA_PKCS1_PSS_PADDING: c_int = 6;
    /// `EVP_CTRL_AEAD_SET_IVLEN`.
    pub const EVP_CTRL_GCM_SET_IVLEN: c_int = 0x9;
    /// `EVP_CTRL_AEAD_GET_TAG`.
    pub const EVP_CTRL_GCM_GET_TAG: c_int = 0x10;
    /// `EVP_CTRL_AEAD_SET_TAG`.
    pub const EVP_CTRL_GCM_SET_TAG: c_int = 0x11;
    /// `EVP_CIPHER_CTX_FLAG_WRAP_ALLOW`, required before an AES key-wrap cipher is initialised.
    pub const EVP_CIPHER_CTX_FLAG_WRAP_ALLOW: c_int = 0x1;

    entry_points! {
        pub fn EVP_CIPHER_CTX_new() -> *mut EVP_CIPHER_CTX;
        pub fn EVP_CIPHER_CTX_free(ctx: *mut EVP_CIPHER_CTX);
        pub fn EVP_CIPHER_CTX_set_flags(ctx: *mut EVP_CIPHER_CTX, flags: c_int);
        pub fn EVP_CIPHER_CTX_ctrl(ctx: *mut EVP_CIPHER_CTX, kind: c_int, arg: c_int, ptr: *mut c_void) -> c_int;

        pub fn EVP_aes_128_gcm() -> *const EVP_CIPHER;
        pub fn EVP_aes_192_gcm() -> *const EVP_CIPHER;
        pub fn EVP_aes_256_gcm() -> *const EVP_CIPHER;
        pub fn EVP_aes_128_cbc() -> *const EVP_CIPHER;
        pub fn EVP_aes_192_cbc() -> *const EVP_CIPHER;
        pub fn EVP_aes_256_cbc() -> *const EVP_CIPHER;
        pub fn EVP_aes_128_ctr() -> *const EVP_CIPHER;
        pub fn EVP_aes_192_ctr() -> *const EVP_CIPHER;
        pub fn EVP_aes_256_ctr() -> *const EVP_CIPHER;
        pub fn EVP_aes_128_wrap() -> *const EVP_CIPHER;
        pub fn EVP_aes_192_wrap() -> *const EVP_CIPHER;
        pub fn EVP_aes_256_wrap() -> *const EVP_CIPHER;

        pub fn EVP_EncryptInit_ex(ctx: *mut EVP_CIPHER_CTX, cipher: *const EVP_CIPHER, engine: *mut c_void, key: *const u8, iv: *const u8) -> c_int;
        pub fn EVP_EncryptUpdate(ctx: *mut EVP_CIPHER_CTX, out: *mut u8, outl: *mut c_int, input: *const u8, inl: c_int) -> c_int;
        pub fn EVP_EncryptFinal_ex(ctx: *mut EVP_CIPHER_CTX, out: *mut u8, outl: *mut c_int) -> c_int;
        pub fn EVP_DecryptInit_ex(ctx: *mut EVP_CIPHER_CTX, cipher: *const EVP_CIPHER, engine: *mut c_void, key: *const u8, iv: *const u8) -> c_int;
        pub fn EVP_DecryptUpdate(ctx: *mut EVP_CIPHER_CTX, out: *mut u8, outl: *mut c_int, input: *const u8, inl: c_int) -> c_int;
        pub fn EVP_DecryptFinal_ex(ctx: *mut EVP_CIPHER_CTX, out: *mut u8, outl: *mut c_int) -> c_int;

        pub fn EVP_sha1() -> *const EVP_MD;
        pub fn EVP_sha256() -> *const EVP_MD;
        pub fn EVP_sha384() -> *const EVP_MD;
        pub fn EVP_sha512() -> *const EVP_MD;

        pub fn EVP_MD_CTX_new() -> *mut EVP_MD_CTX;
        pub fn EVP_MD_CTX_free(ctx: *mut EVP_MD_CTX);
        pub fn EVP_DigestSignInit(ctx: *mut EVP_MD_CTX, pctx: *mut *mut EVP_PKEY_CTX, md: *const EVP_MD, engine: *mut c_void, pkey: *mut EVP_PKEY) -> c_int;
        pub fn EVP_DigestSign(ctx: *mut EVP_MD_CTX, sig: *mut u8, siglen: *mut usize, tbs: *const u8, tbslen: usize) -> c_int;
        pub fn EVP_DigestVerifyInit(ctx: *mut EVP_MD_CTX, pctx: *mut *mut EVP_PKEY_CTX, md: *const EVP_MD, engine: *mut c_void, pkey: *mut EVP_PKEY) -> c_int;
        pub fn EVP_DigestVerify(ctx: *mut EVP_MD_CTX, sig: *const u8, siglen: usize, tbs: *const u8, tbslen: usize) -> c_int;

        pub fn EVP_PKEY_CTX_new(pkey: *mut EVP_PKEY, engine: *mut c_void) -> *mut EVP_PKEY_CTX;
        pub fn EVP_PKEY_CTX_new_id(id: c_int, engine: *mut c_void) -> *mut EVP_PKEY_CTX;
        pub fn EVP_PKEY_CTX_free(ctx: *mut EVP_PKEY_CTX);
        pub fn EVP_PKEY_CTX_set_rsa_padding(ctx: *mut EVP_PKEY_CTX, padding: c_int) -> c_int;
        pub fn EVP_PKEY_CTX_set_rsa_pss_saltlen(ctx: *mut EVP_PKEY_CTX, saltlen: c_int) -> c_int;
        pub fn EVP_PKEY_CTX_set_rsa_oaep_md(ctx: *mut EVP_PKEY_CTX, md: *const EVP_MD) -> c_int;
        pub fn EVP_PKEY_CTX_set0_rsa_oaep_label(ctx: *mut EVP_PKEY_CTX, label: *mut c_void, len: c_int) -> c_int;
        pub fn EVP_PKEY_CTX_set_rsa_keygen_bits(ctx: *mut EVP_PKEY_CTX, bits: c_int) -> c_int;
        pub fn EVP_PKEY_CTX_set1_rsa_keygen_pubexp(ctx: *mut EVP_PKEY_CTX, pubexp: *mut BIGNUM) -> c_int;
        pub fn EVP_PKEY_keygen_init(ctx: *mut EVP_PKEY_CTX) -> c_int;
        pub fn EVP_PKEY_keygen(ctx: *mut EVP_PKEY_CTX, ppkey: *mut *mut EVP_PKEY) -> c_int;
        pub fn EVP_PKEY_encrypt_init(ctx: *mut EVP_PKEY_CTX) -> c_int;
        pub fn EVP_PKEY_encrypt(ctx: *mut EVP_PKEY_CTX, out: *mut u8, outlen: *mut usize, input: *const u8, inlen: usize) -> c_int;
        pub fn EVP_PKEY_decrypt_init(ctx: *mut EVP_PKEY_CTX) -> c_int;
        pub fn EVP_PKEY_decrypt(ctx: *mut EVP_PKEY_CTX, out: *mut u8, outlen: *mut usize, input: *const u8, inlen: usize) -> c_int;
        pub fn EVP_PKEY_free(pkey: *mut EVP_PKEY);
        pub fn EVP_PKEY_get_bn_param(pkey: *const EVP_PKEY, name: *const c_char, bn: *mut *mut BIGNUM) -> c_int;

        pub fn d2i_PUBKEY(a: *mut *mut EVP_PKEY, pp: *mut *const u8, length: c_long) -> *mut EVP_PKEY;
        pub fn i2d_PUBKEY(a: *const EVP_PKEY, pp: *mut *mut u8) -> c_int;
        pub fn d2i_PKCS8_PRIV_KEY_INFO(a: *mut *mut PKCS8_PRIV_KEY_INFO, pp: *mut *const u8, length: c_long) -> *mut PKCS8_PRIV_KEY_INFO;
        pub fn i2d_PKCS8_PRIV_KEY_INFO(a: *const PKCS8_PRIV_KEY_INFO, pp: *mut *mut u8) -> c_int;
        pub fn PKCS8_PRIV_KEY_INFO_free(info: *mut PKCS8_PRIV_KEY_INFO);
        pub fn EVP_PKCS82PKEY(info: *const PKCS8_PRIV_KEY_INFO) -> *mut EVP_PKEY;
        pub fn EVP_PKEY2PKCS8(pkey: *const EVP_PKEY) -> *mut PKCS8_PRIV_KEY_INFO;

        pub fn BN_bin2bn(bytes: *const u8, length: c_int, ret: *mut BIGNUM) -> *mut BIGNUM;
        pub fn BN_bn2bin(bn: *const BIGNUM, out: *mut u8) -> c_int;
        pub fn BN_num_bits(bn: *const BIGNUM) -> c_int;
        pub fn BN_free(bn: *mut BIGNUM);

        pub fn EVP_get_cipherbyname(name: *const c_char) -> *const EVP_CIPHER;
        pub fn EVP_CIPHER_fetch(libctx: *mut c_void, algorithm: *const c_char, properties: *const c_char) -> *mut EVP_CIPHER;
        pub fn EVP_CIPHER_free(cipher: *mut EVP_CIPHER);
        pub fn EVP_CIPHER_get0_name(cipher: *const EVP_CIPHER) -> *const c_char;
        pub fn EVP_CIPHER_get_nid(cipher: *const EVP_CIPHER) -> c_int;
        pub fn EVP_CIPHER_get_mode(cipher: *const EVP_CIPHER) -> c_int;
        pub fn EVP_CIPHER_get_iv_length(cipher: *const EVP_CIPHER) -> c_int;
        pub fn EVP_CIPHER_get_key_length(cipher: *const EVP_CIPHER) -> c_int;
        pub fn EVP_CIPHER_get_block_size(cipher: *const EVP_CIPHER) -> c_int;
        pub fn EVP_CIPHER_do_all_sorted(
            callback: extern "C" fn(*const EVP_CIPHER, *const c_char, *const c_char, *mut c_void),
            arg: *mut c_void,
        );
        pub fn OBJ_nid2sn(nid: c_int) -> *const c_char;
        pub fn EVP_CipherInit_ex(ctx: *mut EVP_CIPHER_CTX, cipher: *const EVP_CIPHER, engine: *mut c_void, key: *const u8, iv: *const u8, enc: c_int) -> c_int;
        pub fn EVP_CipherUpdate(ctx: *mut EVP_CIPHER_CTX, out: *mut u8, outl: *mut c_int, input: *const u8, inl: c_int) -> c_int;
        pub fn EVP_CipherFinal_ex(ctx: *mut EVP_CIPHER_CTX, out: *mut u8, outl: *mut c_int) -> c_int;
        pub fn EVP_CIPHER_CTX_set_key_length(ctx: *mut EVP_CIPHER_CTX, keylen: c_int) -> c_int;
        pub fn EVP_CIPHER_CTX_set_padding(ctx: *mut EVP_CIPHER_CTX, padding: c_int) -> c_int;
        pub fn EVP_CIPHER_CTX_get_block_size(ctx: *const EVP_CIPHER_CTX) -> c_int;
        pub fn ERR_peek_error() -> core::ffi::c_ulong;
        pub fn ERR_lib_error_string(code: core::ffi::c_ulong) -> *const c_char;
        pub fn ERR_reason_error_string(code: core::ffi::c_ulong) -> *const c_char;

        pub fn CRYPTO_malloc(num: usize, file: *const c_char, line: c_int) -> *mut c_void;
        pub fn ERR_get_error() -> core::ffi::c_ulong;
        pub fn ERR_clear_error();
        pub fn ERR_error_string_n(code: core::ffi::c_ulong, buf: *mut c_char, len: usize);
    }

    /// The entry points, resolved when [`ensure`] first loads the library; the error of a
    /// load that failed.
    #[cfg(x2_openssl_dlopen)]
    static IMAGE: OnceLock<Result<Table, String>> = OnceLock::new();

    /// Loads the shared libcrypto and resolves every entry point, once per process: the first
    /// operation of `internal:openssl` pays for it, and x2 starts without it.
    ///
    /// # Errors
    /// `RuntimeError` when the library is missing or lacks an entry point, with the loader's
    /// message, at this and every later operation.
    #[cfg(x2_openssl_dlopen)]
    pub fn ensure(rt: &mut Rt) -> PyResult<()> {
        match IMAGE.get_or_init(|| {
            // SAFETY: the library is OpenSSL's libcrypto, whose initializers are safe to run
            // from any thread.
            let handle = unsafe { crate::openssl_image::open() }?;
            // SAFETY: `handle` is a live library handle, never closed.
            unsafe { Table::resolve(handle) }
        }) {
            Ok(_) => Ok(()),
            Err(message) => Err(rt.raise(Exc::RuntimeError, format!("OpenSSL is not available: {message}"))),
        }
    }

    /// Nothing to load: libcrypto is linked.
    #[cfg(not(x2_openssl_dlopen))]
    #[allow(clippy::unnecessary_wraps, reason = "the signature of the loading variant")]
    pub fn ensure(_: &mut Rt) -> PyResult<()> {
        Ok(())
    }

    /// The resolved entry points.
    #[cfg(x2_openssl_dlopen)]
    fn table() -> &'static Table {
        match IMAGE.get() {
            Some(Ok(table)) => table,
            _ => unreachable!("internal:openssl calls libcrypto only after `ensure` succeeded"),
        }
    }

    /// The address of `name` (NUL-terminated) in `image`.
    #[cfg(x2_openssl_dlopen)]
    fn symbol(image: *mut c_void, name: &'static str) -> Result<*mut c_void, String> {
        // SAFETY: `image` is a live handle and `name` NUL-terminated.
        let found = unsafe { libc::dlsym(image, name.as_ptr().cast()) };
        if found.is_null() {
            return Err(format!("libcrypto lacks {}", name.trim_end_matches('\0')));
        }
        Ok(found)
    }
}

// ---------------------------------------------------------------------------------------
// Owned libcrypto objects. Each frees its object exactly once, on every return path.
// ---------------------------------------------------------------------------------------

#[cfg(x2_openssl)]
mod owned {
    //! RAII wrappers over the libcrypto objects the module allocates.

    use super::ffi;
    use core::ptr;

    /// An `EVP_CIPHER_CTX`.
    pub struct CipherCtx(pub *mut ffi::EVP_CIPHER_CTX);
    impl CipherCtx {
        /// A fresh context, or `None` when allocation fails.
        pub fn new() -> Option<Self> {
            let ctx = unsafe { ffi::EVP_CIPHER_CTX_new() };
            (!ctx.is_null()).then_some(Self(ctx))
        }
    }
    impl Drop for CipherCtx {
        fn drop(&mut self) {
            // SAFETY: the context was created for this wrapper and is freed once, here.
            unsafe { ffi::EVP_CIPHER_CTX_free(self.0) };
        }
    }

    /// An `EVP_MD_CTX`.
    pub struct MdCtx(pub *mut ffi::EVP_MD_CTX);
    impl MdCtx {
        /// A fresh context, or `None` when allocation fails.
        pub fn new() -> Option<Self> {
            let ctx = unsafe { ffi::EVP_MD_CTX_new() };
            (!ctx.is_null()).then_some(Self(ctx))
        }
    }
    impl Drop for MdCtx {
        fn drop(&mut self) {
            // SAFETY: as for `CipherCtx`.
            unsafe { ffi::EVP_MD_CTX_free(self.0) };
        }
    }

    /// An `EVP_PKEY_CTX`.
    pub struct PkeyCtx(pub *mut ffi::EVP_PKEY_CTX);
    impl PkeyCtx {
        /// A context for `pkey` (borrowed), or `None` when allocation fails.
        pub fn for_key(pkey: *mut ffi::EVP_PKEY) -> Option<Self> {
            let ctx = unsafe { ffi::EVP_PKEY_CTX_new(pkey, ptr::null_mut()) };
            (!ctx.is_null()).then_some(Self(ctx))
        }
        /// A fresh context for a key algorithm id, or `None` when allocation fails.
        pub fn new_id(id: core::ffi::c_int) -> Option<Self> {
            let ctx = unsafe { ffi::EVP_PKEY_CTX_new_id(id, ptr::null_mut()) };
            (!ctx.is_null()).then_some(Self(ctx))
        }
    }
    impl Drop for PkeyCtx {
        fn drop(&mut self) {
            // SAFETY: as for `CipherCtx`.
            unsafe { ffi::EVP_PKEY_CTX_free(self.0) };
        }
    }

    /// An `EVP_PKEY`.
    pub struct Pkey(pub *mut ffi::EVP_PKEY);
    impl Drop for Pkey {
        fn drop(&mut self) {
            // SAFETY: as for `CipherCtx`.
            unsafe { ffi::EVP_PKEY_free(self.0) };
        }
    }

    /// A `PKCS8_PRIV_KEY_INFO`.
    pub struct Pkcs8(pub *mut ffi::PKCS8_PRIV_KEY_INFO);
    impl Drop for Pkcs8 {
        fn drop(&mut self) {
            // SAFETY: as for `CipherCtx`.
            unsafe { ffi::PKCS8_PRIV_KEY_INFO_free(self.0) };
        }
    }

    /// A `BIGNUM` owned by the caller.
    pub struct Bn(pub *mut ffi::BIGNUM);
    impl Drop for Bn {
        fn drop(&mut self) {
            // SAFETY: as for `CipherCtx`.
            unsafe { ffi::BN_free(self.0) };
        }
    }
}

#[cfg(x2_openssl)]
use owned::{Bn, CipherCtx, MdCtx, Pkcs8, Pkey, PkeyCtx};

/// The big-endian name of each RSA component, for `EVP_PKEY_get_bn_param` (the canonical
/// OpenSSL 3 parameter names).
#[cfg(x2_openssl)]
mod names {
    pub const N: &[u8] = b"n\0";
    pub const E: &[u8] = b"e\0";
    pub const D: &[u8] = b"d\0";
    pub const P: &[u8] = b"rsa-factor1\0";
    pub const Q: &[u8] = b"rsa-factor2\0";
    pub const DP: &[u8] = b"rsa-exponent1\0";
    pub const DQ: &[u8] = b"rsa-exponent2\0";
    pub const QI: &[u8] = b"rsa-coefficient1\0";
}

// ---------------------------------------------------------------------------------------
// Errors and arguments.
// ---------------------------------------------------------------------------------------

/// The `RuntimeError` a build without libcrypto raises for every operation.
#[cfg(not(x2_openssl))]
fn unavailable(rt: &mut Rt) -> objects::Raised {
    rt.raise(Exc::RuntimeError, "OpenSSL is not available: x2 was built without OpenSSL")
}

/// The `RuntimeError` for a failed libcrypto call, carrying its error queue text.
#[cfg(x2_openssl)]
fn failure(rt: &mut Rt, what: &str) -> objects::Raised {
    let code = unsafe { ffi::ERR_get_error() };
    if code == 0 {
        return rt.raise(Exc::RuntimeError, format!("internal:openssl: {what} failed"));
    }
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is a live 256-byte buffer written up to its length.
    unsafe { ffi::ERR_error_string_n(code, buf.as_mut_ptr().cast(), buf.len()) };
    let end = buf.iter().position(|byte| *byte == 0).unwrap_or(buf.len());
    rt.raise(Exc::RuntimeError, format!("internal:openssl: {what}: {}", String::from_utf8_lossy(&buf[..end])))
}

/// A non-negative integer argument (a length in bits or bytes).
#[cfg(x2_openssl)]
fn usize_arg(rt: &mut Rt, value: Value) -> PyResult<usize> {
    let number = if value.is_int() {
        Some(value.as_int())
    } else if value.is_float() && value.as_f64().fract() == 0.0 {
        Some(value.as_f64() as i64)
    } else {
        None
    };
    number
        .and_then(|number| usize::try_from(number).ok())
        .ok_or_else(|| type_error(rt, "internal:openssl: expected a non-negative integer"))
}

/// A signed integer argument (an RSA-PSS salt length).
#[cfg(x2_openssl)]
fn i32_arg(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let number = if value.is_int() {
        Some(value.as_int())
    } else if value.is_float() && value.as_f64().fract() == 0.0 {
        Some(value.as_f64() as i64)
    } else {
        None
    };
    number
        .and_then(|number| i32::try_from(number).ok())
        .ok_or_else(|| type_error(rt, "internal:openssl: expected an int32"))
}

/// A string argument (a digest or padding name).
#[cfg(x2_openssl)]
fn text_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<String> {
    Gc::<Str>::downcast(value).map(rust_text).ok_or_else(|| type_error(rt, format!("internal:openssl: {what} must be a string")))
}

/// A fresh JS object with `fields`.
fn object(rt: &mut Rt, fields: &[(&'static str, Value)]) -> PyResult<Value> {
    let value = dict::new(rt)?;
    let storage = Gc::<Dict>::exact(value).expect("fresh dict");
    for (key, item) in fields {
        put(rt, storage, key, *item)?;
    }
    Ok(value)
}

// ---------------------------------------------------------------------------------------
// AES.
// ---------------------------------------------------------------------------------------

/// The EVP cipher for an AES mode and key length in bits, or null for an unsupported size.
#[cfg(x2_openssl)]
fn aes_cipher(mode: &str, bits: usize) -> *const ffi::EVP_CIPHER {
    // SAFETY: each entry point returns a static cipher description.
    unsafe {
        match (mode, bits) {
            ("gcm", 128) => ffi::EVP_aes_128_gcm(),
            ("gcm", 192) => ffi::EVP_aes_192_gcm(),
            ("gcm", 256) => ffi::EVP_aes_256_gcm(),
            ("cbc", 128) => ffi::EVP_aes_128_cbc(),
            ("cbc", 192) => ffi::EVP_aes_192_cbc(),
            ("cbc", 256) => ffi::EVP_aes_256_cbc(),
            ("ctr", 128) => ffi::EVP_aes_128_ctr(),
            ("ctr", 192) => ffi::EVP_aes_192_ctr(),
            ("ctr", 256) => ffi::EVP_aes_256_ctr(),
            ("wrap", 128) => ffi::EVP_aes_128_wrap(),
            ("wrap", 192) => ffi::EVP_aes_192_wrap(),
            ("wrap", 256) => ffi::EVP_aes_256_wrap(),
            _ => core::ptr::null(),
        }
    }
}

/// `aesGcmEncrypt(key, iv, data, aad, tagLength)`: the ciphertext of `data` with the tag
/// (in bytes) appended.
#[cfg(x2_openssl)]
fn gcm_encrypt(rt: &mut Rt, key: &[u8], iv: &[u8], data: &[u8], aad: &[u8], tag: usize) -> PyResult<Value> {
    let ctx = CipherCtx::new().ok_or_else(|| failure(rt, "EVP_CIPHER_CTX_new"))?;
    let cipher = aes_cipher("gcm", key.len() * 8);
    if cipher.is_null() {
        return Err(failure(rt, "unsupported AES key length"));
    }
    // SAFETY: `ctx` is live, the buffers are lent for the call, and every return code is checked.
    unsafe {
        if ffi::EVP_EncryptInit_ex(ctx.0, cipher, core::ptr::null_mut(), core::ptr::null(), core::ptr::null()) != 1 {
            return Err(failure(rt, "EVP_EncryptInit_ex"));
        }
        if ffi::EVP_CIPHER_CTX_ctrl(ctx.0, ffi::EVP_CTRL_GCM_SET_IVLEN, iv.len() as core::ffi::c_int, core::ptr::null_mut()) != 1 {
            return Err(failure(rt, "EVP_CTRL_GCM_SET_IVLEN"));
        }
        if ffi::EVP_EncryptInit_ex(ctx.0, core::ptr::null(), core::ptr::null_mut(), key.as_ptr(), iv.as_ptr()) != 1 {
            return Err(failure(rt, "EVP_EncryptInit_ex key/iv"));
        }
        let mut outl: core::ffi::c_int = 0;
        if !aad.is_empty()
            && ffi::EVP_EncryptUpdate(ctx.0, core::ptr::null_mut(), &mut outl, aad.as_ptr(), aad.len() as core::ffi::c_int) != 1
        {
            return Err(failure(rt, "EVP_EncryptUpdate additional data"));
        }
        let mut out = vec![0u8; data.len() + 16];
        if ffi::EVP_EncryptUpdate(ctx.0, out.as_mut_ptr(), &mut outl, data.as_ptr(), data.len() as core::ffi::c_int) != 1 {
            return Err(failure(rt, "EVP_EncryptUpdate"));
        }
        let mut fin: core::ffi::c_int = 0;
        if ffi::EVP_EncryptFinal_ex(ctx.0, out.as_mut_ptr().add(outl as usize), &mut fin) != 1 {
            return Err(failure(rt, "EVP_EncryptFinal_ex"));
        }
        out.truncate((outl + fin) as usize);
        let mut tag_bytes = vec![0u8; tag];
        if ffi::EVP_CIPHER_CTX_ctrl(ctx.0, ffi::EVP_CTRL_GCM_GET_TAG, tag as core::ffi::c_int, tag_bytes.as_mut_ptr().cast()) != 1 {
            return Err(failure(rt, "EVP_CTRL_GCM_GET_TAG"));
        }
        out.extend_from_slice(&tag_bytes);
        uint8_from_vec(rt, out)
    }
}

/// `aesGcmDecrypt(key, iv, data, aad, tagLength)`: the plaintext, or an error when the tag
/// (the last `tag` bytes of `data`) does not verify.
#[cfg(x2_openssl)]
fn gcm_decrypt(rt: &mut Rt, key: &[u8], iv: &[u8], data: &[u8], aad: &[u8], tag: usize) -> PyResult<Value> {
    if data.len() < tag {
        return Err(failure(rt, "ciphertext is shorter than the tag"));
    }
    let (body, tag_bytes) = data.split_at(data.len() - tag);
    let ctx = CipherCtx::new().ok_or_else(|| failure(rt, "EVP_CIPHER_CTX_new"))?;
    let cipher = aes_cipher("gcm", key.len() * 8);
    if cipher.is_null() {
        return Err(failure(rt, "unsupported AES key length"));
    }
    // SAFETY: as in `gcm_encrypt`; `tag_bytes` is a live slice of the lent ciphertext.
    unsafe {
        if ffi::EVP_DecryptInit_ex(ctx.0, cipher, core::ptr::null_mut(), core::ptr::null(), core::ptr::null()) != 1 {
            return Err(failure(rt, "EVP_DecryptInit_ex"));
        }
        if ffi::EVP_CIPHER_CTX_ctrl(ctx.0, ffi::EVP_CTRL_GCM_SET_IVLEN, iv.len() as core::ffi::c_int, core::ptr::null_mut()) != 1 {
            return Err(failure(rt, "EVP_CTRL_GCM_SET_IVLEN"));
        }
        if ffi::EVP_DecryptInit_ex(ctx.0, core::ptr::null(), core::ptr::null_mut(), key.as_ptr(), iv.as_ptr()) != 1 {
            return Err(failure(rt, "EVP_DecryptInit_ex key/iv"));
        }
        let mut outl: core::ffi::c_int = 0;
        if !aad.is_empty()
            && ffi::EVP_DecryptUpdate(ctx.0, core::ptr::null_mut(), &mut outl, aad.as_ptr(), aad.len() as core::ffi::c_int) != 1
        {
            return Err(failure(rt, "EVP_DecryptUpdate additional data"));
        }
        let mut out = vec![0u8; body.len() + 16];
        if ffi::EVP_DecryptUpdate(ctx.0, out.as_mut_ptr(), &mut outl, body.as_ptr(), body.len() as core::ffi::c_int) != 1 {
            return Err(failure(rt, "EVP_DecryptUpdate"));
        }
        if ffi::EVP_CIPHER_CTX_ctrl(ctx.0, ffi::EVP_CTRL_GCM_SET_TAG, tag as core::ffi::c_int, tag_bytes.as_ptr().cast_mut().cast()) != 1 {
            return Err(failure(rt, "EVP_CTRL_GCM_SET_TAG"));
        }
        let mut fin: core::ffi::c_int = 0;
        if ffi::EVP_DecryptFinal_ex(ctx.0, out.as_mut_ptr().add(outl as usize), &mut fin) != 1 {
            return Err(failure(rt, "authentication failed"));
        }
        out.truncate((outl + fin) as usize);
        uint8_from_vec(rt, out)
    }
}

/// `aesCbcEncrypt`/`aesCbcDecrypt`: one PKCS#7-padded CBC pass over `data`.
#[cfg(x2_openssl)]
fn cbc(rt: &mut Rt, key: &[u8], iv: &[u8], data: &[u8], encrypt: bool) -> PyResult<Value> {
    let ctx = CipherCtx::new().ok_or_else(|| failure(rt, "EVP_CIPHER_CTX_new"))?;
    let cipher = aes_cipher("cbc", key.len() * 8);
    if cipher.is_null() {
        return Err(failure(rt, "unsupported AES key length"));
    }
    // SAFETY: as in `gcm_encrypt`; CBC's default PKCS#7 padding makes the output `data.len()+16`.
    unsafe {
        let started = if encrypt {
            ffi::EVP_EncryptInit_ex(ctx.0, cipher, core::ptr::null_mut(), key.as_ptr(), iv.as_ptr())
        } else {
            ffi::EVP_DecryptInit_ex(ctx.0, cipher, core::ptr::null_mut(), key.as_ptr(), iv.as_ptr())
        };
        if started != 1 {
            return Err(failure(rt, "EVP_CipherInit_ex"));
        }
        let mut out = vec![0u8; data.len() + 16];
        let mut outl: core::ffi::c_int = 0;
        let updated = if encrypt {
            ffi::EVP_EncryptUpdate(ctx.0, out.as_mut_ptr(), &mut outl, data.as_ptr(), data.len() as core::ffi::c_int)
        } else {
            ffi::EVP_DecryptUpdate(ctx.0, out.as_mut_ptr(), &mut outl, data.as_ptr(), data.len() as core::ffi::c_int)
        };
        if updated != 1 {
            return Err(failure(rt, "EVP_CipherUpdate"));
        }
        let mut fin: core::ffi::c_int = 0;
        let finished = if encrypt {
            ffi::EVP_EncryptFinal_ex(ctx.0, out.as_mut_ptr().add(outl as usize), &mut fin)
        } else {
            ffi::EVP_DecryptFinal_ex(ctx.0, out.as_mut_ptr().add(outl as usize), &mut fin)
        };
        if finished != 1 {
            return Err(failure(rt, if encrypt { "EVP_EncryptFinal_ex" } else { "EVP_DecryptFinal_ex" }));
        }
        out.truncate((outl + fin) as usize);
        uint8_from_vec(rt, out)
    }
}

/// `aesCtr(key, counter, data)`: AES-CTR with `counter` as the initial 128-bit block.
#[cfg(x2_openssl)]
fn ctr(rt: &mut Rt, key: &[u8], counter: &[u8], data: &[u8]) -> PyResult<Value> {
    let ctx = CipherCtx::new().ok_or_else(|| failure(rt, "EVP_CIPHER_CTX_new"))?;
    let cipher = aes_cipher("ctr", key.len() * 8);
    if cipher.is_null() {
        return Err(failure(rt, "unsupported AES key length"));
    }
    // SAFETY: as in `gcm_encrypt`; CTR never pads, so the output length equals the input's.
    unsafe {
        if ffi::EVP_EncryptInit_ex(ctx.0, cipher, core::ptr::null_mut(), key.as_ptr(), counter.as_ptr()) != 1 {
            return Err(failure(rt, "EVP_EncryptInit_ex"));
        }
        let mut out = vec![0u8; data.len() + 16];
        let mut outl: core::ffi::c_int = 0;
        if ffi::EVP_EncryptUpdate(ctx.0, out.as_mut_ptr(), &mut outl, data.as_ptr(), data.len() as core::ffi::c_int) != 1 {
            return Err(failure(rt, "EVP_EncryptUpdate"));
        }
        let mut fin: core::ffi::c_int = 0;
        if ffi::EVP_EncryptFinal_ex(ctx.0, out.as_mut_ptr().add(outl as usize), &mut fin) != 1 {
            return Err(failure(rt, "EVP_EncryptFinal_ex"));
        }
        out.truncate((outl + fin) as usize);
        uint8_from_vec(rt, out)
    }
}

/// `aesKwWrap`/`aesKwUnwrap`: one RFC 3394 key-wrap pass over `data`.
#[cfg(x2_openssl)]
fn kw(rt: &mut Rt, key: &[u8], data: &[u8], wrap: bool) -> PyResult<Value> {
    let ctx = CipherCtx::new().ok_or_else(|| failure(rt, "EVP_CIPHER_CTX_new"))?;
    let cipher = aes_cipher("wrap", key.len() * 8);
    if cipher.is_null() {
        return Err(failure(rt, "unsupported AES key length"));
    }
    // SAFETY: as in `gcm_encrypt`; key wrap is a block operation with an 8-byte overhead.
    unsafe {
        ffi::EVP_CIPHER_CTX_set_flags(ctx.0, ffi::EVP_CIPHER_CTX_FLAG_WRAP_ALLOW);
        let started = if wrap {
            ffi::EVP_EncryptInit_ex(ctx.0, cipher, core::ptr::null_mut(), key.as_ptr(), core::ptr::null())
        } else {
            ffi::EVP_DecryptInit_ex(ctx.0, cipher, core::ptr::null_mut(), key.as_ptr(), core::ptr::null())
        };
        if started != 1 {
            return Err(failure(rt, "EVP_CipherInit_ex"));
        }
        let mut out = vec![0u8; data.len() + 16];
        let mut outl: core::ffi::c_int = 0;
        let updated = if wrap {
            ffi::EVP_EncryptUpdate(ctx.0, out.as_mut_ptr(), &mut outl, data.as_ptr(), data.len() as core::ffi::c_int)
        } else {
            ffi::EVP_DecryptUpdate(ctx.0, out.as_mut_ptr(), &mut outl, data.as_ptr(), data.len() as core::ffi::c_int)
        };
        if updated != 1 {
            return Err(failure(rt, "EVP_CipherUpdate"));
        }
        let mut fin: core::ffi::c_int = 0;
        let finished = if wrap {
            ffi::EVP_EncryptFinal_ex(ctx.0, out.as_mut_ptr().add(outl as usize), &mut fin)
        } else {
            ffi::EVP_DecryptFinal_ex(ctx.0, out.as_mut_ptr().add(outl as usize), &mut fin)
        };
        if finished != 1 {
            return Err(failure(rt, "EVP_CipherFinal_ex"));
        }
        out.truncate((outl + fin) as usize);
        uint8_from_vec(rt, out)
    }
}

// ---------------------------------------------------------------------------------------
// RSA.
// ---------------------------------------------------------------------------------------

/// The EVP digest for a Web Crypto hash name, or null for an unknown one.
#[cfg(x2_openssl)]
fn digest(name: &str) -> *const ffi::EVP_MD {
    // SAFETY: each entry point returns a static digest description.
    unsafe {
        match name {
            "SHA-1" => ffi::EVP_sha1(),
            "SHA-256" => ffi::EVP_sha256(),
            "SHA-384" => ffi::EVP_sha384(),
            "SHA-512" => ffi::EVP_sha512(),
            _ => core::ptr::null(),
        }
    }
}

/// Loads a PKCS#8 (private) or SPKI (public) DER key.
#[cfg(x2_openssl)]
fn load_key(der: &[u8], private: bool) -> Option<Pkey> {
    let mut cursor = der.as_ptr();
    // SAFETY: `cursor` walks the live `der` buffer; the parsed object is owned by the wrapper.
    unsafe {
        if private {
            let info = ffi::d2i_PKCS8_PRIV_KEY_INFO(core::ptr::null_mut(), &mut cursor, der.len() as core::ffi::c_long);
            if info.is_null() {
                return None;
            }
            let info = Pkcs8(info);
            let key = ffi::EVP_PKCS82PKEY(info.0);
            (!key.is_null()).then_some(Pkey(key))
        } else {
            let key = ffi::d2i_PUBKEY(core::ptr::null_mut(), &mut cursor, der.len() as core::ffi::c_long);
            (!key.is_null()).then_some(Pkey(key))
        }
    }
}

/// The DER bytes an `i2d` encoder writes for a value, via a length pass then an encode pass.
#[cfg(x2_openssl)]
fn der_bytes(encode: impl Fn(*mut *mut u8) -> core::ffi::c_int) -> Option<Vec<u8>> {
    let length = encode(core::ptr::null_mut());
    if length <= 0 {
        return None;
    }
    let mut bytes = vec![0u8; length as usize];
    let mut cursor = bytes.as_mut_ptr();
    let written = encode(&mut cursor);
    if written <= 0 {
        return None;
    }
    bytes.truncate(written as usize);
    Some(bytes)
}

/// The DER of `key`: PKCS#8 when `private`, SPKI otherwise.
#[cfg(x2_openssl)]
fn export_der(key: &Pkey, private: bool) -> Option<Vec<u8>> {
    if private {
        // SAFETY: the PKCS#8 info is owned by the wrapper, freed when `info` drops.
        let info = unsafe { ffi::EVP_PKEY2PKCS8(key.0) };
        if info.is_null() {
            return None;
        }
        let info = Pkcs8(info);
        der_bytes(|out| unsafe { ffi::i2d_PKCS8_PRIV_KEY_INFO(info.0, out) })
    } else {
        // SAFETY: the encoder only reads the live key.
        der_bytes(|out| unsafe { ffi::i2d_PUBKEY(key.0, out) })
    }
}

/// The big-endian bytes of the `name` BIGNUM parameter of `key`, or `None` when it is absent.
#[cfg(x2_openssl)]
fn bn_param(key: &Pkey, name: &[u8]) -> Option<Vec<u8>> {
    let mut bn: *mut ffi::BIGNUM = core::ptr::null_mut();
    // SAFETY: `name` is NUL-terminated, the key is live and libcrypto allocates the BIGNUM.
    let ok = unsafe { ffi::EVP_PKEY_get_bn_param(key.0, name.as_ptr().cast(), &mut bn) };
    if ok != 1 || bn.is_null() {
        // SAFETY: clearing the error entry this expected absence pushed onto the queue.
        unsafe { ffi::ERR_clear_error() };
        return None;
    }
    let bn = Bn(bn);
    // SAFETY: the BIGNUM is live; its big-endian encoding fits `BN_num_bits`.
    unsafe {
        let bits = ffi::BN_num_bits(bn.0);
        if bits <= 0 {
            return Some(Vec::new());
        }
        let mut bytes = vec![0u8; ((bits + 7) / 8) as usize];
        ffi::BN_bn2bin(bn.0, bytes.as_mut_ptr());
        Some(bytes)
    }
}

/// `rsaGenerate(modulusLength, publicExponent)`: a fresh RSA key pair's PKCS#8 and SPKI DER.
#[cfg(x2_openssl)]
fn generate(rt: &mut Rt, bits: usize, exponent: &[u8]) -> PyResult<Value> {
    let ctx = PkeyCtx::new_id(ffi::EVP_PKEY_RSA).ok_or_else(|| failure(rt, "EVP_PKEY_CTX_new_id"))?;
    // SAFETY: the exponent BIGNUM is owned by us and freed after the context copied it.
    let public = unsafe { ffi::BN_bin2bn(exponent.as_ptr(), exponent.len() as core::ffi::c_int, core::ptr::null_mut()) };
    if public.is_null() {
        return Err(failure(rt, "BN_bin2bn"));
    }
    let public = Bn(public);
    // SAFETY: every return code is checked; the generated key is owned by the wrapper.
    unsafe {
        if ffi::EVP_PKEY_keygen_init(ctx.0) != 1 {
            return Err(failure(rt, "EVP_PKEY_keygen_init"));
        }
        if ffi::EVP_PKEY_CTX_set_rsa_keygen_bits(ctx.0, bits as core::ffi::c_int) != 1 {
            return Err(failure(rt, "EVP_PKEY_CTX_set_rsa_keygen_bits"));
        }
        if ffi::EVP_PKEY_CTX_set1_rsa_keygen_pubexp(ctx.0, public.0) != 1 {
            return Err(failure(rt, "EVP_PKEY_CTX_set1_rsa_keygen_pubexp"));
        }
        let mut key: *mut ffi::EVP_PKEY = core::ptr::null_mut();
        if ffi::EVP_PKEY_keygen(ctx.0, &mut key) != 1 || key.is_null() {
            return Err(failure(rt, "EVP_PKEY_keygen"));
        }
        let key = Pkey(key);
        let private_der = export_der(&key, true).ok_or_else(|| failure(rt, "encode PKCS#8"))?;
        let public_der = export_der(&key, false).ok_or_else(|| failure(rt, "encode SPKI"))?;
        let private_key = uint8_from_vec(rt, private_der)?;
        let public_key = uint8_from_vec(rt, public_der)?;
        object(rt, &[("privateKey", private_key), ("publicKey", public_key)])
    }
}

/// `rsaExport(der, isPrivate)`: the key's big-endian components, empty when absent.
#[cfg(x2_openssl)]
fn export_components(rt: &mut Rt, der: &[u8], private: bool) -> PyResult<Value> {
    let key = load_key(der, private).ok_or_else(|| failure(rt, "invalid RSA key"))?;
    let mut fields: [(&'static str, Value); 8] = [
        ("n", Value::UNDEFINED),
        ("e", Value::UNDEFINED),
        ("d", Value::UNDEFINED),
        ("p", Value::UNDEFINED),
        ("q", Value::UNDEFINED),
        ("dp", Value::UNDEFINED),
        ("dq", Value::UNDEFINED),
        ("qi", Value::UNDEFINED),
    ];
    let sources = [
        names::N,
        names::E,
        names::D,
        names::P,
        names::Q,
        names::DP,
        names::DQ,
        names::QI,
    ];
    for (field, name) in fields.iter_mut().zip(sources) {
        let bytes = bn_param(&key, name).unwrap_or_default();
        field.1 = uint8_from_vec(rt, bytes)?;
    }
    object(rt, &fields)
}

/// The DER encoding of the `rsaEncryption` OID (1.2.840.113549.1.1.1).
#[cfg(x2_openssl)]
const RSA_OID: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

/// Appends a DER length in its short or long form.
#[cfg(x2_openssl)]
fn der_length(out: &mut Vec<u8>, length: usize) {
    if length < 0x80 {
        out.push(length as u8);
    } else {
        let bytes = length.to_be_bytes();
        let first = bytes.iter().position(|byte| *byte != 0).unwrap_or(bytes.len() - 1);
        out.push(0x80 | (bytes.len() - first) as u8);
        out.extend_from_slice(&bytes[first..]);
    }
}

/// Appends the DER tag-length-value `tag` with `body`.
#[cfg(x2_openssl)]
fn der_tlv(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
    out.push(tag);
    der_length(out, body.len());
    out.extend_from_slice(body);
}

/// Appends a DER INTEGER for the big-endian magnitude `bytes` (leading zeros dropped, a sign
/// byte added when the high bit is set).
#[cfg(x2_openssl)]
fn der_integer(out: &mut Vec<u8>, bytes: &[u8]) {
    let start = bytes.iter().position(|byte| *byte != 0).unwrap_or(bytes.len());
    let magnitude = &bytes[start..];
    if magnitude.is_empty() {
        der_tlv(out, 0x02, &[0]);
    } else if magnitude[0] & 0x80 != 0 {
        let mut signed = Vec::with_capacity(magnitude.len() + 1);
        signed.push(0);
        signed.extend_from_slice(magnitude);
        der_tlv(out, 0x02, &signed);
    } else {
        der_tlv(out, 0x02, magnitude);
    }
}

/// The DER of an `RSAPrivateKey` (RFC 8017) with those big-endian components.
#[cfg(x2_openssl)]
fn rsa_private_der(n: &[u8], e: &[u8], d: &[u8], p: &[u8], q: &[u8], dp: &[u8], dq: &[u8], qi: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    der_integer(&mut body, &[0]);
    for component in [n, e, d, p, q, dp, dq, qi] {
        der_integer(&mut body, component);
    }
    let mut out = Vec::new();
    der_tlv(&mut out, 0x30, &body);
    out
}

/// The DER of a PKCS#8 `PrivateKeyInfo` wrapping `inner` under `rsaEncryption`.
#[cfg(x2_openssl)]
fn pkcs8_der(inner: &[u8]) -> Vec<u8> {
    let mut algorithm = Vec::new();
    der_tlv(&mut algorithm, 0x06, RSA_OID);
    der_tlv(&mut algorithm, 0x05, &[]);
    let mut body = Vec::new();
    der_integer(&mut body, &[0]);
    der_tlv(&mut body, 0x30, &algorithm);
    der_tlv(&mut body, 0x04, inner);
    let mut out = Vec::new();
    der_tlv(&mut out, 0x30, &body);
    out
}

/// The DER of an SPKI (`SubjectPublicKeyInfo`) wrapping the `RSAPublicKey` of `n` and `e`.
#[cfg(x2_openssl)]
fn spki_der(n: &[u8], e: &[u8]) -> Vec<u8> {
    let mut rsa = Vec::new();
    der_integer(&mut rsa, n);
    der_integer(&mut rsa, e);
    let mut bit_string = vec![0u8];
    der_tlv(&mut bit_string, 0x30, &rsa);
    let mut algorithm = Vec::new();
    der_tlv(&mut algorithm, 0x06, RSA_OID);
    der_tlv(&mut algorithm, 0x05, &[]);
    let mut body = Vec::new();
    der_tlv(&mut body, 0x30, &algorithm);
    der_tlv(&mut body, 0x03, &bit_string);
    let mut out = Vec::new();
    der_tlv(&mut out, 0x30, &body);
    out
}

/// `rsaImportJwk(isPrivate, n, e, d, p, q, dp, dq, qi)`: the PKCS#8 (private) or SPKI (public)
/// DER of the key with those big-endian components.
///
/// The DER is encoded here rather than through `EVP_PKEY_fromdata`, which rejects some valid
/// keys (its pairwise check trips when a CRT component is as wide as its prime), while this
/// DER decodes everywhere.
#[cfg(x2_openssl)]
fn import_jwk(
    rt: &mut Rt,
    private: bool,
    n: &[u8],
    e: &[u8],
    d: &[u8],
    p: &[u8],
    q: &[u8],
    dp: &[u8],
    dq: &[u8],
    qi: &[u8],
) -> PyResult<Value> {
    let der = if private {
        pkcs8_der(&rsa_private_der(n, e, d, p, q, dp, dq, qi))
    } else {
        spki_der(n, e)
    };
    uint8_from_vec(rt, der)
}

/// `rsaSign(der, hash, padding, saltLength, data)`: a signature over `data`.
#[cfg(x2_openssl)]
fn sign(rt: &mut Rt, der: &[u8], hash: &str, padding: &str, salt_length: i32, data: &[u8]) -> PyResult<Value> {
    let key = load_key(der, true).ok_or_else(|| failure(rt, "invalid private key"))?;
    let md = digest(hash);
    if md.is_null() {
        return Err(failure(rt, "unknown digest"));
    }
    let ctx = MdCtx::new().ok_or_else(|| failure(rt, "EVP_MD_CTX_new"))?;
    // SAFETY: the digest context owns `pctx`; `sig` is grown to the two-pass length.
    unsafe {
        let mut pctx: *mut ffi::EVP_PKEY_CTX = core::ptr::null_mut();
        if ffi::EVP_DigestSignInit(ctx.0, &mut pctx, md, core::ptr::null_mut(), key.0) != 1 {
            return Err(failure(rt, "EVP_DigestSignInit"));
        }
        if padding == "pss" {
            if ffi::EVP_PKEY_CTX_set_rsa_padding(pctx, ffi::RSA_PKCS1_PSS_PADDING) <= 0 {
                return Err(failure(rt, "EVP_PKEY_CTX_set_rsa_padding"));
            }
            if ffi::EVP_PKEY_CTX_set_rsa_pss_saltlen(pctx, salt_length) <= 0 {
                return Err(failure(rt, "EVP_PKEY_CTX_set_rsa_pss_saltlen"));
            }
        }
        let mut siglen: usize = 0;
        if ffi::EVP_DigestSign(ctx.0, core::ptr::null_mut(), &mut siglen, data.as_ptr(), data.len()) != 1 {
            return Err(failure(rt, "EVP_DigestSign"));
        }
        let mut sig = vec![0u8; siglen];
        if ffi::EVP_DigestSign(ctx.0, sig.as_mut_ptr(), &mut siglen, data.as_ptr(), data.len()) != 1 {
            return Err(failure(rt, "EVP_DigestSign"));
        }
        sig.truncate(siglen);
        uint8_from_vec(rt, sig)
    }
}

/// `rsaVerify(der, hash, padding, saltLength, signature, data)`: whether `signature`
/// verifies over `data`.
#[cfg(x2_openssl)]
fn verify(rt: &mut Rt, der: &[u8], hash: &str, padding: &str, salt_length: i32, signature: &[u8], data: &[u8]) -> PyResult<Value> {
    let key = load_key(der, false).ok_or_else(|| failure(rt, "invalid public key"))?;
    let md = digest(hash);
    if md.is_null() {
        return Err(failure(rt, "unknown digest"));
    }
    let ctx = MdCtx::new().ok_or_else(|| failure(rt, "EVP_MD_CTX_new"))?;
    // SAFETY: the digest context owns `pctx`; every buffer is lent for the call.
    unsafe {
        let mut pctx: *mut ffi::EVP_PKEY_CTX = core::ptr::null_mut();
        if ffi::EVP_DigestVerifyInit(ctx.0, &mut pctx, md, core::ptr::null_mut(), key.0) != 1 {
            return Err(failure(rt, "EVP_DigestVerifyInit"));
        }
        if padding == "pss" {
            if ffi::EVP_PKEY_CTX_set_rsa_padding(pctx, ffi::RSA_PKCS1_PSS_PADDING) <= 0 {
                return Err(failure(rt, "EVP_PKEY_CTX_set_rsa_padding"));
            }
            if ffi::EVP_PKEY_CTX_set_rsa_pss_saltlen(pctx, salt_length) <= 0 {
                return Err(failure(rt, "EVP_PKEY_CTX_set_rsa_pss_saltlen"));
            }
        }
        let result = ffi::EVP_DigestVerify(ctx.0, signature.as_ptr(), signature.len(), data.as_ptr(), data.len());
        Ok(Value::from_bool(result == 1))
    }
}

/// `rsaEncrypt`/`rsaDecrypt`: one RSA-OAEP pass over `data` with `label`.
#[cfg(x2_openssl)]
fn oaep(rt: &mut Rt, der: &[u8], hash: &str, label: &[u8], data: &[u8], encrypt: bool) -> PyResult<Value> {
    let key = load_key(der, !encrypt).ok_or_else(|| failure(rt, if encrypt { "invalid public key" } else { "invalid private key" }))?;
    let md = digest(hash);
    if md.is_null() {
        return Err(failure(rt, "unknown digest"));
    }
    let ctx = PkeyCtx::for_key(key.0).ok_or_else(|| failure(rt, "EVP_PKEY_CTX_new"))?;
    // SAFETY: the context owns any label copy; the output is grown to the two-pass length.
    unsafe {
        let started = if encrypt { ffi::EVP_PKEY_encrypt_init(ctx.0) } else { ffi::EVP_PKEY_decrypt_init(ctx.0) };
        if started != 1 {
            return Err(failure(rt, "EVP_PKEY_encrypt_init"));
        }
        if ffi::EVP_PKEY_CTX_set_rsa_padding(ctx.0, ffi::RSA_PKCS1_OAEP_PADDING) <= 0 {
            return Err(failure(rt, "EVP_PKEY_CTX_set_rsa_padding"));
        }
        if ffi::EVP_PKEY_CTX_set_rsa_oaep_md(ctx.0, md) <= 0 {
            return Err(failure(rt, "EVP_PKEY_CTX_set_rsa_oaep_md"));
        }
        if !label.is_empty() {
            let buffer = ffi::CRYPTO_malloc(label.len(), core::ptr::null(), 0);
            if buffer.is_null() {
                return Err(failure(rt, "CRYPTO_malloc"));
            }
            core::ptr::copy_nonoverlapping(label.as_ptr(), buffer.cast::<u8>(), label.len());
            if ffi::EVP_PKEY_CTX_set0_rsa_oaep_label(ctx.0, buffer, label.len() as core::ffi::c_int) <= 0 {
                return Err(failure(rt, "EVP_PKEY_CTX_set0_rsa_oaep_label"));
            }
        }
        let mut outlen: usize = 0;
        let measured = if encrypt {
            ffi::EVP_PKEY_encrypt(ctx.0, core::ptr::null_mut(), &mut outlen, data.as_ptr(), data.len())
        } else {
            ffi::EVP_PKEY_decrypt(ctx.0, core::ptr::null_mut(), &mut outlen, data.as_ptr(), data.len())
        };
        if measured != 1 {
            return Err(failure(rt, "EVP_PKEY_encrypt"));
        }
        let mut out = vec![0u8; outlen];
        let written = if encrypt {
            ffi::EVP_PKEY_encrypt(ctx.0, out.as_mut_ptr(), &mut outlen, data.as_ptr(), data.len())
        } else {
            ffi::EVP_PKEY_decrypt(ctx.0, out.as_mut_ptr(), &mut outlen, data.as_ptr(), data.len())
        };
        if written != 1 {
            return Err(failure(rt, "EVP_PKEY_encrypt"));
        }
        out.truncate(outlen);
        uint8_from_vec(rt, out)
    }
}

// ---------------------------------------------------------------------------------------
// Module entry points.
// ---------------------------------------------------------------------------------------

value_entry!(aes_gcm_encrypt_entry, aes_gcm_encrypt, a, b, c, d, e);
value_entry!(aes_gcm_decrypt_entry, aes_gcm_decrypt, a, b, c, d, e);
value_entry!(aes_cbc_encrypt_entry, aes_cbc_encrypt, a, b, c);
value_entry!(aes_cbc_decrypt_entry, aes_cbc_decrypt, a, b, c);
value_entry!(aes_ctr_entry, aes_ctr, a, b, c);
value_entry!(aes_kw_wrap_entry, aes_kw_wrap, a, b);
value_entry!(aes_kw_unwrap_entry, aes_kw_unwrap, a, b);
value_entry!(rsa_generate_entry, rsa_generate, a, b);
value_entry!(rsa_export_entry, rsa_export, a, b);
value_entry!(rsa_import_jwk_entry, rsa_import_jwk, a, b, c, d, e, f, g, h, i);
value_entry!(rsa_sign_entry, rsa_sign, a, b, c, d, e);
value_entry!(rsa_verify_entry, rsa_verify, a, b, c, d, e, f);
value_entry!(rsa_encrypt_entry, rsa_encrypt, a, b, c, d);
value_entry!(rsa_decrypt_entry, rsa_decrypt, a, b, c, d);
value_entry!(cipher_new_entry, cipher_new, a, b, c, d, e);
value_entry!(cipher_update_entry, cipher_update, a, b);
value_entry!(cipher_final_entry, cipher_final, a);
value_entry!(cipher_set_auto_padding_entry, cipher_set_auto_padding, a, b);
value_entry!(cipher_get_auth_tag_entry, cipher_get_auth_tag, a);
value_entry!(cipher_set_auth_tag_entry, cipher_set_auth_tag, a, b);
value_entry!(cipher_set_aad_entry, cipher_set_aad, a, b, c);
value_entry!(cipher_names_entry, cipher_names,);
value_entry!(cipher_info_entry, cipher_info, a, b, c);
value_entry!(error_info_entry, error_info, a);


const V4: &[SigArg] = &[SigArg::Value, SigArg::Value, SigArg::Value, SigArg::Value];
const V5: &[SigArg] = &[SigArg::Value, SigArg::Value, SigArg::Value, SigArg::Value, SigArg::Value];
const V6: &[SigArg] = &[SigArg::Value, SigArg::Value, SigArg::Value, SigArg::Value, SigArg::Value, SigArg::Value];
const V9: &[SigArg] = &[
    SigArg::Value,
    SigArg::Value,
    SigArg::Value,
    SigArg::Value,
    SigArg::Value,
    SigArg::Value,
    SigArg::Value,
    SigArg::Value,
    SigArg::Value,
];

static AES_GCM_ENCRYPT: NativeSig = value_sig(aes_gcm_encrypt_entry as *const (), V5);
static AES_GCM_DECRYPT: NativeSig = value_sig(aes_gcm_decrypt_entry as *const (), V5);
static AES_CBC_ENCRYPT: NativeSig = value_sig(aes_cbc_encrypt_entry as *const (), V3);
static AES_CBC_DECRYPT: NativeSig = value_sig(aes_cbc_decrypt_entry as *const (), V3);
static AES_CTR: NativeSig = value_sig(aes_ctr_entry as *const (), V3);
static AES_KW_WRAP: NativeSig = value_sig(aes_kw_wrap_entry as *const (), V2);
static AES_KW_UNWRAP: NativeSig = value_sig(aes_kw_unwrap_entry as *const (), V2);
static RSA_GENERATE: NativeSig = value_sig(rsa_generate_entry as *const (), V2);
static RSA_EXPORT: NativeSig = value_sig(rsa_export_entry as *const (), V2);
static RSA_IMPORT_JWK: NativeSig = value_sig(rsa_import_jwk_entry as *const (), V9);
static RSA_SIGN: NativeSig = value_sig(rsa_sign_entry as *const (), V5);
static RSA_VERIFY: NativeSig = value_sig(rsa_verify_entry as *const (), V6);
static RSA_ENCRYPT: NativeSig = value_sig(rsa_encrypt_entry as *const (), V4);
static RSA_DECRYPT: NativeSig = value_sig(rsa_decrypt_entry as *const (), V4);
static CIPHER_NEW: NativeSig = value_sig(cipher_new_entry as *const (), V5);
static CIPHER_UPDATE: NativeSig = value_sig(cipher_update_entry as *const (), V2);
static CIPHER_FINAL: NativeSig = value_sig(cipher_final_entry as *const (), V1);
static CIPHER_SET_AUTO_PADDING: NativeSig = value_sig(cipher_set_auto_padding_entry as *const (), V2);
static CIPHER_GET_AUTH_TAG: NativeSig = value_sig(cipher_get_auth_tag_entry as *const (), V1);
static CIPHER_SET_AUTH_TAG: NativeSig = value_sig(cipher_set_auth_tag_entry as *const (), V2);
static CIPHER_SET_AAD: NativeSig = value_sig(cipher_set_aad_entry as *const (), V3);
static CIPHER_NAMES: NativeSig = value_sig(cipher_names_entry as *const (), &[]);
static CIPHER_INFO: NativeSig = value_sig(cipher_info_entry as *const (), V3);
static ERROR_INFO: NativeSig = value_sig(error_info_entry as *const (), V1);

static FUNCTIONS: &[MethodDef] = &[
    positional("aesGcmEncrypt", 5, aes_gcm_encrypt).with_sig(&AES_GCM_ENCRYPT),
    positional("aesGcmDecrypt", 5, aes_gcm_decrypt).with_sig(&AES_GCM_DECRYPT),
    positional("aesCbcEncrypt", 3, aes_cbc_encrypt).with_sig(&AES_CBC_ENCRYPT),
    positional("aesCbcDecrypt", 3, aes_cbc_decrypt).with_sig(&AES_CBC_DECRYPT),
    positional("aesCtr", 3, aes_ctr).with_sig(&AES_CTR),
    positional("aesKwWrap", 2, aes_kw_wrap).with_sig(&AES_KW_WRAP),
    positional("aesKwUnwrap", 2, aes_kw_unwrap).with_sig(&AES_KW_UNWRAP),
    positional("rsaGenerate", 2, rsa_generate).with_sig(&RSA_GENERATE),
    positional("rsaExport", 2, rsa_export).with_sig(&RSA_EXPORT),
    positional("rsaImportJwk", 9, rsa_import_jwk).with_sig(&RSA_IMPORT_JWK),
    positional("rsaSign", 5, rsa_sign).with_sig(&RSA_SIGN),
    positional("rsaVerify", 6, rsa_verify).with_sig(&RSA_VERIFY),
    positional("rsaEncrypt", 4, rsa_encrypt).with_sig(&RSA_ENCRYPT),
    positional("rsaDecrypt", 4, rsa_decrypt).with_sig(&RSA_DECRYPT),
    positional("cipherNew", 5, cipher_new).with_sig(&CIPHER_NEW),
    positional("cipherUpdate", 2, cipher_update).with_sig(&CIPHER_UPDATE),
    positional("cipherFinal", 1, cipher_final).with_sig(&CIPHER_FINAL),
    positional("cipherSetAutoPadding", 2, cipher_set_auto_padding).with_sig(&CIPHER_SET_AUTO_PADDING),
    positional("cipherGetAuthTag", 1, cipher_get_auth_tag).with_sig(&CIPHER_GET_AUTH_TAG),
    positional("cipherSetAuthTag", 2, cipher_set_auth_tag).with_sig(&CIPHER_SET_AUTH_TAG),
    positional("cipherSetAAD", 3, cipher_set_aad).with_sig(&CIPHER_SET_AAD),
    positional("cipherNames", 0, cipher_names).with_sig(&CIPHER_NAMES),
    positional("cipherInfo", 3, cipher_info).with_sig(&CIPHER_INFO),
    positional("errorInfo", 1, error_info).with_sig(&ERROR_INFO),
];

/// Returns the `internal:openssl` module.
///
/// # Errors
/// Allocation failures.
pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    #[cfg(x2_openssl)]
    if vm.registered_type(&CIPHER_TYPE).is_none() {
        let base = vm.rt.ty(objects::BuiltinType::Object);
        let ty = super::native_expando::new_type(
            &mut vm.rt,
            &objects::typeops::StaticTypeSpec {
                name: "OpenSSLCipher",
                module: "js",
                doc: None,
                layout: objects::native::layout(0),
                flags: objects::TypeFlags::NONE,
                methods: &[],
            },
            &[base],
        )?;
        vm.register_type(&CIPHER_TYPE, ty);
    }
    natives_module(vm, &MODULE, FUNCTIONS)
}

/// A module function whose body is the `cipher` submodule's; it raises without libcrypto.
macro_rules! cipher_function {
    ($name:ident, |$rt:ident, $args:ident| $body:expr) => {
        fn $name($rt: &mut Rt, _: Value, $args: &[Value]) -> PyResult<Value> {
            #[cfg(not(x2_openssl))]
            {
                let _ = $args;
                Err(unavailable($rt))
            }
            #[cfg(x2_openssl)]
            {
                ffi::ensure($rt)?;
                $body
            }
        }
    };
}

cipher_function!(cipher_new, |rt, args| cipher::create(rt, args));
cipher_function!(cipher_update, |rt, args| cipher::update(rt, args));
cipher_function!(cipher_final, |rt, args| cipher::finish(rt, args));
cipher_function!(cipher_set_auto_padding, |rt, args| cipher::set_auto_padding(rt, args));
cipher_function!(cipher_get_auth_tag, |rt, args| cipher::get_auth_tag(rt, args));
cipher_function!(cipher_set_auth_tag, |rt, args| cipher::set_auth_tag(rt, args));
cipher_function!(cipher_set_aad, |rt, args| cipher::set_aad(rt, args));
cipher_function!(cipher_names, |rt, args| {
    let _ = args;
    cipher::names(rt)
});
cipher_function!(cipher_info, |rt, args| cipher::info(rt, args));
cipher_function!(error_info, |rt, args| cipher::error_info(rt, args));

// ---------------------------------------------------------------------------------------
// Bodies. Without libcrypto each raises `RuntimeError`; with it each runs the EVP path.
// ---------------------------------------------------------------------------------------

fn aes_gcm_encrypt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    #[cfg(not(x2_openssl))]
    {
        let _ = args;
        Err(unavailable(rt))
    }
    #[cfg(x2_openssl)]
    {
        ffi::ensure(rt)?;
        let tag = usize_arg(rt, arg(args, 4))? / 8;
        with_source(rt, arg(args, 0), |rt, key| {
            with_source(rt, arg(args, 1), |rt, iv| {
                with_source(rt, arg(args, 2), |rt, data| {
                    with_source(rt, arg(args, 3), |rt, aad| gcm_encrypt(rt, key, iv, data, aad, tag))
                })
            })
        })
    }
}

fn aes_gcm_decrypt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    #[cfg(not(x2_openssl))]
    {
        let _ = args;
        Err(unavailable(rt))
    }
    #[cfg(x2_openssl)]
    {
        ffi::ensure(rt)?;
        let tag = usize_arg(rt, arg(args, 4))? / 8;
        with_source(rt, arg(args, 0), |rt, key| {
            with_source(rt, arg(args, 1), |rt, iv| {
                with_source(rt, arg(args, 2), |rt, data| {
                    with_source(rt, arg(args, 3), |rt, aad| gcm_decrypt(rt, key, iv, data, aad, tag))
                })
            })
        })
    }
}

fn aes_cbc_encrypt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    #[cfg(not(x2_openssl))]
    {
        let _ = args;
        Err(unavailable(rt))
    }
    #[cfg(x2_openssl)]
    {
        ffi::ensure(rt)?;
        with_source(rt, arg(args, 0), |rt, key| {
            with_source(rt, arg(args, 1), |rt, iv| {
                with_source(rt, arg(args, 2), |rt, data| cbc(rt, key, iv, data, true))
            })
        })
    }
}

fn aes_cbc_decrypt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    #[cfg(not(x2_openssl))]
    {
        let _ = args;
        Err(unavailable(rt))
    }
    #[cfg(x2_openssl)]
    {
        ffi::ensure(rt)?;
        with_source(rt, arg(args, 0), |rt, key| {
            with_source(rt, arg(args, 1), |rt, iv| {
                with_source(rt, arg(args, 2), |rt, data| cbc(rt, key, iv, data, false))
            })
        })
    }
}

fn aes_ctr(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    #[cfg(not(x2_openssl))]
    {
        let _ = args;
        Err(unavailable(rt))
    }
    #[cfg(x2_openssl)]
    {
        ffi::ensure(rt)?;
        with_source(rt, arg(args, 0), |rt, key| {
            with_source(rt, arg(args, 1), |rt, counter| {
                with_source(rt, arg(args, 2), |rt, data| ctr(rt, key, counter, data))
            })
        })
    }
}

fn aes_kw_wrap(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    #[cfg(not(x2_openssl))]
    {
        let _ = args;
        Err(unavailable(rt))
    }
    #[cfg(x2_openssl)]
    {
        ffi::ensure(rt)?;
        with_source(rt, arg(args, 0), |rt, key| {
            with_source(rt, arg(args, 1), |rt, data| kw(rt, key, data, true))
        })
    }
}

fn aes_kw_unwrap(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    #[cfg(not(x2_openssl))]
    {
        let _ = args;
        Err(unavailable(rt))
    }
    #[cfg(x2_openssl)]
    {
        ffi::ensure(rt)?;
        with_source(rt, arg(args, 0), |rt, key| {
            with_source(rt, arg(args, 1), |rt, data| kw(rt, key, data, false))
        })
    }
}

fn rsa_generate(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    #[cfg(not(x2_openssl))]
    {
        let _ = args;
        Err(unavailable(rt))
    }
    #[cfg(x2_openssl)]
    {
        ffi::ensure(rt)?;
        let bits = usize_arg(rt, arg(args, 0))?;
        with_source(rt, arg(args, 1), |rt, exponent| generate(rt, bits, exponent))
    }
}

fn rsa_export(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    #[cfg(not(x2_openssl))]
    {
        let _ = args;
        Err(unavailable(rt))
    }
    #[cfg(x2_openssl)]
    {
        ffi::ensure(rt)?;
        let private = arg(args, 1) == Value::TRUE;
        with_source(rt, arg(args, 0), |rt, der| export_components(rt, der, private))
    }
}

fn rsa_import_jwk(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    #[cfg(not(x2_openssl))]
    {
        let _ = args;
        Err(unavailable(rt))
    }
    #[cfg(x2_openssl)]
    {
        ffi::ensure(rt)?;
        let private = arg(args, 0) == Value::TRUE;
        with_source(rt, arg(args, 1), |rt, n| {
            with_source(rt, arg(args, 2), |rt, e| {
                with_source(rt, arg(args, 3), |rt, d| {
                    with_source(rt, arg(args, 4), |rt, p| {
                        with_source(rt, arg(args, 5), |rt, q| {
                            with_source(rt, arg(args, 6), |rt, dp| {
                                with_source(rt, arg(args, 7), |rt, dq| {
                                    with_source(rt, arg(args, 8), |rt, qi| import_jwk(rt, private, n, e, d, p, q, dp, dq, qi))
                                })
                            })
                        })
                    })
                })
            })
        })
    }
}

fn rsa_sign(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    #[cfg(not(x2_openssl))]
    {
        let _ = args;
        Err(unavailable(rt))
    }
    #[cfg(x2_openssl)]
    {
        ffi::ensure(rt)?;
        let hash = text_arg(rt, arg(args, 1), "hash")?;
        let padding = text_arg(rt, arg(args, 2), "padding")?;
        let salt_length = i32_arg(rt, arg(args, 3))?;
        with_source(rt, arg(args, 0), |rt, der| {
            with_source(rt, arg(args, 4), |rt, data| sign(rt, der, &hash, &padding, salt_length, data))
        })
    }
}

fn rsa_verify(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    #[cfg(not(x2_openssl))]
    {
        let _ = args;
        Err(unavailable(rt))
    }
    #[cfg(x2_openssl)]
    {
        ffi::ensure(rt)?;
        let hash = text_arg(rt, arg(args, 1), "hash")?;
        let padding = text_arg(rt, arg(args, 2), "padding")?;
        let salt_length = i32_arg(rt, arg(args, 3))?;
        with_source(rt, arg(args, 0), |rt, der| {
            with_source(rt, arg(args, 4), |rt, signature| {
                with_source(rt, arg(args, 5), |rt, data| verify(rt, der, &hash, &padding, salt_length, signature, data))
            })
        })
    }
}

fn rsa_encrypt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    #[cfg(not(x2_openssl))]
    {
        let _ = args;
        Err(unavailable(rt))
    }
    #[cfg(x2_openssl)]
    {
        ffi::ensure(rt)?;
        let hash = text_arg(rt, arg(args, 1), "hash")?;
        with_source(rt, arg(args, 0), |rt, der| {
            with_source(rt, arg(args, 2), |rt, label| {
                with_source(rt, arg(args, 3), |rt, data| oaep(rt, der, &hash, label, data, true))
            })
        })
    }
}

fn rsa_decrypt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    #[cfg(not(x2_openssl))]
    {
        let _ = args;
        Err(unavailable(rt))
    }
    #[cfg(x2_openssl)]
    {
        ffi::ensure(rt)?;
        let hash = text_arg(rt, arg(args, 1), "hash")?;
        with_source(rt, arg(args, 0), |rt, der| {
            with_source(rt, arg(args, 2), |rt, label| {
                with_source(rt, arg(args, 3), |rt, data| oaep(rt, der, &hash, label, data, false))
            })
        })
    }
}
