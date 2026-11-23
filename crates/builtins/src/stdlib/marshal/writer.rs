use core::hint::black_box;
use std::collections::HashMap;

use abi::Value;
use objects::dict::{self, Dict};
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, PyResult, Rt, attribute, bytes, complex, container, int, intern,
    list, string,
};

use vm::VmThread;
use vm::code::Code;

use super::{CODE, CODE_STAND_IN, CODE_TWIN, CODE_UNIT, CodePermission, FLAG_REF, MAX_DEPTH, Options};

struct Reference {
    index: u32,
    complete: bool,
}

#[derive(Clone, Copy)]
enum Sequence {
    Tuple(Gc<Tuple>),
    List(Gc<list::List>),
}

enum Task {
    Object(Value, usize),
    /// Makes a slice or frozendict referenceable once its contents are written.
    Complete(Value),
    Sequence {
        source: Sequence,
        next: usize,
        count: usize,
        depth: usize,
    },
    Dictionary {
        source: Gc<Dict>,
        cursor: usize,
        depth: usize,
    },
    /// Computes the sort keys (marshalled forms) of a set's elements; `set` is the set
    /// (held), whose size must still be the element count afterwards.
    SortSet {
        set: Value,
        elements: Vec<(Vec<u8>, Value)>,
        next: usize,
        depth: usize,
    },
    SortedSet {
        elements: std::vec::IntoIter<(Vec<u8>, Value)>,
        depth: usize,
    },
}

struct Writer {
    data: Vec<u8>,
    references: HashMap<u64, Reference>,
    tasks: Vec<Task>,
    held: Gc<list::List>,
    options: Options,
}

enum Step {
    Continue,
    SortKey(Value),
    Done,
}

enum BlobError {
    Size,
    Memory,
}

fn blob_error(rt: &mut Rt, error: BlobError) -> objects::Raised {
    match error {
        BlobError::Size => unsupported(rt),
        BlobError::Memory => rt.raise(Exc::MemoryError, ErrArg::Empty),
    }
}

/// Encodes one object without consuming the Rust call stack for nested containers.
pub(super) fn encode(rt: &mut Rt, root: Value, options: Options) -> PyResult<Vec<u8>> {
    // A buffer exporter may run Python and mutate the original graph. Retain visited
    // owners and scheduled children independently of that graph, just as CPython's
    // strong references do. The Rust work vectors themselves are not GC roots.
    let held = list::from_slice(rt, &[root])?;
    let held = Gc::<list::List>::downcast(held).expect("writer roots");
    // Independent set-sort writers use an explicit stack as well.
    let result = (|| {
        let mut writers = vec![Writer::new(root, options, held)];
        loop {
            let step = match writers.last_mut().expect("active writer").step(rt) {
                Ok(step) => step,
                Err(_) if writers.len() > 1 => {
                    // A failed independent set sort-key dump is translated by
                    // CPython's enclosing writer to its generic marshal error.
                    rt.clear_exception();
                    return Err(unsupported(rt));
                }
                Err(raised) => return Err(raised),
            };
            match step {
                Step::Continue => {}
                Step::SortKey(value) => {
                    if writers.len() >= MAX_DEPTH {
                        return Err(too_deep(rt));
                    }
                    writers.push(Writer::new(value, options, held));
                }
                Step::Done => {
                    let writer = writers.pop().expect("completed writer");
                    if let Some(parent) = writers.last_mut() {
                        parent.accept_key(writer.data);
                    } else {
                        return Ok(writer.data);
                    }
                }
            }
        }
    })();
    black_box((root, held));
    result
}

fn too_deep(rt: &mut Rt) -> objects::Raised {
    rt.raise(Exc::ValueError, "object too deeply nested to marshal")
}

fn unsupported(rt: &mut Rt) -> objects::Raised {
    rt.raise(Exc::ValueError, "unmarshallable object")
}

impl Writer {
    fn new(value: Value, options: Options, held: Gc<list::List>) -> Self {
        Self {
            data: Vec::new(),
            references: HashMap::new(),
            tasks: vec![Task::Object(value, 1)],
            held,
            options,
        }
    }

    fn hold(&self, rt: &mut Rt, value: Value) -> PyResult<()> {
        if objects::object_of(value).is_some() {
            list::append(rt, self.held, value)?;
        }
        Ok(())
    }

    fn reserve(&mut self, rt: &mut Rt, count: usize) -> PyResult<()> {
        self.data
            .try_reserve(count)
            .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))
    }

    fn integer32(&mut self, value: i32) {
        self.data.extend_from_slice(&value.to_le_bytes());
    }

    fn size(&mut self, rt: &mut Rt, value: usize) -> PyResult<()> {
        let value = i32::try_from(value).map_err(|_| unsupported(rt))?;
        self.integer32(value);
        Ok(())
    }

    fn reference(&mut self, rt: &mut Rt, value: Value) -> PyResult<Option<u8>> {
        if self.options.version < 3 {
            return Ok(Some(0));
        }
        if let Some(reference) = self.references.get(&value.to_bits()) {
            if !reference.complete {
                return Err(unsupported(rt));
            }
            self.data.push(b'r');
            self.data.extend_from_slice(&reference.index.to_le_bytes());
            return Ok(None);
        }
        let index = u32::try_from(self.references.len())
            .ok()
            .filter(|&index| index < i32::MAX as u32)
            .ok_or_else(|| rt.raise(Exc::ValueError, "too many objects"))?;
        self.references.insert(
            value.to_bits(),
            Reference {
                index,
                complete: !rt.is_exact(value, BuiltinType::Slice)
                    && !rt.is_exact(value, BuiltinType::FrozenDict)
                    && Gc::<Code>::downcast(value).is_none_or(|code| code.stand_in().is_none()),
            },
        );
        Ok(Some(FLAG_REF))
    }

    fn step(&mut self, rt: &mut Rt) -> PyResult<Step> {
        let Some(task) = self.tasks.pop() else {
            return Ok(Step::Done);
        };
        self.reserve(rt, 64)?;
        match task {
            Task::Sequence {
                source,
                next,
                count,
                depth,
            } => {
                if next < count {
                    let value = match source {
                        Sequence::Tuple(tuple) => tuple::item(tuple, next),
                        Sequence::List(list) => {
                            list::item_at(list, next).ok_or_else(|| unsupported(rt))?
                        }
                    };
                    self.tasks.push(Task::Sequence {
                        source,
                        next: next + 1,
                        count,
                        depth,
                    });
                    self.tasks.push(Task::Object(value, depth + 1));
                }
            }
            Task::Dictionary {
                source,
                mut cursor,
                depth,
            } => {
                if let Some((key, value)) = dict::next_item(source, &mut cursor) {
                    self.hold(rt, key)?;
                    self.hold(rt, value)?;
                    self.tasks.push(Task::Dictionary {
                        source,
                        cursor,
                        depth,
                    });
                    self.tasks.push(Task::Object(value, depth + 1));
                    self.tasks.push(Task::Object(key, depth + 1));
                } else {
                    if depth + 1 > MAX_DEPTH {
                        return Err(too_deep(rt));
                    }
                    self.data.push(b'0');
                }
            }
            Task::SortedSet {
                mut elements,
                depth,
            } => {
                if let Some((_, value)) = elements.next() {
                    self.tasks.push(Task::SortedSet { elements, depth });
                    self.tasks.push(Task::Object(value, depth + 1));
                }
            }
            Task::Complete(value) => {
                if let Some(reference) = self.references.get_mut(&value.to_bits()) {
                    reference.complete = true;
                }
            }
            Task::SortSet {
                set,
                mut elements,
                next,
                depth,
            } => {
                if next < elements.len() {
                    let element = elements[next].1;
                    self.tasks.push(Task::SortSet {
                        set,
                        elements,
                        next,
                        depth,
                    });
                    return Ok(Step::SortKey(element));
                }
                // Marshalling an element can run code (an audit hook, `__buffer__`) that
                // resizes the set: CPython's `WFERR_SET_CHANGED_SIZE`.
                if container::len(rt, set)? != elements.len() {
                    return Err(rt.raise(Exc::RuntimeError, "set changed size during iteration"));
                }
                elements.sort_by(|left, right| left.0.cmp(&right.0));
                self.tasks.push(Task::SortedSet {
                    elements: elements.into_iter(),
                    depth,
                });
            }
            Task::Object(value, depth) => {
                if depth > MAX_DEPTH {
                    return Err(too_deep(rt));
                }
                self.hold(rt, value)?;
                let singleton = if value.is_none() {
                    Some(b'N')
                } else if value == Value::FALSE {
                    Some(b'F')
                } else if value == Value::TRUE {
                    Some(b'T')
                } else if value == Value::ELLIPSIS {
                    Some(b'.')
                } else if value == rt.ty(BuiltinType::StopIteration).value(rt) {
                    Some(b'S')
                } else {
                    None
                };
                if let Some(code) = singleton {
                    self.data.push(code);
                } else if let Some(flag) = self.reference(rt, value)? {
                    self.object(rt, value, depth, flag)?;
                }
            }
        }
        Ok(Step::Continue)
    }

    fn accept_key(&mut self, data: Vec<u8>) {
        let Some(Task::SortSet { elements, next, .. }) = self.tasks.last_mut() else {
            unreachable!("a child writer supplies a set's next sort key");
        };
        elements[*next].0 = data;
        *next += 1;
    }

    fn object(&mut self, rt: &mut Rt, value: Value, depth: usize, flag: u8) -> PyResult<()> {
        if rt.is_exact(value, BuiltinType::Int) {
            self.number(rt, value, flag)?;
        } else if rt.is_exact(value, BuiltinType::Float) {
            self.data
                .push(if self.options.version > 1 { b'g' } else { b'f' } | flag);
            self.float(rt, value.as_f64())?;
        } else if rt.is_exact(value, BuiltinType::Complex) {
            let (real, imaginary) = complex::parts(rt, value).expect("complex parts");
            self.data
                .push(if self.options.version > 1 { b'y' } else { b'x' } | flag);
            self.float(rt, real)?;
            self.float(rt, imaginary)?;
        } else if rt.is_exact(value, BuiltinType::Str) {
            self.text(rt, Gc::<string::Str>::downcast(value).expect("str"), flag)?;
        } else if rt.is_exact(value, BuiltinType::Bytes) {
            let value = Gc::<bytes::Bytes>::downcast(value).expect("bytes");
            self.blob(rt, bytes::as_bytes(&value), flag)?;
        } else if Gc::<bytes::ByteArray>::downcast(value).is_some() {
            self.buffer(rt, value, flag)?;
        } else if rt.is_exact(value, BuiltinType::Tuple) {
            let tuple = Gc::<Tuple>::downcast(value).expect("tuple");
            let count = tuple::len(tuple);
            if self.options.version >= 4 && count < 256 {
                self.data.extend_from_slice(&[b')' | flag, count as u8]);
            } else {
                self.data.push(b'(' | flag);
                self.size(rt, count)?;
            }
            self.tasks.push(Task::Sequence {
                source: Sequence::Tuple(tuple),
                next: 0,
                count,
                depth,
            });
        } else if rt.is_exact(value, BuiltinType::List) {
            let list = Gc::<list::List>::downcast(value).expect("list");
            let count = list::len(list);
            self.data.push(b'[' | flag);
            self.size(rt, count)?;
            self.tasks.push(Task::Sequence {
                source: Sequence::List(list),
                next: 0,
                count,
                depth,
            });
        } else if rt.is_exact(value, BuiltinType::Dict) {
            let dictionary = Gc::<Dict>::downcast(value).expect("dict");
            self.data.push(b'{' | flag);
            self.tasks.push(Task::Dictionary {
                source: dictionary,
                cursor: 0,
                depth,
            });
        } else if rt.is_exact(value, BuiltinType::FrozenDict) {
            if self.options.version < 6 {
                return Err(unsupported(rt));
            }
            let storage = dict::frozen_storage(value).expect("frozendict storage");
            self.data.push(b'}' | flag);
            self.tasks.push(Task::Complete(value));
            self.tasks.push(Task::Dictionary {
                source: storage,
                cursor: 0,
                depth,
            });
        } else if rt.is_exact(value, BuiltinType::Set) || rt.is_exact(value, BuiltinType::FrozenSet)
        {
            self.data.push(
                if rt.is_exact(value, BuiltinType::Set) {
                    b'<'
                } else {
                    b'>'
                } | flag,
            );
            let count = container::len(rt, value)?;
            self.size(rt, count)?;
            let iterator = container::iter(rt, value)?;
            let mut elements = Vec::with_capacity(count);
            while let Some(element) = container::next(rt, iterator)? {
                self.hold(rt, element)?;
                elements.push((Vec::new(), element));
            }
            self.tasks.push(Task::SortSet {
                set: value,
                elements,
                next: 0,
                depth,
            });
        } else if rt.is_exact(value, BuiltinType::Slice) && self.options.version >= 5 {
            self.data.push(b':' | flag);
            self.tasks.push(Task::Complete(value));
            for name in ["step", "stop", "start"] {
                let name = intern::intern_static(rt, name)?;
                let part = attribute::getattr(rt, value, name)?;
                self.hold(rt, part)?;
                self.tasks.push(Task::Object(part, depth + 1));
            }
        } else if let Some(code) = Gc::<Code>::downcast(value) {
            if self.options.code == CodePermission::Disallow {
                return Err(rt.raise(Exc::ValueError, "marshalling code objects is disallowed"));
            }
            self.code(rt, code, depth, flag)?;
        } else {
            self.buffer(rt, value, flag)?;
        }
        Ok(())
    }

    /// A code object (ADR 0079): its unit's `compiler::cache` blob, or the reported fields
    /// of a stand-in or twin (the latter also records its original code object).
    fn code(&mut self, rt: &mut Rt, code: Gc<Code>, depth: usize, flag: u8) -> PyResult<()> {
        if let Some(fields) = code.stand_in() {
            let kind = if code.twin_original().is_some() {
                CODE_TWIN
            } else {
                CODE_STAND_IN
            };
            self.data.extend_from_slice(&[CODE | flag, kind]);
            self.tasks.push(Task::Complete(code.value(rt)));
            self.tasks.push(Task::Object(fields.value(rt), depth + 1));
            return Ok(());
        }
        // SAFETY: native module functions run on the Rt prefix of their VmThread.
        let vm = unsafe { VmThread::from_rt(rt) };
        vm::code::prepare_tree(vm, code)?;
        // Slice constants need format 5, as in CPython.
        let Some(unit) = vm::code::to_unit(vm, code)
            .filter(|unit| self.options.version >= 5 || !has_slice(unit))
        else {
            return Err(unsupported(rt));
        };
        let blob = compiler::cache::encode(&unit);
        self.data.extend_from_slice(&[CODE | flag, CODE_UNIT]);
        self.size(rt, blob.len())?;
        self.reserve(rt, blob.len())?;
        self.data.extend_from_slice(&blob);
        Ok(())
    }

    fn buffer(&mut self, rt: &mut Rt, value: Value, flag: u8) -> PyResult<()> {
        if let Ok(result) =
            objects::buffer::with_bytes(rt, value, |data| self.copy_blob(data, flag))
        {
            result.map_err(|error| blob_error(rt, error))
        } else {
            // CPython's marshal writer translates a failed buffer acquisition
            // (as well as an unsupported type) to its generic ValueError.
            rt.clear_exception();
            Err(unsupported(rt))
        }
    }

    fn blob(&mut self, rt: &mut Rt, data: &[u8], flag: u8) -> PyResult<()> {
        self.copy_blob(data, flag)
            .map_err(|error| blob_error(rt, error))
    }

    fn copy_blob(&mut self, data: &[u8], flag: u8) -> Result<(), BlobError> {
        let count = i32::try_from(data.len()).map_err(|_| BlobError::Size)?;
        self.data
            .try_reserve(data.len() + 5)
            .map_err(|_| BlobError::Memory)?;
        self.data.push(b's' | flag);
        self.integer32(count);
        self.data.extend_from_slice(data);
        Ok(())
    }

    fn number(&mut self, rt: &mut Rt, value: Value, flag: u8) -> PyResult<()> {
        if let Some(value) = int::to_i64(value).and_then(|value| i32::try_from(value).ok()) {
            self.data.push(b'i' | flag);
            self.integer32(value);
            return Ok(());
        }
        let count = int::with_big(value, |value| value.bits().div_ceil(15));
        let count = i32::try_from(count).map_err(|_| unsupported(rt))?;
        self.data.push(b'l' | flag);
        self.integer32(if int::is_negative(value) {
            -count
        } else {
            count
        });
        self.reserve(rt, count as usize * 2)?;
        int::with_big(value, |value| {
            let mut bits = 0;
            let mut accumulator = 0_u64;
            let mut remaining = count as usize;
            for word in value.iter_u32_digits() {
                accumulator |= u64::from(word) << bits;
                bits += 32;
                while bits >= 15 && remaining != 0 {
                    self.data
                        .extend_from_slice(&((accumulator & 0x7fff) as u16).to_le_bytes());
                    accumulator >>= 15;
                    bits -= 15;
                    remaining -= 1;
                }
                if remaining == 0 {
                    break;
                }
            }
            if remaining != 0 {
                self.data
                    .extend_from_slice(&(accumulator as u16).to_le_bytes());
            }
        });
        Ok(())
    }

    fn float(&mut self, rt: &mut Rt, number: f64) -> PyResult<()> {
        if self.options.version > 1 {
            self.data.extend_from_slice(&number.to_bits().to_le_bytes());
        } else {
            let text = float_text(number);
            self.reserve(rt, text.len() + 1)?;
            self.data.push(text.len() as u8);
            self.data.extend_from_slice(text.as_bytes());
        }
        Ok(())
    }

    fn text(&mut self, rt: &mut Rt, text: Gc<string::Str>, flag: u8) -> PyResult<()> {
        let interned = string::is_interned(text);
        if self.options.version >= 4 && string::is_ascii(text) {
            let length = string::len(text);
            let short = length < 256;
            let code = match (short, interned) {
                (true, true) => b'Z',
                (true, false) => b'z',
                (false, true) => b'A',
                (false, false) => b'a',
            };
            self.data.push(code | flag);
            if short {
                self.data.push(length as u8);
            } else {
                self.size(rt, length)?;
            }
            self.reserve(rt, length)?;
            self.data
                .extend(string::code_points(text).map(|point| point as u8));
        } else {
            self.data.push(
                if self.options.version >= 3 && interned {
                    b't'
                } else {
                    b'u'
                } | flag,
            );
            let encoding = intern::intern_static(rt, "utf-8")?;
            let errors = intern::intern_static(rt, "surrogatepass")?;
            let data = string::encode(rt, text, encoding, errors)?;
            self.size(rt, data.len())?;
            self.reserve(rt, data.len())?;
            self.data.extend_from_slice(&data);
        }
        Ok(())
    }
}

/// True when `unit` or a nested unit has a slice constant.
fn has_slice(unit: &compiler::CodeUnit) -> bool {
    unit.consts
        .iter()
        .any(|constant| matches!(constant, compiler::Constant::Slice { .. }))
        || unit.children.iter().any(has_slice)
}

// PyOS_double_to_string('g', 17), without allocating a temporary Python string.
// Rust's scientific formatter supplies correctly rounded 17 significant digits;
// only general-format decimal placement and CPython's exponent spelling differ.
fn float_text(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf"
        } else {
            "inf"
        }
        .to_owned();
    }
    let scientific = format!("{value:.16e}");
    let (mantissa, exponent) = scientific.split_once('e').expect("scientific float");
    let exponent: i32 = exponent.parse().expect("decimal exponent");
    if !(-4..17).contains(&exponent) {
        let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!("{mantissa}e{sign}{:02}", exponent.unsigned_abs());
    }
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa
        .trim_start_matches('-')
        .chars()
        .filter(|&ch| ch != '.')
        .collect();
    let mut output = String::with_capacity(24);
    if negative {
        output.push('-');
    }
    let point = exponent + 1;
    if point <= 0 {
        output.push_str("0.");
        output.extend(std::iter::repeat_n('0', (-point) as usize));
        output.push_str(&digits);
    } else if point as usize >= digits.len() {
        output.push_str(&digits);
        output.extend(std::iter::repeat_n('0', point as usize - digits.len()));
    } else {
        let point = point as usize;
        output.push_str(&digits[..point]);
        output.push('.');
        output.push_str(&digits[point..]);
    }
    if output.contains('.') {
        output.truncate(output.trim_end_matches('0').trim_end_matches('.').len());
    }
    output
}
