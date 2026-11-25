use core::hint::black_box;

use abi::Value;
use num_bigint::{BigInt, Sign};
use objects::dict::{self, Dict};
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, PyResult, Rt, bytes, complex, int, intern, list, number, repr,
    set, slice, string, typeops,
};

use vm::VmThread;

use super::{
    CODE, CODE_STAND_IN, CODE_TWIN, CODE_UNIT, CodePermission, FLAG_REF, MAX_DEPTH, bad_data,
    named_call,
};

/// Marshal supplies verified instructions, not the JS compiler's scope analysis.
fn drop_js_scope_claim(unit: &mut compiler::CodeUnit) {
    unit.flags = unit.flags.without_js_live_locals();
    for child in &mut unit.children {
        drop_js_scope_claim(child);
    }
}

/// A pinned immutable input, a retained buffer export, or a binary file protocol.
pub(super) enum Source {
    Bytes {
        owner: Gc<bytes::Bytes>,
        position: usize,
    },
    Buffer {
        owner: Value,
        position: usize,
    },
    File(Value),
}

impl Source {
    /// Validates and retains a bytes-like argument before `allow_code` is converted.
    pub(super) fn from_value(rt: &mut Rt, value: Value) -> PyResult<Self> {
        if rt.is_exact(value, BuiltinType::Bytes) {
            let owner = Gc::<bytes::Bytes>::downcast(value).expect("bytes");
            return Ok(Self::Bytes { owner, position: 0 });
        }
        // Keep the export alive across allow_code.__bool__: mutable data changes
        // remain visible, but resizing the exporter is forbidden until release.
        let owner = match objects::buffer::memoryview(rt, value) {
            Ok(owner) => owner,
            Err(raised) => {
                // memoryview(obj) prefixes its unsupported-object diagnostic;
                // marshal's buffer converter uses the same error without that prefix.
                let message = if rt.pending_matches(Exc::TypeError) {
                    match rt.pending_arg() {
                        ErrArg::Static(message) => message.strip_prefix("memoryview: "),
                        ErrArg::Text(message) => message.strip_prefix("memoryview: "),
                        _ => None,
                    }
                    .filter(|message| message.starts_with("a bytes-like object is required, not '"))
                    .map(str::to_owned)
                } else {
                    None
                };
                return match message {
                    Some(message) => Err(rt.raise(Exc::TypeError, message)),
                    None => Err(raised),
                };
            }
        };
        // Acquiring a simple buffer also checks contiguity, as the clinic converter does.
        if let Err(raised) = objects::buffer::with_bytes(rt, owner, |_| ()) {
            return release_input(rt, Some(owner), Err(raised));
        }
        Ok(Self::Buffer { owner, position: 0 })
    }

    /// The private view whose export must be released after argument conversion as well.
    pub(super) const fn export(&self) -> Option<Value> {
        match self {
            Self::Buffer { owner, .. } => Some(*owner),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum SequenceKind {
    Tuple,
    List,
}

enum Frame {
    Sequence {
        owner: Value,
        next: usize,
        count: usize,
        kind: SequenceKind,
    },
    Dictionary {
        owner: Value,
        key: Option<Value>,
        /// `Building` for a frozendict, frozen (and referenced) once complete.
        frozen: Frozen,
    },
    Set {
        owner: Value,
        remaining: usize,
        frozen: Frozen,
    },
    Slice {
        parts: [Value; 3],
        next: usize,
        reference: Option<usize>,
    },
    /// A stand-in or twin, awaiting its fields tuple.
    CodeFields {
        reference: Option<usize>,
        twin: bool,
    },
}

enum Frozen {
    Mutable,
    Building(Option<usize>),
}

enum Item {
    Value(Value),
    Null,
    Open(Frame),
}

enum Feed {
    More(Frame),
    Complete(Item),
}

struct Reader {
    source: Source,
    buffer: Vec<u8>,
    // Both collections below contain references in Rust heap memory. Every live
    // target is also in `held`, a traced Python list, before any allocation.
    references: Vec<Option<Value>>,
    frames: Vec<Frame>,
    held: Gc<list::List>,
    code: CodePermission,
}

/// Decodes exactly one object, leaving trailing input untouched.
pub(super) fn decode(rt: &mut Rt, source: Source, code: CodePermission) -> PyResult<Value> {
    let held = list::from_slice(rt, &[])?;
    let held = Gc::<list::List>::downcast(held).expect("root list");
    let mut reader = Reader {
        source,
        buffer: Vec::new(),
        references: Vec::new(),
        frames: Vec::new(),
        held,
        code,
    };
    let result = reader.run(rt);
    black_box(held);
    // Keep the input owner (in particular immutable inline bytes) alive as well.
    black_box(&reader.source);
    result
}

impl Reader {
    fn read<'a>(&'a mut self, rt: &mut Rt, count: usize) -> PyResult<&'a [u8]> {
        match &mut self.source {
            Source::Bytes { owner, position } => {
                let data = bytes::as_bytes(owner);
                let end = position
                    .checked_add(count)
                    .filter(|&end| end <= data.len())
                    .ok_or_else(|| rt.raise(Exc::EOFError, "marshal data too short"))?;
                let result = &data[*position..end];
                *position = end;
                Ok(result)
            }
            Source::Buffer { owner, position } => {
                let end = position
                    .checked_add(count)
                    .ok_or_else(|| rt.raise(Exc::EOFError, "marshal data too short"))?;
                let output = &mut self.buffer;
                output.clear();
                let copied = objects::buffer::with_bytes(rt, *owner, |data| {
                    let Some(data) = data.get(*position..end) else {
                        return Ok(false);
                    };
                    output.try_reserve(data.len())?;
                    output.extend_from_slice(data);
                    Ok::<_, std::collections::TryReserveError>(true)
                })?
                .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
                if !copied {
                    return Err(rt.raise(Exc::EOFError, "marshal data too short"));
                }
                *position = end;
                Ok(output)
            }
            Source::File(file) => {
                self.buffer = read_into(rt, *file, count)?;
                Ok(&self.buffer)
            }
        }
    }

    fn byte(&mut self, rt: &mut Rt) -> PyResult<u8> {
        match self.read(rt, 1) {
            Ok(data) => Ok(data[0]),
            Err(_) if rt.catch(Exc::EOFError) => {
                Err(rt.raise(Exc::EOFError, "EOF read where not expected"))
            }
            Err(raised) => Err(raised),
        }
    }

    fn fixed<const N: usize>(&mut self, rt: &mut Rt) -> PyResult<[u8; N]> {
        let mut result = [0; N];
        result.copy_from_slice(self.read(rt, N)?);
        Ok(result)
    }

    fn integer32(&mut self, rt: &mut Rt) -> PyResult<i32> {
        Ok(i32::from_le_bytes(self.fixed(rt)?))
    }

    fn length(&mut self, rt: &mut Rt, kind: &str) -> PyResult<usize> {
        let count = self.integer32(rt)?;
        usize::try_from(count).map_err(|_| bad_data(rt, &format!("{kind} size out of range")))
    }

    fn hold(&self, rt: &mut Rt, value: Value) -> PyResult<()> {
        list::append(rt, self.held, value)
    }

    fn remember(&mut self, rt: &mut Rt, value: Value, flag: u8) -> PyResult<()> {
        if flag != 0 {
            self.reserve_reference(rt)?;
            self.hold(rt, value)?;
            self.references.push(Some(value));
        }
        Ok(())
    }

    fn reserve_reference(&self, rt: &mut Rt) -> PyResult<()> {
        if self.references.len() >= 0x7fff_fffe {
            Err(bad_data(rt, "index list too large"))
        } else {
            Ok(())
        }
    }

    fn reserve_pending(&mut self, rt: &mut Rt, flag: u8) -> PyResult<Option<usize>> {
        if flag == 0 {
            return Ok(None);
        }
        self.reserve_reference(rt)?;
        let index = self.references.len();
        self.references.push(None);
        Ok(Some(index))
    }

    fn complete_reference(
        &mut self,
        rt: &mut Rt,
        index: Option<usize>,
        value: Value,
    ) -> PyResult<()> {
        if let Some(index) = index {
            self.hold(rt, value)?;
            self.references[index] = Some(value);
        }
        Ok(())
    }

    fn container(&mut self, rt: &mut Rt, value: Value, flag: u8) -> PyResult<()> {
        if flag == 0 {
            self.hold(rt, value)
        } else {
            self.remember(rt, value, flag)
        }
    }

    fn run(&mut self, rt: &mut Rt) -> PyResult<Value> {
        loop {
            let mut item = self.object(rt)?;
            loop {
                if let Item::Open(frame) = item {
                    self.frames.push(frame);
                    break;
                }
                let Some(frame) = self.frames.pop() else {
                    return match item {
                        Item::Value(value) => Ok(value),
                        Item::Null => Err(null_object(rt, "object")),
                        Item::Open(_) => unreachable!("open frames handled above"),
                    };
                };
                match self.feed(rt, frame, item)? {
                    Feed::More(frame) => {
                        self.frames.push(frame);
                        break;
                    }
                    Feed::Complete(result) => item = result,
                }
            }
        }
    }

    fn object(&mut self, rt: &mut Rt) -> PyResult<Item> {
        let code = match self.byte(rt) {
            Ok(code) => code,
            Err(_) if rt.catch(Exc::EOFError) => {
                return Err(rt.raise(Exc::EOFError, "EOF read where object expected"));
            }
            Err(raised) => return Err(raised),
        };
        if self.frames.len() + 1 > MAX_DEPTH {
            return Err(rt.raise(Exc::ValueError, "recursion limit exceeded"));
        }
        let flag = code & FLAG_REF;
        let code = code & !FLAG_REF;
        let value = match code {
            b'0' => return Ok(Item::Null),
            // CPython intentionally ignores FLAG_REF on its special constants.
            b'N' => return Ok(Item::Value(Value::NONE)),
            b'F' => return Ok(Item::Value(Value::FALSE)),
            b'T' => return Ok(Item::Value(Value::TRUE)),
            b'.' => return Ok(Item::Value(Value::ELLIPSIS)),
            b'S' => return Ok(Item::Value(rt.ty(BuiltinType::StopIteration).value(rt))),
            b'i' => {
                let value = self.integer32(rt)?;
                int::from_i64(rt, i64::from(value))?
            }
            b'I' => {
                let value = i64::from_le_bytes(self.fixed(rt)?);
                int::from_i64(rt, value)?
            }
            b'l' => self.long(rt)?,
            b'g' => Value::from_f64(f64::from_bits(u64::from_le_bytes(self.fixed(rt)?))),
            b'f' => Value::from_f64(self.float_text(rt)?),
            b'y' | b'x' => {
                let (real, imaginary) = if code == b'y' {
                    let real = f64::from_bits(u64::from_le_bytes(self.fixed(rt)?));
                    let imaginary = f64::from_bits(u64::from_le_bytes(self.fixed(rt)?));
                    (real, imaginary)
                } else {
                    (self.float_text(rt)?, self.float_text(rt)?)
                };
                complex::new(rt, real, imaginary)?
            }
            b's' => {
                let count = self.length(rt, "bytes object")?;
                let data = self.read(rt, count)?;
                bytes::from_bytes(rt, data)?
            }
            b'a' | b'A' | b'z' | b'Z' | b'u' | b't' => self.text(rt, code)?,
            b'(' | b')' | b'[' => {
                let kind = if code == b'[' {
                    SequenceKind::List
                } else {
                    SequenceKind::Tuple
                };
                let count = if code == b')' {
                    usize::from(self.byte(rt)?)
                } else {
                    self.length(rt, if code == b'[' { "list" } else { "tuple" })?
                };
                let owner = match kind {
                    SequenceKind::Tuple => tuple::new_uninitialized(rt, count)?.value(rt),
                    SequenceKind::List => list::from_slice(rt, &[])?,
                };
                self.container(rt, owner, flag)?;
                return if count == 0 {
                    Ok(Item::Value(owner))
                } else {
                    Ok(Item::Open(Frame::Sequence {
                        owner,
                        next: 0,
                        count,
                        kind,
                    }))
                };
            }
            b'{' => {
                let owner = dict::new(rt)?;
                self.container(rt, owner, flag)?;
                return Ok(Item::Open(Frame::Dictionary {
                    owner,
                    key: None,
                    frozen: Frozen::Mutable,
                }));
            }
            b'}' => {
                // Like a slice, a frozendict is only referenceable once it is complete.
                let owner = dict::new(rt)?;
                self.hold(rt, owner)?;
                let reference = self.reserve_pending(rt, flag)?;
                return Ok(Item::Open(Frame::Dictionary {
                    owner,
                    key: None,
                    frozen: Frozen::Building(reference),
                }));
            }
            b'<' | b'>' => {
                let count = self.length(rt, "set")?;
                let owner = set::new(rt)?;
                self.hold(rt, owner)?;
                let frozen = if code == b'<' {
                    self.remember(rt, owner, flag)?;
                    Frozen::Mutable
                } else {
                    Frozen::Building(self.reserve_pending(rt, flag)?)
                };
                let frame = Frame::Set {
                    owner,
                    remaining: count,
                    frozen,
                };
                return if count == 0 {
                    Ok(Item::Value(self.finish_set(rt, frame)?))
                } else {
                    Ok(Item::Open(frame))
                };
            }
            b':' => {
                let reference = self.reserve_pending(rt, flag)?;
                return Ok(Item::Open(Frame::Slice {
                    parts: [Value::NONE; 3],
                    next: 0,
                    reference,
                }));
            }
            b'r' => {
                let index = self.integer32(rt)?;
                let value = usize::try_from(index)
                    .ok()
                    .and_then(|index| self.references.get(index).copied().flatten())
                    .ok_or_else(|| bad_data(rt, "invalid reference"))?;
                return Ok(Item::Value(value));
            }
            CODE => {
                if self.code == CodePermission::Disallow {
                    return Err(
                        rt.raise(Exc::ValueError, "unmarshalling code objects is disallowed")
                    );
                }
                match self.byte(rt)? {
                    CODE_UNIT => {
                        let count = self.length(rt, "code object")?;
                        let mut unit = compiler::cache::decode(self.read(rt, count)?)
                            .map_err(|_| bad_data(rt, "invalid x2 code object"))?;
                        drop_js_scope_claim(&mut unit);
                        // SAFETY: native module functions run on the Rt prefix of their
                        // VmThread.
                        let vm = unsafe { VmThread::from_rt(rt) };
                        vm::code::load_owned(vm, unit)?.value(&vm.rt)
                    }
                    kind @ (CODE_STAND_IN | CODE_TWIN) => {
                        let reference = self.reserve_pending(rt, flag)?;
                        return Ok(Item::Open(Frame::CodeFields {
                            reference,
                            twin: kind == CODE_TWIN,
                        }));
                    }
                    _ => return Err(bad_data(rt, "unknown code object kind")),
                }
            }
            b'c' => {
                let message = if self.code == CodePermission::Disallow {
                    "unmarshalling code objects is disallowed"
                } else {
                    "cannot unmarshal CPython code objects: x2 bytecode is incompatible"
                };
                return Err(rt.raise(Exc::ValueError, message));
            }
            _ => return Err(bad_data(rt, "unknown type code")),
        };
        self.remember(rt, value, flag)?;
        Ok(Item::Value(value))
    }

    fn feed(&mut self, rt: &mut Rt, frame: Frame, item: Item) -> PyResult<Feed> {
        let value = match item {
            Item::Value(value) => Some(value),
            Item::Null => None,
            Item::Open(_) => unreachable!("only completed children are fed to parents"),
        };
        match frame {
            Frame::Sequence {
                owner,
                next,
                count,
                kind,
            } => {
                let name = match kind {
                    SequenceKind::Tuple => "tuple",
                    SequenceKind::List => "list",
                };
                let value = value.ok_or_else(|| null_object(rt, name))?;
                match kind {
                    SequenceKind::Tuple => {
                        let tuple = Gc::<Tuple>::downcast(owner).expect("tuple frame");
                        // SAFETY: this decoder exclusively constructs each element once;
                        // the tuple is only reachable through our private construction graph.
                        unsafe { tuple::set_initial_item(rt, tuple, next, value) };
                    }
                    SequenceKind::List => {
                        list::append(
                            rt,
                            Gc::<list::List>::downcast(owner).expect("list frame"),
                            value,
                        )?;
                    }
                }
                if next + 1 == count {
                    Ok(Feed::Complete(Item::Value(owner)))
                } else {
                    Ok(Feed::More(Frame::Sequence {
                        owner,
                        next: next + 1,
                        count,
                        kind,
                    }))
                }
            }
            Frame::Dictionary { owner, key, frozen } => {
                let Some(value) = value else {
                    let Frozen::Building(reference) = frozen else {
                        return Ok(Feed::Complete(Item::Value(owner)));
                    };
                    let source = Gc::<Dict>::downcast(owner).expect("dict frame");
                    let value = dict::frozen_from_dict(rt, source)?;
                    self.complete_reference(rt, reference, value)?;
                    return Ok(Feed::Complete(Item::Value(value)));
                };
                if let Some(key) = key {
                    dict::setitem(
                        rt,
                        Gc::<Dict>::downcast(owner).expect("dict frame"),
                        key,
                        value,
                    )?;
                    Ok(Feed::More(Frame::Dictionary {
                        owner,
                        key: None,
                        frozen,
                    }))
                } else {
                    // The pending key otherwise lives only in the Rust frame vector.
                    self.hold(rt, value)?;
                    Ok(Feed::More(Frame::Dictionary {
                        owner,
                        key: Some(value),
                        frozen,
                    }))
                }
            }
            Frame::Set {
                owner,
                remaining,
                frozen,
            } => {
                let value = value.ok_or_else(|| null_object(rt, "set"))?;
                set::add(
                    rt,
                    Gc::<set::Set>::downcast(owner).expect("set frame"),
                    value,
                )?;
                let frame = Frame::Set {
                    owner,
                    remaining: remaining - 1,
                    frozen,
                };
                if remaining == 1 {
                    Ok(Feed::Complete(Item::Value(self.finish_set(rt, frame)?)))
                } else {
                    Ok(Feed::More(frame))
                }
            }
            Frame::Slice {
                mut parts,
                next,
                reference,
            } => {
                let Some(value) = value else {
                    return Ok(Feed::Complete(Item::Null));
                };
                self.hold(rt, value)?;
                parts[next] = value;
                if next == 2 {
                    let value = slice::new(rt, parts[0], parts[1], parts[2])?;
                    self.complete_reference(rt, reference, value)?;
                    Ok(Feed::Complete(Item::Value(value)))
                } else {
                    Ok(Feed::More(Frame::Slice {
                        parts,
                        next: next + 1,
                        reference,
                    }))
                }
            }
            Frame::CodeFields { reference, twin } => {
                let fields = value.ok_or_else(|| null_object(rt, "code"))?;
                let Some(fields) = Gc::<Tuple>::exact(fields) else {
                    return Err(bad_data(rt, "invalid code object fields"));
                };
                let value = vm::callables::unmarshal_code_fields(rt, fields, twin)?;
                black_box(fields);
                self.complete_reference(rt, reference, value)?;
                Ok(Feed::Complete(Item::Value(value)))
            }
        }
    }

    fn finish_set(&mut self, rt: &mut Rt, frame: Frame) -> PyResult<Value> {
        let Frame::Set { owner, frozen, .. } = frame else {
            unreachable!("set finalization only receives set frames");
        };
        match frozen {
            Frozen::Mutable => Ok(owner),
            Frozen::Building(reference) => {
                let ty = rt.ty(BuiltinType::FrozenSet);
                let value = typeops::call_type(rt, ty, &[owner], Value::NONE)?;
                self.complete_reference(rt, reference, value)?;
                Ok(value)
            }
        }
    }

    fn long(&mut self, rt: &mut Rt) -> PyResult<Value> {
        let signed = self.integer32(rt)?;
        if signed == i32::MIN {
            return Err(bad_data(rt, "long size out of range"));
        }
        let count = signed.unsigned_abs() as usize;
        if count == 0 {
            return Ok(Value::int(0).expect("zero"));
        }
        let mut limbs = Vec::new();
        limbs
            .try_reserve_exact((count * 15).div_ceil(32))
            .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        let mut accumulator = 0_u64;
        let mut bits = 0;
        for index in 0..count {
            let digit = u16::from_le_bytes(self.fixed(rt)?);
            if digit >= 0x8000 {
                return Err(bad_data(rt, "digit out of range in long"));
            }
            if digit == 0 && index + 1 == count {
                return Err(bad_data(rt, "unnormalized long data"));
            }
            accumulator |= u64::from(digit) << bits;
            bits += 15;
            if bits >= 32 {
                limbs.push(accumulator as u32);
                accumulator >>= 32;
                bits -= 32;
            }
        }
        if bits != 0 {
            limbs.push(accumulator as u32);
        }
        let sign = if signed < 0 { Sign::Minus } else { Sign::Plus };
        int::from_big(rt, BigInt::new(sign, limbs))
    }

    fn float_text(&mut self, rt: &mut Rt) -> PyResult<f64> {
        let count = usize::from(self.byte(rt)?);
        let data = self.read(rt, count)?;
        // The historical C parser stops at an embedded NUL, but consumes the field.
        let end = data
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(data.len());
        let data = &data[..end];
        let text = std::str::from_utf8(data).ok();
        if !data
            .iter()
            .any(|&byte| byte.is_ascii_whitespace() || byte == b'_')
            && let Some(value) = text.and_then(|text| text.parse::<f64>().ok())
        {
            return Ok(value);
        }
        let points: Vec<u32> = String::from_utf8_lossy(data)
            .chars()
            .map(u32::from)
            .collect();
        let text = string::from_code_points(rt, &points)?;
        let text = repr::repr(rt, text)?;
        let text = Gc::<string::Str>::downcast(text).expect("repr string");
        Err(rt.raise(
            Exc::ValueError,
            format!("could not convert string to float: {}", *text),
        ))
    }

    fn text(&mut self, rt: &mut Rt, code: u8) -> PyResult<Value> {
        let count = if matches!(code, b'z' | b'Z') {
            usize::from(self.byte(rt)?)
        } else {
            self.length(rt, "string")?
        };
        let value = if matches!(code, b'a' | b'A' | b'z' | b'Z') {
            // Despite its name TYPE_ASCII accepts the full Latin-1 range on read.
            let points: Vec<u32> = self
                .read(rt, count)?
                .iter()
                .copied()
                .map(u32::from)
                .collect();
            string::from_code_points(rt, &points)?
        } else {
            let encoding = intern::intern_static(rt, "utf-8")?;
            let errors = intern::intern_static(rt, "surrogatepass")?;
            let data = self.read(rt, count)?;
            bytes::decode(rt, data, encoding, errors)?
        };
        if matches!(code, b'A' | b'Z' | b't') {
            intern::intern(
                rt,
                Gc::<string::Str>::downcast(value).expect("decoded string"),
            )
        } else {
            Ok(value)
        }
    }
}

/// Releases a private input export without replacing an existing decoding error.
pub(super) fn release_input<T>(
    rt: &mut Rt,
    view: Option<Value>,
    result: PyResult<T>,
) -> PyResult<T> {
    let Some(view) = view else {
        return result;
    };
    let pending = result.as_ref().err().map(|_| rt.take_exception());
    let release = named_call(rt, view, "release", &[]);
    if let Some(exception) = pending {
        rt.clear_exception();
        return Err(rt.raise_value(exception));
    }
    release?;
    result
}

fn null_object(rt: &mut Rt, kind: &str) -> objects::Raised {
    rt.raise(
        Exc::TypeError,
        format!("NULL object in marshal data for {kind}"),
    )
}

// Never fall back to read(n): CPython requires readinto after its initial read(0).
fn read_into(rt: &mut Rt, file: Value, count: usize) -> PyResult<Vec<u8>> {
    let count_value = int::from_i64(rt, count as i64)?;
    let ty = rt.ty(BuiltinType::ByteArray);
    let scratch = typeops::call_type(rt, ty, &[count_value], Value::NONE)?;
    let view = objects::buffer::anonymous_memoryview(rt, scratch)?;
    let size = named_call(rt, file, "readinto", &[view])?;
    let size = number::index_isize(rt, size, Some(Exc::ValueError))?;
    if size != count as isize {
        return if size > count as isize {
            Err(rt.raise(
                Exc::ValueError,
                format!("read() returned too much data: {count} bytes requested, {size} returned"),
            ))
        } else {
            Err(rt.raise(Exc::EOFError, "EOF read where not expected"))
        };
    }
    Ok(bytes::as_vec(scratch).expect("bytearray scratch"))
}
