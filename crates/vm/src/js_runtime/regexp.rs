//! JS `RegExp`, with a native ECMAScript regular expression engine.
//!
//! A `RegExp` keeps its source, its flags and its compiled program in fields. `lastIndex`,
//! an own writable, non-enumerable, non-configurable data property, lives in a field too
//! while the `RegExp` has no instance dict: [`native_props`](super::native_props) reflects
//! it as an own property, and a method load needs no shadow check. The first expando,
//! definition, deletion or integrity change creates the dict holding `lastIndex`
//! ([`materialize`]), which is from then on its home. Instances of subclasses get the dict
//! when they are initialized. A pattern is
//! parsed when its `RegExp` is created ([`syntax`], which reports every `SyntaxError`) and
//! compiled when it first runs ([`matcher`] compiles and runs it over UTF-16 code units).
//! Programs are compiled once per source and flags and shared through a small per-thread
//! cache, and the compiled payload itself through a per-interpreter dict, since a regular
//! expression literal creates a new object at every evaluation.

mod charset;
mod jit;
mod matcher;
mod predicate;
pub use predicate::Predicate as RangePredicate;
mod syntax;

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;

use abi::{Value, rooted};
use objects::dict::Dict;
use objects::list;
use objects::native::{self, NativeObject};
use objects::string::{self, Str};
use objects::typeobj::Type;
use objects::{BuiltinType, Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, TypeFlags, call, instance, typeops};
use regex::input::{Input, WideUnits};

use super::ops_helpers::{get_prop, js_to_number, set_prop};
use super::properties::{self, Attributes, Property};
use super::{
    JS_REGEXP_TYPE, arg, from_utf16, int_value, is_callable, is_js_instance, js_to_string, name,
    new_str, registered, borrowed_rust_text, syntax_error, type_error, type_rt, utf16_units,
};
use crate::registry::{StateKey, TypeKey};
use crate::state::VmThread;
use matcher::{Program, UNSET};
use syntax::Pattern;

/// The source field.
const SOURCE: u32 = 0;
/// The original flags field.
const FLAGS: u32 = 1;
/// The compiled program field.
const PROGRAM: u32 = 2;
/// The instance dict field (expandos, and `lastIndex` once materialized).
const DICT: u32 = 3;
/// The `lastIndex` value while the instance has no dict; `UNBOUND` once the dict holds it.
const LAST_INDEX: u32 = 4;

/// Compiled payloads by flags string, then by source string.
static COMPILED_CACHE: StateKey = StateKey::new("js.RegExp.compiled");

/// The internal type of a compiled program.
static PROGRAM_TYPE: TypeKey = TypeKey::new("js.RegExpProgram");

static STREAM_TYPE: TypeKey = TypeKey::new("js.RegExpStream");

static MATCH_ITERATOR_TYPE: TypeKey = TypeKey::new("js.RegExpStringIterator");

struct MatchIterator {
    matcher: Value,
    subject: Value,
    flags: Flags,
    done: Cell<bool>,
    // Only a four-byte VM string needs a UTF-16 copy. Build it on the first native exec
    // and reuse it: a fresh conversion per match would make an astral subject quadratic.
    wide_units: OnceCell<Vec<u16>>,
}

// SAFETY: the two immutable Value fields are the only GC edges.
unsafe impl NativeObject for MatchIterator {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.matcher);
        tracer.value(self.subject);
    }

    fn external_bytes(&self) -> usize {
        self.wide_units.get().map_or(0, |units| units.capacity() * size_of::<u16>())
    }
}

struct Stream {
    state: RefCell<regex::RegexStream>,
    unicode: bool,
}

// SAFETY: the stream owns only Rust matcher state, never JS values or input chunks.
unsafe impl NativeObject for Stream {
    fn external_bytes(&self) -> usize {
        self.state.borrow().external_bytes()
    }
}

/// The flags of a `RegExp`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Flags {
    indices: bool,
    global: bool,
    ignore_case: bool,
    multiline: bool,
    dot_all: bool,
    unicode: bool,
    sets: bool,
    sticky: bool,
}

impl Flags {
    fn parse(text: &str) -> Option<Self> {
        let mut flags = Self::default();
        for c in text.chars() {
            let slot = match c {
                'd' => &mut flags.indices,
                'g' => &mut flags.global,
                'i' => &mut flags.ignore_case,
                'm' => &mut flags.multiline,
                's' => &mut flags.dot_all,
                'u' => &mut flags.unicode,
                'v' => &mut flags.sets,
                'y' => &mut flags.sticky,
                _ => return None,
            };
            if *slot {
                return None;
            }
            *slot = true;
        }
        (!(flags.unicode && flags.sets)).then_some(flags)
    }

    /// The `flags` accessor's string, in the specification's order.
    fn text(self) -> String {
        [
            (self.indices, 'd'),
            (self.global, 'g'),
            (self.ignore_case, 'i'),
            (self.multiline, 'm'),
            (self.dot_all, 's'),
            (self.unicode, 'u'),
            (self.sets, 'v'),
            (self.sticky, 'y'),
        ]
        .into_iter()
        .filter_map(|(set, c)| set.then_some(c))
        .collect()
    }

    const fn full_unicode(self) -> bool {
        self.unicode || self.sets
    }

    /// The flags pattern modifiers can change.
    const fn mode(self) -> syntax::Mode {
        syntax::Mode { ignore_case: self.ignore_case, multiline: self.multiline, dot_all: self.dot_all }
    }
}

/// A `RegExp`'s flags and program.
///
/// The program is compiled on first use: a module creates many patterns while it loads that
/// start-up never runs, and parsing alone finds every `SyntaxError`.
struct Compiled {
    flags: Flags,
    program: OnceCell<Arc<Program>>,
    /// The parsed pattern and its [`PROGRAMS`] key until `program` is compiled.
    pending: Cell<Option<(Pattern, ProgramKey)>>,
}

// SAFETY: the payload holds no GC references.
unsafe impl NativeObject for Compiled {}

/// A program's source units and flags.
type ProgramKey = (Vec<u16>, String);

thread_local! {
    /// Programs by source units and flags. Bounded: cleared when it grows past the limit.
    static PROGRAMS: RefCell<HashMap<ProgramKey, Arc<Program>>> = RefCell::new(HashMap::new());
}

const CACHE_LIMIT: usize = 512;

impl Compiled {
    /// The `RegExp` state for `source` and `flags`: its program when [`PROGRAMS`] has it,
    /// else its parsed pattern; or the `SyntaxError` detail.
    fn new(source: &[u16], flags_text: &str, flags: Flags) -> Result<Self, &'static str> {
        let key = (source.to_vec(), flags_text.to_owned());
        if let Some(program) = PROGRAMS.with(|cache| cache.borrow().get(&key).cloned()) {
            return Ok(Self { flags, program: OnceCell::from(program), pending: Cell::new(None) });
        }
        let unicode = flags.full_unicode();
        let chars: Vec<u32> = if unicode {
            char::decode_utf16(source.iter().copied())
                .map(|c| c.map_or_else(|lone| u32::from(lone.unpaired_surrogate()), u32::from))
                .collect()
        } else {
            source.iter().map(|&u| u32::from(u)).collect()
        };
        let pattern = syntax::parse(&chars, unicode, flags.sets, flags.mode())?;
        Ok(Self { flags, program: OnceCell::new(), pending: Cell::new(Some((pattern, key))) })
    }

    /// The program, compiled on the first call (or taken from [`PROGRAMS`]).
    fn program(&self) -> &Arc<Program> {
        self.program.get_or_init(|| {
            let (pattern, key) = self.pending.take().expect("an uncompiled RegExp keeps its pattern");
            if let Some(program) = PROGRAMS.with(|cache| cache.borrow().get(&key).cloned()) {
                return program;
            }
            let flags = self.flags;
            let program = Arc::new(matcher::compile(pattern, flags.mode(), flags.full_unicode(), flags.sets));
            PROGRAMS.with(|cache| {
                let mut cache = cache.borrow_mut();
                if cache.len() >= CACHE_LIMIT {
                    cache.clear();
                }
                cache.insert(key, Arc::clone(&program));
            });
            program
        })
    }
}

/// `EscapeRegExpPattern`: the `source` that reparses to the same pattern.
fn escape_source(source: &[u16]) -> Vec<u16> {
    if source.is_empty() {
        return "(?:)".encode_utf16().collect();
    }
    let mut out = Vec::with_capacity(source.len());
    let mut in_class = false;
    let mut index = 0;
    while index < source.len() {
        let unit = source[index];
        match unit {
            0x5C => {
                out.push(unit);
                if let Some(&next) = source.get(index + 1) {
                    index += 1;
                    match next {
                        0x0A => out.extend("n".encode_utf16()),
                        0x0D => out.extend("r".encode_utf16()),
                        0x2028 => out.extend("u2028".encode_utf16()),
                        0x2029 => out.extend("u2029".encode_utf16()),
                        _ => out.push(next),
                    }
                }
            }
            0x2F if !in_class => out.extend("\\/".encode_utf16()),
            0x0A => out.extend("\\n".encode_utf16()),
            0x0D => out.extend("\\r".encode_utf16()),
            0x2028 => out.extend("\\u2028".encode_utf16()),
            0x2029 => out.extend("\\u2029".encode_utf16()),
            _ => {
                if unit == 0x5B {
                    in_class = true;
                } else if unit == 0x5D {
                    in_class = false;
                }
                out.push(unit);
            }
        }
        index += 1;
    }
    out
}

/// `EncodeForRegExpEscape`: a literal, a two-character escape, or a numeric escape.
#[derive(Clone, Copy)]
enum LiteralEscape {
    Literal(u32),
    Backslash(u8),
    Hex(u32),
}

impl LiteralEscape {
    fn classify(point: u32, first: bool) -> Self {
        let Some(c) = char::from_u32(point) else {
            return Self::Hex(point); // lone surrogate
        };
        let after_slash = match c {
            '^' | '$' | '\\' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '/' => c as u8,
            '\t' => b't',
            '\n' => b'n',
            '\u{b}' => b'v',
            '\u{c}' => b'f',
            '\r' => b'r',
            _ if (first && c.is_ascii_alphanumeric()) || (c.is_ascii_punctuation() && c != '_')
                || super::ops_helpers::is_js_space(c) => return Self::Hex(point),
            _ => return Self::Literal(point),
        };
        Self::Backslash(after_slash)
    }

    fn length(self) -> usize {
        match self {
            Self::Literal(_) => 1,
            Self::Backslash(_) => 2,
            Self::Hex(c) if c <= 0xff => 4,
            Self::Hex(_) => 6,
        }
    }

    fn points(self) -> impl Iterator<Item = u32> {
        let slash = u32::from(b'\\');
        let hex = |n: u32| u32::from(b"0123456789abcdef"[(n & 15) as usize]);
        let units = match self {
            Self::Literal(c) => [c, 0, 0, 0, 0, 0],
            Self::Backslash(c) => [slash, u32::from(c), 0, 0, 0, 0],
            Self::Hex(c) if c <= 0xff => [slash, u32::from(b'x'), hex(c >> 4), hex(c), 0, 0],
            Self::Hex(c) => [slash, u32::from(b'u'), hex(c >> 12), hex(c >> 8), hex(c >> 4), hex(c)],
        };
        units.into_iter().take(self.length())
    }
}

/// `RegExp.escape` requires a primitive string; it never calls `ToString`.
fn regexp_escape(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let text = Gc::<Str>::exact(value).ok_or_else(|| type_error(rt, "RegExp.escape requires a string"))?;
    let mut input = string::code_points(text).peekable();
    let mut first = true;
    let escapes = std::iter::from_fn(move || {
        let mut c = input.next()?;
        // A JS string can also contain a pair assembled from two separate lone surrogates.
        if (0xd800..=0xdbff).contains(&c)
            && let Some(low) = input.next_if(|lo| (0xdc00..=0xdfff).contains(lo))
        {
            c = 0x10000 + ((c - 0xd800) << 10) + low - 0xdc00;
        }
        Some(LiteralEscape::classify(c, core::mem::take(&mut first)))
    });
    let (mut length, mut maximum, mut unchanged) = (0usize, 0, true);
    for escape in escapes.clone() {
        length = length.checked_add(escape.length()).ok_or_else(|| super::range_error(rt, "Invalid string length"))?;
        match escape {
            LiteralEscape::Literal(c) => maximum = maximum.max(c),
            _ => {
                maximum = maximum.max(127); // all escape sequences are ASCII
                unchanged = false;
            }
        }
    }
    if unchanged && length == string::len(text) {
        return Ok(value);
    }
    string::from_sized_code_points(rt, length, maximum, escapes.flat_map(LiteralEscape::points))
}

pub(super) static REGEXP_METHODS: &[MethodDef] = &[
    MethodDef::static_method("__new__", NativeFn::Keywords(regexp_new)),
    MethodDef::static_method("escape", NativeFn::JsOneArg(regexp_escape)),
    method("__init__", regexp_init),
    method("exec", regexp_exec).with_sig(&EXEC_SIG),
    method("test", regexp_test).with_sig(&TEST_SIG),
    method("stream", regexp_stream),
    MethodDef::method("toString", NativeFn::NoArgs(regexp_to_string)),
    MethodDef::method("__str__", NativeFn::NoArgs(regexp_to_string)),
    MethodDef::getter("source", regexp_source),
    MethodDef::getter("flags", regexp_flags),
    MethodDef::getter("hasIndices", regexp_has_indices),
    MethodDef::getter("global", regexp_global),
    MethodDef::getter("ignoreCase", regexp_ignore_case),
    MethodDef::getter("multiline", regexp_multiline),
    MethodDef::getter("dotAll", regexp_dot_all),
    MethodDef::getter("unicode", regexp_unicode),
    MethodDef::getter("unicodeSets", regexp_unicode_sets),
    MethodDef::getter("sticky", regexp_sticky),
];

static STREAM_METHODS: &[MethodDef] = &[
    method("push", stream_push),
    MethodDef::getter("matched", stream_matched),
];

// Typed entries (ADR 0184) of `re.exec(s)` and `re.test(s)`: the receiver, then the
// subject. Coercing the subject or `lastIndex` may run JavaScript.
extern "C" fn exec_entry(th: *mut abi::Thread, this: Value, subject: Value) -> Value {
    // SAFETY: compiled code calls typed entries with the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    regexp_exec(rt, this, &[subject]).unwrap_or(Value::ERR)
}

extern "C" fn test_entry(th: *mut abi::Thread, this: Value, subject: Value) -> Value {
    // SAFETY: compiled code calls typed entries with the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    regexp_test(rt, this, &[subject]).unwrap_or(Value::ERR)
}

static EXEC_SIG: NativeSig = super::native_entry::callback_sig(exec_entry as *const (), super::native_entry::V2);
static TEST_SIG: NativeSig = super::native_entry::callback_sig(test_entry as *const (), super::native_entry::V2);

const fn method(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

/// Creates the `RegExp` class and its program type.
///
/// # Errors
/// Type-creation failures.
pub fn install(vm: &mut VmThread) -> PyResult<()> {
    let base = vm.rt.ty(BuiltinType::Object);
    let mut layout = base.layout();
    layout.fields += 5;
    layout.dict_field = u16::try_from(DICT).expect("a small field index");
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "RegExp",
            module: "js",
            doc: None,
            layout,
            flags: TypeFlags::BASE_TYPE,
            methods: REGEXP_METHODS,
        },
        &[base],
    )?;
    vm.register_type(&JS_REGEXP_TYPE, ty);
    let program = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "RegExpProgram",
            module: "js",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods: &[],
        },
        &[base],
    )?;
    vm.register_type(&PROGRAM_TYPE, program);
    let stream = super::native_expando::new_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "RegExpStream", module: "js", doc: None, layout: native::layout(0),
            flags: TypeFlags::NONE, methods: STREAM_METHODS,
        },
        &[base],
    )?;
    vm.register_type(&STREAM_TYPE, stream);
    let iter = super::native_expando::new_type(&mut vm.rt, &typeops::StaticTypeSpec {
        name: "RegExpStringIterator", module: "js", doc: None, layout: native::layout(0),
        flags: TypeFlags::NONE, methods: &[],
    }, &[base])?;
    super::iterators::NativeKind::RegExp.mark(iter);
    iter.iternext.set(Some(match_iterator_step));
    vm.register_type(&MATCH_ITERATOR_TYPE, iter);
    Ok(())
}

/// The JS `RegExp` class (for the globals).
///
/// # Errors
/// `SystemError` before [`install`].
pub fn regexp_type(rt: &mut Rt) -> PyResult<Gc<Type>> {
    registered(rt, &JS_REGEXP_TYPE)
}

/// Brand check for `%RegExpStringIteratorPrototype%.next`, independent of its prototype.
pub(super) fn is_match_iterator(rt: &Rt, value: Value) -> bool {
    value.is_obj() && type_rt(rt, &MATCH_ITERATOR_TYPE) == Some(rt.type_of(value))
}

/// Whether `value` is a JS `RegExp`.
pub fn is_regexp(rt: &Rt, value: Value) -> bool {
    is_js_instance(rt, value, &JS_REGEXP_TYPE)
}

/// Bun compares the stored pattern, not the escaped `source` property, and ignores `lastIndex`.
pub(super) fn deep_equal(rt: &Rt, a: Value, b: Value) -> Option<bool> {
    if !is_regexp(rt, a) || !is_regexp(rt, b) {
        return None;
    }
    let left = instance::field(rt, a, PROGRAM);
    let right = instance::field(rt, b, PROGRAM);
    Some(native::get::<Compiled>(&left)?.flags == native::get::<Compiled>(&right)?.flags
        && properties::same_value(instance::field(rt, a, SOURCE), instance::field(rt, b, SOURCE)))
}

/// A `RegExp`'s program and flags.
fn compiled(rt: &mut Rt, re: Value) -> PyResult<(Arc<Program>, Flags)> {
    if is_plain(rt, re) || is_regexp(rt, re) {
        let program = instance::field(rt, re, PROGRAM);
        if let Some(compiled) = native::get::<Compiled>(&program) {
            return Ok((Arc::clone(compiled.program()), compiled.flags));
        }
    }
    Err(type_error(rt, "RegExp method called on an incompatible receiver"))
}

fn units_of(rt: &mut Rt, value: Value) -> PyResult<Vec<u16>> {
    let text = js_to_string(rt, value)?;
    Ok(utf16_units(Gc::<Str>::exact(text).expect("ToString returns a string")))
}

/// Keep the coerced string rooted while matching or calling JS. Narrow strings can run
/// directly through the byte JIT; only four-byte VM strings need conversion to JS indices.
fn with_subject<T>(
    rt: &mut Rt, value: Value, program: &Program, flags: Flags,
    f: impl FnOnce(&mut Rt, Value, Input<'_>) -> PyResult<T>,
) -> PyResult<T> {
    let value = js_to_string(rt, value)?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, value);
        let text = Gc::<Str>::exact(value).expect("ToString returns a string");
        let (view, copy) = (OnceCell::new(), OnceCell::new());
        f(rt, value, subject_input(&text, program, flags, 0, &view, &copy))
    })
}

/// Four-byte subjects up to this many UTF-16 units may be copied for the native matcher:
/// the copy costs about as much as the view's lookups would.
const WIDE_COPY_LIMIT: usize = 256;

/// The matcher input of a subject: its own units when they are UTF-16 already (one- and
/// two-byte strings). A four-byte string reads its code points through a UTF-16 view
/// (`view`), so a match costs only the units it inspects, not a transcoding of the whole
/// subject per call. Unicode-mode UTF-16 always takes the portable matcher, and a regular
/// program switches from the view to a copy by itself ([`Program::reads_view`]). For the
/// other (backtracking) programs a non-Unicode search makes a UTF-16 copy (`copy`) the
/// native matcher can run over when the subject is short, or when the search starts at
/// zero and is not anchored, so may scan the whole subject anyway. A search resuming at
/// `start` (a step of an exec loop) reads the view unless an owner such as a match
/// iterator already holds the copy.
fn subject_input<'a>(
    text: &'a Gc<Str>, program: &Program, flags: Flags, start: usize,
    view: &'a OnceCell<WideUnits<'a>>, copy: &'a OnceCell<Vec<u16>>,
) -> Input<'a> {
    if let Some(bytes) = string::narrow_units(text) {
        return Input::Latin1(bytes);
    }
    let unicode = flags.full_unicode();
    if let Some(units) = string::ucs2_units(text) {
        return if unicode { Input::Utf16(units) } else { Input::Ucs2(units) };
    }
    if !unicode && let Some(units) = copy.get() {
        return Input::Ucs2(units);
    }
    let bounded = flags.sticky || start > 0 || program.anchored();
    if unicode || program.reads_view() || view.get().is_some() || bounded && string::utf16_len(*text) > WIDE_COPY_LIMIT {
        return Input::Wide(view.get_or_init(|| {
            let (points, size, first) = string::utf16_layout(text).expect("a four-byte string");
            let view = WideUnits::new(points, size, first, unicode);
            // Start the view's cursor where the search starts, found through the string's
            // own cursor: a scan resuming at successive offsets (a sticky lexer) then walks
            // only from the previous offset, not from the first astral on every call.
            match string::utf16_point_at(text, start) {
                Some((point, offset)) => view.with_cursor(point, offset),
                None => view,
            }
        }));
    }
    Input::Ucs2(copy.get_or_init(|| utf16_units(*text)))
}

fn regexp_stream(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    let (program, flags) = compiled(rt, this)?;
    let Some(state) = program.stream(flags.sticky) else { return Ok(Value::UNDEFINED) };
    let ty = registered(rt, &STREAM_TYPE)?;
    native::alloc(rt, ty, Stream { state: RefCell::new(state), unicode: flags.full_unicode() })
}

fn stream_receiver<'a>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a Stream> {
    native::get(this).ok_or_else(|| type_error(rt, "RegExpStream method called on an incompatible receiver"))
}

fn stream_matched(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(stream_receiver(rt, &this)?.state.borrow().matched()))
}

fn stream_push(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let stream = stream_receiver(rt, &this)?;
    // ToString can call this stream's push again. Don't hold a mutable borrow across it.
    let chunk = js_to_string(rt, arg(args, 0))?;
    let text = Gc::<Str>::exact(chunk).expect("ToString returns a string");
    let mut state = stream.state.borrow_mut();
    if let Some(bytes) = string::narrow_units(&text) {
        // Latin-1 cannot contain a surrogate, even in a stream using `u` or `v`.
        state.push_bytes(bytes);
    } else {
        let mut push = |units: &[u16]| {
            if stream.unicode {
                state.push_utf16(units);
            } else {
                state.push_points(units.iter().copied().map(u32::from));
            }
        };
        if let Some(units) = string::ucs2_units(&text) {
            push(units);
        } else {
            // Encode four-byte strings in bounded windows. Lone surrogates are valid JS units.
            let mut buf = [0u16; 128];
            let mut used = 0;
            for point in string::code_points(text) {
                if used + 2 > buf.len() {
                    push(&buf[..used]);
                    used = 0;
                }
                if point <= 0xffff {
                    buf[used] = point as u16;
                    used += 1;
                } else {
                    let n = point - 0x10000;
                    buf[used] = 0xd800 | (n >> 10) as u16;
                    buf[used + 1] = 0xdc00 | (n & 0x3ff) as u16;
                    used += 2;
                }
            }
            push(&buf[..used]);
        }
    }
    Ok(Value::UNDEFINED)
}

/// A recipe belongs to its code's constant pool. Weak identity keys avoid both re-hashing
/// source text on every evaluation and keeping a discarded code object's recipes alive.
static LITERAL_SITES: StateKey = StateKey::new("js.RegExp.literalSites");

pub(super) static LITERAL: MethodDef = super::native_entry::positional("js_regexp_literal", 1, regexp_literal)
    .with_sig(&LITERAL_SIG);
super::native_entry::value_entry!(literal_entry, regexp_literal, site);
static LITERAL_SIG: NativeSig = super::native_entry::value_sig(literal_entry as *const (), super::native_entry::V1);

/// Initial fields of a fresh literal when its immutable recipe has already run in
/// this realm. A trace roots the class, strings and compiled payload; it must still
/// allocate a distinct instance and must not skip the original observable allocation.
pub fn regexp_literal_plan(rt: &Rt, def: &MethodDef, site: Value) -> Option<(Gc<Type>, [(u16, Value); 4])> {
    if !core::ptr::eq(def, &LITERAL) || rt.heap().alloc_observed() { return None; }
    let recipe = Gc::<objects::tuple::Tuple>::exact(site)?;
    if objects::tuple::len(recipe) != 2 { return None; }
    let payload = super::weak_collections::trusted_get(super::state_rt(rt, &LITERAL_SITES), site)?;
    let class = type_rt(rt, &JS_REGEXP_TYPE)?;
    let layout = instance::fresh_layout(class)?;
    if layout.fields <= LAST_INDEX as usize || class.version.get() == 0 { return None; }
    let physical = |field| u16::try_from(layout.capacity + field as usize).ok();
    Some((class, [
        (physical(SOURCE)?, objects::tuple::item(recipe, 0)),
        (physical(FLAGS)?, objects::tuple::item(recipe, 1)),
        (physical(PROGRAM)?, payload),
        (physical(LAST_INDEX)?, int_value(0)),
    ]))
}

fn regexp_literal(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let site = arg(args, 0);
    let recipe = Gc::<objects::tuple::Tuple>::exact(site)
        .filter(|&tuple| objects::tuple::len(tuple) == 2)
        .ok_or_else(|| type_error(rt, "expected a RegExp literal recipe"))?;
    let source = objects::tuple::item(recipe, 0);
    let flags = objects::tuple::item(recipe, 1);
    let mut sites = super::state_rt(rt, &LITERAL_SITES);
    let compiled = match super::weak_collections::trusted_get(sites, site) {
        Some(compiled) => compiled,
        None => {
            if sites.is_unbound() {
                sites = super::weak_collections::new_map(rt)?;
                super::vm_of(rt).set_state(&LITERAL_SITES, sites);
            }
            if !source.is_str() || !flags.is_str() {
                return Err(type_error(rt, "expected string RegExp literal source and flags"));
            }
            let compiled = shared_compiled(rt, source, flags)?;
            super::weak_collections::put(rt, sites, site, compiled)?;
            compiled
        }
    };
    let ty = regexp_type(rt)?;
    instance::new_with_fields(rt, ty, [source, flags, compiled, Value::UNBOUND, int_value(0)])
}

fn shared_compiled(rt: &mut Rt, source: Value, flags: Value) -> PyResult<Value> {
    if let Some(compiled) = cached_compiled(rt, source, flags)? {
        return Ok(compiled);
    }
    let compiled = compile_payload(rt, source, flags)?;
    remember_compiled(rt, source, flags, compiled)?;
    Ok(compiled)
}

fn regexp_new(rt: &mut Rt, _: Value, args: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<objects::typeobj::Type>::downcast(arg(args, 0))
        .ok_or_else(|| type_error(rt, "expected RegExp class"))?;
    instance::new(rt, class)
}

fn regexp_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (pattern, flags_arg) = (arg(args, 0), arg(args, 1));
    rooted(rt, 3, |rt, roots| {
        roots.set(2, this);
        let is_re = is_regexp(rt, pattern);
        roots.set(0, if is_re {
            instance::field(rt, pattern, SOURCE)
        } else if pattern.is_undefined() {
            new_str(rt, "")?
        } else {
            js_to_string(rt, pattern)?
        });
        roots.set(1, if !flags_arg.is_undefined() {
            js_to_string(rt, flags_arg)?
        } else if is_re {
            instance::field(rt, pattern, FLAGS)
        } else {
            new_str(rt, "")?
        });
        let compiled = shared_compiled(rt, roots[0], roots[1])?;
        let this = roots[2];
        instance::set_field(rt, this, SOURCE, roots[0]);
        instance::set_field(rt, this, FLAGS, roots[1]);
        instance::set_field(rt, this, PROGRAM, compiled);
        if is_plain(rt, this) && objects::attrs::existing_dict(rt, this).is_none() {
            instance::set_field(rt, this, LAST_INDEX, int_value(0));
            return Ok(Value::NONE);
        }
        // A subclass instance keeps `lastIndex` in its dict, which the class view manages.
        instance::set_field(rt, this, LAST_INDEX, Value::UNBOUND);
        let storage = objects::attrs::instance_dict(rt, this)?.expect("a RegExp has an instance dict");
        let key = name(rt, "lastIndex")?;
        let attributes = Attributes { writable: true, enumerable: false, configurable: false };
        properties::install_data(rt, storage, key, int_value(0), attributes)?;
        Ok(Value::NONE)
    })
}

/// A new compiled payload for `source` and `flags` (strings), or the `SyntaxError`.
fn compile_payload(rt: &mut Rt, source: Value, flags: Value) -> PyResult<Value> {
    let flags = Gc::<Str>::exact(flags).expect("a string");
    let flags_text = borrowed_rust_text(&flags);
    let Some(parsed) = Flags::parse(&flags_text) else {
        return Err(syntax_error(rt, format_args!("Invalid regular expression flags '{flags_text}'")));
    };
    let units = utf16_units(Gc::<Str>::exact(source).expect("a string"));
    let compiled = match Compiled::new(&units, &flags_text, parsed) {
        Ok(compiled) => compiled,
        Err(detail) => {
            let source = Gc::<Str>::exact(source).expect("a string");
            let shown = borrowed_rust_text(&source);
            return Err(syntax_error(rt, format_args!("Invalid regular expression: /{shown}/{flags_text}: {detail}")));
        }
    };
    let ty = registered(rt, &PROGRAM_TYPE)?;
    native::alloc(rt, ty, compiled)
}

/// The cache of compiled payloads: a dict from flags strings to dicts from sources.
fn compiled_cache(rt: &mut Rt) -> PyResult<Gc<Dict>> {
    let vm = super::vm_of(rt);
    let cached = vm.state(&COMPILED_CACHE);
    if let Some(cache) = Gc::<Dict>::exact(cached) {
        return Ok(cache);
    }
    let cache = objects::dict::new(&mut vm.rt)?;
    vm.set_state(&COMPILED_CACHE, cache);
    Ok(Gc::<Dict>::exact(cache).expect("a fresh dict"))
}

/// The shared compiled payload of an earlier `RegExp` with these source and flags strings.
fn cached_compiled(rt: &mut Rt, source: Value, flags: Value) -> PyResult<Option<Value>> {
    let cache = compiled_cache(rt)?;
    let Some(by_source) = objects::dict::lookup(rt, cache, flags)?.and_then(Gc::<Dict>::exact) else {
        return Ok(None);
    };
    objects::dict::lookup(rt, by_source, source)
}

/// Shares `compiled` with later `RegExp`s of the same source and flags. Bounded: a flags
/// entry is cleared when it grows past [`CACHE_LIMIT`].
fn remember_compiled(rt: &mut Rt, source: Value, flags: Value, compiled: Value) -> PyResult<()> {
    rooted(rt, 4, |rt, roots| {
        roots.set(0, source);
        roots.set(1, flags);
        roots.set(2, compiled);
        let cache = compiled_cache(rt)?;
        let by_source = match objects::dict::lookup(rt, cache, roots[1])?.and_then(Gc::<Dict>::exact) {
            Some(by_source) => by_source,
            None => {
                let created = objects::dict::new(rt)?;
                roots.set(3, created);
                let cache = compiled_cache(rt)?;
                objects::dict::setitem(rt, cache, roots[1], created)?;
                Gc::<Dict>::exact(roots[3]).expect("a fresh dict")
            }
        };
        if objects::dict::len(by_source) >= CACHE_LIMIT {
            objects::dict::clear(rt, by_source);
        }
        objects::dict::setitem(rt, by_source, roots[0], roots[2])
    })
}

/// Whether `value` is an instance of `RegExp` itself, not of a subclass.
pub(super) fn is_plain(rt: &Rt, value: Value) -> bool {
    value.is_obj() && type_rt(rt, &JS_REGEXP_TYPE).is_some_and(|ty| rt.type_of(value) == ty)
}

/// The `lastIndex` field of a plain `RegExp` without an instance dict.
fn last_index_field(rt: &Rt, value: Value) -> Option<Value> {
    if !is_plain(rt, value) {
        return None;
    }
    let field = instance::field(rt, value, LAST_INDEX);
    (!field.is_unbound()).then_some(field)
}

fn is_last_index_key(key: Value) -> bool {
    Gc::<Str>::exact(key).is_some_and(|text| string::narrow_units(&text) == Some(b"lastIndex".as_slice()))
}

/// The property dict of a plain `RegExp` that has one (`lastIndex` among its entries).
pub(super) fn property_storage(rt: &Rt, value: Value) -> Option<Gc<Dict>> {
    if !is_plain(rt, value) {
        return None;
    }
    objects::attrs::existing_dict(rt, value)
}

/// The property dict of a plain `RegExp`, created with its `lastIndex` on first need; `None`
/// for every other value.
///
/// # Errors
/// Allocation failures.
pub(super) fn materialize(rt: &mut Rt, value: Value) -> PyResult<Option<Gc<Dict>>> {
    if !is_plain(rt, value) {
        return Ok(None);
    }
    if let Some(storage) = objects::attrs::existing_dict(rt, value) {
        return Ok(Some(storage));
    }
    rooted(rt, 2, |rt, roots| {
        roots.set(0, value);
        roots.set(1, instance::field(rt, value, LAST_INDEX));
        let key = name(rt, "lastIndex")?;
        let storage = objects::attrs::instance_dict(rt, roots[0])?.expect("a RegExp has an instance dict");
        let attributes = Attributes { writable: true, enumerable: false, configurable: false };
        properties::install_data(rt, storage, key, roots[1], attributes)?;
        instance::set_field(rt, roots[0], LAST_INDEX, Value::UNBOUND);
        Ok(Some(storage))
    })
}

thread_local! {
    /// The `RegExp` type (address and version) and `Object.prototype` keys version under
    /// which [`builtin_protocol`] last found no `Symbol.match`, `matchAll`, `replace`,
    /// `search` or `split` on the `RegExp` prototype chain.
    static PROTOCOL_FREE: Cell<(usize, u32, u32)> = const { Cell::new((0, 0, 0)) };
}

/// The version of this VM's exact RegExp class under which ordinary method lookup
/// selected its intrinsic `exec`. Unlike the String protocols, `test` does not care
/// about Symbol methods. A getter returning the intrinsic cannot establish this proof.
static INTRINSIC_EXEC_VERSION: StateKey = StateKey::new("js.RegExp.exec.version");

/// Caller checks for an exact RegExp without own overrides.
fn intrinsic_exec_version(rt: &Rt, re: Value) -> bool {
    let version = rt.type_of(re).version.get();
    version != 0 && super::state_rt(rt, &INTRINSIC_EXEC_VERSION) == int_value(i64::from(version))
}

fn plain_intrinsic_exec(rt: &mut Rt, re: Value) -> PyResult<bool> {
    if !is_plain(rt, re) || objects::attrs::existing_dict(rt, re).is_some() {
        return Ok(false);
    }
    if intrinsic_exec_version(rt, re) { return Ok(true); }
    let key = name(rt, "exec")?;
    let ty = rt.type_of(re);
    if super::class_prototype::reparented(rt, ty) { return Ok(false); }
    let intrinsic = objects::attrs::unbound_method(rt, re, key)?.is_some_and(|f| is_intrinsic_exec(f, re));
    let version = ty.version.get();
    if intrinsic && version != 0 {
        super::vm_of(rt).set_state(&INTRINSIC_EXEC_VERSION, int_value(i64::from(version)));
    }
    Ok(intrinsic)
}

/// Whether the `String.prototype` regex methods may run `value` through the builtin
/// algorithms without looking up its `Symbol.match`/`matchAll`/`replace`/`search`/`split`:
/// a plain `RegExp` without own properties beside `lastIndex` whose prototype chain
/// (`RegExp.prototype`, `Object.prototype`) defines none of them. The answer for the chain is
/// kept until the `RegExp` class's version (every prototype change, reparenting included) or
/// `Object.prototype`'s keys change.
///
/// # Errors
/// Property lookup failures while the answer is first computed.
pub(super) fn builtin_protocol(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if !is_plain(rt, value) || objects::attrs::existing_dict(rt, value).is_some() {
        return Ok(false);
    }
    let ty = rt.type_of(value);
    let Some(object_proto) = Gc::<Dict>::exact(super::state_rt(rt, &super::JS_OBJECT_PROTO_KEY)) else {
        return Ok(false);
    };
    let keys = objects::dict::keys_version(rt, object_proto);
    let state = (ty.as_ptr().addr(), ty.version.get(), keys);
    if state.1 == 0 || keys == 0 || super::class_prototype::reparented(rt, ty) {
        return Ok(false);
    }
    if PROTOCOL_FREE.get() == state {
        return Ok(true);
    }
    use super::symbols::Matcher;
    for which in [Matcher::Match, Matcher::MatchAll, Matcher::Replace, Matcher::Search, Matcher::Split] {
        let key = super::symbols::matcher(rt, which);
        // An `Object.prototype` entry must be absent, not undefined: its keys version does
        // not see a later store of a function there.
        // Probe raw namespaces: Get (even one returning undefined) could run an
        // accessor for this or an unrelated protocol and cannot establish absence.
        for base in objects::mro::mro_types(ty) {
            if objects::dict::lookup(rt, super::type_namespace(base), key)?.is_some() {
                return Ok(false);
            }
        }
        if objects::dict::lookup(rt, object_proto, key)?.is_some()
            || (super::class_prototype::has_view(ty) && !super::class_prototype::instance_lookup_misses(rt, ty, key))
        {
            return Ok(false);
        }
    }
    // Prime the independent exec proof for traced replacements as well.
    plain_intrinsic_exec(rt, value)?;
    PROTOCOL_FREE.set(state);
    Ok(true)
}

/// A read-only, callback-free regex step. Never warm the protocol cache here:
/// establishing it takes the ordinary property lookup path.
pub(super) fn trace_readable(rt: &Rt, re: Value, protocol: bool) -> bool {
    if !last_index_field(rt, re).is_some_and(Value::is_int) || rt.heap().alloc_observed() {
        return false;
    }
    let program = instance::field(rt, re, PROGRAM);
    if !native::get::<Compiled>(&program).is_some_and(|p| !p.flags.global && !p.flags.sticky) {
        return false;
    }
    if protocol {
        cached_protocol(rt, re)
    } else {
        objects::attrs::existing_dict(rt, re).is_none() && intrinsic_exec_version(rt, re)
    }
}

/// A callback-free intrinsic `exec` step (`test`: a `test` step, which looks `exec` up) on the
/// plain `RegExp` `re`: an integer `lastIndex` in its field, a compiled program, no instance
/// dict and, for `test`, the intrinsic `exec` that lookup finds. `Some(true)` when the step
/// writes `lastIndex` back (a global or sticky program), `Some(false)` when it only reads.
/// Like [`trace_readable`], never warms the protocol cache.
pub(super) fn trace_step(rt: &Rt, re: Value, test: bool) -> Option<bool> {
    if !last_index_field(rt, re).is_some_and(Value::is_int)
        || rt.heap().alloc_observed()
        || objects::attrs::existing_dict(rt, re).is_some()
        || (test && !intrinsic_exec_version(rt, re))
    {
        return None;
    }
    let program = instance::field(rt, re, PROGRAM);
    let flags = native::get::<Compiled>(&program)?.flags;
    Some(flags.global || flags.sticky)
}

/// The fields a trace guards to run a plain `RegExp`'s intrinsic `exec` or `test` itself
/// ([`direct_match_end`], [`direct_exec`]): no instance dict (so no own `exec` and
/// `lastIndex` in its field), the compiled payload pinned by identity (so the program and its
/// flags are the recorded ones) and an immediate integer `lastIndex`, which the trace reads
/// and, for a stateful program, writes itself. The class version pins the intrinsic `exec`
/// a `test` looks up ([`trace_step`]).
pub struct RegExpDirectPlan {
    /// The instance dict (`UNBOUND`) and the compiled payload, guarded by identity.
    pub exact_fields: [(u32, Value); 2],
    /// The `lastIndex` field: an immediate integer at every run.
    pub index_field: u32,
    /// A global or sticky program: the step starts at `lastIndex` and writes it back.
    pub stateful: bool,
}

/// The [`RegExpDirectPlan`] of the plain `RegExp` `re` for `exec` (`test` false) or `test`
/// when the intrinsic step reads only its field `lastIndex`, an immediate integer, and calls
/// nothing ([`trace_step`]), with its program compiled already. Never compiles or warms a cache.
pub fn direct_plan(rt: &Rt, re: Value, test: bool) -> Option<RegExpDirectPlan> {
    let stateful = trace_step(rt, re, test)?;
    let payload = instance::field(rt, re, PROGRAM);
    native::get::<Compiled>(&payload)?.program.get()?;
    Some(RegExpDirectPlan { exact_fields: [(DICT, Value::UNBOUND), (PROGRAM, payload)], index_field: LAST_INDEX, stateful })
}

/// The match of a [`direct_plan`]'s compiled `payload` on `text` that `RegExpBuiltinExec` makes
/// with the integer `last_index` (`ToLength`: a negative one is 0; a program neither global nor
/// sticky ignores it and searches from 0): the match's end, or -1 for none. The caller writes a
/// stateful program's `lastIndex` (the end, or 0 for none). Allocates no VM object and calls
/// nothing: the whole of an intrinsic `test`.
///
/// # Panics
/// When `payload` is not a compiled `RegExp` payload (a caller that did not guard it).
pub fn direct_match_end(payload: Value, text: Gc<Str>, last_index: i64) -> i64 {
    let compiled = native::get::<Compiled>(&payload).expect("a guarded compiled RegExp payload");
    let (program, flags) = (compiled.program(), compiled.flags);
    if !(flags.global || flags.sticky) {
        return if test_from_zero(program, flags, text) { 0 } else { -1 };
    }
    direct_match_end_stateful(program, flags, text, last_index)
}

#[inline(never)]
fn direct_match_end_stateful(program: &Program, flags: Flags, text: Gc<Str>, last_index: i64) -> i64 {
    let start = usize::try_from(last_index).unwrap_or(0);
    if let Some(bytes) = string::narrow_units(&text) {
        return find_match(program, flags, Input::Latin1(bytes), start)
            .map_or(-1, |found| i64::try_from(found.end()).unwrap_or(i64::MAX));
    }
    let (view, copy) = (OnceCell::new(), OnceCell::new());
    find_match(program, flags, subject_input(&text, program, flags, start, &view, &copy), start)
        .map_or(-1, |found| i64::try_from(found.end()).unwrap_or(i64::MAX))
}

/// The intrinsic `exec` of the plain `RegExp` `re` on the string `subject` under a
/// [`direct_plan`] its caller guarded, with that `lastIndex` (an immediate integer): writes a
/// stateful program's `lastIndex` (the match's end, or 0 for none), then the match array or
/// `null`. Nothing calls JS: no `ToString`, `lastIndex` coercion or property lookup.
///
/// # Errors
/// Allocation failures building the match array.
///
/// # Panics
/// When `re` or `subject` is not what the plan guarded.
pub fn direct_exec(rt: &mut Rt, re: Value, subject: Value, last_index: i64) -> PyResult<Value> {
    let payload = instance::field(rt, re, PROGRAM);
    let compiled = native::get::<Compiled>(&payload).expect("a guarded compiled RegExp payload");
    // No reference count: the rooted `re` holds the payload, and nothing below runs JS that
    // could replace it.
    let (program, flags) = (compiled.program(), compiled.flags);
    let text = Gc::<Str>::exact(subject).expect("a guarded string subject");
    let stateful = flags.global || flags.sticky;
    let start = if stateful { usize::try_from(last_index).unwrap_or(0) } else { 0 };
    let (view, copy) = (OnceCell::new(), OnceCell::new());
    let found = find_match(program, flags, subject_input(&text, program, flags, start, &view, &copy), start);
    if stateful {
        let end = found.as_ref().map_or(0, Found::end);
        instance::set_field(rt, re, LAST_INDEX, int_value(i64::try_from(end).unwrap_or(i64::MAX)));
    }
    let Some(found) = found else { return Ok(Value::NONE) };
    rooted(rt, 2, |rt, roots| {
        roots.set(0, subject);
        roots.set(1, re);
        let units = subject_input(&text, program, flags, start, &view, &copy);
        match_array(rt, program, flags, roots[0], units, &found)
    })
}

/// The one start a [`direct_plan`] search of a compiled payload tries, and the first units a
/// match there can begin with ([`start_reject`]).
#[derive(Clone, Copy, Debug)]
pub struct StartReject {
    /// The program's first-unit set: bit `u & 63` of word `u >> 6` for a unit `u` below 256.
    /// It lives as long as the payload (an immutable compiled program it holds).
    pub mask: &'static [u64; 4],
    /// The start is `lastIndex` (a sticky program), not 0 (a start-anchored one).
    pub sticky: bool,
}

impl StartReject {
    /// Whether no match starts with the one-byte unit `unit`.
    #[must_use]
    pub fn rejects(&self, unit: u8) -> bool {
        self.mask[usize::from(unit >> 6)] >> (unit & 63) & 1 == 0
    }
}

/// When every [`direct_plan`] search of the compiled `payload` is tried at one start (a sticky
/// program at `lastIndex`, or a start-anchored one neither global nor sticky at 0) by a
/// nonempty pattern whose first unit has a known set: that set. A one-byte subject whose unit
/// there is outside it (or that ends before it) has no match, as the search itself would find
/// first ([`regex::CompiledRegex::rejects_start`]); a trace decides that miss inline.
pub fn start_reject(payload: Value) -> Option<StartReject> {
    let compiled = native::get::<Compiled>(&payload)?;
    let program = compiled.program.get()?;
    let analysis = program.native()?.analysis();
    let sticky = compiled.flags.sticky;
    if analysis.min_len == 0 || !(sticky || analysis.anchored_start && !compiled.flags.global) {
        return None;
    }
    let mask = analysis.start_bytes.as_ref()?;
    // SAFETY: the mask is part of the program's immutable analysis, which the payload's `Arc`
    // keeps at one address for the payload's life; a caller holds the payload (a trace pins
    // it as a constant) while it reads the mask.
    let mask = unsafe { &*core::ptr::from_ref(mask) };
    Some(StartReject { mask, sticky })
}

/// The most capture positions (two per group, group 0 the whole match) a trace reads from
/// [`direct_find`]: programs with more groups keep the real match array.
pub const MATCH_POSITIONS: usize = 32;

thread_local! {
    /// [`direct_find`]'s positions, read by the calling trace right after the call.
    static FOUND_POSITIONS: core::cell::UnsafeCell<[i64; MATCH_POSITIONS]> =
        const { core::cell::UnsafeCell::new([-1; MATCH_POSITIONS]) };
}

/// What a trace needs to keep an `exec` result virtual: the number of positions
/// [`direct_find`] writes (two per group, the whole match first) and whether the program
/// has named groups (whose `groups` object only the real array holds). `None` for a
/// payload with more than [`MATCH_POSITIONS`] positions.
pub fn match_shape(payload: Value) -> Option<(usize, bool)> {
    let program = native::get::<Compiled>(&payload)?.program.get()?;
    let positions = 2 * (program.captures + 1);
    (positions <= MATCH_POSITIONS).then_some((positions, !program.names.is_empty()))
}

/// The match [`direct_exec`] makes with the compiled `payload` on `text` from the integer
/// `last_index` (ignored, as there, by a program neither global nor sticky), as positions in
/// a buffer of this thread: two per group (UTF-16 start and end, -1 for a group that did not
/// participate), the whole match first, and -1 at index 0 for no match. The buffer holds
/// them until the thread's next call; allocates no VM object, writes no VM memory and calls
/// nothing. A trace reads the positions to keep the match array virtual, materialised only
/// when it escapes ([`match_array_at`] from the same `last_index`).
///
/// # Panics
/// When `payload` is not a compiled `RegExp` payload with at most [`MATCH_POSITIONS`]
/// positions (a caller that did not check [`match_shape`]).
pub fn direct_find(payload: Value, text: Gc<Str>, last_index: i64) -> *const i64 {
    let compiled = native::get::<Compiled>(&payload).expect("a guarded compiled RegExp payload");
    let (program, flags) = (compiled.program(), compiled.flags);
    let start = if flags.global || flags.sticky { usize::try_from(last_index).unwrap_or(0) } else { 0 };
    let (view, copy) = (OnceCell::new(), OnceCell::new());
    let found = find_match(program, flags, subject_input(&text, program, flags, start, &view, &copy), start);
    FOUND_POSITIONS.with(|cell| {
        let buffer = cell.get();
        // SAFETY: this thread's buffer; no reference into it outlives this call.
        let positions = unsafe { &mut *buffer };
        match found {
            Some(found) => {
                let count = (2 * (program.captures + 1)).min(MATCH_POSITIONS);
                for (out, &at) in positions[..count].iter_mut().zip(&found.slots) {
                    *out = if at == UNSET { -1 } else { i64::try_from(at).unwrap_or(i64::MAX) };
                }
            }
            None => positions[0] = -1,
        }
        buffer.cast::<i64>().cast_const()
    })
}

/// The match array `exec` returned for the compiled `payload` on the string `subject` from
/// the boxed integer `last_index`, made again: an exit, or an escape the trace could not keep
/// virtual, materialises a [`direct_find`] result this way. The match is deterministic, so
/// it is the one the trace read; `lastIndex` is not written (the trace did that). `null`
/// when nothing matches (which a caller that saw a match never meets).
///
/// # Errors
/// Allocation failures.
pub fn match_array_at(rt: &mut Rt, payload: Value, subject: Value, last_index: Value) -> PyResult<Value> {
    let (Some(compiled), Some(text)) = (native::get::<Compiled>(&payload), Gc::<Str>::exact(subject)) else {
        return Err(rt.raise(objects::Exc::SystemError, "x2: invalid virtual RegExp match"));
    };
    let (program, flags) = (Arc::clone(compiled.program()), compiled.flags);
    let last_index = if last_index.is_int() { last_index.as_int() } else { 0 };
    let start = if flags.global || flags.sticky { usize::try_from(last_index).unwrap_or(0) } else { 0 };
    let (view, copy) = (OnceCell::new(), OnceCell::new());
    let found = find_match(&program, flags, subject_input(&text, &program, flags, start, &view, &copy), start);
    let Some(found) = found else { return Ok(Value::NONE) };
    rooted(rt, 2, |rt, roots| {
        roots.set(0, subject);
        roots.set(1, payload);
        let units = subject_input(&text, &program, flags, start, &view, &copy);
        match_array(rt, &program, flags, roots[0], units, &found)
    })
}

/// Physical field guards and immutable operands for a range-only `RegExp.test`.
pub struct RegExpTestPlan {
    /// Empty instance dictionary, then the compiled program to pin.
    pub exact_fields: [(u32, Value); 2],
    /// This field must still hold an immediate integer, even for non-global tests.
    pub index_field: u32,
    /// Immutable single-range program proved by the payload identity.
    pub predicate: RangePredicate,
}

/// Do not initialize a pending program or perform an observable `exec` lookup to record.
pub fn test_plan(rt: &Rt, re: Value) -> Option<RegExpTestPlan> {
    if !trace_readable(rt, re, false) { return None; }
    let payload = instance::field(rt, re, PROGRAM);
    let predicate = native::get::<Compiled>(&payload)?.program.get()?.predicate?;
    Some(RegExpTestPlan { exact_fields: [(DICT, Value::UNBOUND), (PROGRAM, payload)], index_field: LAST_INDEX, predicate })
}

fn cached_protocol(rt: &Rt, re: Value) -> bool {
    let ty = rt.type_of(re);
    let Some(proto) = Gc::<objects::dict::Dict>::exact(super::state_rt(rt, &super::JS_OBJECT_PROTO_KEY)) else {
        return false;
    };
    let keys = proto.keys_version.get();
    objects::attrs::existing_dict(rt, re).is_none() && !super::class_prototype::reparented(rt, ty)
        && ty.version.get() != 0 && keys != 0 && keys != objects::dict::KEYS_UNCACHEABLE
        && PROTOCOL_FREE.get() == (ty.as_ptr().addr(), ty.version.get(), keys)
}

/// What a trace runs directly on a fresh literal ([`fresh_op_plan`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FreshOp {
    /// A non-global `match` ([`fresh_match`]).
    Match,
    /// A global `replace` of positive class runs by `""` ([`fresh_delete`]).
    Delete,
    /// A global `replace` by a Latin-1 literal without `$` ([`fresh_replace`]).
    Replace,
}

/// Metadata for intrinsic matching, deletion or replacement (`op`) with a fresh literal. The
/// caller proves its initialization from its own IR. Prototype changes must still invalidate
/// the class/version and Object.prototype key guards before matching the program.
pub fn fresh_op_plan(rt: &Rt, re: Value, op: FreshOp) -> Option<(Gc<Dict>, [(u16, Value); 4])> {
    if !is_plain(rt, re) || !trace_replaceable(rt, re) {
        return None;
    }
    let cap = instance::fresh_layout(rt.type_of(re))?.capacity;
    let proto = Gc::<Dict>::exact(super::state_rt(rt, &super::JS_OBJECT_PROTO_KEY))?;
    let payload = instance::field(rt, re, PROGRAM);
    let compiled = native::get::<Compiled>(&payload)?;
    let program = compiled.program.get()?;
    let global = compiled.flags.global;
    let refused = match op {
        FreshOp::Match => global,
        FreshOp::Delete => !global || program.greedy_latin1_run_mask().is_none(),
        FreshOp::Replace => !global,
    };
    if compiled.flags.sticky || refused {
        return None;
    }
    // Compare all four initialization stores, not just the compiled payload.
    // In particular, an intervening assignment to lastIndex can have coercion
    // side effects even when matching ignores the resulting number.
    let field = |f, v| Some((u16::try_from(cap + f as usize).ok()?, v));
    Some((proto, [
        field(SOURCE, instance::field(rt, re, SOURCE))?,
        field(FLAGS, instance::field(rt, re, FLAGS))?,
        field(PROGRAM, payload)?,
        field(LAST_INDEX, int_value(0))?,
    ]))
}

/// Executes the immutable program directly for a plain fresh, non-global,
/// non-sticky literal. Neither the subject nor `lastIndex` needs coercion, and
/// all protocol lookups have already been guarded. A hit produces the ordinary
/// complete match array, including named/indices properties and capture holes.
///
/// # Safety
/// `payload` is the rooted, initialized `Compiled` of a non-global `fresh_op_plan`.
pub unsafe fn fresh_match(rt: &mut Rt, payload: Value, text: Gc<Str>) -> PyResult<Value> {
    // SAFETY: the recorder rooted the exact recipe payload.
    let compiled = unsafe { native::get_unchecked::<Compiled>(&payload) };
    let program = compiled.program.get().expect("warmed literal program");
    let (view, copy) = (OnceCell::new(), OnceCell::new());
    let units = subject_input(&text, program, compiled.flags, 0, &view, &copy);
    match find_match(program, compiled.flags, units, 0) {
        Some(found) => match_array(rt, program, compiled.flags, text.value(rt), units, &found),
        None => Ok(Value::NONE),
    }
}

/// Delete a global literal's complete positive class runs without constructing
/// its wrapper or touching `lastIndex` (the fresh value and the final value
/// are both zero). Decline before any effect on a non-short or wide string.
///
/// # Safety
/// `payload` is the rooted, initialized `Compiled` of a deletion `fresh_op_plan`.
pub unsafe fn fresh_delete(rt: &mut Rt, payload: Value, text: Gc<Str>) -> PyResult<Value> {
    let Some(bytes) = string::narrow_units(&text).filter(|b| b.len() <= 64) else {
        return Ok(Value::UNBOUND);
    };
    // SAFETY: the recorder rooted the exact recipe payload, with this run mask.
    let compiled = unsafe { native::get_unchecked::<Compiled>(&payload) };
    let mask = compiled.program.get().and_then(|p| p.greedy_latin1_run_mask()).expect("literal class runs");
    compact_deleted_bytes(rt, text.value(rt), bytes, mask)
}

/// Replace every match of a global fresh literal in the Latin-1 `text` by the Latin-1
/// `literal` without `$` ([`FreshOp::Replace`]): its `lastIndex` starts and ends at zero, so
/// only the result is observable. `UNBOUND` for a subject that is not Latin-1, before any
/// effect.
///
/// # Safety
/// `payload` is the rooted, initialized `Compiled` of a replacing `fresh_op_plan`; `literal`
/// is Latin-1 without `$`.
pub unsafe fn fresh_replace(rt: &mut Rt, payload: Value, text: Gc<Str>, literal: Gc<Str>) -> PyResult<Value> {
    let (Some(bytes), Some(literal)) = (string::narrow_units(&text), string::narrow_units(&literal)) else {
        return Ok(Value::UNBOUND);
    };
    let Ok(len) = u32::try_from(bytes.len()) else { return Ok(Value::UNBOUND) };
    // SAFETY: the recorder rooted the exact recipe payload.
    let compiled = unsafe { native::get_unchecked::<Compiled>(&payload) };
    let program = compiled.program.get().expect("warmed literal program");
    replace_latin1_spans(rt, program, false, text, bytes, len, literal)
}

/// Inputs for recording the no-separator case of a split with its default
/// limit. Guard the class, root prototype keys, empty instance dictionary and
/// compiled payload before using the pure search proof.
pub fn split_miss_plan(rt: &Rt, re: Value, text: Value) -> Option<(Gc<Dict>, u32, u32, Value)> {
    if rt.heap().alloc_observed() || !is_plain(rt, re)
        || !intrinsic_exec_version(rt, re) || !cached_protocol(rt, re)
    {
        return None;
    }
    let payload = instance::field(rt, re, PROGRAM);
    if !split_miss(payload, Gc::<Str>::exact(text)?) { return None; }
    let proto = Gc::<Dict>::exact(super::state_rt(rt, &super::JS_OBJECT_PROTO_KEY))?;
    Some((proto, DICT, PROGRAM, payload))
}

/// An immutable compiled program's prefix analysis proves absence on these
/// exact Latin-1 units. False includes unsupported encodings and possible hits.
pub fn split_miss(payload: Value, text: Gc<Str>) -> bool {
    let Some(bytes) = string::narrow_units(&text) else { return false };
    native::get::<Compiled>(&payload).and_then(|p| p.program.get())
        .is_some_and(|program| program.excludes_bytes(bytes))
}

/// The trace never warms a cache or looks up a property: every decline precedes even
/// the global reset of `lastIndex`. A plain integer field cannot run coercion code.
pub(super) fn trace_replaceable(rt: &Rt, re: Value) -> bool {
    if !last_index_field(rt, re).is_some_and(Value::is_int) || rt.heap().alloc_observed() {
        return false;
    }
    intrinsic_exec_version(rt, re) && cached_protocol(rt, re)
}

/// `[[GetOwnProperty]]` of a plain `RegExp`'s `lastIndex` while it lives in its field.
pub(super) fn own_last_index(rt: &Rt, value: Value, key: Value) -> Option<Property> {
    if !is_last_index_key(key) {
        return None;
    }
    last_index_field(rt, value).map(|index| Property::data(index, true, false, false))
}

/// The trailing field that holds the plain `RegExp` `re`'s `lastIndex` while it lives there,
/// for a trace's direct `re.lastIndex` read or store ([`own_last_index`],
/// [`store_last_index`]); `None` for another receiver or key. A property dict takes
/// `lastIndex` over and leaves the field `UNBOUND`, so a trace guards the field bound.
pub fn last_index_slot(rt: &Rt, re: Value, key: Value) -> Option<u32> {
    (is_last_index_key(key) && last_index_field(rt, re).is_some()).then_some(LAST_INDEX)
}

/// Assigns a plain `RegExp`'s `lastIndex` while it lives in its field: `false` otherwise.
pub(super) fn store_last_index(rt: &Rt, value: Value, key: Value, index: Value) -> bool {
    if !is_last_index_key(key) || last_index_field(rt, value).is_none() {
        return false;
    }
    instance::set_field(rt, value, LAST_INDEX, index);
    true
}

fn last_index_key(rt: &mut Rt) -> PyResult<Value> {
    name(rt, "lastIndex")
}

/// `ToLength(Get(re, "lastIndex"))`.
fn last_index(rt: &mut Rt, re: Value) -> PyResult<usize> {
    let value = match last_index_field(rt, re) {
        Some(value) => value,
        None => {
            let key = last_index_key(rt)?;
            get_prop(rt, re, key)?
        }
    };
    if value.is_int() {
        return Ok(usize::try_from(value.as_int()).unwrap_or(0));
    }
    let n = js_to_number(rt, value)?;
    Ok(if n.is_nan() || n <= 0.0 { 0 } else { n.min(9_007_199_254_740_991.0) as usize })
}

fn set_last_index(rt: &mut Rt, re: Value, index: usize) -> PyResult<()> {
    let value = int_value(i64::try_from(index).unwrap_or(i64::MAX));
    if last_index_field(rt, re).is_some() {
        instance::set_field(rt, re, LAST_INDEX, value);
        return Ok(());
    }
    let key = last_index_key(rt)?;
    set_prop(rt, re, key, value)
}

/// A successful match: capture slots in UTF-16 units.
struct Found {
    slots: Vec<usize>,
}

impl Found {
    fn start(&self) -> usize {
        self.slots[0]
    }

    fn end(&self) -> usize {
        self.slots[1]
    }

    fn group(&self, group: usize) -> Option<(usize, usize)> {
        let start = self.slots[2 * group];
        (start != UNSET).then(|| (start, self.slots[2 * group + 1]))
    }
}

impl Drop for Found {
    /// The next search on this thread fills these registers instead of allocating.
    fn drop(&mut self) {
        regex::recycle_captures(core::mem::take(&mut self.slots));
    }
}

/// `RegExpBuiltinExec` on the subject's units.
fn builtin_exec(rt: &mut Rt, re: Value, program: &Program, flags: Flags, units: Input<'_>) -> PyResult<Option<Found>> {
    let start = last_index(rt, re)?;
    let found = find_match(program, flags, units, start);
    update_match_index(rt, re, flags, found.as_ref())?;
    Ok(found)
}

fn find_match(program: &Program, flags: Flags, units: Input<'_>, start: usize) -> Option<Found> {
    let mut start = if flags.global || flags.sticky { start } else { 0 };
    if start > units.len() {
        return None;
    }
    // In Unicode mode an index inside a surrogate pair names the pair's character.
    if flags.full_unicode()
        && start > 0
        && start < units.len()
        && (0xDC00..0xE000).contains(&units.raw_unit(start))
        && (0xD800..0xDC00).contains(&units.raw_unit(start - 1))
    {
        start -= 1;
    }
    matcher::exec(program, units, start, flags.sticky).map(|slots| Found { slots })
}

fn update_match_index(rt: &mut Rt, re: Value, flags: Flags, found: Option<&Found>) -> PyResult<()> {
    if flags.global || flags.sticky {
        set_last_index(rt, re, found.map_or(0, Found::end))?;
    }
    Ok(())
}

fn input_string(rt: &mut Rt, input: Input<'_>, start: usize, end: usize) -> PyResult<Value> {
    if let Input::Wide(view) = input {
        string::from_utf16_units(rt, || view.units(start, end))
    } else if let Some(bytes) = input.as_bytes() {
        string::from_latin1(rt, &bytes[start..end])
    } else {
        from_utf16(rt, &input.as_u16().expect("a JS UTF-16 subject")[start..end])
    }
}

fn substring(rt: &mut Rt, units: Input<'_>, range: Option<(usize, usize)>) -> PyResult<Value> {
    match range {
        Some((start, end)) => input_string(rt, units, start, end),
        None => Ok(Value::UNDEFINED),
    }
}

/// The `groups` object of a match, or `undefined` without named groups.
fn groups_object(rt: &mut Rt, program: &Program, units: Input<'_>, found: &Found) -> PyResult<Value> {
    if program.names.is_empty() {
        return Ok(Value::UNDEFINED);
    }
    let object = properties::create(rt, Value::NONE)?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, object);
        let storage = Gc::<Dict>::downcast(object).expect("an object");
        for (group_name, indices) in &program.names {
            let range = indices.iter().find_map(|&g| found.group(g));
            let value = substring(rt, units, range)?;
            let key = new_str(rt, group_name)?;
            properties::define_data(rt, storage, key, value)?;
        }
        Ok(roots[0])
    })
}

/// The match array `exec` returns.
fn match_array(rt: &mut Rt, program: &Program, flags: Flags, subject: Value, units: Input<'_>, found: &Found) -> PyResult<Value> {
    rooted(rt, 3, |rt, roots| {
        roots.set(1, subject);
        // The named properties first, so the array is made with them in its backing (no
        // reallocation to add them), then the groups it holds.
        let groups = groups_object(rt, program, units, found)?;
        roots.set(2, groups);
        let index = int_value(i64::try_from(found.start()).unwrap_or(i64::MAX));
        let template = match_template(rt)?;
        let named = objects::dict::from_literal_template(rt, template, &[index, roots[1], roots[2]])?;
        roots.set(2, named);
        let out = list::with_js_properties(rt, program.captures + 1, roots[2])?;
        roots.set(0, out.value(rt));
        for group in 0..=program.captures {
            let value = substring(rt, units, found.group(group))?;
            list::append(rt, out, value)?;
        }
        if flags.indices {
            let pairs = index_pairs(rt, program, found)?;
            super::array_props::define_data(rt, out, "indices", pairs)?;
        }
        Ok(roots[0])
    })
}

/// The literal template of a match array's own named properties.
static MATCH_TEMPLATE: StateKey = StateKey::new("js.RegExp.match.template");

/// The shared template of a match array's `index`, `input` and `groups` properties.
fn match_template(rt: &mut Rt) -> PyResult<Gc<objects::dict::FrozenDict>> {
    let mut template = super::state_rt(rt, &MATCH_TEMPLATE);
    if template.is_unbound() {
        let keys = [name(rt, "index")?, name(rt, "input")?, name(rt, "groups")?];
        template = objects::dict::literal_template(rt, keys.into_iter())?;
        super::vm_of(rt).set_state(&MATCH_TEMPLATE, template);
    }
    Ok(Gc::<objects::dict::FrozenDict>::downcast(template).expect("match array template"))
}

/// The `indices` array of a `d`-flag match: `[start, end]` per group, with `groups`.
fn index_pairs(rt: &mut Rt, program: &Program, found: &Found) -> PyResult<Value> {
    let pairs = list::with_capacity(rt, program.captures + 1)?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, pairs.value(rt));
        let pair_of = |rt: &mut Rt, range: Option<(usize, usize)>| -> PyResult<Value> {
            match range {
                Some((start, end)) => {
                    let start = int_value(i64::try_from(start).unwrap_or(i64::MAX));
                    let end = int_value(i64::try_from(end).unwrap_or(i64::MAX));
                    list::from_slice(rt, &[start, end])
                }
                None => Ok(Value::UNDEFINED),
            }
        };
        for group in 0..=program.captures {
            let pair = pair_of(rt, found.group(group))?;
            list::append(rt, pairs, pair)?;
        }
        let groups = if program.names.is_empty() {
            Value::UNDEFINED
        } else {
            let object = properties::create(rt, Value::NONE)?;
            let storage = Gc::<Dict>::downcast(object).expect("an object");
            for (group_name, indices) in &program.names {
                let pair = pair_of(rt, indices.iter().find_map(|&g| found.group(g)))?;
                let key = new_str(rt, group_name)?;
                properties::define_data(rt, storage, key, pair)?;
            }
            object
        };
        super::array_props::define_data(rt, pairs, "groups", groups)?;
        Ok(roots[0])
    })
}

pub(super) fn regexp_exec(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let input = arg(args, 0);
    // A plain RegExp with an immediate integer `lastIndex` on a string: one check of the
    // receiver, then the step, with no `ToString`, coercion or repeated receiver checks.
    if Gc::<Str>::exact(input).is_some() && trace_step(rt, this, false).is_some() {
        let index = instance::field(rt, this, LAST_INDEX).as_int();
        return direct_exec(rt, this, input, index);
    }
    let (program, flags) = compiled(rt, this)?;
    let subject = js_to_string(rt, arg(args, 0))?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, subject);
        let text = Gc::<Str>::exact(subject).expect("ToString returns a string");
        exec_array(rt, this, &program, flags, text, &OnceCell::new(), None)
    })
}

/// The intrinsic exec, optionally reusing a match iterator's owned wide conversion.
/// Finish lastIndex coercion before borrowing the string; reacquire its units after Set.
fn exec_array(
    rt: &mut Rt, re: Value, program: &Program, flags: Flags, text: Gc<Str>,
    wide: &OnceCell<Vec<u16>>, owner: Option<&Value>,
) -> PyResult<Value> {
    let start = last_index(rt, re)?;
    let was_wide = wide.get().is_some();
    // A match iterator steps through the whole subject: one copy it keeps serves every step.
    if !was_wide && owner.is_some() && !flags.full_unicode() && string::ucs4_units(&text).is_some() {
        wide.get_or_init(|| utf16_units(text));
    }
    let view = OnceCell::new();
    let from = if flags.global || flags.sticky { start } else { 0 };
    let found = find_match(program, flags, subject_input(&text, program, flags, from, &view, wide), start);
    if !was_wide && wide.get().is_some() && let Some(owner) = owner {
        native::sync_external::<MatchIterator>(rt, owner);
    }
    update_match_index(rt, re, flags, found.as_ref())?;
    match found {
        Some(found) => {
            let subject = text.value(rt);
            let units = subject_input(&text, program, flags, from, &view, wide);
            match_array(rt, program, flags, subject, units, &found)
        }
        None => Ok(Value::NONE),
    }
}

/// Boolean-only execution from index zero. Range predicates read the VM string directly;
/// narrow subjects skip `OnceCell` / `subject_input` setup and enter the Latin-1 matcher.
#[inline]
fn test_from_zero(program: &Program, flags: Flags, text: Gc<Str>) -> bool {
    if let Some(predicate) = &program.predicate {
        return predicate.test(text);
    }
    if let Some(bytes) = string::narrow_units(&text) {
        return program.is_match_latin1(bytes, 0);
    }
    test_from_zero_wide(program, flags, text)
}

#[inline(never)]
fn test_from_zero_wide(program: &Program, flags: Flags, text: Gc<Str>) -> bool {
    let (view, copy) = (OnceCell::new(), OnceCell::new());
    program.is_match(subject_input(&text, program, flags, 0, &view, &copy), 0)
}

/// `trace_readable(rt, re, false)` established an intrinsic `exec`, an integer `lastIndex`
/// and a non-global, non-sticky program. No step here calls JS or allocates a GC object.
pub(super) fn trace_test(rt: &Rt, re: Value, subject: Value) -> Value {
    let field = instance::field(rt, re, PROGRAM);
    let compiled = native::get::<Compiled>(&field).expect("guarded RegExp");
    let text = Gc::<Str>::exact(subject).expect("guarded string");
    Value::from_bool(test_from_zero(compiled.program(), compiled.flags, text))
}

pub(super) fn regexp_test(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let input = arg(args, 0);
    if input.is_str() && trace_readable(rt, this, false) {
        return Ok(trace_test(rt, this, input));
    }
    // A global or sticky one under the same conditions, with the intrinsic `exec` it would
    // look up: its match, and `lastIndex` written in place.
    if let Some(text) = Gc::<Str>::exact(input)
        && trace_step(rt, this, true) == Some(true)
    {
        let index = instance::field(rt, this, LAST_INDEX).as_int();
        let end = direct_match_end(instance::field(rt, this, PROGRAM), text, index);
        instance::set_field(rt, this, LAST_INDEX, int_value(end.max(0)));
        return Ok(Value::from_bool(end >= 0));
    }
    if !super::is_js_object(this) {
        return Err(type_error(rt, "RegExp method called on an incompatible receiver"));
    }
    let subject = js_to_string(rt, input)?;
    rooted(rt, 2, |rt, roots| {
        roots.set(0, subject);
        // RegExpExec gets the current `exec` *after* ToString and before ToLength.
        if !plain_intrinsic_exec(rt, this)? {
            let key = name(rt, "exec")?;
            let exec = get_prop(rt, this, key)?;
            if is_callable(rt, exec) && !is_intrinsic_exec(exec, this) {
                roots.set(1, exec);
                let result = super::call_this(rt, roots[1], this, &[subject])?;
                if !result.is_none() && !super::is_js_object(result) {
                    return Err(type_error(rt, "RegExp exec method must return an object or null"));
                }
                return Ok(Value::from_bool(!result.is_none()));
            }
        }
        let (program, flags) = compiled(rt, this)?;
        // ToLength is observable even when the matcher does not use its result.
        let start = last_index(rt, this)?;
        let text = Gc::<Str>::exact(subject).expect("ToString returns a string");
        if !flags.global && !flags.sticky {
            return Ok(Value::from_bool(test_from_zero(&program, flags, text)));
        }
        let (view, copy) = (OnceCell::new(), OnceCell::new());
        let found = find_match(&program, flags, subject_input(&text, &program, flags, start, &view, &copy), start);
        update_match_index(rt, this, flags, found.as_ref())?;
        Ok(Value::from_bool(found.is_some()))
    })
}

fn regexp_to_string(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let source_key = name(rt, "source")?;
    let source = get_prop(rt, this, source_key)?;
    let mut text = vec![u16::from(b'/')];
    text.extend(units_of(rt, source)?);
    text.push(u16::from(b'/'));
    let flags_key = name(rt, "flags")?;
    let flags = get_prop(rt, this, flags_key)?;
    text.extend(units_of(rt, flags)?);
    from_utf16(rt, &text)
}

fn regexp_source(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if !is_regexp(rt, this) {
        return new_str(rt, "(?:)");
    }
    let source = utf16_units(Gc::<Str>::exact(instance::field(rt, this, SOURCE)).expect("a string"));
    from_utf16(rt, &escape_source(&source))
}

fn regexp_flags(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if !is_regexp(rt, this) {
        return new_str(rt, "");
    }
    let (_, flags) = compiled(rt, this)?;
    new_str(rt, &flags.text())
}

fn flag(rt: &mut Rt, this: Value, test: fn(Flags) -> bool) -> PyResult<Value> {
    if !is_regexp(rt, this) {
        return Ok(Value::UNDEFINED);
    }
    let (_, flags) = compiled(rt, this)?;
    Ok(Value::from_bool(test(flags)))
}

fn regexp_has_indices(rt: &mut Rt, this: Value) -> PyResult<Value> {
    flag(rt, this, |f| f.indices)
}

fn regexp_global(rt: &mut Rt, this: Value) -> PyResult<Value> {
    flag(rt, this, |f| f.global)
}

fn regexp_ignore_case(rt: &mut Rt, this: Value) -> PyResult<Value> {
    flag(rt, this, |f| f.ignore_case)
}

fn regexp_multiline(rt: &mut Rt, this: Value) -> PyResult<Value> {
    flag(rt, this, |f| f.multiline)
}

fn regexp_dot_all(rt: &mut Rt, this: Value) -> PyResult<Value> {
    flag(rt, this, |f| f.dot_all)
}

fn regexp_unicode(rt: &mut Rt, this: Value) -> PyResult<Value> {
    flag(rt, this, |f| f.unicode)
}

fn regexp_unicode_sets(rt: &mut Rt, this: Value) -> PyResult<Value> {
    flag(rt, this, |f| f.sets)
}

fn regexp_sticky(rt: &mut Rt, this: Value) -> PyResult<Value> {
    flag(rt, this, |f| f.sticky)
}

/// A `RegExp` from a `match`/`search`/`matchAll` argument: itself, or `new RegExp(value,
/// flags)`.
fn coerce_regexp(rt: &mut Rt, value: Value, flags: &str) -> PyResult<Value> {
    if is_regexp(rt, value) {
        return Ok(value);
    }
    let class = regexp_type(rt)?.value(rt);
    let flags = new_str(rt, flags)?;
    call::call(rt, class, &[value, flags], Value::NONE)
}

/// Every match of a global `re` from index 0, advancing past empty matches.
fn all_matches(rt: &mut Rt, re: Value, units: Input<'_>) -> PyResult<Vec<Found>> {
    let (program, flags) = compiled(rt, re)?;
    set_last_index(rt, re, 0)?;
    let mut out = Vec::new();
    let mut pos = 0;
    while pos <= units.len() {
        let Some(slots) = matcher::exec(&program, units, pos, flags.sticky) else { break };
        let found = Found { slots };
        pos = if found.start() == found.end() { units.advance_one(found.end(), units.len()) } else { found.end() };
        out.push(found);
    }
    Ok(out)
}

/// `subject.match(pattern)`: all matched strings for a global regexp, else the `exec`
/// result.
///
/// # Errors
/// `SyntaxError` for an invalid pattern; `lastIndex` coercion errors.
pub fn regexp_match(rt: &mut Rt, pattern: Value, subject: Value) -> PyResult<Value> {
    let re = coerce_regexp(rt, pattern, "")?;
    rooted(rt, 2, |rt, roots| {
        roots.set(0, re);
        let (program, flags) = compiled(rt, re)?;
        with_subject(rt, subject, &program, flags, |rt, subject, units| {
            if !flags.global {
                return match builtin_exec(rt, re, &program, flags, units)? {
                    Some(found) => match_array(rt, &program, flags, subject, units, &found),
                    None => Ok(Value::NONE),
                };
            }
            set_last_index(rt, re, 0)?;
            let mut spans = Vec::new();
            program.for_each_span(units, flags.sticky, |at, to| spans.push((at, to)));
            if spans.is_empty() {
                return Ok(Value::NONE);
            }
            let out = list::with_capacity(rt, spans.len())?;
            roots.set(1, out.value(rt));
            for (at, to) in spans {
                let text = input_string(rt, units, at, to)?;
                list::append(rt, out, text)?;
            }
            Ok(roots[1])
        })
    })
}

/// `subject.matchAll(pattern)`: an iterator of the match arrays of a global regexp.
///
/// # Errors
/// `TypeError` for a non-global `RegExp`; `SyntaxError` for an invalid pattern.
pub fn regexp_match_all(rt: &mut Rt, pattern: Value, subject: Value) -> PyResult<Value> {
    let re = coerce_regexp(rt, pattern, "g")?;
    rooted(rt, 3, |rt, roots| {
        roots.set(0, re);
        let program = instance::field(rt, re, PROGRAM);
        let flags = native::get::<Compiled>(&program)
            .ok_or_else(|| type_error(rt, "RegExp method called on an incompatible receiver"))?.flags;
        if !flags.global {
            return Err(type_error(rt, "String.prototype.matchAll called with a non-global RegExp argument"));
        }
        // Clone the matcher and snapshot ToLength(lastIndex) now, but don't run exec yet.
        let class = regexp_type(rt)?.value(rt);
        let flags_text = instance::field(rt, re, FLAGS);
        roots.set(1, call::call(rt, class, &[re, flags_text], Value::NONE)?);
        let start = last_index(rt, re)?;
        set_last_index(rt, roots[1], start)?;
        roots.set(2, js_to_string(rt, subject)?);
        let iter = MatchIterator {
            matcher: roots[1], subject: roots[2], flags,
            done: Cell::new(false), wide_units: OnceCell::new(),
        };
        let ty = registered(rt, &MATCH_ITERATOR_TYPE)?;
        // SAFETY: matcher and subject, the only traced edges, are held inline.
        unsafe { native::alloc_direct(rt, ty, iter) }
    })
}

/// The Python iternext slot and the body of the branded JS next. RegExpExec gets the
/// current `exec` every time, even when the iterator itself was acquired before a patch.
fn match_iterator_step(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    rooted(rt, 2, |rt, roots| {
        roots.set(0, this);
        let iter = native::get::<MatchIterator>(&this)
            .ok_or_else(|| type_error(rt, "not a RegExp String Iterator"))?;
        if iter.done.get() {
            return Ok(None);
        }
        let key = name(rt, "exec")?;
        // Skip allocating a bound method only when ordinary JS method lookup would do
        // the same. All other cases, notably getters, go through Get exactly once.
        let exec = if last_index_field(rt, iter.matcher).is_some()
            && !super::class_prototype::reparented(rt, rt.type_of(iter.matcher))
            && let Some(method) = objects::attrs::unbound_method(rt, iter.matcher, key)?
        {
            method
        } else {
            get_prop(rt, iter.matcher, key)?
        };
        let result = if is_callable(rt, exec) && !is_intrinsic_exec(exec, iter.matcher) {
            super::call_this(rt, exec, iter.matcher, &[iter.subject])?
        } else {
            // The matcher has [[RegExpMatcher]], so a non-callable exec falls back to
            // RegExpBuiltinExec. The intrinsic method itself runs that same algorithm.
            let (program, flags) = compiled(rt, iter.matcher)?;
            let text = Gc::<Str>::exact(iter.subject).expect("captured subject string");
            exec_array(rt, iter.matcher, &program, flags, text, &iter.wide_units, Some(&this))?
        };
        if result.is_none() {
            iter.done.set(true);
            return Ok(None);
        }
        if !super::is_js_object(result) {
            return Err(type_error(rt, "RegExp exec method must return an object or null"));
        }
        roots.set(1, result);
        if !iter.flags.global {
            iter.done.set(true);
        } else {
            let value = super::ops_helpers::get_elem(rt, result, int_value(0))?;
            let matched = js_to_string(rt, value)?;
            if string::len(Gc::<Str>::exact(matched).expect("ToString returns a string")) == 0 {
                let index = last_index(rt, iter.matcher)?;
                let text = Gc::<Str>::exact(iter.subject).expect("captured subject string");
                let pair = iter.flags.full_unicode() && string::utf16_code_point_at(text, index).is_some_and(|cp| cp > 0xffff);
                set_last_index(rt, iter.matcher, index + if pair { 2 } else { 1 })?;
            }
        }
        Ok(Some(result))
    })
}

fn is_intrinsic_exec(exec: Value, matcher: Value) -> bool {
    use objects::descr::{NativeEntry, native_entry};
    let def = match native_entry(exec) {
        Some(NativeEntry::Bound { def, bound }) if bound == matcher => def,
        Some(NativeEntry::Unbound { def, .. }) => def,
        _ => return false,
    };
    def.sig.is_some_and(|sig| core::ptr::eq(sig, &EXEC_SIG))
}

/// `subject.search(pattern)`: the index of the first match, or -1; `lastIndex` is kept.
///
/// # Errors
/// `SyntaxError` for an invalid pattern; `lastIndex` access errors.
pub fn regexp_search(rt: &mut Rt, pattern: Value, subject: Value) -> PyResult<Value> {
    let re = coerce_regexp(rt, pattern, "")?;
    rooted(rt, 2, |rt, roots| {
        roots.set(0, re);
        let (program, flags) = compiled(rt, re)?;
        with_subject(rt, subject, &program, flags, |rt, _, units| {
            let key = last_index_key(rt)?;
            roots.set(1, get_prop(rt, re, key)?);
            set_last_index(rt, re, 0)?;
            let found = matcher::exec(&program, units, 0, flags.sticky).map(|slots| Found { slots });
            if flags.global || flags.sticky {
                set_last_index(rt, re, found.as_ref().map_or(0, Found::end))?;
            }
            set_prop(rt, re, key, roots[1])?;
            Ok(int_value(found.map_or(-1, |found| i64::try_from(found.start()).unwrap_or(i64::MAX))))
        })
    })
}

/// Find the next separator that makes progress. In Unicode mode an empty match
/// at `start` skips one code point, not just one UTF-16 unit.
fn split_match(program: &Program, units: Input<'_>, start: usize) -> Option<Found> {
    let mut pos = start;
    while pos < units.len() {
        let found = Found { slots: matcher::exec(program, units, pos, false)? };
        if found.start() >= units.len() { break; }
        if found.end() != start { return Some(found); }
        pos = units.advance_one(found.start(), units.len());
    }
    None
}

/// Allocate one Latin-1 piece for `regexp_split`, skipping the `is_ascii` scan when the
/// source string is already known ASCII.
#[inline(always)]
fn split_latin1_piece(rt: &mut Rt, bytes: &[u8], start: usize, end: usize, ascii: bool) -> PyResult<Value> {
    let slice = &bytes[start..end];
    if ascii {
        // SAFETY: every slice of an ASCII string is ASCII.
        unsafe { string::from_ascii_unchecked(rt, slice) }
    } else {
        string::from_latin1(rt, slice)
    }
}

/// `subject.split(re)`: the pieces between the matches, with the captures in between.
///
/// # Errors
/// Allocation failures.
pub fn regexp_split(rt: &mut Rt, re: Value, subject: Value, limit: usize) -> PyResult<Value> {
    let (program, flags) = compiled(rt, re)?;
    if let Some(text) = Gc::<Str>::exact(subject) {
        if limit == 0 {
            return list::from_slice(rt, &[]);
        }
        if let (Some(bytes), Some(re_compiled)) = (string::narrow_units(&text), program.regular_nonempty_latin1()) {
            let mut stack = [(0usize, 0usize); 32];
            let mut extra = Vec::new();
            let mut count = 0usize;
            let mut oom = false;
            re_compiled.for_each_latin1_span_while(bytes, false, |at, to| {
                if count < stack.len() {
                    stack[count] = (at, to);
                } else if extra.try_reserve(1).is_ok() {
                    extra.push((at, to));
                } else {
                    oom = true;
                    return false;
                }
                count += 1;
                count < limit
            });
            if oom {
                return Err(rt.raise(objects::Exc::MemoryError, objects::ErrArg::Empty));
            }
            if count == 0 {
                return rooted(rt, 1, |rt, roots| {
                    roots.set(0, subject);
                    list::from_slice(rt, &[roots[0]])
                });
            }
            let trailing = count < limit;
            let total = count + usize::from(trailing);
            let ascii = string::is_ascii(text);
            return rooted(rt, 2, |rt, roots| {
                roots.set(0, subject);
                let out = list::with_capacity(rt, total)?;
                roots.set(1, out.value(rt));
                let mut prev = 0usize;
                for &(at, to) in stack[..count.min(stack.len())].iter().chain(&extra) {
                    let piece = split_latin1_piece(rt, bytes, prev, at, ascii)?;
                    list::append(rt, out, piece)?;
                    prev = to;
                }
                if trailing {
                    let rest = split_latin1_piece(rt, bytes, prev, bytes.len(), ascii)?;
                    list::append(rt, out, rest)?;
                }
                Ok(roots[1])
            });
        }
    }
    with_subject(rt, subject, &program, flags, |rt, subject, units| {
        if limit == 0 { return list::from_slice(rt, &[]); }
        let size = units.len();
        if size == 0 && matcher::exec(&program, units, 0, true).map(regex::recycle_captures).is_some() {
            return list::from_slice(rt, &[]);
        }
        let Some(mut found) = split_match(&program, units, 0) else {
            // Nothing separates the input. Only the array is fresh; the entire
            // immutable string is already the required element.
            return list::from_slice(rt, &[subject]);
        };
        let out = list::with_capacity(rt, limit.min(program.captures + 2))?;
        rooted(rt, 1, |rt, roots| {
            roots.set(0, out.value(rt));
            let mut start = 0;
            loop {
                let piece = input_string(rt, units, start, found.start())?;
                list::append(rt, out, piece)?;
                if list::len(out) == limit { return Ok(roots[0]); }
                for group in 1..=program.captures {
                    let value = substring(rt, units, found.group(group))?;
                    list::append(rt, out, value)?;
                    if list::len(out) == limit { return Ok(roots[0]); }
                }
                start = found.end().min(size);
                let Some(next) = split_match(&program, units, start) else { break };
                found = next;
            }
            let rest = input_string(rt, units, start, size)?;
            list::append(rt, out, rest)?;
            Ok(roots[0])
        })
    })
}

fn append_input(out: &mut Vec<u16>, input: Input<'_>, start: usize, end: usize) {
    if let Input::Wide(view) = input {
        out.extend(view.units(start, end));
    } else if let Some(bytes) = input.as_bytes() {
        out.extend(bytes[start..end].iter().copied().map(u16::from));
    } else {
        out.extend_from_slice(&input.as_u16().expect("a JS UTF-16 subject")[start..end]);
    }
}

/// `GetSubstitution`: expands `$$`, `$&`, `` $` ``, `$'`, `$n`, `$nn` and `$<name>`.
fn substitution(
    rt: &mut Rt,
    out: &mut Vec<u16>,
    template: &[u16],
    units: Input<'_>,
    found: &Found,
    captures: usize,
    groups: Value,
) -> PyResult<()> {
    let mut index = 0;
    let digit = |u: u16| (u16::from(b'0')..=u16::from(b'9')).contains(&u).then(|| usize::from(u - u16::from(b'0')));
    while index < template.len() {
        let unit = template[index];
        if unit != u16::from(b'$') || index + 1 == template.len() {
            out.push(unit);
            index += 1;
            continue;
        }
        let next = template[index + 1];
        match next {
            0x24 => {
                out.push(next);
                index += 2;
            }
            0x26 => {
                append_input(out, units, found.start(), found.end());
                index += 2;
            }
            0x60 => {
                append_input(out, units, 0, found.start());
                index += 2;
            }
            0x27 => {
                append_input(out, units, found.end().min(units.len()), units.len());
                index += 2;
            }
            0x3C if !groups.is_undefined() => {
                let Some(close) = template[index + 2..].iter().position(|&u| u == u16::from(b'>')) else {
                    out.push(unit);
                    index += 1;
                    continue;
                };
                let group_name = from_utf16(rt, &template[index + 2..index + 2 + close])?;
                let value = get_prop(rt, groups, group_name)?;
                if !value.is_undefined() {
                    out.extend(units_of(rt, value)?);
                }
                index += close + 3;
            }
            _ => {
                let Some(first) = digit(next) else {
                    out.push(unit);
                    index += 1;
                    continue;
                };
                let two = template.get(index + 2).and_then(|&u| digit(u)).map(|second| first * 10 + second);
                let (group, width) = match two {
                    Some(n) if (1..=captures).contains(&n) => (n, 2),
                    _ if (1..=captures).contains(&first) => (first, 1),
                    _ => {
                        out.push(unit);
                        index += 1;
                        continue;
                    }
                };
                if let Some((start, end)) = found.group(group) {
                    append_input(out, units, start, end);
                }
                index += 1 + width;
            }
        }
    }
    Ok(())
}

/// Join only the live prefix: the bytecode compacts private callback records in place.
pub(super) fn join_replacement(rt: &mut Rt, parts: Gc<list::List>, count: usize) -> PyResult<Value> {
    let empty = Gc::<Str>::exact(rt.shared().consts.empty_str).expect("empty string");
    // SAFETY: parts is rooted by the caller, no longer mutated, and join_utf16 on
    // these exact strings cannot call guest code.
    let items = unsafe { list::items_slice(&parts) };
    string::join_utf16(rt, empty, &items[..count])
}

/// Only builtin matcher results enter here. All execs (and lastIndex changes) have
/// finished. Building the arguments uses capture ranges, not getters on result objects.
fn replace_match_callbacks(
    rt: &mut Rt, program: &Program, units: Input<'_>, results: &[Found], subject: Value, callback: Value,
) -> PyResult<Option<Value>> {
    static DIRECT: super::selfhosted::CallbackKernel =
        super::selfhosted::CallbackKernel::new("internal:callback-replace", "replaceMatches");
    static WIDE: super::selfhosted::CallbackKernel =
        super::selfhosted::CallbackKernel::new("internal:callback-replace", "replaceWide");
    let named = !program.names.is_empty();
    let arity = program.captures + 3 + usize::from(named);
    // Ordinary arities use fixed CALL windows. For arbitrary arity the VM's own
    // unmapped arguments object has an own intrinsic iterator even if the callback
    // replaces Array.prototype[Symbol.iterator]; spreading a guest array would not.
    let wide = arity > 6;
    let body = if wide { &WIDE } else { &DIRECT };
    let Some(kernel) = body.select(rt, callback, Value::UNDEFINED, results.len())? else { return Ok(None); };
    let stride = if wide { 2 } else { arity + 1 };
    let capacity = results.len().checked_mul(stride).and_then(|n| n.checked_add(1))
        .ok_or_else(|| rt.raise(objects::Exc::MemoryError, objects::ErrArg::Empty))?;
    abi::try_rooted(rt, arity + 1, |rt, roots| {
        let parts = list::with_capacity(rt, capacity)?;
        roots.set(0, parts.value(rt));
        let mut next = 0;
        for found in results {
            let gap = input_string(rt, units, next, found.start())?;
            list::append(rt, parts, gap)?;
            for group in 0..=program.captures {
                roots.set(1 + group, substring(rt, units, found.group(group))?);
            }
            let position = int_value(i64::try_from(found.start()).unwrap_or(i64::MAX));
            roots.set(program.captures + 2, position);
            roots.set(program.captures + 3, subject);
            if named {
                roots.set(arity, groups_object(rt, program, units, found)?);
            }
            if wide {
                let args = super::arguments::original_arguments(rt, &roots[1..])?;
                list::append(rt, parts, args)?;
            } else {
                list::extend_from_slice(rt, parts, &roots[1..])?;
            }
            next = found.end();
        }
        let tail = input_string(rt, units, next, units.len())?;
        list::append(rt, parts, tail)?;
        if wide {
            kernel.call(rt, &[callback, roots[0]])?;
        } else {
            kernel.call(rt, &[callback, roots[0], int_value(arity as i64)])?;
        }
        join_replacement(rt, parts, results.len() * 2 + 1).map(Some)
    }).map_err(|_| rt.raise(objects::Exc::MemoryError, objects::ErrArg::Empty))?
}

/// The empty global replacement of positive class runs, for a short Latin-1
/// input. Span boundaries are not observable. Write a candidate at the output
/// cursor, advancing it only for a surviving byte: one scan, at most one copy,
/// and no staging allocation (including the unchanged/all-deleted outcomes).
fn compact_deleted_bytes(rt: &mut Rt, subject: Value, bytes: &[u8], remove: &[u64; 4]) -> PyResult<Value> {
    use core::mem::MaybeUninit;
    let mut scratch = [MaybeUninit::<u8>::uninit(); u64::BITS as usize];
    let slots = &mut scratch[..bytes.len()];
    let mut count = 0usize;
    for &b in bytes {
        // SAFETY: before processing byte i, at most i bytes have survived.
        unsafe { slots.get_unchecked_mut(count) }.write(b);
        count += usize::from(remove[usize::from(b >> 6)] & (1_u64 << (b & 63)) == 0);
    }
    if count == bytes.len() { return Ok(subject); }
    // SAFETY: the surviving bytes were initialized consecutively, in source order.
    let kept = unsafe { core::slice::from_raw_parts(scratch.as_ptr().cast::<u8>(), count) };
    string::from_latin1(rt, kept)
}

/// The global replacement of every match in a Latin-1 `subject` of `len` units by a
/// Latin-1 `literal` without `$`. Collect the changed spans, then write the result once
/// at its exact length: no staging copy of the whole subject.
fn replace_latin1_spans(
    rt: &mut Rt, program: &Program, sticky: bool, subject: Gc<Str>, bytes: &[u8], len: u32, literal: &[u8],
) -> PyResult<Value> {
    // The first spans stay on the stack: a short subject needs no allocation for them.
    let mut first = [[0u32; 2]; 32];
    let mut more: Vec<[u32; 2]> = Vec::new();
    let mut count = 0;
    let mut removed = 0;
    program.for_each_span(Input::Latin1(bytes), sticky, |at, to| {
        // A run already equal to the replacement needs no copy.
        // The next changed span will include it in its prefix.
        if &bytes[at..to] == literal { return; }
        removed += to - at;
        // Both ends are at most `len`, a `u32`.
        let span = [at, to].map(|end| u32::try_from(end).unwrap_or(len));
        match first.get_mut(count) {
            Some(slot) => *slot = span,
            None => more.push(span),
        }
        count += 1;
    });
    if count == 0 { return Ok(subject.value(rt)); }
    let spans = first[..count.min(first.len())].iter().chain(&more);
    let size = literal.len().checked_mul(count).and_then(|added| (bytes.len() - removed).checked_add(added))
        .ok_or_else(|| rt.raise(objects::Exc::MemoryError, objects::ErrArg::Empty))?;
    // A flagged subject needs no scan: the result holds its bytes and the literal.
    let known_ascii = string::is_ascii(subject);
    let fill = |out: &mut [core::mem::MaybeUninit<u8>]| {
        let mut written = 0;
        // Pieces between nearby matches are short: copy them inline, not by a library call.
        let mut put = |piece: &[u8]| {
            let target = &mut out[written..written + piece.len()];
            // SAFETY: `target` is `piece.len()` writable bytes of the unpublished result,
            // which shares no memory with the subject or the literal.
            unsafe { objects::layout::copy_bytes(piece.as_ptr(), target.as_mut_ptr().cast(), piece.len()) };
            written += piece.len();
        };
        let mut next = 0;
        let mut ascii = literal.is_ascii();
        for &[at, to] in spans {
            let kept = &bytes[next..at as usize];
            ascii &= known_ascii || kept.is_ascii();
            put(kept);
            put(literal);
            next = to as usize;
        }
        let tail = &bytes[next..];
        ascii &= known_ascii || tail.is_ascii();
        put(tail);
        ascii
    };
    // SAFETY: the kept runs between spans and one literal per span partition the output,
    // `size` units in all, each written once in order. The flag describes exactly those units.
    unsafe { string::from_latin1_fill(rt, size, fill) }
}

/// [`regexp_replace`] of a plain `RegExp` neither global nor sticky, with an immediate integer
/// `lastIndex` (read, and ignored, without a call; not written), on a one-byte string by a
/// one-byte literal without `$`: the first match's units replaced in one allocation, or the
/// subject itself. Borrows the program from the payload (`re`, held by the caller, keeps it)
/// and coerces nothing. `None`, with nothing done, for any other call.
fn replace_first_literal(rt: &mut Rt, re: Value, subject: Value, replacement: Value) -> Option<PyResult<Value>> {
    let (text, literal) = (Gc::<Str>::exact(subject)?, Gc::<Str>::exact(replacement)?);
    if !last_index_field(rt, re)?.is_int() {
        return None;
    }
    let payload = instance::field(rt, re, PROGRAM);
    let compiled = native::get::<Compiled>(&payload)?;
    let flags = compiled.flags;
    if flags.global || flags.sticky {
        return None;
    }
    let program = compiled.program.get()?;
    let (bytes, literal) = (string::narrow_units(&text)?, string::narrow_units(&literal)?);
    if literal.contains(&b'$') {
        return None;
    }
    let Some(found) = find_match(program, flags, Input::Latin1(bytes), 0) else { return Some(Ok(subject)) };
    let (start, end) = (found.start(), found.end());
    drop(found);
    if &bytes[start..end] == literal {
        return Some(Ok(subject));
    }
    let (prefix, suffix) = (&bytes[..start], &bytes[end..]);
    let Some(size) = (bytes.len() - (end - start)).checked_add(literal.len()) else {
        return Some(Err(rt.raise(objects::Exc::MemoryError, objects::ErrArg::Empty)));
    };
    // SAFETY: the three slices partition the output and contain all its bytes; the flag
    // describes exactly those units. The subject and literal stay live in the caller, and the
    // collector does not move their payloads.
    Some(unsafe {
        string::from_latin1_fill(rt, size, |out| {
            let (a, rest) = out.split_at_mut(prefix.len());
            let (b, c) = rest.split_at_mut(literal.len());
            a.write_copy_of_slice(prefix);
            b.write_copy_of_slice(literal);
            c.write_copy_of_slice(suffix);
            prefix.is_ascii() && literal.is_ascii() && suffix.is_ascii()
        })
    })
}

/// `subject.replace(re, replacement)` / `replaceAll`.
///
/// # Errors
/// `TypeError` for `replaceAll` with a non-global `RegExp`; the replacer's exceptions.
pub fn regexp_replace(rt: &mut Rt, re: Value, subject: Value, replacement: Value, all: bool) -> PyResult<Value> {
    if !all && let Some(result) = replace_first_literal(rt, re, subject, replacement) {
        return result;
    }
    let (program, flags) = compiled(rt, re)?;
    if all && !flags.global {
        return Err(type_error(rt, "replaceAll must be called with a global RegExp"));
    }
    rooted(rt, 4, |rt, roots| {
        roots.set(0, re);
        roots.set(1, subject);
        roots.set(2, replacement);
        with_subject(rt, subject, &program, flags, |rt, subject, units| {
            let functional = is_callable(rt, replacement);
            if !functional {
                let value = js_to_string(rt, replacement)?;
                roots.set(2, value);
                let text = Gc::<Str>::exact(value).expect("ToString returns a string");
                if let (Some(bytes), Some(literal)) = (units.as_bytes(), string::narrow_units(&text))
                    && !literal.contains(&b'$')
                {
                    if !flags.global {
                        let Some(found) = builtin_exec(rt, re, &program, flags, units)? else {
                            return Ok(subject);
                        };
                        let (start, end) = (found.start(), found.end());
                        if &bytes[start..end] == literal { return Ok(subject); }
                        let (prefix, suffix) = (&bytes[..start], &bytes[end..]);
                        let size = (bytes.len() - (end - start)).checked_add(literal.len())
                            .ok_or_else(|| rt.raise(objects::Exc::MemoryError, objects::ErrArg::Empty))?;
                        // SAFETY: the three slices partition the output and contain all
                        // its bytes. The flag describes exactly those retained units.
                        return unsafe { string::from_latin1_fill(rt, size, |out| {
                            let (a, rest) = out.split_at_mut(prefix.len());
                            let (b, c) = rest.split_at_mut(literal.len());
                            a.write_copy_of_slice(prefix);
                            b.write_copy_of_slice(literal);
                            c.write_copy_of_slice(suffix);
                            prefix.is_ascii() && literal.is_ascii() && suffix.is_ascii()
                        }) };
                    }
                    set_last_index(rt, re, 0)?;
                    if literal.is_empty() && bytes.len() <= u64::BITS as usize {
                        if !flags.sticky && let Some(mask) = program.greedy_latin1_run_mask() {
                            return compact_deleted_bytes(rt, subject, bytes, mask);
                        }
                        // One bit per input unit gives the exact output length and
                        // retained spans without a heap-allocated staging string.
                        let mut removed = 0u64;
                        program.for_each_span(units, flags.sticky, |at, to| {
                            if at != to { removed |= (u64::MAX >> (64 - (to - at))) << at; }
                        });
                        if removed == 0 { return Ok(subject); }
                        let len = bytes.len() - removed.count_ones() as usize;
                        // SAFETY: each nonremoved source byte is copied exactly once,
                        // into successive disjoint slots; these account for `len`.
                        return unsafe { string::from_latin1_fill(rt, len, |out| {
                            let mut written = 0;
                            let mut start = 0;
                            let mut ascii = true;
                            while removed != 0 {
                                let keep = removed.trailing_zeros() as usize;
                                let chunk = &bytes[start..start + keep];
                                out[written..written + keep].write_copy_of_slice(chunk);
                                ascii &= chunk.is_ascii();
                                written += keep;
                                removed >>= keep;
                                let drop = removed.trailing_ones() as usize;
                                start += keep + drop;
                                removed = removed.checked_shr(drop as u32).unwrap_or(0);
                            }
                            let tail = &bytes[start..];
                            out[written..].write_copy_of_slice(tail);
                            ascii && tail.is_ascii()
                        }) };
                    }
                    if let Ok(len) = u32::try_from(bytes.len()) {
                        let text = Gc::<Str>::exact(subject).expect("ToString returns a string");
                        return replace_latin1_spans(rt, &program, flags.sticky, text, bytes, len, literal);
                    }
                }
            }
            let results = if flags.global {
                all_matches(rt, re, units)?
            } else {
                builtin_exec(rt, re, &program, flags, units)?.into_iter().collect()
            };
            if results.is_empty() { return Ok(subject); }
            if flags.global && functional
                && let Some(result) = replace_match_callbacks(rt, &program, units, &results, subject, replacement)?
            {
                return Ok(result);
            }
            // Coercion occurred before matching, but a miss needn't copy the
            // replacement into UTF-16 just to return the original subject.
            let template = if functional { Vec::new() } else {
                utf16_units(Gc::<Str>::exact(roots[2]).expect("rooted replacement string"))
            };
            let callback =
                if functional { Some(super::callback::Callback::new(rt, replacement, Value::UNDEFINED)?) } else { None };
            let mut out = Vec::with_capacity(units.len());
            let mut next = 0;
            for found in &results {
                let position = found.start().min(units.len());
                let groups = groups_object(rt, &program, units, found)?;
                roots.set(3, groups);
                if position >= next { append_input(&mut out, units, next, position); }
                if let Some(callback) = &callback {
                    let groups = roots[3];
                    let count = program.captures + 3 + usize::from(!groups.is_undefined());
                    let result = abi::try_rooted(rt, count, |rt, args| {
                        for group in 0..=program.captures {
                            args.set(group, substring(rt, units, found.group(group))?);
                        }
                        args.set(program.captures + 1, int_value(i64::try_from(position).unwrap_or(i64::MAX)));
                        args.set(program.captures + 2, subject);
                        if !groups.is_undefined() { args.set(program.captures + 3, groups); }
                        callback.call(rt, args)
                    }).map_err(|_| rt.raise(objects::Exc::MemoryError, objects::ErrArg::Empty))??;
                    if position >= next { out.extend(units_of(rt, result)?); }
                } else if position >= next {
                    substitution(rt, &mut out, &template, units, found, program.captures, roots[3])?;
                }
                if position >= next {
                    next = found.end().max(position);
                }
            }
            append_input(&mut out, units, next, units.len());
            from_utf16(rt, &out)
        })
    })
}
