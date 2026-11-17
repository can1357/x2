//! Compiled struct layouts, including zero-repeat native alignment.

use abi::Value;
use objects::{Exc, Gc, PyResult, Rt, TypeFlags, bytes, string};

/// One run of equally sized fields in a compiled format.
pub(super) struct Field {
    /// Format character.
    pub code: u8,
    /// Byte offset of the run.
    pub offset: usize,
    /// Bytes occupied by one field.
    pub size: usize,
    /// Number of Python arguments/results in this run.
    pub repeat: usize,
}

/// Byte order independent of native field alignment.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ByteOrder {
    /// Least significant byte first.
    Little,
    /// Most significant byte first.
    Big,
}

impl ByteOrder {
    /// Whether this byte order matches native scalar storage.
    pub(super) const fn is_native(self) -> bool {
        matches!(self, Self::Little) == cfg!(target_endian = "little")
    }
}

#[derive(Clone, Copy)]
enum Alignment {
    Native,
    Standard,
}

/// Immutable, callback-safe compiled format shared by Struct and its iterators.
pub(super) struct Compiled {
    /// Original ASCII spelling, retained for the format property and repr.
    pub text: Vec<u8>,
    /// Runs excluding padding and zero-repeat scalars.
    pub fields: Vec<Field>,
    /// Total byte length.
    pub size: usize,
    /// Number of arguments/results.
    pub count: usize,
    /// Byte order, independently of native alignment.
    pub order: ByteOrder,
}

const fn dimensions(code: u8, alignment: Alignment) -> Option<(usize, usize)> {
    let native = matches!(alignment, Alignment::Native);
    let result = match code {
        b'x' | b'c' | b's' | b'p' | b'b' | b'B' | b'?' => (1, 1),
        b'e' => (2, align_of::<u16>()),
        b'h' | b'H' => (2, align_of::<libc::c_short>()),
        b'i' | b'I' => (4, align_of::<libc::c_int>()),
        b'l' | b'L' if native => (size_of::<libc::c_long>(), align_of::<libc::c_long>()),
        b'l' | b'L' => (4, 1),
        b'q' | b'Q' => (8, align_of::<libc::c_longlong>()),
        b'n' | b'N' | b'P' if native => (size_of::<usize>(), align_of::<usize>()),
        b'f' => (4, align_of::<f32>()),
        b'd' => (8, align_of::<f64>()),
        b'F' => (8, align_of::<f32>()),
        b'D' => (16, align_of::<f64>()),
        _ => return None,
    };
    Some((result.0, if native { result.1 } else { 1 }))
}

fn non_ascii(rt: &mut Rt) -> objects::Raised {
    rt.raise(Exc::ValueError, "non-ASCII character in struct format")
}

/// Converts the accepted str/bytes format and compiles checked offsets and counts.
pub(super) fn compile(rt: &mut Rt, value: Value) -> PyResult<Compiled> {
    let text = if rt.has_type_flags(value, TypeFlags::STR_SUBCLASS) {
        let text = Gc::<string::Str>::downcast(value).expect("str format");
        if !string::is_ascii(text) {
            return Err(non_ascii(rt));
        }
        let mut result = Vec::new();
        result
            .try_reserve_exact(string::len(text))
            .map_err(|_| rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
        result.extend(string::code_points(text).map(|point| point as u8));
        result
    } else if rt.has_type_flags(value, TypeFlags::BYTES_SUBCLASS) {
        // Bytes are decoded with surrogateescape, so any non-ASCII byte is non-ASCII text.
        let data = bytes::as_vec(value).expect("bytes format");
        if !data.is_ascii() {
            return Err(non_ascii(rt));
        }
        data
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "Struct() argument 1 must be a str or bytes object, not {}",
                rt.type_name(value)
            ),
        ));
    };
    if text.contains(&0) {
        return Err(super::error(rt, "embedded null character"));
    }
    let prefix = text.first().copied().unwrap_or(b'@');
    let explicit = matches!(prefix, b'@' | b'=' | b'<' | b'>' | b'!');
    let alignment = if !explicit || prefix == b'@' {
        Alignment::Native
    } else {
        Alignment::Standard
    };
    let order = match prefix {
        b'<' => ByteOrder::Little,
        b'>' | b'!' => ByteOrder::Big,
        _ if cfg!(target_endian = "little") => ByteOrder::Little,
        _ => ByteOrder::Big,
    };
    let mut result = Compiled {
        text,
        fields: Vec::new(),
        size: 0,
        count: 0,
        order,
    };
    let mut index = usize::from(explicit);
    while index < result.text.len() {
        let mut code = result.text[index];
        index += 1;
        if matches!(code, b' ' | b'\t' | b'\n' | b'\r' | 11 | 12) {
            continue;
        }
        let mut count = 1_usize;
        if code.is_ascii_digit() {
            count = usize::from(code - b'0');
            while index < result.text.len() && result.text[index].is_ascii_digit() {
                count = count
                    .checked_mul(10)
                    .and_then(|n| n.checked_add(usize::from(result.text[index] - b'0')))
                    .filter(|&n| isize::try_from(n).is_ok())
                    .ok_or_else(|| super::error(rt, "total struct size too long"))?;
                index += 1;
            }
            if index == result.text.len() {
                return Err(super::error(
                    rt,
                    "repeat count given without format specifier",
                ));
            }
            code = result.text[index];
            index += 1;
        }
        // The two-character complex spellings `Zf` and `Zd` are aliases of `F` and `D`.
        if code == b'Z' {
            code = match result.text.get(index) {
                Some(b'f') => b'F',
                Some(b'd') => b'D',
                _ => return Err(super::error(rt, "bad char in struct format")),
            };
            index += 1;
        }
        let (size, alignment) = dimensions(code, alignment)
            .ok_or_else(|| super::error(rt, "bad char in struct format"))?;
        let offset = result
            .size
            .checked_add(alignment - 1)
            .map(|n| n & !(alignment - 1))
            .filter(|&n| isize::try_from(n).is_ok())
            .ok_or_else(|| super::error(rt, "total struct size too long"))?;
        result.size = count
            .checked_mul(size)
            .and_then(|n| n.checked_add(offset))
            .filter(|&n| isize::try_from(n).is_ok())
            .ok_or_else(|| super::error(rt, "total struct size too long"))?;
        let string = matches!(code, b's' | b'p');
        let repeat = if string {
            1
        } else if code == b'x' {
            0
        } else {
            count
        };
        result.count = result
            .count
            .checked_add(repeat)
            .filter(|&n| isize::try_from(n).is_ok())
            .ok_or_else(|| super::error(rt, "total struct size too long"))?;
        if repeat != 0 {
            result
                .fields
                .try_reserve(1)
                .map_err(|_| rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
            result.fields.push(Field {
                code,
                offset,
                size: if string { count } else { size },
                repeat,
            });
        }
    }
    Ok(result)
}
