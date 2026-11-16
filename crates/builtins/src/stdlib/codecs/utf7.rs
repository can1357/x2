//! RFC 2152 UTF-7, including CPython's permissive decoding and incremental rollback.

use abi::Value;
use objects::string::Str;
use objects::{Exc, Gc, PyResult, Rt, bytes, string};

use super::{buffer, errors, get_attr, unicode_error};

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn digit(b: u8) -> Option<u32> {
    match b {
        b'A'..=b'Z' => Some(u32::from(b - b'A')),
        b'a'..=b'z' => Some(u32::from(b - b'a') + 26),
        b'0'..=b'9' => Some(u32::from(b - b'0') + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

const fn direct(cp: u32) -> bool {
    matches!(cp, 9 | 10 | 13 | 32..=42 | 44..=91 | 93..=125)
}

pub(super) fn encode(rt: &mut Rt, source: Gc<Str>) -> PyResult<Vec<u8>> {
    let mut output = Vec::new();
    let capacity = string::len(source)
        .checked_mul(8)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
    output
        .try_reserve(capacity)
        .map_err(|_| rt.raise(Exc::MemoryError, ""))?;
    let mut shift = false;
    let mut bits = 0_u32;
    let mut buffer = 0_u32;
    for cp in string::code_points(source) {
        if direct(cp) {
            if shift {
                if bits != 0 {
                    output.push(BASE64[((buffer << (6 - bits)) & 63) as usize]);
                }
                if digit(cp as u8).is_some() || cp == u32::from(b'-') {
                    output.push(b'-');
                }
                shift = false;
                bits = 0;
                buffer = 0;
            }
            output.push(cp as u8);
            continue;
        }
        if !shift && cp == u32::from(b'+') {
            output.extend(b"+-");
            continue;
        }
        if !shift {
            output.push(b'+');
            shift = true;
        }
        let units = if cp >= 0x10000 {
            [
                0xd800 | ((cp - 0x10000) >> 10),
                0xdc00 | ((cp - 0x10000) & 1023),
            ]
        } else {
            [cp, 0]
        };
        let count = if cp >= 0x10000 { 2 } else { 1 };
        for &unit in &units[..count] {
            buffer = (buffer << 16) | unit;
            bits += 16;
            while bits >= 6 {
                bits -= 6;
                output.push(BASE64[((buffer >> bits) & 63) as usize]);
            }
            buffer &= (1 << bits) - 1;
        }
    }
    if bits != 0 {
        output.push(BASE64[((buffer << (6 - bits)) & 63) as usize]);
    }
    if shift {
        output.push(b'-');
    }
    Ok(output)
}

#[derive(Clone, Copy)]
pub(super) enum Mode {
    Final,
    Incremental,
}

fn error(
    rt: &mut Rt,
    data: &mut Vec<u8>,
    output: &mut Vec<u32>,
    policy: &str,
    start: usize,
    end: usize,
    reason: &str,
) -> PyResult<usize> {
    let input = bytes::from_bytes(rt, data)?;
    let exception = unicode_error(
        rt,
        Exc::UnicodeDecodeError,
        "utf7",
        input,
        start,
        end,
        reason,
    )?;
    let (replacement, next) = errors::invoke(rt, policy, exception)?;
    let replacement = Gc::<Str>::downcast(replacement).expect("validated decoding replacement");
    output
        .try_reserve(string::len(replacement))
        .map_err(|_| rt.raise(Exc::MemoryError, ""))?;
    output.extend(string::code_points(replacement));
    let input = get_attr(rt, exception, "object")?;
    *data = buffer(rt, input)?;
    Ok(next)
}

pub(super) fn decode(
    rt: &mut Rt,
    input: &[u8],
    policy: &str,
    mode: Mode,
) -> PyResult<(Value, usize)> {
    let mut data = input.to_vec();
    let mut output = Vec::new();
    output
        .try_reserve(data.len())
        .map_err(|_| rt.raise(Exc::MemoryError, ""))?;
    let mut position = 0;
    let mut shift = false;
    let mut shift_start = 0;
    let mut output_start = 0;
    let mut bits = 0_u32;
    let mut accumulator = 0_u32;
    let mut surrogate: Option<u32> = None;
    loop {
        while position < data.len() {
            let b = data[position];
            if shift {
                if let Some(digit) = digit(b) {
                    accumulator = (accumulator << 6) | digit;
                    bits += 6;
                    position += 1;
                    if bits >= 16 {
                        bits -= 16;
                        let unit = accumulator >> bits;
                        accumulator &= (1 << bits) - 1;
                        if let Some(high) = surrogate.take() {
                            if (0xdc00..=0xdfff).contains(&unit) {
                                let high = (high - 0xd800) << 10;
                                let low = unit - 0xdc00;
                                output.push(0x10000 + high + low);
                                continue;
                            }
                            output.push(high);
                        }
                        if (0xd800..=0xdbff).contains(&unit) {
                            surrogate = Some(unit);
                        } else {
                            output.push(unit);
                        }
                    }
                } else {
                    shift = false;
                    let reason = if bits >= 6 {
                        Some("partial character in shift sequence")
                    } else if bits != 0 && accumulator != 0 {
                        Some("non-zero padding bits in shift sequence")
                    } else {
                        None
                    };
                    if let Some(reason) = reason {
                        position += 1;
                        position = error(
                            rt,
                            &mut data,
                            &mut output,
                            policy,
                            shift_start,
                            position,
                            reason,
                        )?;
                        surrogate = None;
                        continue;
                    }
                    if b <= 127
                        && b != b'+'
                        && let Some(high) = surrogate.take()
                    {
                        output.push(high);
                    }
                    surrogate = None;
                    if b == b'-' {
                        position += 1;
                    }
                }
            } else if b == b'+' {
                shift_start = position;
                position += 1;
                if data.get(position) == Some(&b'-') {
                    position += 1;
                    output.push(u32::from(b'+'));
                } else if data.get(position).is_some_and(|b| digit(*b).is_none()) {
                    position += 1;
                    position = error(
                        rt,
                        &mut data,
                        &mut output,
                        policy,
                        shift_start,
                        position,
                        "ill-formed sequence",
                    )?;
                } else {
                    shift = true;
                    output_start = output.len();
                    bits = 0;
                    accumulator = 0;
                    surrogate = None;
                }
            } else if b <= 127 {
                output.push(u32::from(b));
                position += 1;
            } else {
                let start = position;
                position += 1;
                position = error(
                    rt,
                    &mut data,
                    &mut output,
                    policy,
                    start,
                    position,
                    "unexpected special character",
                )?;
            }
        }
        if shift
            && matches!(mode, Mode::Final)
            && (surrogate.is_some() || bits >= 6 || (bits != 0 && accumulator != 0))
        {
            shift = false;
            let end = data.len();
            position = error(
                rt,
                &mut data,
                &mut output,
                policy,
                shift_start,
                end,
                "unterminated shift sequence",
            )?;
            if position < data.len() {
                continue;
            }
        }
        let consumed = if shift && matches!(mode, Mode::Incremental) {
            output.truncate(output_start);
            shift_start
        } else {
            position
        };
        let output = string::from_code_points(rt, &output)?;
        return Ok((output, consumed));
    }
}
