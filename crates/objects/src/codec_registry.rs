//! The boundary between this crate's fixed text codecs (`string::encode`, `bytes::decode`) and
//! the Python-level codec machinery in `builtins` (`codecs.register`, `codecs.register_error`).
//!
//! **Encodings.** The fixed codecs handle their own names. An unknown name goes to the encode
//! or decode hook ([`Rt::encode_via_registry`], [`Rt::decode_via_registry`]), which searches
//! the Python registry and raises `LookupError` itself (including "'rot13' is not a text
//! encoding; …"). As in CPython, the registry cannot replace a fixed codec.
//!
//! **Error handlers.** A codec asks [`Rt::error_route`] only when an error occurs, so success
//! paths pay nothing. A built-in handler name (`strict`, `replace`, …) stays native unless
//! Python re-registered that name ([`Rt::override_error_handler`]) *and* CPython itself
//! consults the registry for that codec and handler ([`handled_natively`]); then, like every
//! other name, it goes to the error hook ([`Rt::call_error_handler`]).
//!
//! Standalone runtimes (no hooks) keep `LookupError: unknown encoding: …` and
//! `LookupError: unknown error handler name '…'`.

use abi::Value;

use crate::error::{Exc, PyResult};
use crate::layout::Gc;
use crate::runtime::Rt;
use crate::string::Str;

/// These codecs produce the same bytes and code points for ASCII input, regardless of registry.
///
/// ASCII input raises no codec error, so the built-in error handlers, which the fixed codecs
/// look up only when one occurs (and [`Rt::check_codec_arguments`] accepts unseen), are as
/// good as `strict`.
pub(crate) fn ascii_codec_call(args: &[Value], names: Value) -> bool {
    let units = |value| {
        let text = Gc::<Str>::exact(value)?;
        // Return the owner, so the string's borrowed contents never outlive it.
        Some(text)
    };
    if !names.is_none() || args.len() > 2 {
        return false;
    }
    if let Some(&name) = args.first() {
        let Some(name) = units(name) else {
            return false;
        };
        if !matches!(
            crate::string::narrow_units(&name),
            Some(b"utf-8" | b"ascii" | b"latin-1")
        ) {
            return false;
        }
    }
    args.get(1).is_none_or(|&errors| {
        units(errors).is_some_and(|s| {
            matches!(
                crate::string::narrow_units(&s),
                Some(b"strict" | b"surrogateescape" | b"ignore" | b"replace" | b"surrogatepass")
            )
        })
    })
}

/// A codec name as the fixed codecs match it, into `buffer` without allocating: ASCII
/// alphanumerics and dots lowercased, every other run one `_` between words. `None` when it
/// outgrows `buffer`, which no fixed codec name does.
pub(crate) fn normalize_name<'a>(name: &str, buffer: &'a mut [u8; 32]) -> Option<&'a str> {
    let mut length = 0;
    let mut separator = false;
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'.' {
            if separator && length != 0 {
                *buffer.get_mut(length)? = b'_';
                length += 1;
            }
            *buffer.get_mut(length)? = byte.to_ascii_lowercase();
            length += 1;
            separator = false;
        } else {
            separator = true;
        }
    }
    // SAFETY: only ASCII alphanumerics, dots and underscores were written to the prefix.
    Some(unsafe { core::str::from_utf8_unchecked(&buffer[..length]) })
}

/// Encodes with a registered Python codec: `(text, encoding, errors)` → an exact `bytes`.
///
/// `text` is a `str`, `encoding` the `str` the caller received, `errors` a `str` or
/// `Value::MISSING` (meaning `'strict'`). The hook converts a `bytearray` result and raises
/// `TypeError` for other result types.
pub type TextEncodeHook = fn(&mut Rt, Value, Value, Value) -> PyResult<Value>;

/// Decodes with a registered Python codec: `(data, encoding, errors)` → a `str`. `data` is a
/// bytes-like object (the caller passes an exact `bytes` copy when it only has a slice).
pub type TextDecodeHook = fn(&mut Rt, Value, Value, Value) -> PyResult<Value>;

/// Calls the registered error handler `name` with a `UnicodeEncodeError` /
/// `UnicodeDecodeError` instance, returning `(replacement, resume position)`.
///
/// The hook validates CPython's result shape (encoders accept `str` or `bytes`, decoders
/// `str`; otherwise `TypeError: encoding error handler must return (str/bytes, int) tuple`
/// or `decoding …(str, int) tuple`), normalises a negative position against the length of
/// the exception's `object`, raises `IndexError: position N from error handler out of
/// bounds`, and raises `LookupError: unknown error handler name '…'` for unregistered names.
pub type CodecErrorHook = fn(&mut Rt, &str, Value) -> PyResult<(Value, usize)>;

/// `codecs.lookup(encoding)`: the `CodecInfo` registered for `encoding` (a `str`), or
/// `LookupError: unknown encoding: …` when no search function knows it.
///
/// Other exceptions (raised by a search function) propagate as they are.
pub type CodecLookupHook = fn(&mut Rt, Value) -> PyResult<Value>;

/// The three hooks `builtins` installs together.
#[derive(Clone, Copy, Debug)]
pub struct CodecHooks {
    /// Unknown encodings, encoding direction.
    pub encode: TextEncodeHook,
    /// Unknown encodings, decoding direction.
    pub decode: TextDecodeHook,
    /// Registered (or overridden built-in) error handlers.
    pub error: CodecErrorHook,
}

/// Codec state kept in `Rt`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CodecState {
    hooks: Option<CodecHooks>,
    lookup: Option<CodecLookupHook>,
    /// One bit per [`ErrorHandler`] whose name Python re-registered.
    overridden: u8,
    /// Development mode (`-X dev`): [`Rt::check_codec_arguments`] looks the names up.
    dev_mode: bool,
}

impl CodecState {
    /// The state as words for a heap image (ADR 0213): the three codec hooks and the lookup
    /// hook as executable addresses (0 for none), then the overridden-handler bits and the
    /// development-mode flag.
    pub(crate) fn image_words(&self) -> [u64; 6] {
        let hooks = self.hooks;
        [
            crate::image::static_word(hooks.map(|hooks| hooks.encode)),
            crate::image::static_word(hooks.map(|hooks| hooks.decode)),
            crate::image::static_word(hooks.map(|hooks| hooks.error)),
            crate::image::static_word(self.lookup),
            u64::from(self.overridden),
            u64::from(self.dev_mode),
        ]
    }

    /// The state [`Self::image_words`] described, with executable addresses moved by `slide`.
    ///
    /// # Safety
    /// The addresses are this executable's codec functions of the matching types, captured
    /// by [`Self::image_words`] in a process running the same build.
    pub(crate) unsafe fn from_image_words(words: [u64; 6], slide: usize) -> Self {
        // SAFETY: the caller's contract; each word is 0 or a function of its type.
        unsafe {
            let encode = crate::image::word_static::<TextEncodeHook>(words[0], slide);
            let decode = crate::image::word_static::<TextDecodeHook>(words[1], slide);
            let error = crate::image::word_static::<CodecErrorHook>(words[2], slide);
            Self {
                hooks: match (encode, decode, error) {
                    (Some(encode), Some(decode), Some(error)) => Some(CodecHooks {
                        encode,
                        decode,
                        error,
                    }),
                    _ => None,
                },
                lookup: crate::image::word_static::<CodecLookupHook>(words[3], slide),
                overridden: words[4] as u8,
                dev_mode: words[5] != 0,
            }
        }
    }
}

/// The built-in error handlers, which the fixed codecs implement natively.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum ErrorHandler {
    /// `strict`
    Strict,
    /// `ignore`
    Ignore,
    /// `replace`
    Replace,
    /// `backslashreplace`
    BackslashReplace,
    /// `xmlcharrefreplace`
    XmlCharRefReplace,
    /// `namereplace`
    NameReplace,
    /// `surrogateescape`
    SurrogateEscape,
    /// `surrogatepass`
    SurrogatePass,
}

impl ErrorHandler {
    /// Every built-in handler.
    pub const ALL: [Self; 8] = [
        Self::Strict,
        Self::Ignore,
        Self::Replace,
        Self::BackslashReplace,
        Self::XmlCharRefReplace,
        Self::NameReplace,
        Self::SurrogateEscape,
        Self::SurrogatePass,
    ];

    /// The registered name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Ignore => "ignore",
            Self::Replace => "replace",
            Self::BackslashReplace => "backslashreplace",
            Self::XmlCharRefReplace => "xmlcharrefreplace",
            Self::NameReplace => "namereplace",
            Self::SurrogateEscape => "surrogateescape",
            Self::SurrogatePass => "surrogatepass",
        }
    }

    /// The built-in handler named `name` (exact spelling, as CPython compares).
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|handler| handler.name() == name)
    }

    const fn bit(self) -> u8 {
        1 << self as u8
    }
}

/// The codec families whose error handling differs in CPython.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum CodecFamily {
    /// `utf-8`, `utf-8-sig`.
    Utf8,
    /// `ascii`.
    Ascii,
    /// `latin-1`.
    Latin1,
    /// `utf-16` in any byte order.
    Utf16,
    /// `utf-32` in any byte order.
    Utf32,
    /// Table codecs: `cp1252`.
    Charmap,
    /// `unicode_escape`.
    UnicodeEscape,
    /// `raw_unicode_escape`.
    RawUnicodeEscape,
}

/// Which way a codec runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Direction {
    /// `str` → `bytes`.
    Encode,
    /// `bytes` → `str`.
    Decode,
}

/// How a codec handles an error, from [`Rt::error_route`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum ErrorRoute {
    /// Run the built-in handler natively.
    Native(ErrorHandler),
    /// Build the `UnicodeError` instance and call [`Rt::call_error_handler`].
    Registry,
    /// No such handler and no registry: raise `LookupError: unknown error handler name '…'`.
    Unknown,
}

/// Checks whether a codec error handler runs natively.
///
/// Whether CPython 3.14 runs `handler` natively for `family` in `direction` even when Python
/// re-registered the handler's name (measured on the oracle). Families that never fail in a
/// direction (`latin-1` decoding, the escape codecs encoding) count as native.
pub const fn handled_natively(
    family: CodecFamily,
    direction: Direction,
    handler: ErrorHandler,
) -> bool {
    use CodecFamily as F;
    use ErrorHandler as H;
    match (direction, family) {
        (Direction::Encode, F::Utf8) => matches!(
            handler,
            H::Ignore | H::Replace | H::BackslashReplace | H::XmlCharRefReplace | H::SurrogatePass
        ),
        (Direction::Encode, F::Ascii | F::Latin1) => matches!(
            handler,
            H::Strict | H::Ignore | H::Replace | H::BackslashReplace | H::XmlCharRefReplace
        ),
        (Direction::Encode, F::Charmap) => {
            matches!(
                handler,
                H::Strict | H::Ignore | H::Replace | H::XmlCharRefReplace
            )
        }
        (Direction::Encode, F::UnicodeEscape | F::RawUnicodeEscape)
        | (Direction::Decode, F::Latin1) => true,
        (Direction::Decode, F::Utf8 | F::Ascii) => {
            matches!(handler, H::Ignore | H::Replace | H::SurrogateEscape)
        }
        (_, F::Utf16 | F::Utf32)
        | (Direction::Decode, F::Charmap | F::UnicodeEscape | F::RawUnicodeEscape) => false,
    }
}

impl Rt {
    /// Installs the codec hooks (`builtins`, once, after its `codecs` registry exists).
    pub const fn set_codec_hooks(&mut self, hooks: CodecHooks) {
        self.shared.get_mut().codecs.hooks = Some(hooks);
    }

    /// Records that Python re-registered the built-in handler name of `handler`
    /// (`codecs.register_error('replace', f)`); from now on [`Rt::error_route`] may send it
    /// to the registry. Never reset: registrations cannot be removed.
    pub const fn override_error_handler(&mut self, handler: ErrorHandler) {
        self.shared.get_mut().codecs.overridden |= handler.bit();
    }

    /// How a `family` codec running in `direction` handles an error under the handler named
    /// `name`. Call it only when an error occurs.
    pub fn error_route(&self, family: CodecFamily, direction: Direction, name: &str) -> ErrorRoute {
        let registry = self.shared.get().codecs.hooks.is_some();
        match ErrorHandler::from_name(name) {
            Some(handler)
                if !registry
                    || self.shared.get().codecs.overridden & handler.bit() == 0
                    || handled_natively(family, direction, handler) =>
            {
                ErrorRoute::Native(handler)
            }
            Some(_) => ErrorRoute::Registry,
            None if registry => ErrorRoute::Registry,
            None => ErrorRoute::Unknown,
        }
    }

    /// Calls the error handler `name` through the error hook with the `UnicodeError`
    /// instance `exc`; see [`CodecErrorHook`]. Without hooks, raises `LookupError`.
    pub fn call_error_handler(&mut self, name: &str, exc: Value) -> PyResult<(Value, usize)> {
        match self.shared.get_mut().codecs.hooks {
            Some(hooks) => (hooks.error)(self, name, exc),
            None => Err(self.raise(
                Exc::LookupError,
                format_args!("unknown error handler name '{name}'"),
            )),
        }
    }

    /// Encodes `text` with a codec the fixed set does not know; `None` when no hooks are
    /// installed (the caller raises `LookupError: unknown encoding: …`).
    pub fn encode_via_registry(
        &mut self,
        text: Value,
        encoding: Value,
        errors: Value,
    ) -> Option<PyResult<Value>> {
        let hooks = self.shared.get_mut().codecs.hooks?;
        Some((hooks.encode)(self, text, encoding, errors))
    }

    /// Decodes `data` (a bytes-like object) with a codec the fixed set does not know; `None`
    /// when no hooks are installed.
    pub fn decode_via_registry(
        &mut self,
        data: Value,
        encoding: Value,
        errors: Value,
    ) -> Option<PyResult<Value>> {
        let hooks = self.shared.get_mut().codecs.hooks?;
        Some((hooks.decode)(self, data, encoding, errors))
    }

    /// Turns on development mode's codec argument checks ([`Rt::check_codec_arguments`]).
    pub const fn set_codec_dev_mode(&mut self) {
        self.shared.get_mut().codecs.dev_mode = true;
    }

    /// CPython's `unicode_check_encoding_errors`: in development mode, `str(bytes, …)`,
    /// `bytes.decode()` and `str.encode()` look up a named codec (other than UTF-8) and error
    /// handler (other than the five built into the fast paths) even when the data needs
    /// neither, so a misspelled name fails on empty input too. Arguments that were not passed
    /// (`Value::MISSING`) are not checked, nor is anything before the codec registry exists.
    ///
    /// # Errors
    /// `LookupError` for an unknown name, or what the registry raises.
    pub fn check_codec_arguments(&mut self, encoding: Value, errors: Value) -> PyResult<()> {
        if !self.shared.get_mut().codecs.dev_mode || self.shared.get_mut().codecs.lookup.is_none() {
            return Ok(());
        }
        if let Some(name) = Gc::<Str>::downcast(encoding)
            && !matches!(&*name.to_string(), "utf-8" | "utf8")
        {
            self.lookup_codec(encoding)?;
        }
        if let Some(name) = Gc::<Str>::downcast(errors)
            && !matches!(
                &*name.to_string(),
                "strict" | "ignore" | "replace" | "surrogateescape" | "surrogatepass"
            )
        {
            let codecs = self.import_module("_codecs")?;
            let lookup_error = crate::intern::intern_static(self, "lookup_error")?;
            let lookup_error = crate::attribute::getattr(self, codecs, lookup_error)?;
            crate::call::call(self, lookup_error, &[errors], Value::NONE)?;
        }
        Ok(())
    }

    /// Installs the codec lookup hook (`builtins`, next to [`Rt::set_codec_hooks`]).
    pub const fn set_codec_lookup_hook(&mut self, hook: CodecLookupHook) {
        self.shared.get_mut().codecs.lookup = Some(hook);
    }

    /// `codecs.lookup(encoding)` (`encoding` a `str`): the `CodecInfo` object. Raises
    /// `LookupError: unknown encoding: <encoding>` for a name no codec knows, also when no
    /// hook is installed; exceptions a search function raises propagate unchanged.
    pub fn lookup_codec(&mut self, encoding: Value) -> PyResult<Value> {
        if let Some(hook) = self.shared.get_mut().codecs.lookup {
            return hook(self, encoding);
        }
        let name = Gc::<Str>::downcast(encoding).map_or_else(String::new, |name| name.to_string());
        Err(self.raise(Exc::LookupError, format_args!("unknown encoding: {name}")))
    }
}
