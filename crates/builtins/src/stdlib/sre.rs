//! CPython 3.15 SRE bytecode, pattern objects, matches and replacement templates.

use core::cell::{Cell, RefCell};

use abi::Value;
use objects::runtime::try_rooted;
use objects::layout::Fields;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, attribute, buffer, bytes,
    call, compare, dict, hashing, instance, int, intern, list, native, number, repr, seqiter,
    string, tuple,
};
use regex::hir::UNSET;
use vm::{TypeKey, VmThread};

mod engine;
mod jit;
mod prefix;
mod source;
mod validate;
use engine::{Hit, Mode};

/// Registry identity of `re.Pattern`.
pub static PATTERN_TYPE: TypeKey = TypeKey::new("re.Pattern");
/// Registry identity of `re.Match`.
pub static MATCH_TYPE: TypeKey = TypeKey::new("re.Match");
/// Registry identity of `_sre.SRE_Scanner`.
pub static SCANNER_TYPE: TypeKey = TypeKey::new("_sre.SRE_Scanner");
static STREAM_TYPE: TypeKey = TypeKey::new("_sre.SRE_Stream");
/// Registry identity of the private replacement-template type.
pub static TEMPLATE_TYPE: TypeKey = TypeKey::new("_sre.SRE_Template");
/// Private registered namespace holding the module's lazily resolved template compiler.
pub static STATE_TYPE: TypeKey = TypeKey::new("_sre._State");

const P_PATTERN: usize = 0;
const P_FLAGS: usize = 1;
const P_GROUPS: usize = 2;
const P_GROUPINDEX: usize = 3;
const P_INDEXGROUP: usize = 4;
const M_PATTERN: usize = 0;
const M_STRING: usize = 1;
/// The `regs` tuple once it was asked for; unbound until then.
const M_REGS: usize = 2;
const S_PATTERN: usize = 0;
const S_STRING: usize = 1;
const S_POS: usize = 2;
const S_ENDPOS: usize = 3;
const S_CURRENT: usize = 4;
const S_ADVANCE: usize = 5;
const S_DONE: usize = 6;
const S_BUSY: usize = 7;
const S_EXPORT: usize = 8;
const STREAM_PATTERN: usize = 0;

struct PatternData {
    code: Vec<u32>,
    code_hash: i64,
    /// Capture groups, as in the `P_GROUPS` field.
    groups: usize,
    /// Whether the `P_PATTERN` field is a `str`; `None` for a pattern compiled without source.
    text: Option<bool>,
    prefix: Option<prefix::Prefix>,
    /// Lazily built JIT-backed regex engine (translated from validated SRE bytecode).
    jit: std::sync::OnceLock<Option<regex::CompiledRegex>>,
    /// The SRE steps matches have taken, towards preparing [`Self::jit`] (`regex::tier`).
    warmup: regex::tier::Warmup,
}

// SAFETY: the bytecode, prefix, and CompiledRegex own only scalar/native Rust storage, with no GC edges.
unsafe impl native::NativeObject for PatternData {
    fn external_bytes(&self) -> usize {
        self.code.capacity() * size_of::<u32>()
            + self
                .prefix
                .as_ref()
                .map_or(0, prefix::Prefix::external_bytes)
    }
}

#[derive(Clone, Copy)]
struct Code<'a>(&'a [u32]);
impl Code<'_> {
    const fn len(self) -> usize {
        self.0.len()
    }

    fn get(self, index: usize) -> Option<u32> {
        self.0.get(index).copied()
    }

    // Validation bounds the leading INFO block; its contents are only hints.
    fn entry(self) -> usize {
        if self.get(0) == Some(14) {
            1 + self.0[1] as usize
        } else {
            0
        }
    }
}

struct StreamData {
    cursor: RefCell<regex::RegexStream>,
    // _sre.compile(None, ...) has no declared subject kind. Pin it on the first push.
    untyped_bytes: Cell<Option<bool>>,
}

// SAFETY: the stream owns only native program and cursor state. Its pattern edge
// lives in the traced STREAM_PATTERN field, and chunks are never retained.
unsafe impl native::NativeObject for StreamData {
    fn external_bytes(&self) -> usize {
        // The cursor allocates its entire workspace at construction.
        self.cursor.borrow().external_bytes()
    }
}

fn compiled(value: &Value) -> &PatternData {
    native::get(value).expect("compiled Pattern payload")
}

/// The payload of a `re.Match` whose marks are inline: its offsets and the bounds searched.
struct Matched {
    hit: Hit,
    pos: usize,
    endpos: usize,
}

/// The payload of a `re.Match` whose marks own heap memory, which the collector releases.
struct SpilledMatch(Matched);

// SAFETY: scalar offsets only, with no Python references; `make_match` gives this payload
// only inline marks, so it owns no memory and needs no destructor.
unsafe impl native::NativeObject for Matched {}

// SAFETY: scalar offsets and a boxed slice of them. It has no Python references, and its
// destructor only releases its own Rust allocation.
unsafe impl native::NativeObject for SpilledMatch {
    fn external_bytes(&self) -> usize {
        self.0.hit.marks.external_bytes()
    }
}

fn match_data(value: &Value) -> &Matched {
    native::get::<Matched>(value)
        .or_else(|| native::get::<SpilledMatch>(value).map(|spilled| &spilled.0))
        .expect("native Match payload")
}

fn matched(value: &Value) -> &Hit {
    &match_data(value).hit
}

fn group_count(hit: &Hit) -> usize {
    hit.marks.as_slice().len() / 2 + 1
}

fn hit_span(hit: &Hit, index: usize) -> (i64, i64) {
    if index == 0 {
        return (hit.start as i64, hit.end as i64);
    }
    let marks = hit.marks.as_slice();
    match (marks[(index - 1) * 2], marks[(index - 1) * 2 + 1]) {
        (UNSET, _) | (_, UNSET) => (-1, -1),
        (start, end) => (start as i64, end as i64),
    }
}

// An export pins an address, not its contents. Keep only that address across polls;
// each byte borrow ends before anything can run Python or drop the GIL.
enum Subject {
    Text(Gc<string::Str>),
    Bytes(Gc<bytes::Bytes>),
    Export(*const [u8]),
}
impl Subject {
    fn len(&self) -> usize {
        match self {
            Self::Text(value) => string::len(*value),
            Self::Bytes(value) => bytes::as_bytes(value).len(),
            Self::Export(span) => span.len(),
        }
    }
    fn at(&self, index: usize) -> u32 {
        match self {
            Self::Text(value) => string::code_point_at(*value, index),
            Self::Bytes(value) => u32::from(bytes::as_bytes(value)[index]),
            Self::Export(span) => {
                assert!(index < span.len());
                // SAFETY: with_subject pins this contiguous span. This scalar load
                // runs under the GIL and leaves no reference into mutable storage.
                u32::from(unsafe { *span.cast::<u8>().add(index) })
            }
        }
    }
    fn narrow<'a>(&'a self, _rt: &'a Rt) -> Option<&'a [u8]> {
        match self {
            Self::Text(value) => string::narrow_units(value),
            Self::Bytes(value) => Some(bytes::as_bytes(value)),
            // SAFETY: rooted export, held GIL. Borrowing the runtime prevents a
            // poll/callback while a search window references the exporter.
            Self::Export(span) => Some(unsafe { &**span }),
        }
    }

    const fn is_bytes(&self) -> bool {
        !matches!(self, Self::Text(_))
    }
    fn slice(&self, rt: &mut Rt, start: usize, end: usize) -> PyResult<Value> {
        match self {
            Self::Text(value) => string::substring(rt, *value, start, end),
            Self::Bytes(value) => {
                let source = value.value(rt);
                if start == 0 && end == bytes::as_bytes(value).len() {
                    Ok(source)
                } else {
                    bytes::from_bytes(rt, &bytes::as_bytes(value)[start..end])
                }
            }
            Self::Export(span) => {
                assert!(start <= end && end <= span.len());
                bytes::from_fn(rt, end - start, |out| {
                    // SAFETY: only the address is retained across allocation. The
                    // output is unpublished; the source remains pinned and in bounds.
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            span.cast::<u8>().add(start),
                            out.as_mut_ptr(),
                            out.len(),
                        );
                    }
                })
            }
        }
    }
}

fn direct_subject(rt: &Rt, value: Value) -> Option<Subject> {
    if let Some(text) = Gc::<string::Str>::downcast(value) {
        Some(Subject::Text(text))
    } else if rt.is_exact(value, BuiltinType::Bytes) {
        Some(Subject::Bytes(
            Gc::<bytes::Bytes>::downcast(value).expect("bytes"),
        ))
    } else {
        None
    }
}

fn subject_type_error(rt: &mut Rt, value: Value) -> objects::Raised {
    rt.raise(
        Exc::TypeError,
        format!(
            "expected string or bytes-like object, got '{}'",
            rt.type_name(value)
        ),
    )
}

fn with_subject(
    rt: &mut Rt,
    value: Value,
    body: impl FnOnce(&mut Rt, &Subject) -> PyResult<Value>,
) -> PyResult<Value> {
    if let Some(input) = direct_subject(rt, value) {
        return body(rt, &input);
    }
    try_rooted(rt, 1, |rt, roots| {
        let mut acquired = false;
        let result = buffer::with_contiguous_export(rt, value, |rt, span| {
            acquired = true;
            // __release_buffer__ may collect before the helper returns.
            roots.set(0, body(rt, &Subject::Export(span))?);
            Ok(())
        });
        if result.is_err() && !acquired && !rt.pending_matches(Exc::MemoryError) {
            rt.clear_exception();
            return Err(subject_type_error(rt, value));
        }
        result?;
        Ok(roots[0])
    })
}

fn fields(rt: &Rt, this: Value) -> Fields {
    // Patterns, matches and streams are native payloads: their fields need no family dispatch.
    match Gc::<native::Native>::downcast(this) {
        Some(object) => object.fields(),
        None => rt.fields(this).expect("SRE instance"),
    }
}
fn field(rt: &Rt, this: Value, index: usize) -> Value {
    fields(rt, this).get(index)
}
fn set(rt: &Rt, this: Value, index: usize, value: Value) {
    fields(rt, this).set(rt, index, value);
}
fn integer(value: Value) -> usize {
    int::to_i64(value).expect("SRE integer field") as usize
}
const fn boolean(value: bool) -> Value {
    if value { Value::TRUE } else { Value::FALSE }
}
fn new(rt: &mut Rt, key: &'static TypeKey) -> PyResult<Value> {
    // SAFETY: every SRE native function is called by the VM owning this runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm.registered_type(key).expect("SRE initialized");
    instance::new(&mut vm.rt, ty)
}

fn bind<const N: usize>(
    rt: &mut Rt,
    name: &str,
    args: &[Value],
    names: Value,
    parameters: [&str; N],
    required: usize,
) -> PyResult<[Value; N]> {
    let keys = Gc::<tuple::Tuple>::downcast(names);
    let keywords = keys.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if args.len() > N {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes at most {N} arguments ({} given)",
                args.len()
            ),
        ));
    }
    let mut result = Value::padded::<N>(&args[..positional]);
    for i in 0..keywords {
        let key = tuple::item(keys.expect("keywords"), i);
        let key = Gc::<string::Str>::downcast(key).expect("keyword string");
        let Some(index) = parameters
            .iter()
            .position(|parameter| string::code_points(key).eq(parameter.bytes().map(u32::from)))
        else {
            return Err(rt.raise(
                Exc::TypeError,
                format!("{name}() got an unexpected keyword argument '{}'", *key),
            ));
        };
        if result[index] != Value::MISSING {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for {name}() given by name ('{}') and position ({})",
                    parameters[index],
                    index + 1
                ),
            ));
        }
        result[index] = args[positional + i];
    }
    for i in 0..required {
        if result[i] == Value::MISSING {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() missing required argument '{}' (pos {})",
                    parameters[i],
                    i + 1
                ),
            ));
        }
    }
    Ok(result)
}

fn subject_mismatch(pattern: &PatternData, is_bytes: bool) -> Option<&'static str> {
    match (pattern.text?, is_bytes) {
        (true, true) => Some("cannot use a string pattern on a bytes-like object"),
        (false, false) => Some("cannot use a bytes pattern on a string-like object"),
        _ => None,
    }
}

fn pattern_stream(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let data = compiled(&this);
    let groups = data.groups;
    let stream = data
        .jit
        .get_or_init(|| jit::compile_sre(Code(&data.code), groups))
        .as_ref()
        .and_then(|regex| regex.stream(false))
        .ok_or_else(|| {
            rt.raise(
                Exc::NotImplementedError,
                "pattern does not support streaming search",
            )
        })?;
    // SAFETY: this method runs in the VM owning the runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm.registered_type(&STREAM_TYPE).expect("SRE initialized");
    let result = native::alloc(
        &mut vm.rt,
        ty,
        StreamData {
            cursor: RefCell::new(stream),
            untyped_bytes: Cell::new(None),
        },
    )?;
    set(&vm.rt, result, STREAM_PATTERN, this);
    Ok(result)
}

fn stream_push(rt: &mut Rt, this: Value, chunk: Value) -> PyResult<Value> {
    let pattern = field(rt, this, STREAM_PATTERN);
    // Acquisition and release can call Python (including push on this same stream).
    // Borrow the cursor only inside the native-only interval between them.
    with_checked_subject(rt, compiled(&pattern), chunk, |rt, subject| {
        let data = native::get::<StreamData>(&this).expect("SRE stream");
        if field(rt, pattern, P_PATTERN).is_none() {
            let bytes = subject.is_bytes();
            match data.untyped_bytes.get() {
                Some(kind) if kind != bytes => {
                    return Err(rt.raise(Exc::TypeError, "cannot mix str and bytes-like chunks"));
                }
                None => data.untyped_bytes.set(Some(bytes)),
                Some(_) => {}
            }
        }
        let mut cursor = data.cursor.borrow_mut();
        match subject {
            Subject::Text(text) => {
                // Dispatch once per chunk. UCS-2 units are Python code points, not UTF-16.
                if let Some(units) = string::narrow_units(text) {
                    cursor.push_bytes(units);
                } else if let Some(units) = string::ucs2_units(text) {
                    cursor.push_points(units.iter().copied().map(u32::from));
                } else {
                    let units = string::ucs4_units(text).expect("wide Python str");
                    cursor.push_points(units.iter().copied());
                }
            }
            Subject::Bytes(_) | Subject::Export(_) => {
                cursor.push_bytes(subject.narrow(rt).expect("bytes-like subject"));
            }
        }
        Ok(Value::NONE)
    })
}

fn stream_matched(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    let data = native::get::<StreamData>(&this).expect("SRE stream");
    Ok(boolean(data.cursor.borrow().matched()))
}

fn with_checked_subject(
    rt: &mut Rt,
    pattern: &PatternData,
    value: Value,
    body: impl FnOnce(&mut Rt, &Subject) -> PyResult<Value>,
) -> PyResult<Value> {
    with_subject(rt, value, |rt, input| {
        if let Some(message) = subject_mismatch(pattern, input.is_bytes()) {
            return Err(rt.raise(Exc::TypeError, message));
        }
        body(rt, input)
    })
}

fn bounds(rt: &mut Rt, pos: Value, endpos: Value) -> PyResult<(usize, usize)> {
    let pos = if pos == Value::MISSING {
        0
    } else {
        number::index_isize(rt, pos, Some(Exc::OverflowError))?
    };
    let end = if endpos == Value::MISSING {
        isize::MAX
    } else {
        number::index_isize(rt, endpos, Some(Exc::OverflowError))?
    };
    Ok((pos.max(0) as usize, end.max(0) as usize))
}

/// Whether `pattern` matches `input` in `pos..end`, with the match in `hit`.
#[expect(
    clippy::too_many_arguments,
    reason = "SRE entry state is explicit and has no heap values"
)]
#[inline]
fn execute(
    rt: &mut Rt,
    pattern: &PatternData,
    input: &Subject,
    pos: usize,
    end: usize,
    mode: Mode,
    advance: bool,
    hit: &mut Hit,
) -> PyResult<bool> {
    // SAFETY: the native caller's runtime is the prefix of its VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    engine::run(vm, pattern, input, pos, end, mode, advance, hit)
}

fn make_match(
    rt: &mut Rt,
    pattern: Value,
    source: Value,
    pos: usize,
    end: usize,
    hit: Hit,
) -> PyResult<Value> {
    // SAFETY: this native method runs on its interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm.registered_type(&MATCH_TYPE).expect("SRE initialized");
    let data = Matched {
        hit,
        pos,
        endpos: end,
    };
    let result = if data.hit.marks.is_inline() {
        // SAFETY: the payload has no edges, and with inline marks it owns no memory, now
        // or later (nothing mutates a match), so it needs no release.
        unsafe { native::alloc_uninit_unreleased_direct(&mut vm.rt, ty, data) }?
    } else {
        // SAFETY: the payload has no edges.
        unsafe { native::alloc_direct(&mut vm.rt, ty, SpilledMatch(data)) }?
    };
    let fields = fields(&vm.rt, result);
    fields.set(&vm.rt, M_PATTERN, pattern);
    fields.set(&vm.rt, M_STRING, source);
    Ok(result)
}

fn pair(rt: &mut Rt, start: i64, end: i64) -> PyResult<Value> {
    let a = int::from_i64(rt, start)?;
    let b = int::from_i64(rt, end)?;
    tuple::from_slice(rt, &[a, b])
}

fn pattern_run(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
    name: &str,
    mode: Mode,
) -> PyResult<Value> {
    let [source, pos, end] = bind(rt, name, args, names, ["string", "pos", "endpos"], 1)?;
    let (pos, end) = bounds(rt, pos, end)?;
    let data = compiled(&this);
    with_checked_subject(rt, data, source, |rt, input| {
        let (pos, end) = (pos.min(input.len()), end.min(input.len()));
        let mut hit = Hit::EMPTY;
        if execute(rt, data, input, pos, end, mode, false, &mut hit)? {
            make_match(rt, this, source, pos, end, hit)
        } else {
            Ok(Value::NONE)
        }
    })
}
/// `prefixmatch`, which `match` aliases (argument errors name `prefixmatch`).
fn pattern_prefixmatch(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    pattern_run(rt, this, args, names, "prefixmatch", Mode::Match)
}
fn pattern_fullmatch(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    pattern_run(rt, this, args, names, "fullmatch", Mode::FullMatch)
}
fn pattern_search(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    pattern_run(rt, this, args, names, "search", Mode::Search)
}

fn trace_pattern_run(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
    mode: Mode,
) -> Option<PyResult<Value>> {
    let (&source, bounds) = args.split_first()?;
    if !names.is_none() || bounds.len() > 2 || !bounds.iter().all(|arg| arg.is_int()) {
        return None;
    }
    // Other buffer exporters or index operands can call Python.
    let input = direct_subject(rt, source)?;
    let data = compiled(&this);
    if let Some(message) = subject_mismatch(data, input.is_bytes()) {
        return Some(Err(rt.raise(Exc::TypeError, message)));
    }
    let bound = |index, default| {
        bounds
            .get(index)
            .map_or(default, |arg: &Value| arg.as_int().max(0) as usize)
            .min(input.len())
    };
    let (pos, end) = (bound(0, 0), bound(1, input.len()));
    // SAFETY: as in `execute`, the runtime is the prefix of its owning VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let mut hit = Hit::EMPTY;
    Some(
        match engine::trace_run(vm, data, &input, pos, end, mode, &mut hit)? {
            Ok(true) => make_match(rt, this, source, pos, end, hit),
            Ok(false) => Ok(Value::NONE),
            Err(raised) => Err(raised),
        },
    )
}

fn scanner_bounds(rt: &Rt, result: Value, pos: usize, end: usize) {
    let pos = Value::int(pos as i64).expect("position");
    set(rt, result, S_POS, pos);
    set(rt, result, S_CURRENT, pos);
    set(
        rt,
        result,
        S_ENDPOS,
        Value::int(end as i64).expect("position"),
    );
    set(rt, result, S_ADVANCE, Value::FALSE);
    set(rt, result, S_DONE, Value::FALSE);
    set(rt, result, S_BUSY, Value::FALSE);
}

enum ScannerResult {
    Scanner,
    Iterator,
}

fn make_scanner(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
    output: ScannerResult,
) -> PyResult<Value> {
    let name = match output {
        ScannerResult::Scanner => "scanner",
        ScannerResult::Iterator => "finditer",
    };
    let [source, pos, end] = bind(rt, name, args, names, ["string", "pos", "endpos"], 1)?;
    let (pos, end) = bounds(rt, pos, end)?;
    let direct = direct_subject(rt, source);
    if let Some(message) =
        subject_mismatch(compiled(&this), direct.as_ref().is_none_or(Subject::is_bytes))
    {
        // Probe non-string inputs before reporting the pattern mismatch, including
        // a synchronous release if the exporter was successfully acquired.
        return with_subject(rt, source, |rt, _| Err(rt.raise(Exc::TypeError, message)));
    }
    try_rooted(rt, 2, |rt, roots| {
        let scanner = new(rt, &SCANNER_TYPE)?;
        roots.set(0, scanner);
        set(rt, scanner, S_PATTERN, this);
        set(rt, scanner, S_STRING, source);
        set(rt, scanner, S_DONE, Value::TRUE);
        // Finish all fallible construction before transferring a persistent export.
        let result = if matches!(output, ScannerResult::Iterator) {
            roots.set(1, get_attr(rt, scanner, "search")?);
            let iter = seqiter::new_callable_iterator(rt, roots[1], Value::NONE)?;
            roots.set(1, iter);
            iter
        } else {
            scanner
        };
        let len = if let Some(input) = direct {
            set(rt, scanner, S_EXPORT, Value::NONE);
            input.len()
        } else {
            // Unlike memoryview(source), this acquires an actual export of a view.
            // The GC-owned pin traces its exporter and handles PEP 688 finalization.
            let pin = buffer::memoryview_with_flags(rt, source, buffer::BufferFlags::SIMPLE)
                .map_err(|err| {
                    if rt.pending_matches(Exc::MemoryError) {
                        err
                    } else {
                        rt.clear_exception();
                        subject_type_error(rt, source)
                    }
                })?;
            set(rt, scanner, S_EXPORT, pin);
            buffer::raw_parts(&pin).expect("new contiguous view").len
        };
        scanner_bounds(rt, scanner, pos.min(len), end.min(len));
        Ok(result)
    })
}
fn pattern_scanner(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    make_scanner(rt, this, args, names, ScannerResult::Scanner)
}

fn scan_guard<R>(
    rt: &mut Rt,
    this: Value,
    body: impl FnOnce(&mut Rt) -> PyResult<R>,
) -> PyResult<R> {
    if field(rt, this, S_BUSY) == Value::TRUE {
        return Err(rt.raise(
            Exc::ValueError,
            "regular expression scanner already executing",
        ));
    }
    set(rt, this, S_BUSY, Value::TRUE);
    let result = body(rt);
    set(rt, this, S_BUSY, Value::FALSE);
    result
}

fn scan(rt: &mut Rt, this: Value, mode: Mode) -> PyResult<Value> {
    scan_guard(rt, this, |rt| {
        if field(rt, this, S_DONE) == Value::TRUE {
            return Ok(Value::NONE);
        }
        let pin = field(rt, this, S_EXPORT);
        let source = if pin.is_none() {
            field(rt, this, S_STRING)
        } else {
            pin
        };
        with_subject(rt, source, |rt, input| scan_unlocked(rt, this, input, mode))
    })
}

fn scan_unlocked(rt: &mut Rt, this: Value, input: &Subject, mode: Mode) -> PyResult<Value> {
    let pattern = field(rt, this, S_PATTERN);
    let source = field(rt, this, S_STRING);
    let current = integer(field(rt, this, S_CURRENT));
    let end = integer(field(rt, this, S_ENDPOS)).min(input.len());
    let advance = field(rt, this, S_ADVANCE) == Value::TRUE;
    let mut hit = Hit::EMPTY;
    if !execute(rt, compiled(&pattern), input, current, end, mode, advance, &mut hit)? {
        set(rt, this, S_DONE, Value::TRUE);
        return Ok(Value::NONE);
    }
    set(
        rt,
        this,
        S_CURRENT,
        Value::int(hit.end as i64).expect("position"),
    );
    set(rt, this, S_ADVANCE, boolean(hit.start == hit.end));
    let pos = integer(field(rt, this, S_POS));
    make_match(rt, pattern, source, pos, end, hit)
}
fn scanner_match(rt: &mut Rt, this: Value) -> PyResult<Value> {
    scan(rt, this, Mode::Match)
}

fn scanner_search(rt: &mut Rt, this: Value) -> PyResult<Value> {
    scan(rt, this, Mode::Search)
}

fn scanner_pattern(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, S_PATTERN))
}
fn pattern_finditer(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    make_scanner(rt, this, args, names, ScannerResult::Iterator)
}
const fn identity(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

const fn deepcopy(_rt: &mut Rt, this: Value, _memo: Value) -> PyResult<Value> {
    Ok(this)
}

struct Cursor {
    position: usize,
    end: usize,
    advance: bool,
}

impl Cursor {
    const fn new(position: usize, end: usize) -> Self {
        Self {
            position,
            end,
            advance: false,
        }
    }

    /// Whether `pattern` matches again past the last match, with the match in `hit`.
    fn next(
        &mut self,
        rt: &mut Rt,
        pattern: &PatternData,
        input: &Subject,
        hit: &mut Hit,
    ) -> PyResult<bool> {
        let found = execute(
            rt,
            pattern,
            input,
            self.position,
            self.end,
            Mode::Search,
            self.advance,
            hit,
        )?;
        if found {
            // Short, frequent matches may never reach a poll within an individual
            // search. Bulk findall/split/sub still checkpoint as their cursor moves.
            if self.position / 4096 != hit.end / 4096 {
                // SAFETY: these methods execute on the VM owning this runtime.
                unsafe { VmThread::from_rt(rt) }.service_poll()?;
            }
            self.position = hit.end;
            self.advance = hit.start == hit.end;
        }
        Ok(found)
    }
}

impl PatternData {
    /// Returns the compiled `crates/regex` engine when the pattern is warm (or `span` is
    /// long enough to warm it per ADR 0216), has no capturing groups, never matches empty,
    /// and either runs a linear single-pass byte scanner or fits within one poll slice.
    fn fast_latin1_regex(&self, span: usize) -> Option<&regex::CompiledRegex> {
        if self.groups != 0 || !self.warmup.ready(true, span) {
            return None;
        }
        let compiled = self
            .jit
            .get_or_init(|| jit::compile_sre(Code(&self.code), self.groups))
            .as_ref()?;
        if compiled.analysis().min_len == 0 {
            return None;
        }
        (span <= 4096 || compiled.has_linear_latin1_scan()).then_some(compiled)
    }
}

fn immutable_latin1(input: &Subject) -> Option<(&[u8], bool, bool)> {
    match input {
        Subject::Text(s) => Some((string::narrow_units(s)?, true, string::is_ascii(*s))),
        Subject::Bytes(b) => Some((bytes::as_bytes(b), false, false)),
        Subject::Export(_) => None,
    }
}

#[inline(always)]
fn narrow_slice(
    rt: &mut Rt,
    bytes: &[u8],
    start: usize,
    end: usize,
    is_str: bool,
    is_ascii: bool,
) -> PyResult<Value> {
    let slice = &bytes[start..end];
    if is_str {
        if is_ascii {
            // SAFETY: every slice of an ASCII string is ASCII.
            unsafe { string::from_ascii_unchecked(rt, slice) }
        } else {
            string::from_latin1(rt, slice)
        }
    } else {
        bytes::from_bytes(rt, slice)
    }
}

fn pattern_findall(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [source, pos, end] = bind(rt, "findall", args, names, ["string", "pos", "endpos"], 1)?;
    let (pos, end) = bounds(rt, pos, end)?;
    let data = compiled(&this);
    with_checked_subject(rt, data, source, |rt, input| {
        let start = pos.min(input.len());
        let stop = end.min(input.len());
        if start == 0
            && stop == input.len()
            && let Some((bytes, is_str, is_ascii)) = immutable_latin1(input)
            && let Some(compiled_re) = data.fast_latin1_regex(bytes.len())
        {
            if rt.thread().pending_poll() != 0 {
                // SAFETY: these methods execute on the VM owning this runtime.
                unsafe { VmThread::from_rt(rt) }.service_poll()?;
            }
            let mut stack = [(0usize, 0usize); 32];
            let mut extra = Vec::new();
            let mut count = 0usize;
            let mut oom = false;
            compiled_re.for_each_latin1_span_while(bytes, false, |at, to| {
                if count < stack.len() {
                    stack[count] = (at, to);
                } else if extra.try_reserve(1).is_ok() {
                    extra.push((at, to));
                } else {
                    oom = true;
                    return false;
                }
                count += 1;
                true
            });
            if oom {
                return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
            }
            if count == 0 {
                return list::from_slice(rt, &[]);
            }
            return try_rooted(rt, 2, |rt, roots| {
                let target = list::with_capacity(rt, count)?;
                roots.set(0, target.value(rt));
                for &(at, to) in stack[..count.min(stack.len())].iter().chain(&extra) {
                    roots.set(1, narrow_slice(rt, bytes, at, to, is_str, is_ascii)?);
                    list::append(rt, target, roots[1])?;
                }
                Ok(roots[0])
            });
        }
        let mut cursor = Cursor::new(start, stop);
        let groups = data.groups;
        try_rooted(rt, 2, |rt, roots| {
            roots.set(0, list::from_slice(rt, &[])?);
            let target = Gc::<list::List>::exact(roots[0]).expect("list");
            let empty = input.slice(rt, 0, 0)?;
            let mut hit = Hit::EMPTY;
            while cursor.next(rt, data, input, &mut hit)? {
                roots.set(
                    1,
                    match groups {
                        0 => hit_slice(rt, &hit, input, 0, empty)?,
                        1 => hit_slice(rt, &hit, input, 1, empty)?,
                        _ => hit_groups(rt, &hit, input, empty)?,
                    },
                );
                list::append(rt, target, roots[1])?;
            }
            Ok(roots[0])
        })
    })
}

fn pattern_split(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [source, maxsplit] = bind(rt, "split", args, names, ["string", "maxsplit"], 1)?;
    let maxsplit = if maxsplit == Value::MISSING {
        0
    } else {
        number::index_isize(rt, maxsplit, Some(Exc::OverflowError))?
    };
    let data = compiled(&this);
    with_checked_subject(rt, data, source, |rt, input| {
        if maxsplit < 0 {
            let whole = input.slice(rt, 0, input.len())?;
            return try_rooted(rt, 1, |rt, roots| {
                roots.set(0, whole);
                list::from_slice(rt, &[roots[0]])
            });
        }
        if let Some((bytes, is_str, is_ascii)) = immutable_latin1(input)
            && let Some(compiled_re) = data.fast_latin1_regex(bytes.len())
        {
            if rt.thread().pending_poll() != 0 {
                // SAFETY: these methods execute on the VM owning this runtime.
                unsafe { VmThread::from_rt(rt) }.service_poll()?;
            }
            let limit = if maxsplit == 0 {
                usize::MAX
            } else {
                maxsplit as usize
            };
            let mut stack = [(0usize, 0usize); 32];
            let mut extra = Vec::new();
            let mut count = 0usize;
            let mut oom = false;
            compiled_re.for_each_latin1_span_while(bytes, false, |at, to| {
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
                return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
            }
            if count == 0 {
                let whole = input.slice(rt, 0, bytes.len())?;
                return try_rooted(rt, 1, |rt, roots| {
                    roots.set(0, whole);
                    list::from_slice(rt, &[roots[0]])
                });
            }
            return try_rooted(rt, 2, |rt, roots| {
                let target = list::with_capacity(rt, count + 1)?;
                roots.set(0, target.value(rt));
                let mut previous = 0usize;
                for &(at, to) in stack[..count.min(stack.len())].iter().chain(&extra) {
                    roots.set(1, narrow_slice(rt, bytes, previous, at, is_str, is_ascii)?);
                    list::append(rt, target, roots[1])?;
                    previous = to;
                }
                roots.set(
                    1,
                    narrow_slice(rt, bytes, previous, bytes.len(), is_str, is_ascii)?,
                );
                list::append(rt, target, roots[1])?;
                Ok(roots[0])
            });
        }
        let mut cursor = Cursor::new(0, input.len());
        let groups = data.groups;
        try_rooted(rt, 2, |rt, roots| {
            roots.set(0, list::from_slice(rt, &[])?);
            let target = Gc::<list::List>::exact(roots[0]).expect("list");
            let mut previous = 0;
            let mut count = 0;
            let mut hit = Hit::EMPTY;
            while maxsplit == 0 || count < maxsplit {
                if !cursor.next(rt, data, input, &mut hit)? {
                    break;
                }
                roots.set(1, input.slice(rt, previous, hit.start)?);
                list::append(rt, target, roots[1])?;
                for index in 1..=groups {
                    roots.set(1, hit_slice(rt, &hit, input, index, Value::NONE)?);
                    list::append(rt, target, roots[1])?;
                }
                previous = hit.end;
                count += 1;
            }
            roots.set(1, input.slice(rt, previous, input.len())?);
            list::append(rt, target, roots[1])?;
            Ok(roots[0])
        })
    })
}

fn get_attr(rt: &mut Rt, object: Value, name: &'static str) -> PyResult<Value> {
    let name = intern::intern_static(rt, name)?;
    attribute::getattr(rt, object, name)
}
fn template_compiler(rt: &mut Rt) -> PyResult<Value> {
    // SAFETY: every caller is a native method on the current VM.
    let vm = unsafe { VmThread::from_rt(rt) };
    let state = vm.registered_type(&STATE_TYPE).expect("SRE initialized");
    let namespace = Gc::<dict::Dict>::downcast(state.dict.get()).expect("state namespace");
    let key = intern::intern_static(&mut vm.rt, "_compiler")?;
    if let Some(compiler) = dict::lookup(&mut vm.rt, namespace, key)? {
        return Ok(compiler);
    }
    let name = intern::intern_static(&mut vm.rt, "re")?;
    let module = vm::import::import_name(
        vm,
        name,
        Value::NONE,
        Value::NONE,
        Value::NONE,
        Value::int(0).expect("zero"),
    )?;
    let compiler = get_attr(&mut vm.rt, module, "_compile_template")?;
    dict::setitem(&mut vm.rt, namespace, key, compiler)?;
    Ok(compiler)
}

fn compile_template(rt: &mut Rt, pattern: Value, replacement: Value) -> PyResult<Value> {
    let compiler = template_compiler(rt)?;
    let result = match call::call(rt, compiler, &[pattern, replacement], Value::NONE) {
        Err(_)
            if rt.pending_matches(Exc::TypeError)
                && !rt.is_exact(replacement, BuiltinType::Str)
                && !rt.is_exact(replacement, BuiltinType::Bytes) =>
        {
            let original = rt.take_exception();
            try_rooted(rt, 2, |rt, roots| {
                roots.set(0, original);
                roots.set(
                    1,
                    match with_subject(rt, replacement, |rt, input| input.slice(rt, 0, input.len()))
                    {
                        Ok(bytes) => bytes,
                        Err(error) if rt.pending_matches(Exc::MemoryError) => return Err(error),
                        Err(_) => {
                            rt.clear_exception();
                            return Err(rt.raise_value(original));
                        }
                    },
                );
                call::call(rt, compiler, &[pattern, roots[1]], Value::NONE)
            })?
        }
        result => result?,
    };
    // SAFETY: the runtime is the current interpreter's prefix.
    let vm = unsafe { VmThread::from_rt(rt) };
    if !vm.is_registered_exact(result, &TEMPLATE_TYPE) {
        return Err(vm.rt.raise(
            Exc::RuntimeError,
            format!(
                "the result of compiling a replacement string is {}",
                vm.rt.type_name(result)
            ),
        ));
    }
    Ok(result)
}

fn template_expand(rt: &mut Rt, template: Value, matched: Value) -> PyResult<Value> {
    let pieces = Gc::<tuple::Tuple>::downcast(field(rt, template, 0)).expect("template pieces");
    if tuple::len(pieces) == 1 {
        return Ok(tuple::item(pieces, 0));
    }
    let source = field(rt, matched, M_STRING);
    expand_parts(rt, template, source, self::matched(&matched))
}

fn expand_parts(rt: &mut Rt, template: Value, source: Value, hit: &Hit) -> PyResult<Value> {
    let pieces = Gc::<tuple::Tuple>::downcast(field(rt, template, 0)).expect("template pieces");
    let first = tuple::item(pieces, 0);
    if tuple::len(pieces) == 1 {
        return Ok(first);
    }
    let empty = if Gc::<string::Str>::downcast(first).is_some() {
        rt.shared().consts.empty_str
    } else {
        rt.shared().consts.empty_bytes
    };
    try_rooted(rt, tuple::len(pieces), |rt, values| {
        values.set(0, first);
        let mut used = 1;
        for offset in (1..tuple::len(pieces)).step_by(2) {
            let index = integer(tuple::item(pieces, offset));
            if index >= group_count(hit) {
                return Err(rt.raise(Exc::IndexError, "no such group"));
            }
            let capture = source_slice(rt, source, hit, index, Value::NONE)?;
            if !capture.is_none() {
                values.set(used, capture);
                used += 1;
            }
            let literal = tuple::item(pieces, offset + 1);
            let empty_literal = Gc::<string::Str>::downcast(literal)
                .is_some_and(|text| string::len(text) == 0)
                || Gc::<bytes::Bytes>::downcast(literal)
                    .is_some_and(|bytes| bytes::as_bytes(&bytes).is_empty());
            if !empty_literal {
                values.set(used, literal);
                used += 1;
            }
        }
        join(rt, empty, &values[..used])
    })
}

fn join(rt: &mut Rt, empty: Value, pieces: &[Value]) -> PyResult<Value> {
    if Gc::<string::Str>::downcast(empty).is_some() {
        objects::format::build_str(rt, pieces)
    } else {
        let pieces = tuple::from_slice(rt, pieces)?;
        let method = get_attr(rt, empty, "join")?;
        call::call(rt, method, &[pieces], Value::NONE)
    }
}

#[derive(Clone, Copy)]
enum Replacement {
    Literal(Value),
    Template(Value),
    Callable(Value),
}

fn replacement(rt: &mut Rt, pattern: Value, value: Value) -> PyResult<Replacement> {
    if value.is_func() || rt.type_of(value).slot(objects::Slot::Call).is_some() {
        return Ok(Replacement::Callable(value));
    }
    let literal = match with_subject(rt, value, |_, input| {
        Ok(boolean((0..input.len()).all(|index| input.at(index) != 92)))
    }) {
        Ok(result) => result == Value::TRUE,
        Err(error) if rt.pending_matches(Exc::MemoryError) => return Err(error),
        Err(_) => {
            rt.clear_exception();
            false
        }
    };
    if literal {
        return Ok(Replacement::Literal(value));
    }
    let compiled = compile_template(rt, pattern, value)?;
    let parts = Gc::<tuple::Tuple>::downcast(field(rt, compiled, 0)).expect("template pieces");
    if tuple::len(parts) == 1 {
        Ok(Replacement::Literal(tuple::item(parts, 0)))
    } else {
        Ok(Replacement::Template(compiled))
    }
}

// For immutable, compatible one-byte literals, retain spans instead of allocating
// a Python substring and two Python list entries per replacement. The final copy
// fills a single unpublished result. Mutable replacements and callables stay on the
// general path: Python code can change them between matches.
fn literal_sub(
    rt: &mut Rt,
    pattern: &PatternData,
    input: &Subject,
    owner: Value,
    replacement: Value,
    count: isize,
) -> PyResult<Option<(Value, usize)>> {
    let text = Gc::<string::Str>::exact(replacement);
    let bytes = Gc::<bytes::Bytes>::downcast(replacement)
        .filter(|_| rt.is_exact(replacement, BuiltinType::Bytes));
    let (source, literal) = match (input, &text, &bytes) {
        (Subject::Text(source), Some(repl), _)
            if string::is_ascii(*source) && string::is_ascii(*repl) =>
        {
            (
                string::narrow_units(source).expect("ASCII string"),
                string::narrow_units(repl).expect("ASCII string"),
            )
        }
        (Subject::Bytes(source), _, Some(repl)) => (bytes::as_bytes(source), bytes::as_bytes(repl)),
        (Subject::Export(span), _, Some(repl))
            if native::get::<buffer::MemoryView>(&owner)
                .is_some_and(buffer::MemoryView::immutable) =>
        {
            // SAFETY: this is the pinned export of this exact memoryview, whose
            // storage (not just this alias) is immutable even across cursor polls.
            (unsafe { &**span }, bytes::as_bytes(repl))
        }
        _ => return Ok(None),
    };
    // The first spans stay on the native stack: most subjects have few matches.
    let mut first = [(0, 0); 16];
    let mut more = Vec::new();
    let mut n = 0;
    let mut removed = 0;
    if count >= 0
        && let Some(compiled_re) = pattern.fast_latin1_regex(source.len())
    {
        if rt.thread().pending_poll() != 0 {
            // SAFETY: these methods execute on the VM owning this runtime.
            unsafe { VmThread::from_rt(rt) }.service_poll()?;
        }
        let limit = if count == 0 {
            usize::MAX
        } else {
            count as usize
        };
        let mut oom = false;
        compiled_re.for_each_latin1_span_while(source, false, |start, end| {
            if let Some(span) = first.get_mut(n) {
                *span = (start, end);
            } else if more.try_reserve(1).is_ok() {
                more.push((start, end));
            } else {
                oom = true;
                return false;
            }
            removed += end - start;
            n += 1;
            n < limit
        });
        if oom {
            return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
        }
    } else {
        let mut cursor = Cursor::new(0, source.len());
        let mut hit = Hit::EMPTY;
        while count == 0 || (n as isize) < count {
            if !cursor.next(rt, pattern, input, &mut hit)? {
                break;
            }
            if let Some(span) = first.get_mut(n) {
                *span = (hit.start, hit.end);
            } else {
                more.try_reserve(1)
                    .map_err(|_| rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
                more.push((hit.start, hit.end));
            }
            removed += hit.end - hit.start;
            n += 1;
        }
    }
    if n == 0 {
        return Ok(Some((input.slice(rt, 0, source.len())?, 0)));
    }
    if n == 1 && removed == source.len() {
        return Ok(Some((replacement, 1)));
    }
    let Some(length) = n
        .checked_mul(literal.len())
        .and_then(|size| size.checked_add(source.len() - removed))
        .filter(|&size| isize::try_from(size).is_ok())
    else {
        return Err(rt.raise(
            Exc::OverflowError,
            if text.is_some() {
                "join() result is too long for a Python string"
            } else {
                "join() result is too long"
            },
        ));
    };
    let fill = |out: &mut [u8]| {
        let mut previous = 0;
        let mut dest = 0;
        for &(start, end) in first[..n.min(first.len())].iter().chain(&more) {
            let chunk = &source[previous..start];
            out[dest..dest + chunk.len()].copy_from_slice(chunk);
            dest += chunk.len();
            out[dest..dest + literal.len()].copy_from_slice(literal);
            dest += literal.len();
            previous = end;
        }
        out[dest..].copy_from_slice(&source[previous..]);
    };
    let result = if text.is_some() {
        string::from_ascii_fn(rt, length, fill)?
    } else {
        bytes::from_fn(rt, length, fill)?
    };
    Ok(Some((result, n)))
}

fn sub_result(rt: &mut Rt, result: Value, replaced: usize, with_count: bool) -> PyResult<Value> {
    if with_count {
        let count = int::from_i64(rt, replaced as i64)?;
        tuple::from_slice(rt, &[result, count])
    } else {
        Ok(result)
    }
}

fn substitute(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
    with_count: bool,
) -> PyResult<Value> {
    let name = if with_count { "subn" } else { "sub" };
    let [replacement, source, count] = bind(rt, name, args, names, ["repl", "string", "count"], 2)?;
    let count = if count == Value::MISSING {
        0
    } else {
        number::index_isize(rt, count, Some(Exc::OverflowError))?
    };
    let replacement = self::replacement(rt, this, replacement)?;
    let data = compiled(&this);
    try_rooted(rt, 3, |rt, roots| {
        roots.set(
            0,
            match replacement {
                Replacement::Literal(v) | Replacement::Template(v) | Replacement::Callable(v) => v,
            },
        );
        with_checked_subject(rt, data, source, |rt, input| {
            if let Replacement::Literal(value) = replacement
                && let Some((result, n)) = literal_sub(rt, data, input, source, value, count)?
            {
                roots.set(2, result);
                return sub_result(rt, result, n, with_count);
            }
            let mut cursor = Cursor::new(0, input.len());
            roots.set(1, list::from_slice(rt, &[])?);
            let target = Gc::<list::List>::exact(roots[1]).expect("list");
            let mut previous = 0;
            let mut replaced = 0;
            let mut hit = Hit::EMPTY;
            while count == 0 || replaced < count {
                if !cursor.next(rt, data, input, &mut hit)? {
                    break;
                }
                if previous < hit.start {
                    roots.set(2, input.slice(rt, previous, hit.start)?);
                    list::append(rt, target, roots[2])?;
                }
                let end = hit.end;
                let replacement = match replacement {
                    Replacement::Literal(value) => value,
                    Replacement::Template(template) => expand_parts(rt, template, source, &hit)?,
                    Replacement::Callable(callable) => {
                        let hit = core::mem::replace(&mut hit, Hit::EMPTY);
                        roots.set(2, make_match(rt, this, source, 0, input.len(), hit)?);
                        call::call(rt, callable, &[roots[2]], Value::NONE)?
                    }
                };
                roots.set(2, replacement);
                if !roots[2].is_none() {
                    list::append(rt, target, roots[2])?;
                }
                previous = end;
                replaced += 1;
            }
            roots.set(2, input.slice(rt, previous, input.len())?);
            list::append(rt, target, roots[2])?;
            let empty = input.slice(rt, 0, 0)?;
            let method = get_attr(rt, empty, "join")?;
            roots.set(2, call::call(rt, method, &[roots[1]], Value::NONE)?);
            sub_result(rt, roots[2], replaced as usize, with_count)
        })
    })
}
fn pattern_sub(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    substitute(rt, this, args, names, false)
}
fn pattern_subn(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    substitute(rt, this, args, names, true)
}

fn group_index(rt: &mut Rt, this: Value, group: Value) -> PyResult<usize> {
    let count = group_count(matched(&this));
    if int::to_i64(group).is_some() || rt.type_of(group).slot(objects::Slot::Index).is_some() {
        let index = number::index_isize(rt, group, None)?;
        if index >= 0 && (index as usize) < count {
            return Ok(index as usize);
        }
    } else {
        let pattern = field(rt, this, M_PATTERN);
        let mapping =
            Gc::<dict::Dict>::downcast(field(rt, pattern, P_GROUPINDEX)).expect("groupindex");
        if dict::len(mapping) > 0
            && let Some(index) = dict::lookup(rt, mapping, group)?
            && let Some(index) =
                int::to_i64(index).filter(|index| *index >= 0 && (*index as usize) < count)
        {
            return Ok(index as usize);
        }
    }
    Err(rt.raise(Exc::IndexError, "no such group"))
}
fn span_indices(_rt: &Rt, this: Value, index: usize) -> (i64, i64) {
    hit_span(matched(&this), index)
}
fn group_slice(rt: &mut Rt, this: Value, index: usize, default: Value) -> PyResult<Value> {
    let source = field(rt, this, M_STRING);
    source_slice(rt, source, matched(&this), index, default)
}

// Match objects retain offsets and the original source, not an export. CPython
// re-acquires once per participating group, even within a single groups() call.
fn source_slice(
    rt: &mut Rt,
    source: Value,
    hit: &Hit,
    index: usize,
    default: Value,
) -> PyResult<Value> {
    let (start, end) = hit_span(hit, index);
    if start < 0 {
        return Ok(default);
    }
    with_subject(rt, source, |rt, input| capture(rt, input, start, end))
}

fn hit_slice(
    rt: &mut Rt,
    hit: &Hit,
    input: &Subject,
    index: usize,
    default: Value,
) -> PyResult<Value> {
    let (start, end) = hit_span(hit, index);
    if start < 0 {
        return Ok(default);
    }
    capture(rt, input, start, end)
}

fn capture(rt: &mut Rt, input: &Subject, start: i64, end: i64) -> PyResult<Value> {
    if start > end {
        return Err(rt.raise(
            Exc::SystemError,
            "The span of capturing group is wrong, please report a bug for the re module.",
        ));
    }
    input.slice(
        rt,
        (start as usize).min(input.len()),
        (end as usize).min(input.len()),
    )
}

fn match_group(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    if args.is_empty() {
        return group_slice(rt, this, 0, Value::NONE);
    }
    if args.len() == 1 {
        let index = group_index(rt, this, args[0])?;
        return group_slice(rt, this, index, Value::NONE);
    }
    try_rooted(rt, args.len(), |rt, values| {
        for (slot, &group) in values.cells().iter().zip(args) {
            let index = group_index(rt, this, group)?;
            slot.set(group_slice(rt, this, index, Value::NONE)?);
        }
        tuple::from_slice(rt, values)
    })
}
fn match_getitem(rt: &mut Rt, this: Value, group: Value) -> PyResult<Value> {
    let index = group_index(rt, this, group)?;
    group_slice(rt, this, index, Value::NONE)
}

fn hit_groups(rt: &mut Rt, hit: &Hit, input: &Subject, default: Value) -> PyResult<Value> {
    try_rooted(rt, group_count(hit) - 1, |rt, values| {
        for (i, slot) in values.cells().iter().enumerate() {
            slot.set(hit_slice(rt, hit, input, i + 1, default)?);
        }
        tuple::from_slice(rt, values)
    })
}
fn match_groups(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [default] = bind(rt, "groups", args, names, ["default"], 0)?;
    let default = if default.is_missing() {
        Value::NONE
    } else {
        default
    };
    try_rooted(rt, group_count(matched(&this)) - 1, |rt, values| {
        for (index, slot) in values.cells().iter().enumerate() {
            slot.set(group_slice(rt, this, index + 1, default)?);
        }
        tuple::from_slice(rt, values)
    })
}
fn match_groupdict(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [default] = bind(rt, "groupdict", args, names, ["default"], 0)?;
    let default = if default == Value::MISSING {
        Value::NONE
    } else {
        default
    };
    let pattern = field(rt, this, M_PATTERN);
    let mapping = Gc::<dict::Dict>::downcast(field(rt, pattern, P_GROUPINDEX)).expect("mapping");
    try_rooted(rt, 2, |rt, roots| {
        roots.set(0, dict::new(rt)?);
        let target = Gc::<dict::Dict>::exact(roots[0]).expect("dict");
        let mut cursor = 0;
        while let Some((key, _)) = dict::next_item(mapping, &mut cursor) {
            let index = group_index(rt, this, key)?;
            roots.set(1, group_slice(rt, this, index, default)?);
            dict::setitem(rt, target, key, roots[1])?;
        }
        Ok(roots[0])
    })
}
fn match_start(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let index = group_index(
        rt,
        this,
        args.first()
            .copied()
            .unwrap_or(Value::int(0).expect("zero")),
    )?;
    let start = span_indices(rt, this, index).0;
    int::from_i64(rt, start)
}
fn match_end(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let index = group_index(
        rt,
        this,
        args.first()
            .copied()
            .unwrap_or(Value::int(0).expect("zero")),
    )?;
    let end = span_indices(rt, this, index).1;
    int::from_i64(rt, end)
}
fn match_span(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let index = group_index(
        rt,
        this,
        args.first()
            .copied()
            .unwrap_or(Value::int(0).expect("zero")),
    )?;
    let (start, end) = hit_span(matched(&this), index);
    pair(rt, start, end)
}
fn match_expand(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [replacement] = bind(rt, "expand", args, names, ["template"], 1)?;
    let pattern = field(rt, this, M_PATTERN);
    try_rooted(rt, 1, |rt, roots| {
        roots.set(0, compile_template(rt, pattern, replacement)?);
        template_expand(rt, roots[0], this)
    })
}
fn match_lastgroup(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let Some(index) = matched(&this).lastindex else {
        return Ok(Value::NONE);
    };
    let pattern = field(rt, this, M_PATTERN);
    let names = Gc::<tuple::Tuple>::downcast(field(rt, pattern, P_INDEXGROUP)).expect("indexgroup");
    Ok(if index < tuple::len(names) {
        tuple::item(names, index)
    } else {
        Value::NONE
    })
}

fn pattern_source(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, P_PATTERN))
}

fn pattern_flags(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, P_FLAGS))
}

fn pattern_groups(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, P_GROUPS))
}
fn pattern_groupindex(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mapping = field(rt, this, P_GROUPINDEX);
    if dict::len(Gc::<dict::Dict>::downcast(mapping).expect("groupindex")) == 0 {
        return dict::new(rt);
    }
    let ty = rt.ty(BuiltinType::MappingProxy).value(rt);
    call::call(rt, ty, &[mapping], Value::NONE)
}
fn match_re(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, M_PATTERN))
}

fn match_string(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, M_STRING))
}

fn match_pos(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, match_data(&this).pos as i64)
}

fn match_endpos(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, match_data(&this).endpos as i64)
}
fn match_regs(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let cached = field(rt, this, M_REGS);
    if cached != Value::UNBOUND {
        return Ok(cached);
    }
    let hit = matched(&this);
    try_rooted(rt, group_count(hit), |rt, values| {
        for (index, slot) in values.cells().iter().enumerate() {
            let (start, end) = hit_span(hit, index);
            slot.set(pair(rt, start, end)?);
        }
        let regs = tuple::from_slice(rt, values)?;
        set(rt, this, M_REGS, regs);
        Ok(regs)
    })
}
fn match_lastindex(rt: &mut Rt, this: Value) -> PyResult<Value> {
    match matched(&this).lastindex {
        Some(index) => int::from_i64(rt, index as i64),
        None => Ok(Value::NONE),
    }
}

fn pattern_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let source = field(rt, this, P_PATTERN);
    let text = repr::repr(rt, source)?;
    let text = Gc::<string::Str>::downcast(text).expect("repr string");
    let text: String = string::code_points(text)
        .take(200)
        .filter_map(char::from_u32)
        .collect();
    let mut flags = integer(field(rt, this, P_FLAGS)) as u32;
    if Gc::<string::Str>::downcast(source).is_some() && flags & (4 | 32 | 256) == 32 {
        flags &= !32;
    }
    let mut names = Vec::new();
    for (flag, name) in [
        (2, "re.IGNORECASE"),
        (4, "re.LOCALE"),
        (8, "re.MULTILINE"),
        (16, "re.DOTALL"),
        (32, "re.UNICODE"),
        (64, "re.VERBOSE"),
        (128, "re.DEBUG"),
        (256, "re.ASCII"),
    ] {
        if flags & flag != 0 {
            names.push(name.to_owned());
            flags &= !flag;
        }
    }
    if flags != 0 {
        names.push(format!("0x{flags:x}"));
    }
    let text = if names.is_empty() {
        format!("re.compile({text})")
    } else {
        format!("re.compile({text}, {})", names.join("|"))
    };
    string::from_str(rt, &text)
}
fn match_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (start, end) = span_indices(rt, this, 0);
    let matched = group_slice(rt, this, 0, Value::NONE)?;
    let text = repr::repr(rt, matched)?;
    let text = Gc::<string::Str>::downcast(text).expect("repr string");
    let text: String = string::code_points(text)
        .take(50)
        .filter_map(char::from_u32)
        .collect();
    string::from_str(
        rt,
        &format!("<re.Match object; span=({start}, {end}), match={text}>"),
    )
}
fn pattern_equal(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    // SAFETY: runtime is the owning VM prefix.
    let vm = unsafe { VmThread::from_rt(rt) };
    if !vm.is_registered_exact(other, &PATTERN_TYPE) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    if compiled(&this).code != compiled(&other).code {
        return Ok(Value::FALSE);
    }
    let left = field(&vm.rt, this, P_PATTERN);
    let right = field(&vm.rt, other, P_PATTERN);
    if pattern_kind(left) != pattern_kind(right) {
        return Ok(Value::FALSE);
    }
    for index in [P_FLAGS, P_PATTERN] {
        let a = field(&vm.rt, this, index);
        let b = field(&vm.rt, other, index);
        if !compare::eq(&mut vm.rt, a, b)? {
            return Ok(Value::FALSE);
        }
    }
    Ok(Value::TRUE)
}
fn pattern_not_equal(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let result = pattern_equal(rt, this, other)?;
    Ok(if result == Value::NOT_IMPLEMENTED {
        result
    } else {
        boolean(result == Value::FALSE)
    })
}

fn pattern_kind(source: Value) -> i64 {
    if source.is_none() {
        -1
    } else {
        i64::from(Gc::<string::Str>::downcast(source).is_none())
    }
}

fn pattern_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let source = field(rt, this, P_PATTERN);
    let data = compiled(&this);
    let mut hash = hashing::hash(rt, source)? ^ data.code_hash;
    hash ^= int::to_i64(field(rt, this, P_FLAGS)).expect("flags");
    hash ^= pattern_kind(source);
    hash ^= data.code.len() as i64;
    int::from_i64(rt, if hash == -1 { -2 } else { hash })
}

fn class_getitem(rt: &mut Rt, class: Value, args: Value) -> PyResult<Value> {
    crate::generics::alias(rt, class, args)
}

fn forbidden_new(rt: &mut Rt, class: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let class = Gc::<objects::Type>::downcast(class).expect("class receiver");
    Err(rt.raise(
        Exc::TypeError,
        format!("cannot create '{}' instances", class.display_name()),
    ))
}

fn char_arg(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let value = number::index(rt, value)?;
    let Some(value) = int::to_i64(value).filter(|value| i32::try_from(*value).is_ok()) else {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C int",
        ));
    };
    Ok(value)
}
fn ascii_iscased(rt: &mut Rt, _this: Value, value: Value) -> PyResult<Value> {
    let ch = char_arg(rt, value)?;
    Ok(boolean(source::ascii_iscased(ch as u32)))
}
fn unicode_iscased(rt: &mut Rt, _this: Value, value: Value) -> PyResult<Value> {
    let ch = char_arg(rt, value)?;
    Ok(boolean(source::unicode_iscased(ch as u32)))
}
fn ascii_tolower(rt: &mut Rt, _this: Value, value: Value) -> PyResult<Value> {
    let ch = char_arg(rt, value)?;
    int::from_i64(rt, if (65..=90).contains(&ch) { ch + 32 } else { ch })
}
fn unicode_tolower(rt: &mut Rt, _this: Value, value: Value) -> PyResult<Value> {
    let ch = char_arg(rt, value)?;
    int::from_i64(rt, engine::lower(ch as u32) as i32 as i64)
}
const fn getcodesize(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::int(4).expect("codesize"))
}

fn compile(rt: &mut Rt, _this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [pattern, flags, code, groups, groupindex, indexgroup] = bind(
        rt,
        "compile",
        args,
        names,
        [
            "pattern",
            "flags",
            "code",
            "groups",
            "groupindex",
            "indexgroup",
        ],
        6,
    )?;
    let flags = char_arg(rt, flags)?;
    let Some(code_list) = Gc::<list::List>::downcast(code) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "compile() argument 'code' must be list, not {}",
                rt.type_name(code)
            ),
        ));
    };
    let groups = number::index_isize(rt, groups, Some(Exc::OverflowError))?;
    if Gc::<dict::Dict>::downcast(groupindex).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "compile() argument 'groupindex' must be dict, not {}",
                rt.type_name(groupindex)
            ),
        ));
    }
    if Gc::<tuple::Tuple>::downcast(indexgroup).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "compile() argument 'indexgroup' must be tuple, not {}",
                rt.type_name(indexgroup)
            ),
        ));
    }
    let length = list::len(code_list);
    let mut words = Vec::new();
    words
        .try_reserve_exact(length)
        .map_err(|_| rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
    for i in 0..length {
        let index = Value::int(i as i64).expect("code index");
        let item = list::getitem(rt, code_list, index)?;
        let item = number::index(rt, item)?;
        let Some(word) = int::to_i64(item) else {
            return Err(rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C unsigned long",
            ));
        };
        if word < 0 {
            return Err(rt.raise(
                Exc::OverflowError,
                "can't convert negative value to unsigned int",
            ));
        }
        if word > i64::from(u32::MAX) {
            return Err(rt.raise(
                Exc::OverflowError,
                "regular expression code size limit exceeded",
            ));
        }
        words.push(word as u32);
    }
    if !pattern.is_none() {
        with_subject(rt, pattern, |_, _| Ok(Value::NONE))?;
    }
    if !(0..=1_073_741_823).contains(&groups) || !validate::valid(Code(&words), groups as usize) {
        return Err(rt.raise(Exc::RuntimeError, "invalid SRE code"));
    }
    let mapping = Gc::<dict::Dict>::downcast(groupindex).expect("validated dict");
    let index = (dict::len(mapping) != 0).then_some((groupindex, indexgroup));
    new_pattern(rt, pattern, flags, words, groups as usize, index)
}

/// A `re.Pattern` running the validated SRE `words`. `index` is the rooted
/// `(groupindex, indexgroup)` pair of a pattern that names a group; without one the pattern
/// gets an empty `groupindex` and `indexgroup`.
fn new_pattern(
    rt: &mut Rt,
    pattern: Value,
    flags: i64,
    words: Vec<u32>,
    groups: usize,
    index: Option<(Value, Value)>,
) -> PyResult<Value> {
    // SAFETY: u32 has no padding; every byte in the initialized vector is valid
    // to read, and the slice is used only while that vector is borrowed.
    let raw = unsafe {
        core::slice::from_raw_parts(words.as_ptr().cast::<u8>(), words.len() * size_of::<u32>())
    };
    let code_hash = hashing::hash_bytes(rt, raw);
    try_rooted(rt, 1, |rt, roots| {
        let (groupindex, indexgroup) = match index {
            Some(pair) => pair,
            None => {
                let empty = dict::new(rt)?;
                roots.set(0, empty);
                (empty, rt.shared().consts.empty_tuple)
            }
        };
        // SAFETY: the caller's runtime is the first field of its VM.
        let vm = unsafe { VmThread::from_rt(rt) };
        let ty = vm.registered_type(&PATTERN_TYPE).expect("SRE initialized");
        let result = native::alloc(
            &mut vm.rt,
            ty,
            PatternData {
                prefix: prefix::Prefix::compile(Code(&words), groups),
                code: words,
                code_hash,
                groups,
                text: (!pattern.is_none())
                    .then(|| Gc::<string::Str>::downcast(pattern).is_some()),
                jit: std::sync::OnceLock::new(),
                warmup: regex::tier::Warmup::new(),
            },
        )?;
        let rt = &mut vm.rt;
        set(rt, result, P_PATTERN, pattern);
        set(rt, result, P_FLAGS, Value::int(flags).expect("flags fit"));
        set(
            rt,
            result,
            P_GROUPS,
            Value::int(groups as i64).expect("groups fit"),
        );
        set(rt, result, P_GROUPINDEX, groupindex);
        set(rt, result, P_INDEXGROUP, indexgroup);
        Ok(result)
    })
}

/// Creates `_x2_re`, the leaf accelerator behind x2's own `re` (ADR 0216): its one
/// function, `compile_source`, stands in for `re._compiler.compile` on a cache miss of
/// `re._compile`.
pub fn init_leaf(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_x2_re")?;
    static COMPILE_SOURCE: MethodDef = MethodDef::method(
        "compile_source",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: compile_source,
        },
    );
    crate::module::native(&mut vm.rt, module, &COMPILE_SOURCE)?;
    Ok(module)
}

/// `_x2_re.compile_source(pattern, flags)`: the `re.Pattern` `re._compiler.compile(pattern,
/// flags)` returns, compiled from source in Rust ([`source`]), or `None` where that would
/// raise or warn, or for a pattern left to it, which then compiles it itself. Only an exact
/// `str` or `bytes` pattern and an exact `int` of flags in the C `int` range are compiled,
/// and only once `_sre` (which owns `re.Pattern`) has been imported.
fn compile_source(rt: &mut Rt, _this: Value, args: &[Value]) -> PyResult<Value> {
    let [pattern, flags] = [args[0], args[1]];
    // SAFETY: the caller's runtime is the first field of its VM.
    let sre_ready = unsafe { VmThread::from_rt(rt) }
        .registered_type(&PATTERN_TYPE)
        .is_some();
    if !sre_ready || !rt.is_exact(flags, BuiltinType::Int) {
        return Ok(Value::NONE);
    }
    let Some(flags) = int::to_i64(flags)
        .and_then(|flags| u32::try_from(flags).ok())
        .filter(|&flags| i32::try_from(flags).is_ok())
    else {
        return Ok(Value::NONE);
    };
    let (points, text): (Vec<u32>, bool) = if rt.is_exact(pattern, BuiltinType::Str) {
        let text = Gc::<string::Str>::downcast(pattern).expect("exact str");
        (string::code_points(text).collect(), true)
    } else if rt.is_exact(pattern, BuiltinType::Bytes) {
        let data = Gc::<bytes::Bytes>::downcast(pattern).expect("exact bytes");
        (bytes::as_bytes(&data).iter().map(|&byte| u32::from(byte)).collect(), false)
    } else {
        return Ok(Value::NONE);
    };
    let Some(compiled) = source::compile(&points, text, flags) else {
        return Ok(Value::NONE);
    };
    debug_assert!(validate::valid(Code(&compiled.code), compiled.groups));
    let flags = i64::from(compiled.flags);
    if compiled.names.is_empty() {
        return new_pattern(rt, pattern, flags, compiled.code, compiled.groups, None);
    }
    try_rooted(rt, 3, |rt, roots| {
        let groupindex = dict::new(rt)?;
        roots.set(0, groupindex);
        let mapping = Gc::<dict::Dict>::downcast(groupindex).expect("new dict");
        let mut indexgroup = vec![Value::NONE; compiled.groups + 1];
        for (name, group) in &compiled.names {
            let key = string::from_str(rt, name)?;
            roots.set(1, key);
            dict::setitem(rt, mapping, key, Value::int(*group as i64).expect("group fits"))?;
            // The dictionary keeps the name alive from here on.
            indexgroup[*group] = key;
        }
        let indexgroup = tuple::from_slice(rt, &indexgroup)?;
        roots.set(2, indexgroup);
        new_pattern(
            rt,
            pattern,
            flags,
            compiled.code,
            compiled.groups,
            Some((groupindex, indexgroup)),
        )
    })
}

fn template(rt: &mut Rt, _this: Value, args: &[Value]) -> PyResult<Value> {
    let source = args[1];
    let Some(source_list) = Gc::<list::List>::downcast(source) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "template() argument 2 must be list, not {}",
                rt.type_name(source)
            ),
        ));
    };
    let length = list::len(source_list);
    if length == 0 || length & 1 == 0 {
        return Err(rt.raise(Exc::TypeError, "invalid template"));
    }
    let pieces = try_rooted(rt, length, |rt, values| {
        for (i, slot) in values.cells().iter().enumerate() {
            let key = Value::int(i as i64).expect("template index");
            let value = list::getitem(rt, source_list, key)?;
            slot.set(if i & 1 == 0 {
                value
            } else {
                if !value.is_int_or_bool() && !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
                    return Err(rt.raise(Exc::TypeError, "an integer is required"));
                }
                let index = number::index_isize(rt, value, Some(Exc::OverflowError))?;
                if index < 0 {
                    return Err(rt.raise(Exc::TypeError, "invalid template"));
                }
                Value::int(index as i64).expect("template group")
            });
        }
        tuple::from_slice(rt, values)
    })?;
    let result = new(rt, &TEMPLATE_TYPE)?;
    set(rt, result, 0, pieces);
    Ok(result)
}

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("compile", NativeFn::Keywords(compile)),
    MethodDef::method(
        "template",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: template,
        },
    ),
    MethodDef::method("getcodesize", NativeFn::NoArgs(getcodesize)),
    MethodDef::method("ascii_iscased", NativeFn::OneArg(ascii_iscased)),
    MethodDef::method("unicode_iscased", NativeFn::OneArg(unicode_iscased)),
    MethodDef::method("ascii_tolower", NativeFn::OneArg(ascii_tolower)),
    MethodDef::method("unicode_tolower", NativeFn::OneArg(unicode_tolower)),
];
static PATTERN_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(forbidden_new)),
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(class_getitem)),
    MethodDef::method("prefixmatch", NativeFn::Keywords(pattern_prefixmatch)).with_trace(
        |rt, this, args, names| trace_pattern_run(rt, this, args, names, Mode::Match),
    ),
    MethodDef::method("match", NativeFn::Keywords(pattern_prefixmatch)).with_trace(
        |rt, this, args, names| trace_pattern_run(rt, this, args, names, Mode::Match),
    ),
    MethodDef::method("fullmatch", NativeFn::Keywords(pattern_fullmatch)).with_trace(
        |rt, this, args, names| trace_pattern_run(rt, this, args, names, Mode::FullMatch),
    ),
    MethodDef::method("search", NativeFn::Keywords(pattern_search)).with_trace(
        |rt, this, args, names| trace_pattern_run(rt, this, args, names, Mode::Search),
    ),
    MethodDef::method("findall", NativeFn::Keywords(pattern_findall)),
    MethodDef::method("finditer", NativeFn::Keywords(pattern_finditer)),
    MethodDef::method("scanner", NativeFn::Keywords(pattern_scanner)),
    MethodDef::method("stream", NativeFn::NoArgs(pattern_stream)).with_doc(
        "stream($self, /)\n--\n\nStart an incremental search, or raise NotImplementedError if unsupported.",
    ),
    MethodDef::method("split", NativeFn::Keywords(pattern_split)),
    MethodDef::method("sub", NativeFn::Keywords(pattern_sub)),
    MethodDef::method("subn", NativeFn::Keywords(pattern_subn)),
    MethodDef::method("__copy__", NativeFn::NoArgs(identity)),
    MethodDef::method("__deepcopy__", NativeFn::OneArg(deepcopy)),
    MethodDef::method("__repr__", NativeFn::NoArgs(pattern_repr)),
    MethodDef::method("__eq__", NativeFn::OneArg(pattern_equal)),
    MethodDef::method("__ne__", NativeFn::OneArg(pattern_not_equal)),
    MethodDef::method("__hash__", NativeFn::NoArgs(pattern_hash)),
    MethodDef::getter("pattern", pattern_source),
    MethodDef::getter("flags", pattern_flags),
    MethodDef::getter("groups", pattern_groups),
    MethodDef::getter("groupindex", pattern_groupindex),
];
static MATCH_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(forbidden_new)),
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(class_getitem)),
    MethodDef::method(
        "group",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: match_group,
        },
    ),
    MethodDef::method("__getitem__", NativeFn::OneArg(match_getitem)),
    MethodDef::method("groups", NativeFn::Keywords(match_groups)),
    MethodDef::method("groupdict", NativeFn::Keywords(match_groupdict)),
    MethodDef::method(
        "start",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: match_start,
        },
    ),
    MethodDef::method(
        "end",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: match_end,
        },
    ),
    MethodDef::method(
        "span",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: match_span,
        },
    ),
    MethodDef::method("expand", NativeFn::Keywords(match_expand)),
    MethodDef::method("__copy__", NativeFn::NoArgs(identity)),
    MethodDef::method("__deepcopy__", NativeFn::OneArg(deepcopy)),
    MethodDef::method("__repr__", NativeFn::NoArgs(match_repr)),
    MethodDef::getter("re", match_re),
    MethodDef::getter("string", match_string),
    MethodDef::getter("pos", match_pos),
    MethodDef::getter("endpos", match_endpos),
    MethodDef::getter("regs", match_regs),
    MethodDef::getter("lastindex", match_lastindex),
    MethodDef::getter("lastgroup", match_lastgroup),
];
static SCANNER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(forbidden_new)),
    MethodDef::method("prefixmatch", NativeFn::NoArgs(scanner_match)),
    MethodDef::method("match", NativeFn::NoArgs(scanner_match)),
    MethodDef::method("search", NativeFn::NoArgs(scanner_search)),
    MethodDef::getter("pattern", scanner_pattern),
];

static STREAM_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(forbidden_new)),
    MethodDef::method("push", NativeFn::OneArg(stream_push)).with_doc(
        "push($self, chunk, /)\n--\n\nAppend a chunk of the subject and return None.",
    ),
    MethodDef::getter("matched", stream_matched).with_doc(
        "Whether the pattern matches anywhere in the subject so far, treating its current end as final.",
    ),
];

static TEMPLATE_METHODS: &[MethodDef] = &[MethodDef::new(NativeFn::Keywords(forbidden_new))];

/// Creates the native `_sre` module consumed by the unmodified Python `re` package.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let name = intern::intern_static(&mut vm.rt, "_sre")?;
    let module = vm::module::new(&mut vm.rt, name)?.value(&vm.rt);
    for (key, name, module_name, fields, methods) in [
        (&PATTERN_TYPE, "Pattern", "re", 5, PATTERN_METHODS),
        (&MATCH_TYPE, "Match", "re", 3, MATCH_METHODS),
        (&SCANNER_TYPE, "SRE_Scanner", "_sre", 9, SCANNER_METHODS),
        (&STREAM_TYPE, "SRE_Stream", "_sre", 1, STREAM_METHODS),
        (&TEMPLATE_TYPE, "SRE_Template", "_sre", 1, TEMPLATE_METHODS),
        (&STATE_TYPE, "_State", "_sre", 0, TEMPLATE_METHODS),
    ] {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name,
                module: module_name,
                doc: match name {
                    "Pattern" => Some("Compiled regular expression object."),
                    "Match" => Some(
                        "The result of re.match() and re.search().\nMatch objects always have a boolean value of True.",
                    ),
                    _ => None,
                },
                layout: if core::ptr::eq(key, &PATTERN_TYPE)
                    || core::ptr::eq(key, &MATCH_TYPE)
                    || core::ptr::eq(key, &STREAM_TYPE)
                {
                    native::layout(fields)
                } else {
                    instance::layout(fields)
                },
                // Only `re.Pattern` has a weak-reference list in CPython.
                flags: if core::ptr::eq(key, &PATTERN_TYPE) {
                    TypeFlags::SUPPORTS_WEAKREF
                } else {
                    TypeFlags::NONE
                },
                methods,
            },
            &[],
        )?;
        vm.register_type(key, ty);
    }
    for (name, value) in [
        ("MAGIC", 20_230_612),
        ("CODESIZE", 4),
        ("MAXREPEAT", 4_294_967_295),
        ("MAXGROUPS", 1_073_741_823),
    ] {
        let value = int::from_i64(&mut vm.rt, value)?;
        crate::module::add(vm, module, name, value)?;
    }
    let copyright = string::from_str(
        &mut vm.rt,
        " SRE 2.2.2 Copyright (c) 1997-2002 by Secret Labs AB ",
    )?;
    crate::module::add(vm, module, "copyright", copyright)?;
    for def in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    Ok(module)
}
