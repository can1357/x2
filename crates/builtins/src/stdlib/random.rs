//! CPython 3.14's `_random` core: MT19937 with independent, inline instance state.
//!
//! Integer seeds use their unsigned magnitude; every other non-None seed uses its
//! hash cast to `size_t`. The text/bytes SHA-512 transformation belongs exclusively
//! to the unchanged Python `random.Random.seed`, not this native base class.
//!
//! The recurrence and initialization are the MT19937 algorithms of Makoto Matsumoto
//! and Takuji Nishimura, as adapted by CPython's `Modules/_randommodule.c`.
//!
//! Native type identities are per interpreter and survive module reimport. Unlike
//! CPython's multi-phase modules, a new module instance shares the registered type.

/*
Copyright (C) 1997 - 2002, Makoto Matsumoto and Takuji Nishimura,
All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:
1. Redistributions of source code must retain the above copyright notice,
   this list of conditions and the following disclaimer.
2. Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.
3. The names of its contributors may not be used to endorse or promote products
   derived from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER OR CONTRIBUTORS BE
LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR
CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE
GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION)
HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT
LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT
OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
*/

use core::cell::RefCell;

use abi::Value;
use num_bigint::{BigInt, Sign};
use objects::{
    ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, Type, TypeFlags, hashing, int,
    native, number, string, tuple, typeops,
};
use vm::{TypeKey, VmThread};

/// Registry identity of the mutable, subclassable `_random.Random` heap type.
pub static RANDOM_TYPE: TypeKey = TypeKey::new("_random.Random");

const N: usize = 624;
const M: usize = 397;
const MATRIX_A: u32 = 0x9908_b0df;
const UPPER_MASK: u32 = 0x8000_0000;
const LOWER_MASK: u32 = 0x7fff_ffff;

struct Random {
    state: RefCell<Mt19937>,
}

// SAFETY: the inline state contains integers only, with no Python references or
// external resources. No RefCell borrow is held across allocation or Python code.
unsafe impl native::NativeObject for Random {}

struct Mt19937 {
    words: [u32; N],
    index: usize,
}

impl Mt19937 {
    fn next(&mut self) -> u32 {
        if self.index >= N {
            for k in 0..N - M {
                let y = (self.words[k] & UPPER_MASK) | (self.words[k + 1] & LOWER_MASK);
                self.words[k] =
                    self.words[k + M] ^ (y >> 1) ^ if y & 1 != 0 { MATRIX_A } else { 0 };
            }
            for k in N - M..N - 1 {
                let y = (self.words[k] & UPPER_MASK) | (self.words[k + 1] & LOWER_MASK);
                self.words[k] =
                    self.words[k - (N - M)] ^ (y >> 1) ^ if y & 1 != 0 { MATRIX_A } else { 0 };
            }
            let y = (self.words[N - 1] & UPPER_MASK) | (self.words[0] & LOWER_MASK);
            self.words[N - 1] =
                self.words[M - 1] ^ (y >> 1) ^ if y & 1 != 0 { MATRIX_A } else { 0 };
            self.index = 0;
        }
        let mut y = self.words[self.index];
        self.index += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9d2c_5680;
        y ^= (y << 15) & 0xefc6_0000;
        y ^= y >> 18;
        y
    }

    // Recreate the digit iterator when it wraps, avoiding a copied seed buffer even
    // for arbitrarily large Python ints. Every caller supplies at least one word.
    fn seed<I: Iterator<Item = u32>>(&mut self, length: usize, make_words: impl Fn() -> I) {
        self.words[0] = 19_650_218;
        for i in 1..N {
            self.words[i] = 1_812_433_253_u32
                .wrapping_mul(self.words[i - 1] ^ (self.words[i - 1] >> 30))
                .wrapping_add(i as u32);
        }
        self.index = N;
        let mut i = 1;
        let mut j = 0;
        let mut keys = make_words();
        for _ in 0..N.max(length) {
            self.words[i] = (self.words[i]
                ^ (self.words[i - 1] ^ (self.words[i - 1] >> 30)).wrapping_mul(1_664_525))
            .wrapping_add(keys.next().expect("seed digit count"))
            .wrapping_add(j as u32);
            i += 1;
            j += 1;
            if i >= N {
                self.words[0] = self.words[N - 1];
                i = 1;
            }
            if j >= length {
                j = 0;
                keys = make_words();
            }
        }
        for _ in 0..N - 1 {
            self.words[i] = (self.words[i]
                ^ (self.words[i - 1] ^ (self.words[i - 1] >> 30)).wrapping_mul(1_566_083_941))
            .wrapping_sub(i as u32);
            i += 1;
            if i >= N {
                self.words[0] = self.words[N - 1];
                i = 1;
            }
        }
        self.words[0] = UPPER_MASK;
    }

    fn seed_slice(&mut self, words: &[u32]) {
        self.seed(words.len(), || words.iter().copied());
    }

    fn seed_u64(&mut self, seed: u64) {
        let words = [seed as u32, (seed >> 32) as u32];
        self.seed_slice(&words[..if words[1] == 0 { 1 } else { 2 }]);
    }
}

/// Creates `_random` and registers its independent-state `Random` type.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let ty = if let Some(ty) = vm.registered_type(&RANDOM_TYPE) {
        ty
    } else {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name: "Random",
                module: "_random",
                doc: Some(
                    "Random() -> create a random number generator with its own internal state.",
                ),
                layout: native::layout(0),
                flags: TypeFlags::BASE_TYPE.union(TypeFlags::HEAP_TYPE),
                methods: METHODS,
            },
            &[],
        )?;
        // PyType_FromModuleAndSpec creates a mutable heap type, not a static builtin.
        ty.flags.set(ty.flags().without(TypeFlags::IMMUTABLE));
        vm.register_type(&RANDOM_TYPE, ty);
        ty
    };
    let module = crate::module::new(vm, "_random")?;
    crate::module::add(vm, module, "Random", ty.value(&vm.rt))?;
    let doc = string::from_str(
        &mut vm.rt,
        "Module implements the Mersenne Twister random number generator.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    Ok(module)
}

fn new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(class).expect("__new__ checked the class");
    // PyType_GenericNew accepts arbitrary arguments and leaves the state zeroed;
    // only __init__ seeds it. A direct Random.__new__(Random) therefore yields zeros.
    native::alloc(
        rt,
        ty,
        Random {
            state: RefCell::new(Mt19937 {
                words: [0; N],
                index: 0,
            }),
        },
    )
}

fn initialize(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if keywords != 0 {
        let ty = rt.type_of(this);
        // SAFETY: native builtins always execute in a VmThread runtime.
        let base = unsafe { VmThread::from_rt(rt) }
            .registered_type(&RANDOM_TYPE)
            .expect("_random initialized");
        if ty == base || ty.slot(Slot::New) == base.slot(Slot::New) {
            return Err(rt.raise(Exc::TypeError, "Random() takes no keyword arguments"));
        }
    }
    if positional > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("Random expected at most 1 argument, got {positional}"),
        ));
    }
    seed_value(
        rt,
        this,
        args.first()
            .copied()
            .filter(|_| positional != 0)
            .unwrap_or(Value::NONE),
    )?;
    Ok(Value::NONE)
}

fn seed(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    seed_value(rt, this, args.first().copied().unwrap_or(Value::NONE))?;
    Ok(Value::NONE)
}

fn seed_value(rt: &mut Rt, this: Value, seed: Value) -> PyResult<()> {
    if seed.is_none() {
        let mut words = [0_u32; N];
        if entropy(&mut words) {
            native::get::<Random>(&this)
                .expect("Random payload")
                .state
                .borrow_mut()
                .seed_slice(&words);
        } else {
            let realtime = clock_ns(rt, libc::CLOCK_REALTIME)?;
            // SAFETY: getpid has no preconditions and cannot fail.
            let pid = unsafe { libc::getpid() } as u32;
            let monotonic = monotonic_ns(rt)?;
            let words = [
                realtime as u32,
                (realtime >> 32) as u32,
                pid,
                monotonic as u32,
                (monotonic >> 32) as u32,
            ];
            native::get::<Random>(&this)
                .expect("Random payload")
                .state
                .borrow_mut()
                .seed_slice(&words);
        }
    } else if seed.is_int_or_bool() {
        native::get::<Random>(&this)
            .expect("Random payload")
            .state
            .borrow_mut()
            .seed_u64(seed.as_int().unsigned_abs());
    } else if rt.has_type_flags(seed, TypeFlags::INT_SUBCLASS) {
        // Read the stored magnitude directly: int subclasses' __abs__, __int__,
        // __index__ and __hash__ overrides must never participate in seeding.
        let integer = Gc::<int::BigInt>::downcast(seed).expect("integer storage");
        let number = integer.number();
        let length = number.iter_u32_digits().len().max(1);
        native::get::<Random>(&this)
            .expect("Random payload")
            .state
            .borrow_mut()
            .seed(length, || {
                number
                    .iter_u32_digits()
                    .chain(core::iter::once(0))
                    .take(length)
            });
    } else {
        // Hashing may reenter this generator. Do not borrow its mutable state until
        // the callback has finished, and preserve callback mutations on failure.
        let hash = hashing::hash(rt, seed)? as u64;
        native::get::<Random>(&this)
            .expect("Random payload")
            .state
            .borrow_mut()
            .seed_u64(hash);
    }
    Ok(())
}

fn entropy(words: &mut [u32; N]) -> bool {
    let bytes = words.as_mut_ptr().cast::<u8>();
    let length = size_of_val(words);
    let mut offset = 0;
    while offset < length {
        let count = (length - offset).min(256);
        // SAFETY: words supplies length writable bytes, count stays in bounds, and
        // getentropy initializes the entire region on success (maximum 256 bytes).
        if unsafe { libc::getentropy(bytes.add(offset).cast(), count) } == 0 {
            offset += count;
        } else if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return false;
        }
    }
    true
}

fn random(_: &mut Rt, this: Value) -> PyResult<Value> {
    let random = native::get::<Random>(&this).expect("Random payload");
    let mut state = random.state.borrow_mut();
    let a = state.next() >> 5;
    let b = state.next() >> 6;
    Ok(Value::from_f64(
        (f64::from(a) * 67_108_864.0 + f64::from(b)) * (1.0 / 9_007_199_254_740_992.0),
    ))
}

fn getstate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let result = tuple::new_uninitialized(rt, N + 1)?;
    let random = native::get::<Random>(&this).expect("Random payload");
    let state = random.state.borrow();
    for (i, &word) in state.words.iter().enumerate() {
        // SAFETY: result is construction-private, i is in bounds, and every word
        // fits an immediate int; no allocation or callback occurs while borrowed.
        unsafe {
            tuple::set_initial_item(
                rt,
                result,
                i,
                Value::int(i64::from(word)).expect("32-bit state word"),
            );
        }
    }
    // SAFETY: the final construction-private tuple element is in bounds.
    unsafe {
        tuple::set_initial_item(
            rt,
            result,
            N,
            Value::int(state.index as i64).expect("state index"),
        );
    }
    Ok(result.value(rt))
}

fn clock_ns(rt: &mut Rt, clock: libc::clockid_t) -> PyResult<u64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: time is writable and clock is one of libc's supported clock IDs.
    if unsafe { libc::clock_gettime(clock, &raw mut time) } != 0 {
        let error = std::io::Error::last_os_error();
        let errno = error.raw_os_error().unwrap_or(libc::EIO);
        // SAFETY: strerror accepts any errno and returns a terminated message.
        let text = unsafe { std::ffi::CStr::from_ptr(libc::strerror(errno)) };
        let text = string::from_str(rt, &text.to_string_lossy())?;
        let errno = int::from_i64(rt, i64::from(errno))?;
        let args = tuple::from_slice(rt, &[errno, text])?;
        return Err(rt.raise(Exc::OSError, ErrArg::Args(args)));
    }
    let nanoseconds = i128::from(time.tv_sec) * 1_000_000_000 + i128::from(time.tv_nsec);
    let nanoseconds = i64::try_from(nanoseconds).map_err(|_| {
        rt.raise(
            Exc::OverflowError,
            "timestamp too large to convert to C PyTime_t",
        )
    })?;
    Ok(nanoseconds as u64)
}

/// The monotonic clock CPython mixes into the fallback seed: `mach_absolute_time` on
/// macOS, which `CLOCK_UPTIME_RAW` reads in nanoseconds, and `CLOCK_MONOTONIC` elsewhere.
fn monotonic_ns(rt: &mut Rt) -> PyResult<u64> {
    #[cfg(target_os = "macos")]
    const CLOCK: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
    #[cfg(not(target_os = "macos"))]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
    clock_ns(rt, CLOCK)
}

fn unsigned_word(rt: &mut Rt, value: Value) -> PyResult<u32> {
    if !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "an integer is required"));
    }
    if int::is_negative(value) {
        return Err(rt.raise(
            Exc::OverflowError,
            "can't convert negative value to unsigned int",
        ));
    }
    unsigned_u64(value)
        .map(|value| value as u32)
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C unsigned long",
            )
        })
}

// The caller has already verified an integer with nonnegative stored value.
fn unsigned_u64(value: Value) -> Option<u64> {
    if value.is_int_or_bool() {
        return Some(value.as_int() as u64);
    }
    let number = Gc::<int::BigInt>::downcast(value)?;
    let mut digits = number.number().iter_u64_digits();
    let value = digits.next().unwrap_or(0);
    digits.next().is_none().then_some(value)
}

fn setstate(rt: &mut Rt, this: Value, state: Value) -> PyResult<Value> {
    let Some(state) = Gc::<tuple::Tuple>::downcast(state) else {
        return Err(rt.raise(Exc::TypeError, "state vector must be a tuple"));
    };
    if tuple::len(state) != N + 1 {
        return Err(rt.raise(Exc::ValueError, "state vector is the wrong size"));
    }
    let mut words = [0_u32; N];
    for (i, word) in words.iter_mut().enumerate() {
        *word = unsigned_word(rt, tuple::item(state, i))?;
    }
    // Unlike state words (PyLong_AsUnsignedLong), the final PyLong_AsLong index
    // accepts __index__. It may reenter and mutate this generator or raise.
    let index = number::index(rt, tuple::item(state, N))?;
    let index = int::to_i64(index).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })?;
    if !(0..=N as i64).contains(&index) {
        return Err(rt.raise(Exc::ValueError, "invalid state"));
    }
    let random = native::get::<Random>(&this).expect("Random payload");
    let mut target = random.state.borrow_mut();
    target.words = words;
    target.index = index as usize;
    Ok(Value::NONE)
}

fn getrandbits(rt: &mut Rt, this: Value, bits: Value) -> PyResult<Value> {
    let bits = number::index(rt, bits)?;
    if int::is_negative(bits) {
        return Err(rt.raise(Exc::ValueError, "Cannot convert negative int"));
    }
    let bits = unsigned_u64(bits)
        .ok_or_else(|| rt.raise(Exc::OverflowError, "Python int too large for C uint64_t"))?;
    if bits == 0 {
        return Ok(Value::int(0).expect("zero"));
    }
    if bits <= 32 {
        let word = native::get::<Random>(&this)
            .expect("Random payload")
            .state
            .borrow_mut()
            .next();
        return Ok(Value::int(i64::from(word >> (32 - bits))).expect("32-bit random result"));
    }
    let length = (bits - 1) / 32 + 1;
    if length > isize::MAX as u64 / 4 {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    let mut words = Vec::new();
    words
        .try_reserve_exact(length as usize)
        .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    {
        let random = native::get::<Random>(&this).expect("Random payload");
        let mut state = random.state.borrow_mut();
        for i in 0..length {
            let word = state.next();
            let remaining = bits - i * 32;
            words.push(if remaining < 32 {
                word >> (32 - remaining)
            } else {
                word
            });
        }
    }
    int::from_big(rt, BigInt::new(Sign::Plus, words))
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__init__", NativeFn::Keywords(initialize))
        .with_doc("__init__($self, /, *args, **kwargs)\n--\n\nInitialize self.  See help(type(self)) for accurate signature."),
    MethodDef::method("random", NativeFn::NoArgs(random))
        .with_doc("random($self, /)\n--\n\nrandom() -> x in the interval [0, 1)."),
    MethodDef::method("seed", NativeFn::Positional { min: 0, max: 1, f: seed })
        .with_doc("seed($self, n=None, /)\n--\n\nseed([n]) -> None.\n\nDefaults to use urandom and falls back to a combination\nof the current time and the process identifier."),
    MethodDef::method("getstate", NativeFn::NoArgs(getstate))
        .with_doc("getstate($self, /)\n--\n\ngetstate() -> tuple containing the current state."),
    MethodDef::method("setstate", NativeFn::OneArg(setstate))
        .with_doc("setstate($self, state, /)\n--\n\nsetstate(state) -> None.  Restores generator state."),
    MethodDef::method("getrandbits", NativeFn::OneArg(getrandbits))
        .with_doc("getrandbits($self, k, /)\n--\n\ngetrandbits(k) -> x.  Generates an int with k random bits."),
];
