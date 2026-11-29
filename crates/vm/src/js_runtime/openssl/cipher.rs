//! Node's symmetric ciphers (`crypto.createCipheriv`/`createDecipheriv`, `getCiphers`,
//! `getCipherInfo`) over `EVP_CIPHER_CTX`, ported from Node's src/crypto/crypto_cipher.cc
//! (`CipherBase`) with Node 26's tag-length rules (a GCM tag defaults to 16 bytes and must be
//! exactly the expected length when decrypting).
//!
//! | Function | Result |
//! |---|---|
//! | `cipherNew(decipher, name, key, iv, authTagLength)` | a cipher handle (the context is freed with it), or a status |
//! | `cipherUpdate(handle, data)` | the `Uint8Array` output for `data`, or a status |
//! | `cipherFinal(handle)` | the last output block(s), or a status; the context is released |
//! | `cipherSetAutoPadding(handle, padding)` | whether the context is still live |
//! | `cipherGetAuthTag(handle)` | the tag after `cipherFinal` of an AEAD encryption, else `undefined` |
//! | `cipherSetAuthTag(handle, tag)` | `true`, `false` in the wrong state, or `INVALID_AUTH_TAG` |
//! | `cipherSetAAD(handle, aad, plaintextLength)` | `true`, `false` in the wrong state, or a status (`plaintextLength` `-1` when absent) |
//! | `cipherNames()` | every name and alias libcrypto lists (`EVP_CIPHER_do_all_sorted`) that a provider implements |
//! | `cipherInfo(nameOrNid, keyLength, ivLength)` | `{ mode, name, nid, blockSize, ivLength, keyLength }` or `undefined` |
//! | `errorInfo(code)` | `{ message, library, reason, code }` of a libcrypto error code, as Node decorates it |
//!
//! A status is a number: a negative one is one of Node's own conditions (the `*` constants
//! below), a positive one the libcrypto error code a failed call queued. No call runs guest
//! code, and each leaves libcrypto's error queue empty.

use core::cell::Cell;
use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr;
use std::ffi::CString;

use abi::Value;
use objects::string::Str;
use objects::{Gc, PyResult, Rt, list, native};

use super::super::buffers::{uint8_from_vec, with_source};
use super::super::{arg, int_value, new_str, rust_text, type_error, type_rt};
use super::{CIPHER_TYPE, ffi, object};

/// `ERR_CRYPTO_UNKNOWN_CIPHER`.
const UNKNOWN_CIPHER: i64 = -1;
/// `ERR_CRYPTO_INVALID_IV`.
const INVALID_IV: i64 = -2;
/// `ERR_CRYPTO_INVALID_KEYLEN`.
const INVALID_KEYLEN: i64 = -3;
/// `ERR_CRYPTO_INVALID_AUTH_TAG`: `authTagLength required for <cipher>`.
const AUTH_TAG_REQUIRED: i64 = -4;
/// `ERR_CRYPTO_INVALID_AUTH_TAG`: `Invalid authentication tag length: <n>`.
const INVALID_AUTH_TAG: i64 = -5;
/// `ERR_CRYPTO_INVALID_MESSAGELEN`.
const INVALID_MESSAGELEN: i64 = -6;
/// `ERR_MISSING_ARGS`: CCM additional data without `plaintextLength`.
const MISSING_PLAINTEXT_LENGTH: i64 = -7;
/// `ERR_CRYPTO_INVALID_STATE`: `final()` after the context was released.
const INVALID_STATE: i64 = -8;
/// A failed `final()` outside an AEAD mode with nothing queued: `Unsupported state`.
const UNSUPPORTED_STATE: i64 = -9;
/// A failed AEAD `final()` with nothing queued: `Unsupported state or unable to authenticate data`.
const AUTH_FAILED: i64 = -10;
/// A failed `update()` with nothing queued: `Trying to add data in unsupported state`.
const UPDATE_FAILED: i64 = -11;
/// A failed initialisation with nothing queued: `Failed to initialize cipher`.
const INIT_FAILED: i64 = -12;

const STREAM_MODE: c_int = 0x0;
const CBC_MODE: c_int = 0x2;
const ECB_MODE: c_int = 0x1;
const CFB_MODE: c_int = 0x3;
const OFB_MODE: c_int = 0x4;
const CTR_MODE: c_int = 0x5;
const GCM_MODE: c_int = 0x6;
const CCM_MODE: c_int = 0x7;
const XTS_MODE: c_int = 0x10001;
const WRAP_MODE: c_int = 0x10002;
const OCB_MODE: c_int = 0x10003;
/// `NID_chacha20_poly1305`.
const NID_CHACHA20_POLY1305: c_int = 1018;

/// No authentication tag length (a non-AEAD cipher).
const NO_TAG: u32 = u32::MAX;
/// The largest tag any supported AEAD mode produces.
const MAX_TAG: usize = 16;

/// Where a decipher's authentication tag is.
const TAG_UNKNOWN: u8 = 0;
const TAG_KNOWN: u8 = 1;
const TAG_PASSED: u8 = 2;

/// A cipher handle: the context (null once `final` released it) and Node's `CipherBase` state.
pub(super) struct Cipher {
    ctx: Cell<*mut ffi::EVP_CIPHER_CTX>,
    decipher: bool,
    mode: c_int,
    /// GCM, CCM, OCB or ChaCha20-Poly1305 (`IsSupportedAuthenticatedMode`).
    aead: bool,
    chacha: bool,
    /// The tag length in bytes, `NO_TAG` outside an AEAD mode.
    tag_len: u32,
    /// CCM's longest message for the IV length.
    max_message: usize,
    tag: Cell<[u8; MAX_TAG]>,
    tag_state: Cell<u8>,
    pending_auth_failed: Cell<bool>,
}

// SAFETY: the payload holds no GC references, only the libcrypto context it owns.
unsafe impl native::NativeObject for Cipher {}

impl Cipher {
    /// Frees the context, once.
    fn release(&self) {
        let ctx = self.ctx.replace(ptr::null_mut());
        if !ctx.is_null() {
            // SAFETY: the context was created for this handle and is freed once, here.
            unsafe { ffi::EVP_CIPHER_CTX_free(ctx) };
        }
    }

    /// `MaybePassAuthTagToOpenSSL`: hands a known decipher tag to libcrypto.
    fn pass_tag(&self, ctx: *mut ffi::EVP_CIPHER_CTX) -> bool {
        if self.tag_state.get() == TAG_KNOWN {
            let mut tag = self.tag.get();
            // SAFETY: `ctx` is live; `tag` holds `tag_len` (≤ 16) bytes.
            let ok = unsafe { ffi::EVP_CIPHER_CTX_ctrl(ctx, ffi::EVP_CTRL_GCM_SET_TAG, self.tag_len as c_int, tag.as_mut_ptr().cast()) };
            if ok != 1 {
                return false;
            }
            self.tag_state.set(TAG_PASSED);
        }
        true
    }
}

impl Drop for Cipher {
    fn drop(&mut self) {
        self.release();
    }
}

/// Clears libcrypto's error queue on entry and on exit, so a failure's first queued error
/// is the call's own (Node's `MarkPopErrorOnReturn`).
struct ErrScope;

impl ErrScope {
    fn new() -> Self {
        // SAFETY: plain error-queue call.
        unsafe { ffi::ERR_clear_error() };
        Self
    }

    /// The status of a failed call: its first queued error, else `fallback`.
    fn status(&self, fallback: i64) -> Value {
        // SAFETY: plain error-queue call.
        let code = unsafe { ffi::ERR_peek_error() } as i64;
        int_value(if code != 0 { code } else { fallback })
    }
}

impl Drop for ErrScope {
    fn drop(&mut self) {
        // SAFETY: plain error-queue call.
        unsafe { ffi::ERR_clear_error() };
    }
}

fn status(code: i64) -> Value {
    int_value(code)
}

/// `IsSupportedAuthenticatedMode`.
fn is_aead(mode: c_int, nid: c_int) -> bool {
    matches!(mode, GCM_MODE | CCM_MODE | OCB_MODE) || nid == NID_CHACHA20_POLY1305
}

/// NIST SP 800-38D's GCM tag lengths.
fn valid_gcm_tag(len: u32) -> bool {
    len == 4 || len == 8 || (12..=16).contains(&len)
}

/// The cipher for a name or alias, or null.
fn by_name(name: &str) -> *const ffi::EVP_CIPHER {
    let Ok(name) = CString::new(name) else { return ptr::null() };
    // SAFETY: `name` is a NUL-terminated string; the result is a static cipher description.
    unsafe { ffi::EVP_get_cipherbyname(name.as_ptr()) }
}

/// The cipher for a NID (`EVP_get_cipherbynid`), or null.
fn by_nid(nid: c_int) -> *const ffi::EVP_CIPHER {
    // SAFETY: `OBJ_nid2sn` returns a static string or null.
    let name = unsafe { ffi::OBJ_nid2sn(nid) };
    if name.is_null() {
        return ptr::null();
    }
    // SAFETY: `name` is a NUL-terminated static string.
    unsafe { ffi::EVP_get_cipherbyname(name) }
}

/// An integral number argument, `None` for anything else (`undefined` included).
fn int_arg(value: Value) -> Option<i64> {
    if value.is_int() {
        Some(value.as_int())
    } else if value.is_float() && value.as_f64().fract() == 0.0 && value.as_f64().abs() < 9.0e15 {
        Some(value.as_f64() as i64)
    } else {
        None
    }
}

fn cipher_of<'a>(rt: &mut Rt, value: &'a Value) -> PyResult<&'a Cipher> {
    native::get::<Cipher>(value).ok_or_else(|| type_error(rt, "internal:openssl: expected a cipher handle"))
}

/// `cipherNew(decipher, name, key, iv, authTagLength)`: `CipherBase::InitIv` and `CommonInit`;
/// an empty `iv` means none, `authTagLength` is `-1` when not given.
pub(super) fn create(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let decipher = arg(args, 0) == Value::TRUE;
    let Some(name) = Gc::<Str>::downcast(arg(args, 1)).map(rust_text) else {
        return Err(type_error(rt, "internal:openssl: the cipher name must be a string"));
    };
    let tag_len = match int_arg(arg(args, 4)) {
        Some(len) if (0..i64::from(u32::MAX)).contains(&len) => len as u32,
        _ => NO_TAG,
    };
    with_source(rt, arg(args, 2), |rt, key| with_source(rt, arg(args, 3), |rt, iv| init(rt, decipher, &name, key, iv, tag_len)))
}

fn init(rt: &mut Rt, decipher: bool, name: &str, key: &[u8], iv: &[u8], requested_tag: u32) -> PyResult<Value> {
    let scope = ErrScope::new();
    let evp = by_name(name);
    if evp.is_null() {
        return Ok(status(UNKNOWN_CIPHER));
    }
    // SAFETY: `evp` is a live cipher description.
    let (mode, nid, expected_iv) = unsafe { (ffi::EVP_CIPHER_get_mode(evp), ffi::EVP_CIPHER_get_nid(evp), ffi::EVP_CIPHER_get_iv_length(evp)) };
    let aead = is_aead(mode, nid);
    let chacha = nid == NID_CHACHA20_POLY1305;
    let has_iv = !iv.is_empty();
    if (!has_iv && expected_iv != 0)
        || (!aead && has_iv && iv.len() != expected_iv as usize)
        || (chacha && iv.len() > 12)
        || iv.len() > c_int::MAX as usize
    {
        return Ok(status(INVALID_IV));
    }
    // SAFETY: plain allocation; owned by `cipher` from here on, so every return frees it.
    let ctx = unsafe { ffi::EVP_CIPHER_CTX_new() };
    if ctx.is_null() {
        return Err(rt.raise(objects::Exc::MemoryError, "failed to allocate a cipher context"));
    }
    let mut cipher = Cipher {
        ctx: Cell::new(ctx),
        decipher,
        mode,
        aead,
        chacha,
        tag_len: NO_TAG,
        max_message: c_int::MAX as usize,
        tag: Cell::new([0; MAX_TAG]),
        tag_state: Cell::new(TAG_UNKNOWN),
        pending_auth_failed: Cell::new(false),
    };
    let enc = c_int::from(!decipher);
    // SAFETY: `ctx` is live and every pointer handed over is valid for the call.
    unsafe {
        if mode == WRAP_MODE {
            ffi::EVP_CIPHER_CTX_set_flags(ctx, ffi::EVP_CIPHER_CTX_FLAG_WRAP_ALLOW);
        }
        if ffi::EVP_CipherInit_ex(ctx, evp, ptr::null_mut(), ptr::null(), ptr::null(), enc) != 1 {
            return Ok(scope.status(INIT_FAILED));
        }
        if aead {
            // `InitAuthenticated`.
            if ffi::EVP_CIPHER_CTX_ctrl(ctx, ffi::EVP_CTRL_GCM_SET_IVLEN, iv.len() as c_int, ptr::null_mut()) != 1 {
                return Ok(status(INVALID_IV));
            }
            let mut tag_len = requested_tag;
            if mode == GCM_MODE {
                if tag_len == NO_TAG {
                    tag_len = MAX_TAG as u32;
                } else if !valid_gcm_tag(tag_len) {
                    return Ok(status(INVALID_AUTH_TAG));
                }
            } else {
                if tag_len == NO_TAG {
                    if !chacha {
                        return Ok(status(AUTH_TAG_REQUIRED));
                    }
                    tag_len = MAX_TAG as u32;
                }
                if tag_len as usize > MAX_TAG
                    || ffi::EVP_CIPHER_CTX_ctrl(ctx, ffi::EVP_CTRL_GCM_SET_TAG, tag_len as c_int, ptr::null_mut()) != 1
                {
                    return Ok(status(INVALID_AUTH_TAG));
                }
            }
            cipher.tag_len = tag_len;
            if mode == CCM_MODE {
                // NIST SP 800-38C A.1: at most 2^(8·(15 − ivLength)) − 1 bytes.
                cipher.max_message = match iv.len() {
                    12 => 16_777_215,
                    13 => 65_535,
                    _ => c_int::MAX as usize,
                };
            }
        }
        if key.len() > c_int::MAX as usize || ffi::EVP_CIPHER_CTX_set_key_length(ctx, key.len() as c_int) != 1 {
            return Ok(status(INVALID_KEYLEN));
        }
        let iv_ptr = if has_iv { iv.as_ptr() } else { ptr::null() };
        if ffi::EVP_CipherInit_ex(ctx, ptr::null(), ptr::null_mut(), key.as_ptr(), iv_ptr, enc) != 1 {
            return Ok(scope.status(INIT_FAILED));
        }
    }
    let ty = type_rt(rt, &CIPHER_TYPE).expect("internal:openssl initialized");
    native::alloc(rt, ty, cipher)
}

/// `cipherUpdate(handle, data)`: `CipherBase::Update`.
pub(super) fn update(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let handle = arg(args, 0);
    let cipher = cipher_of(rt, &handle)?;
    with_source(rt, arg(args, 1), |rt, data| {
        let scope = ErrScope::new();
        let ctx = cipher.ctx.get();
        if ctx.is_null() || data.len() > c_int::MAX as usize {
            return Ok(scope.status(UPDATE_FAILED));
        }
        if cipher.mode == CCM_MODE && data.len() > cipher.max_message {
            return Ok(status(INVALID_MESSAGELEN));
        }
        if cipher.decipher && cipher.aead {
            cipher.pass_tag(ctx);
        }
        // SAFETY: `ctx` is live.
        let block = unsafe { ffi::EVP_CIPHER_CTX_get_block_size(ctx) }.max(1) as usize;
        if data.len() + block > c_int::MAX as usize {
            return Ok(scope.status(UPDATE_FAILED));
        }
        let mut len = (data.len() + block) as c_int;
        // SAFETY: `ctx` is live, `data` is lent for the call and `out` has room for `len` bytes,
        // the most libcrypto writes (for key wrap, the size it reported first).
        unsafe {
            if !cipher.decipher
                && cipher.mode == WRAP_MODE
                && ffi::EVP_CipherUpdate(ctx, ptr::null_mut(), &mut len, data.as_ptr(), data.len() as c_int) != 1
            {
                return Ok(scope.status(UPDATE_FAILED));
            }
            let mut out: Vec<u8> = Vec::with_capacity(len.max(0) as usize);
            let ok = ffi::EVP_CipherUpdate(ctx, out.as_mut_ptr(), &mut len, data.as_ptr(), data.len() as c_int) == 1;
            if !ok && cipher.decipher && cipher.mode == CCM_MODE {
                // CCM checks the tag while decrypting; `final` reports the failure.
                cipher.pending_auth_failed.set(true);
                return uint8_from_vec(rt, Vec::new());
            }
            if !ok {
                return Ok(scope.status(UPDATE_FAILED));
            }
            out.set_len(len as usize);
            uint8_from_vec(rt, out)
        }
    })
}

/// `cipherFinal(handle)`: `CipherBase::Final`.
pub(super) fn finish(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let handle = arg(args, 0);
    let cipher = cipher_of(rt, &handle)?;
    let scope = ErrScope::new();
    let ctx = cipher.ctx.get();
    if ctx.is_null() {
        return Ok(status(INVALID_STATE));
    }
    let failed = if cipher.aead { AUTH_FAILED } else { UNSUPPORTED_STATE };
    if cipher.decipher && cipher.aead {
        cipher.pass_tag(ctx);
    }
    // libcrypto 1.x did not check that a ChaCha20-Poly1305 tag was given (nodejs/node#45874).
    if cipher.decipher && cipher.chacha && cipher.tag_state.get() != TAG_PASSED {
        return Ok(scope.status(failed));
    }
    // SAFETY: `ctx` is live.
    let block = unsafe { ffi::EVP_CIPHER_CTX_get_block_size(ctx) }.max(1) as usize;
    let mut out = vec![0u8; block];
    let mut len: c_int = 0;
    let ok = if cipher.decipher && cipher.mode == CCM_MODE {
        // CCM verified the tag in `update`; `EVP_CipherFinal_ex` would fail.
        !cipher.pending_auth_failed.get()
    } else {
        // SAFETY: `out` has room for a block, the most a final step writes.
        let mut ok = unsafe { ffi::EVP_CipherFinal_ex(ctx, out.as_mut_ptr(), &mut len) } == 1;
        if ok && !cipher.decipher && cipher.aead {
            let mut tag = [0u8; MAX_TAG];
            // SAFETY: `tag` has room for `tag_len` (≤ 16) bytes.
            ok = unsafe { ffi::EVP_CIPHER_CTX_ctrl(ctx, ffi::EVP_CTRL_GCM_GET_TAG, cipher.tag_len as c_int, tag.as_mut_ptr().cast()) } == 1;
            cipher.tag.set(tag);
        }
        ok
    };
    if !ok {
        let result = scope.status(failed);
        cipher.release();
        return Ok(result);
    }
    cipher.release();
    out.truncate(len.max(0) as usize);
    uint8_from_vec(rt, out)
}

/// `cipherSetAutoPadding(handle, padding)`.
pub(super) fn set_auto_padding(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let handle = arg(args, 0);
    let cipher = cipher_of(rt, &handle)?;
    let ctx = cipher.ctx.get();
    if ctx.is_null() {
        return Ok(Value::FALSE);
    }
    let _scope = ErrScope::new();
    // SAFETY: `ctx` is live.
    let ok = unsafe { ffi::EVP_CIPHER_CTX_set_padding(ctx, c_int::from(arg(args, 1) == Value::TRUE)) } == 1;
    Ok(Value::from_bool(ok))
}

/// `cipherGetAuthTag(handle)`.
pub(super) fn get_auth_tag(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let handle = arg(args, 0);
    let cipher = cipher_of(rt, &handle)?;
    if !cipher.ctx.get().is_null() || cipher.decipher || cipher.tag_len == NO_TAG {
        return Ok(Value::UNDEFINED);
    }
    let tag = cipher.tag.get();
    uint8_from_vec(rt, tag[..cipher.tag_len as usize].to_vec())
}

/// `cipherSetAuthTag(handle, tag)`.
pub(super) fn set_auth_tag(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let handle = arg(args, 0);
    let cipher = cipher_of(rt, &handle)?;
    with_source(rt, arg(args, 1), |_, tag| {
        if cipher.ctx.get().is_null() || !cipher.aead || !cipher.decipher || cipher.tag_state.get() != TAG_UNKNOWN {
            return Ok(Value::FALSE);
        }
        if tag.len() != cipher.tag_len as usize {
            return Ok(status(INVALID_AUTH_TAG));
        }
        let mut stored = [0u8; MAX_TAG];
        stored[..tag.len()].copy_from_slice(tag);
        cipher.tag.set(stored);
        cipher.tag_state.set(TAG_KNOWN);
        Ok(Value::TRUE)
    })
}

/// `cipherSetAAD(handle, aad, plaintextLength)`: `CipherBase::SetAAD`.
pub(super) fn set_aad(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let handle = arg(args, 0);
    let cipher = cipher_of(rt, &handle)?;
    let plaintext_len = int_arg(arg(args, 2)).unwrap_or(-1);
    with_source(rt, arg(args, 1), |_, aad| {
        let ctx = cipher.ctx.get();
        if ctx.is_null() || !cipher.aead || aad.len() > c_int::MAX as usize {
            return Ok(Value::FALSE);
        }
        let _scope = ErrScope::new();
        let mut outl: c_int = 0;
        // SAFETY: `ctx` is live; a null output makes `EVP_CipherUpdate` take additional data
        // (or, with null input, CCM's message length), which every AEAD mode accepts.
        unsafe {
            if cipher.mode == CCM_MODE {
                if plaintext_len < 0 {
                    return Ok(status(MISSING_PLAINTEXT_LENGTH));
                }
                if plaintext_len as u64 > cipher.max_message as u64 {
                    return Ok(status(INVALID_MESSAGELEN));
                }
                if cipher.decipher && !cipher.pass_tag(ctx) {
                    return Ok(Value::FALSE);
                }
                if ffi::EVP_CipherUpdate(ctx, ptr::null_mut(), &mut outl, ptr::null(), plaintext_len as c_int) != 1 {
                    return Ok(Value::FALSE);
                }
            }
            let ok = ffi::EVP_CipherUpdate(ctx, ptr::null_mut(), &mut outl, aad.as_ptr(), aad.len() as c_int) == 1;
            Ok(Value::from_bool(ok))
        }
    })
}

/// `EVP_CIPHER_do_all_sorted`'s callback: keeps the names a provider can fetch (Node's
/// `array_push_back`; libcrypto also lists ciphers only it uses internally).
extern "C" fn push_name(_: *const ffi::EVP_CIPHER, from: *const c_char, _: *const c_char, names: *mut c_void) {
    if from.is_null() {
        return;
    }
    // SAFETY: `from` is a NUL-terminated name and `names` the `Vec` `cipher_names` passed.
    unsafe {
        let evp = ffi::EVP_get_cipherbyname(from);
        if evp.is_null() {
            return;
        }
        let real = ffi::EVP_CIPHER_get0_name(evp);
        if real.is_null() {
            return;
        }
        let fetched = ffi::EVP_CIPHER_fetch(ptr::null_mut(), real, ptr::null());
        if fetched.is_null() {
            return;
        }
        ffi::EVP_CIPHER_free(fetched);
        (*names.cast::<Vec<String>>()).push(CStr::from_ptr(from).to_string_lossy().into_owned());
    }
}

/// `cipherNames()`.
pub(super) fn names(rt: &mut Rt) -> PyResult<Value> {
    let mut found: Vec<String> = Vec::new();
    {
        let _scope = ErrScope::new();
        // SAFETY: the callback only appends to `found`, which outlives the call.
        unsafe { ffi::EVP_CIPHER_do_all_sorted(push_name, (&raw mut found).cast()) };
    }
    abi::rooted(rt, 1, |rt, roots| {
        let out = list::with_capacity(rt, found.len())?;
        roots.set(0, out.value(rt));
        for name in &found {
            let value = new_str(rt, name)?;
            list::append(rt, out, value)?;
        }
        Ok(out.value(rt))
    })
}

/// `cipherInfo(nameOrNid, keyLength, ivLength)`: Node's `GetCipherInfo`; the lengths are
/// checked when given as numbers.
pub(super) fn info(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let target = arg(args, 0);
    let evp = if let Some(name) = Gc::<Str>::downcast(target) {
        by_name(&rust_text(name))
    } else {
        match int_arg(target).and_then(|nid| c_int::try_from(nid).ok()) {
            Some(nid) => by_nid(nid),
            None => ptr::null(),
        }
    };
    if evp.is_null() {
        return Ok(Value::UNDEFINED);
    }
    let _scope = ErrScope::new();
    // SAFETY: `evp` is a live cipher description.
    let (mode, nid, mut iv_len, mut key_len, block) = unsafe {
        (
            ffi::EVP_CIPHER_get_mode(evp),
            ffi::EVP_CIPHER_get_nid(evp),
            ffi::EVP_CIPHER_get_iv_length(evp),
            ffi::EVP_CIPHER_get_key_length(evp),
            ffi::EVP_CIPHER_get_block_size(evp),
        )
    };
    let mut ctx: Option<super::CipherCtx> = None;
    // An encryption context for `evp`, created on first use.
    let context = |ctx: &mut Option<super::CipherCtx>| -> Option<*mut ffi::EVP_CIPHER_CTX> {
        if ctx.is_none() {
            let fresh = super::CipherCtx::new()?;
            // SAFETY: `fresh` is live and `evp` a live cipher description.
            if unsafe { ffi::EVP_CipherInit_ex(fresh.0, evp, ptr::null_mut(), ptr::null(), ptr::null(), 1) } != 1 {
                return None;
            }
            *ctx = Some(fresh);
        }
        ctx.as_ref().map(|ctx| ctx.0)
    };
    if let Some(check) = int_arg(arg(args, 1)).and_then(|len| c_int::try_from(len).ok()) {
        let Some(live) = context(&mut ctx) else { return Ok(Value::UNDEFINED) };
        // SAFETY: `live` is an initialised context.
        if unsafe { ffi::EVP_CIPHER_CTX_set_key_length(live, check) } != 1 {
            return Ok(Value::UNDEFINED);
        }
        key_len = check;
    }
    if let Some(check) = int_arg(arg(args, 2)).and_then(|len| c_int::try_from(len).ok()) {
        match mode {
            CCM_MODE if !(7..=13).contains(&check) => return Ok(Value::UNDEFINED),
            CCM_MODE => {}
            GCM_MODE | OCB_MODE => {
                let Some(live) = context(&mut ctx) else { return Ok(Value::UNDEFINED) };
                // SAFETY: `live` is an initialised context.
                if unsafe { ffi::EVP_CIPHER_CTX_ctrl(live, ffi::EVP_CTRL_GCM_SET_IVLEN, check, ptr::null_mut()) } != 1 {
                    return Ok(Value::UNDEFINED);
                }
            }
            _ if check != iv_len => return Ok(Value::UNDEFINED),
            _ => {}
        }
        iv_len = check;
    }
    let label = match mode {
        CBC_MODE => Some("cbc"),
        CCM_MODE => Some("ccm"),
        CFB_MODE => Some("cfb"),
        CTR_MODE => Some("ctr"),
        ECB_MODE => Some("ecb"),
        GCM_MODE => Some("gcm"),
        OCB_MODE => Some("ocb"),
        OFB_MODE => Some("ofb"),
        STREAM_MODE => Some("stream"),
        WRAP_MODE => Some("wrap"),
        XTS_MODE => Some("xts"),
        _ => None,
    };
    // SAFETY: `OBJ_nid2sn` returns a static string or null.
    let short_name = unsafe { ffi::OBJ_nid2sn(nid) };
    let short_name = if short_name.is_null() {
        String::new()
    } else {
        // SAFETY: a NUL-terminated static string.
        unsafe { CStr::from_ptr(short_name) }.to_string_lossy().into_owned()
    };
    let mut fields: Vec<(&'static str, Value)> = Vec::with_capacity(6);
    if let Some(label) = label {
        fields.push(("mode", new_str(rt, label)?));
    }
    fields.push(("name", new_str(rt, &short_name)?));
    fields.push(("nid", int_value(i64::from(nid))));
    if mode != STREAM_MODE {
        fields.push(("blockSize", int_value(i64::from(block))));
    }
    if iv_len != 0 {
        fields.push(("ivLength", int_value(i64::from(iv_len))));
    }
    fields.push(("keyLength", int_value(i64::from(key_len))));
    object(rt, &fields)
}

/// `errorInfo(code)`: the message and the `library`, `reason` and `code` properties Node's
/// `ThrowCryptoError` gives a libcrypto error.
pub(super) fn error_info(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let code = int_arg(arg(args, 0)).unwrap_or(0) as core::ffi::c_ulong;
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is a live 256-byte buffer written up to its length; the string lookups
    // return static strings or null.
    let (library, reason) = unsafe {
        ffi::ERR_error_string_n(code, buf.as_mut_ptr().cast(), buf.len());
        let text = |ptr: *const c_char| (!ptr.is_null()).then(|| CStr::from_ptr(ptr).to_string_lossy().into_owned());
        (text(ffi::ERR_lib_error_string(code)), text(ffi::ERR_reason_error_string(code)))
    };
    let end = buf.iter().position(|byte| *byte == 0).unwrap_or(buf.len());
    let message = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut fields: Vec<(&'static str, Value)> = Vec::with_capacity(4);
    fields.push(("message", new_str(rt, &message)?));
    if let Some(library) = library {
        fields.push(("library", new_str(rt, &library)?));
    }
    if let Some(reason) = reason {
        let upper: String = reason.chars().map(|c| if c == ' ' { '_' } else { c.to_ascii_uppercase() }).collect();
        let lib = if code & 0x8000_0000 != 0 { 2 } else { (code >> 23) & 0xff };
        let prefix = match lib {
            20 => "",
            _ => "OSSL_",
        };
        let code_text = format!("ERR_{prefix}{}{upper}", lib_prefix(lib));
        fields.push(("reason", new_str(rt, &reason)?));
        fields.push(("code", new_str(rt, &code_text)?));
    }
    object(rt, &fields)
}

/// Node's `OSSL_ERROR_CODES_MAP`: the code infix for a libcrypto library number.
fn lib_prefix(lib: core::ffi::c_ulong) -> &'static str {
    match lib {
        2 => "SYS_",
        3 => "BN_",
        4 => "RSA_",
        5 => "DH_",
        6 => "EVP_",
        7 => "BUF_",
        8 => "OBJ_",
        9 => "PEM_",
        10 => "DSA_",
        11 => "X509_",
        13 => "ASN1_",
        14 => "CONF_",
        15 => "CRYPTO_",
        16 => "EC_",
        20 => "SSL_",
        32 => "BIO_",
        33 => "PKCS7_",
        34 => "X509V3_",
        35 => "PKCS12_",
        36 => "RAND_",
        37 => "DSO_",
        38 => "ENGINE_",
        39 => "OCSP_",
        40 => "UI_",
        41 => "COMP_",
        42 => "ECDSA_",
        43 => "ECDH_",
        44 => "OSSL_STORE_",
        45 => "FIPS_",
        46 => "CMS_",
        47 => "TS_",
        48 => "HMAC_",
        50 => "CT_",
        51 => "ASYNC_",
        52 => "KDF_",
        53 => "SM2_",
        128 => "USER_",
        _ => "",
    }
}
