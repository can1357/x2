//! Guest result representations and language-neutral native errors.

use core::fmt;
use core::marker::PhantomData;

use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::runtime::try_rooted;
use objects::{Exc, Raised, bytes, int, intern, string, tuple};

use super::{Gc, IntoReturn, JavaScript, PyResult, Python, Rt, Value};
use crate::js_runtime::{self, JS_ERROR_TYPE, JS_RANGE_ERROR_TYPE, JS_TYPE_ERROR_TYPE};

/// A failure a native body reports without knowing the calling language.
#[derive(Debug)]
pub enum Fault {
    /// `RuntimeError` in Python or `Error` in JavaScript.
    Runtime(String),
    /// `LookupError` in Python or `Error` in JavaScript.
    Lookup(String),
    /// `ValueError` in Python or `RangeError` in JavaScript.
    Value(String),
    /// `TypeError` in either language.
    Type(String),
    /// A guest exception is already pending; propagate it unchanged.
    Raised(Raised),
}

impl Fault {
    /// Reports a failed operation.
    pub fn runtime(message: impl Into<String>) -> Self {
        Self::Runtime(message.into())
    }

    /// Reports a failed lookup.
    pub fn lookup(message: impl Into<String>) -> Self {
        Self::Lookup(message.into())
    }

    /// Reports a value outside the operation's domain.
    pub fn value(message: impl Into<String>) -> Self {
        Self::Value(message.into())
    }

    /// Reports a value of the wrong type.
    pub fn type_error(message: impl Into<String>) -> Self {
        Self::Type(message.into())
    }
}

impl From<Raised> for Fault {
    #[inline]
    fn from(raised: Raised) -> Self {
        Self::Raised(raised)
    }
}

/// A guest language: [`Python`] or [`JavaScript`], the `L` of the conversion traits.
pub trait Language: sealed::Sealed {
    /// True for [`JavaScript`], false for [`Python`].
    const JS: bool;

    /// Raises the language's own `TypeError` class.
    #[doc(hidden)]
    fn type_error(rt: &mut Rt, message: fmt::Arguments<'_>) -> Raised;

    /// Raises a new native fault or preserves the exception already pending.
    #[doc(hidden)]
    fn raise(rt: &mut Rt, fault: Fault) -> Raised;

    /// Encodes a native integer as a guest integer or number.
    #[doc(hidden)]
    fn integer(rt: &mut Rt, value: i128) -> PyResult<Value>;

    /// Allocates a fresh record.
    #[doc(hidden)]
    fn object(rt: &mut Rt) -> PyResult<Value> {
        // An exact dict is the storage for a plain object in JavaScript.
        dict::new(rt)
    }

    /// Stores a record field using the language's key spelling.
    #[doc(hidden)]
    fn set_field(rt: &mut Rt, record: Gc<Dict>, key: &'static str, value: Value) -> PyResult<()>;

    /// Allocates a sequence from rooted values.
    #[doc(hidden)]
    fn array(rt: &mut Rt, items: &[Value]) -> PyResult<Value> {
        // An exact list is the storage for an Array in JavaScript.
        list::from_slice(rt, items)
    }

    /// Encodes a row of rooted values as a Python tuple or JavaScript array.
    #[doc(hidden)]
    fn tuple(rt: &mut Rt, items: &[Value]) -> PyResult<Value> {
        Self::array(rt, items)
    }

    /// Copies a byte slice into a guest byte collection.
    #[doc(hidden)]
    fn bytes(rt: &mut Rt, data: &[u8]) -> PyResult<Value>;

    /// Converts owned bytes, taking over their storage where the language allows it.
    #[doc(hidden)]
    fn owned_bytes(rt: &mut Rt, data: Box<[u8]>) -> PyResult<Value> {
        Self::bytes(rt, &data)
    }
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::Python {}
    impl Sealed for super::JavaScript {}
}

impl Language for Python {
    const JS: bool = false;

    fn type_error(rt: &mut Rt, message: fmt::Arguments<'_>) -> Raised {
        rt.raise(Exc::TypeError, message)
    }

    fn raise(rt: &mut Rt, fault: Fault) -> Raised {
        let (class, message) = match fault {
            Fault::Runtime(message) => (Exc::RuntimeError, message),
            Fault::Lookup(message) => (Exc::LookupError, message),
            Fault::Value(message) => (Exc::ValueError, message),
            Fault::Type(message) => (Exc::TypeError, message),
            Fault::Raised(raised) => return raised,
        };
        rt.raise(class, message)
    }

    fn integer(rt: &mut Rt, value: i128) -> PyResult<Value> {
        int::from_i128(rt, value)
    }

    fn set_field(rt: &mut Rt, record: Gc<Dict>, key: &'static str, value: Value) -> PyResult<()> {
        let key = intern::intern_static(rt, key)?;
        dict::setitem(rt, record, key, value)
    }

    fn tuple(rt: &mut Rt, items: &[Value]) -> PyResult<Value> {
        tuple::from_slice(rt, items)
    }

    fn bytes(rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
        bytes::from_bytes(rt, data)
    }
}

impl Language for JavaScript {
    const JS: bool = true;

    fn type_error(rt: &mut Rt, message: fmt::Arguments<'_>) -> Raised {
        js_runtime::type_error(rt, message)
    }

    fn raise(rt: &mut Rt, fault: Fault) -> Raised {
        let (key, fallback, message) = match fault {
            Fault::Runtime(message) => (&JS_ERROR_TYPE, Exc::RuntimeError, message),
            Fault::Lookup(message) => (&JS_ERROR_TYPE, Exc::LookupError, message),
            Fault::Value(message) => (&JS_RANGE_ERROR_TYPE, Exc::ValueError, message),
            Fault::Type(message) => (&JS_TYPE_ERROR_TYPE, Exc::TypeError, message),
            Fault::Raised(raised) => return raised,
        };
        match js_runtime::type_rt(rt, key) {
            Some(class) => rt.raise_class(class, message),
            None => rt.raise(fallback, message),
        }
    }

    fn integer(_: &mut Rt, value: i128) -> PyResult<Value> {
        Ok(match i64::try_from(value) {
            Ok(value) => js_runtime::int_value(value),
            Err(_) => Value::from_f64(value as f64),
        })
    }

    fn set_field(rt: &mut Rt, record: Gc<Dict>, key: &'static str, value: Value) -> PyResult<()> {
        let key = camel_key(rt, key)?;
        dict::set_js_property(rt, record, key, value)
    }

    fn bytes(rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
        js_runtime::buffers::uint8_from_vec(rt, data.to_vec())
    }

    fn owned_bytes(rt: &mut Rt, data: Box<[u8]>) -> PyResult<Value> {
        js_runtime::buffers::uint8_from_vec(rt, data.into_vec())
    }
}

/// Converts a snake_case identifier to JavaScript camelCase (`listener_count` →
/// `listenerCount`), keeping leading underscores and `__dunder__` names intact.
#[must_use]
pub fn camel_str(key: &str) -> String {
    if key.starts_with("__") && key.ends_with("__") {
        return key.to_owned();
    }
    let body = key.trim_start_matches('_');
    if !body.contains('_') {
        return key.to_owned();
    }
    let mut out = String::with_capacity(key.len());
    out.push_str(&key[..key.len() - body.len()]);
    for (index, word) in body.split('_').filter(|word| !word.is_empty()).enumerate() {
        let mut chars = word.chars();
        match chars.next() {
            Some(first) if index > 0 => out.extend(first.to_uppercase().chain(chars)),
            _ => out.push_str(word),
        }
    }
    out
}

/// Spells a JavaScript field as the native macro spells an export. Short ASCII keys
/// need only a stack buffer, and keys already in final form use the static intern cache.
fn camel_key(rt: &mut Rt, key: &'static str) -> PyResult<Value> {
    let body = key.trim_start_matches('_');
    if !body.contains('_') || (key.starts_with("__") && key.ends_with("__")) {
        return intern::intern_static(rt, key);
    }
    let prefix = &key[..key.len() - body.len()];
    let words = body.split('_').filter(|word| !word.is_empty());
    let chars = prefix.chars().chain(words.enumerate().flat_map(|(index, word)| {
        let mut rest = word.chars();
        let upper = (index != 0).then(|| rest.next().expect("nonempty word").to_uppercase());
        upper.into_iter().flatten().chain(rest)
    }));
    let mut ascii = [0; 64];
    if key.len() <= ascii.len() && key.is_ascii() {
        let mut len = 0;
        for ch in chars {
            ascii[len] = ch as u8;
            len += 1;
        }
        // SAFETY: ASCII letters uppercase to ASCII letters; the rest are unchanged.
        unsafe { intern::intern_ascii(rt, &ascii[..len]) }
    } else {
        let mut text = String::with_capacity(key.len());
        text.extend(chars);
        intern::intern_str(rt, &text)
    }
}

/// A record: `dict` in Python or a plain object in JavaScript. Keep it in a native local.
pub struct Object<L: Language>(Value, PhantomData<L>);

impl<L: Language> Object<L> {
    /// Allocates an empty record.
    pub fn new(rt: &mut Rt) -> PyResult<Self> {
        Ok(Self(L::object(rt)?, PhantomData))
    }

    /// Converts and sets a field. Pass snake_case; JavaScript gets camelCase.
    pub fn set<T: IntoReturn<L>>(&self, rt: &mut Rt, key: &'static str, value: T) -> PyResult<()> {
        let record = Gc::<Dict>::exact(self.0).expect("record storage is an exact dict");
        let value = value.into_return(rt)?;
        L::set_field(rt, record, key, value)
    }

    /// The guest record itself.
    pub fn value(&self) -> Value {
        self.0
    }
}

impl<L: Language> IntoReturn<L> for Object<L> {
    fn into_return(self, _: &mut Rt) -> PyResult<Value> {
        Ok(self.0)
    }
}

/// A sequence: `list` in Python or `Array` in JavaScript. Keep it in a native local.
pub struct Array<L: Language>(Value, PhantomData<L>);

impl<L: Language> Array<L> {
    /// Allocates an empty sequence.
    pub fn new(rt: &mut Rt) -> PyResult<Self> {
        Ok(Self(L::array(rt, &[])?, PhantomData))
    }

    /// Converts and appends an element.
    pub fn push<T: IntoReturn<L>>(&self, rt: &mut Rt, value: T) -> PyResult<()> {
        let items = Gc::<List>::exact(self.0).expect("sequence storage is an exact list");
        let value = value.into_return(rt)?;
        list::append(rt, items, value)
    }

    /// The guest sequence itself.
    pub fn value(&self) -> Value {
        self.0
    }
}

impl<L: Language> IntoReturn<L> for Array<L> {
    fn into_return(self, _: &mut Rt) -> PyResult<Value> {
        Ok(self.0)
    }
}

/// `bytes` in Python or `Uint8Array` in JavaScript. Keep it in a native local.
pub struct Bytes<L: Language>(Value, PhantomData<L>);

impl<L: Language> Bytes<L> {
    /// Copies `data` into a guest byte collection.
    pub fn new(rt: &mut Rt, data: &[u8]) -> PyResult<Self> {
        Ok(Self(L::bytes(rt, data)?, PhantomData))
    }

    /// The guest byte collection itself.
    pub fn value(&self) -> Value {
        self.0
    }
}

impl<L: Language> IntoReturn<L> for Bytes<L> {
    fn into_return(self, _: &mut Rt) -> PyResult<Value> {
        Ok(self.0)
    }
}

impl<L: Language, T: IntoReturn<L>> IntoReturn<L> for Result<T, Fault> {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        self.map_err(|fault| L::raise(rt, fault))?.into_return(rt)
    }
}

macro_rules! integer_return {
    ($($ty:ty),+) => {$(
        impl<L: Language> IntoReturn<L> for $ty {
            fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
                L::integer(rt, self as i128)
            }
        }
    )+};
}

integer_return!(u8, u16, i64, u64, usize);

impl<L> IntoReturn<L> for &str {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        string::from_str(rt, self)
    }
}

impl<L> IntoReturn<L> for String {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        string::from_str(rt, &self)
    }
}

impl<L: Language> IntoReturn<L> for Box<[u8]> {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        L::owned_bytes(rt, self)
    }
}

impl<L, T: IntoReturn<L>> IntoReturn<L> for Option<T> {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        match self {
            Some(value) => value.into_return(rt),
            None => Ok(Value::NONE),
        }
    }
}

impl<L: Language, T: IntoReturn<L>> IntoReturn<L> for Vec<T> {
    /// Roots the converted values until the list or array owns them. Any guest values
    /// already inside `T` in the Rust vector must have roots of their own.
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        try_rooted(rt, self.len(), |rt, slots| {
            for (index, item) in self.into_iter().enumerate() {
                slots.set(index, item.into_return(rt)?);
            }
            L::array(rt, slots)
        })
    }
}

macro_rules! tuple_return {
    ($count:literal; $($index:tt: $ty:ident),+) => {
        impl<L: Language, $($ty: IntoReturn<L>),+> IntoReturn<L> for ($($ty,)+) {
            fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
                abi::rooted(rt, $count, |rt, slots| {
                    $(slots.set($index, self.$index.into_return(rt)?);)+
                    L::tuple(rt, slots)
                })
            }
        }
    };
}

tuple_return!(2; 0: A, 1: B);
tuple_return!(3; 0: A, 1: B, 2: C);
tuple_return!(4; 0: A, 1: B, 2: C, 3: D);
