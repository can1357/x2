//! CPython's location table (`co_linetable`, `Objects/locations.md`): encoding for the
//! assembler and decoding for `co_lines()` and `co_positions()` of code objects that carry
//! CPython bytecode.
//!
//! The table is a sequence of entries, each covering 1 to 8 code units. An entry starts with
//! a byte `1 kkkk lll` (`kkkk` the [`kind`], `lll` the length minus one) followed by the
//! kind's payload; lines are deltas from the previous entry's line (starting at
//! `co_firstlineno`), varints are little-endian 6-bit groups with `0x40` as continuation bit.

use super::seq::Loc;
use crate::{Location, PositionEntry};

/// Entry kinds (`_PyCodeLocationInfoKind` in `Include/cpython/code.h`).
mod kind {
    /// `PY_CODE_LOCATION_INFO_SHORT0`: same line, column group `0..=9` in the kind.
    pub const SHORT0: u8 = 0;
    /// `PY_CODE_LOCATION_INFO_ONE_LINE0`: line delta 0..=2 in the kind, two column bytes.
    pub const ONE_LINE0: u8 = 10;
    /// `PY_CODE_LOCATION_INFO_ONE_LINE2`.
    pub const ONE_LINE2: u8 = 12;
    /// `PY_CODE_LOCATION_INFO_NO_COLUMNS`: a signed line delta only.
    pub const NO_COLUMNS: u8 = 13;
    /// `PY_CODE_LOCATION_INFO_LONG`: line delta, end-line delta and both columns plus one.
    pub const LONG: u8 = 14;
    /// `PY_CODE_LOCATION_INFO_NONE`: no location.
    pub const NONE: u8 = 15;
}

/// The location part of CPython's assembler (`struct assembler`'s `a_linetable`,
/// `a_lineno`): writes entries for runs of code units.
pub(super) struct Writer {
    /// The table so far.
    table: Vec<u8>,
    /// `a_lineno`: the line of the last entry that carried one.
    lineno: i32,
}

impl Writer {
    /// An empty table whose line deltas start from `firstlineno`.
    pub(super) const fn new(firstlineno: i32) -> Self {
        Self {
            table: Vec::new(),
            lineno: firstlineno,
        }
    }

    /// The finished table.
    pub(super) fn finish(self) -> Vec<u8> {
        self.table
    }

    /// `write_location_entry_start` (`pycore_code.h`).
    fn write_entry_start(&mut self, code: u8, length: i32) {
        debug_assert!(code & 15 == code && (1..=8).contains(&length));
        self.table.push(0x80 | (code << 3) | (length - 1) as u8);
    }

    /// `write_varint` (`pycore_code.h`).
    fn write_varint(&mut self, mut val: u32) {
        while val >= 64 {
            self.table.push(64 | (val & 63) as u8);
            val >>= 6;
        }
        self.table.push(val as u8);
    }

    /// `write_signed_varint` (`pycore_code.h`).
    fn write_signed_varint(&mut self, val: i32) {
        let uval = if val < 0 {
            (val.unsigned_abs() << 1) | 1
        } else {
            (val as u32) << 1
        };
        self.write_varint(uval);
    }

    /// `write_location_info_short_form`.
    fn write_short_form(&mut self, length: i32, column: i32, end_column: i32) {
        debug_assert!(column < 80 && end_column >= column && end_column - column < 16);
        let column_low_bits = column & 7;
        let column_group = column >> 3;
        self.write_entry_start(kind::SHORT0 + column_group as u8, length);
        self.table
            .push(((column_low_bits << 4) | (end_column - column)) as u8);
    }

    /// `write_location_info_oneline_form`.
    fn write_oneline_form(&mut self, length: i32, line_delta: i32, column: i32, end_column: i32) {
        debug_assert!((0..3).contains(&line_delta) && column < 128 && end_column < 128);
        self.write_entry_start(kind::ONE_LINE0 + line_delta as u8, length);
        self.table.push(column as u8);
        self.table.push(end_column as u8);
    }

    /// `write_location_info_long_form`.
    fn write_long_form(&mut self, loc: Loc, length: i32) {
        self.write_entry_start(kind::LONG, length);
        self.write_signed_varint(loc.line - self.lineno);
        debug_assert!(loc.end_line >= loc.line);
        self.write_varint((loc.end_line - loc.line) as u32);
        self.write_varint((loc.col + 1) as u32);
        self.write_varint((loc.end_col + 1) as u32);
    }

    /// `write_location_info_entry`: one entry of `isize` (1 to 8) code units at `loc`.
    fn write_entry(&mut self, loc: Loc, isize: i32) {
        if loc.line == Loc::NONE.line {
            self.write_entry_start(kind::NONE, isize);
            return;
        }
        let line_delta = loc.line - self.lineno;
        let column = loc.col;
        let end_column = loc.end_col;
        if column < 0 || end_column < 0 {
            if loc.end_line == loc.line || loc.end_line < 0 {
                self.write_entry_start(kind::NO_COLUMNS, isize);
                self.write_signed_varint(line_delta);
                self.lineno = loc.line;
                return;
            }
        } else if loc.end_line == loc.line {
            if line_delta == 0 && column < 80 && end_column - column < 16 && end_column >= column {
                self.write_short_form(isize, column, end_column);
                return;
            }
            if (0..3).contains(&line_delta) && column < 128 && end_column < 128 {
                self.write_oneline_form(isize, line_delta, column, end_column);
                self.lineno = loc.line;
                return;
            }
        }
        self.write_long_form(loc, isize);
        self.lineno = loc.line;
    }

    /// `assemble_emit_location`: entries for `isize` code units at `loc`, at most 8 each.
    pub(super) fn emit_location(&mut self, loc: Loc, mut isize: i32) {
        if isize == 0 {
            return;
        }
        while isize > 8 {
            self.write_entry(loc, 8);
            isize -= 8;
        }
        self.write_entry(loc, isize);
    }
}

/// A reader over a location table (`PyCodeAddressRange` and its `opaque` cursor in
/// `Objects/codeobject.c`); malformed input ends the table.
struct Ranges<'a> {
    /// The table.
    table: &'a [u8],
    /// `lo_next`: the start of the next entry.
    next: usize,
    /// `computed_line`.
    computed_line: i64,
    /// `ar_start`, in bytes.
    start: i32,
    /// `ar_end`, in bytes.
    end: i32,
    /// `ar_line`; `-1` for none.
    line: i64,
}

impl<'a> Ranges<'a> {
    /// `_PyLineTable_InitAddressRange`.
    const fn new(table: &'a [u8], firstlineno: i32) -> Self {
        Self {
            table,
            next: 0,
            computed_line: firstlineno as i64,
            start: -1,
            end: 0,
            line: -1,
        }
    }

    /// `at_end`.
    const fn at_end(&self) -> bool {
        self.next >= self.table.len()
    }

    /// `read_byte`, advancing; `None` past the end.
    fn read_byte(&mut self) -> Option<u8> {
        let byte = *self.table.get(self.next)?;
        self.next += 1;
        Some(byte)
    }

    /// Payload bytes cannot start the next entry.
    fn read_payload_byte(&mut self) -> Option<u8> {
        self.read_byte().filter(|byte| byte & 0x80 == 0)
    }

    /// `read_varint`.
    fn read_varint(&mut self) -> Option<u64> {
        let mut val = 0;
        // A signed difference between two u32 lines needs up to 33 bits.
        for shift in (0..36).step_by(6) {
            let group = self.read_payload_byte()?;
            val |= u64::from(group & 63) << shift;
            if group & 64 == 0 {
                return Some(val);
            }
        }
        None
    }

    /// `read_signed_varint`.
    fn read_signed_varint(&mut self) -> Option<i64> {
        let uval = self.read_varint()?;
        let magnitude = (uval >> 1) as i64;
        Some(if uval & 1 != 0 { -magnitude } else { magnitude })
    }

    /// `advance_with_locations`: the next entry with its end line and columns (`-1` for
    /// none); `None` at the end or on malformed input.
    fn advance_with_locations(&mut self) -> Option<(i64, i64, i64)> {
        let first_byte = self.read_byte()?;
        if first_byte & 0x80 == 0 {
            return None;
        }
        let code = (first_byte >> 3) & 15;
        self.start = self.end;
        self.end = self
            .start
            .checked_add((i32::from(first_byte & 7) + 1) * 2)?;
        Some(match code {
            kind::NONE => {
                self.line = -1;
                (-1, -1, -1)
            }
            kind::LONG => {
                self.computed_line = self.computed_line.checked_add(self.read_signed_varint()?)?;
                self.line = self.computed_line;
                let end_line = self.line.checked_add(self.read_varint()? as i64)?;
                let column = self.read_varint()? as i64 - 1;
                let end_column = self.read_varint()? as i64 - 1;
                (end_line, column, end_column)
            }
            kind::NO_COLUMNS => {
                self.computed_line = self.computed_line.checked_add(self.read_signed_varint()?)?;
                self.line = self.computed_line;
                (self.line, -1, -1)
            }
            kind::ONE_LINE0..=kind::ONE_LINE2 => {
                self.computed_line = self
                    .computed_line
                    .checked_add(i64::from(code - kind::ONE_LINE0))?;
                self.line = self.computed_line;
                let column = i64::from(self.read_payload_byte()?);
                let end_column = i64::from(self.read_payload_byte()?);
                (self.line, column, end_column)
            }
            _ => {
                // Short forms.
                let second_byte = self.read_payload_byte()?;
                self.line = self.computed_line;
                let column = i64::from(code) << 3 | i64::from(second_byte >> 4);
                (self.line, column, column + i64::from(second_byte & 15))
            }
        })
    }

    /// `_PyLineTable_NextAddressRange` (`advance`): the next entry's range and line; `None`
    /// at the end or on malformed input.
    fn next_range(&mut self) -> Option<(i32, i32, i64)> {
        if self.at_end() {
            return None;
        }
        self.advance_with_locations()?;
        // Skip anything up to the next entry start, as `advance` does.
        while self.next < self.table.len() && self.table[self.next] & 0x80 == 0 {
            self.next += 1;
        }
        Some((self.start, self.end, self.line))
    }
}

/// `-1` as `None`, as `_source_offset_converter` yields it.
fn offset(value: i64) -> Option<i32> {
    i32::try_from(value).ok().filter(|&offset| offset != -1)
}

/// Strictly decodes a complete location table into x2 position runs.
///
/// A run may be split between entries of the CPython encoding; coalesce it before the
/// instruction-boundary check in the bytecode verifier.
pub fn location_runs(
    linetable: &[u8],
    firstlineno: i32,
    code_units: usize,
) -> Option<Vec<PositionEntry>> {
    let mut ranges = Ranges::new(linetable, firstlineno);
    let mut runs: Vec<PositionEntry> = Vec::new();
    let end = code_units.checked_mul(2)?;
    while !ranges.at_end() {
        let (end_line, col, end_col) = ranges.advance_with_locations()?;
        if ranges.end as usize > end {
            return None;
        }
        let location = if ranges.line == -1 && end_line == -1 && col == -1 && end_col == -1 {
            Location::NONE
        } else {
            Location {
                line: u32::try_from(ranges.line).ok()?,
                end_line: u32::try_from(end_line).ok()?,
                col: u32::try_from(col.max(0)).ok()?,
                end_col: u32::try_from(end_col.max(0)).ok()?,
            }
        };
        if runs.last().is_none_or(|run| run.location != location) {
            runs.push(PositionEntry {
                pc: (ranges.start / 2) as u32,
                location,
            });
        }
    }
    (ranges.end as usize == end).then_some(runs)
}

/// `code.co_positions()` of a code object with this `co_linetable` and `co_firstlineno`.
///
/// One entry per code unit of the bytecode (`code_units` = `len(co_code) / 2`), each
/// `(lineno, end_lineno, col_offset, end_col_offset)` with `None` where CPython yields `None`
/// (`positionsiter_next` in `Objects/codeobject.c`). Like CPython's iterator it stops where
/// the table ends; it also stops after `code_units` entries or at malformed input.
pub fn positions(linetable: &[u8], firstlineno: i32, code_units: usize) -> Vec<[Option<i32>; 4]> {
    let mut ranges = Ranges::new(linetable, firstlineno);
    let mut out = Vec::with_capacity(code_units);
    let mut current = (-1, -1, -1);
    let mut pc = 0;
    while out.len() < code_units {
        if pc >= ranges.end {
            if ranges.at_end() {
                break;
            }
            let Some(entry) = ranges.advance_with_locations() else {
                break;
            };
            current = entry;
        }
        pc += 2;
        let (end_line, column, end_column) = current;
        out.push([
            offset(ranges.line),
            offset(end_line),
            offset(column),
            offset(end_column),
        ]);
    }
    out
}

/// `code.co_lines()` of a code object with this `co_linetable` and `co_firstlineno`.
///
/// The `(start, end, line)` triples (byte offsets; `None` line for no-location ranges),
/// exactly as CPython yields them (`lineiter_next` in `Objects/codeobject.c`): consecutive
/// entries with the same line merge into one range. Decoding stops at malformed input or at a
/// range starting at or past `code_bytes` (`len(co_code)`).
pub fn lines(
    linetable: &[u8],
    firstlineno: i32,
    code_bytes: usize,
) -> Vec<(i32, i32, Option<i32>)> {
    let mut ranges = Ranges::new(linetable, firstlineno);
    let mut out: Vec<(i32, i32, Option<i32>)> = Vec::new();
    let mut last_line = None;
    while let Some((start, end, line)) = ranges.next_range() {
        if usize::try_from(start).is_ok_and(|start| start >= code_bytes) {
            break;
        }
        match out.last_mut() {
            Some(previous) if last_line == Some(line) => previous.1 = end,
            _ => out.push((start, end, offset(line))),
        }
        last_line = Some(line);
    }
    out
}

/// The decoder and encoder against tables CPython 3.15.2 wrote.
#[cfg(test)]
mod tests {
    use super::{Loc, Writer, lines, positions};

    /// A `co_linetable` from CPython 3.15.2 with what its code object's `co_positions()` and
    /// `co_lines()` yield.
    struct Fixture {
        /// `co_linetable`.
        table: &'static [u8],
        /// `co_firstlineno`.
        firstlineno: i32,
        /// `len(co_code)`.
        code_bytes: usize,
        /// `list(co_positions())`.
        positions: &'static [[Option<i32>; 4]],
        /// `list(co_lines())`.
        lines: &'static [(i32, i32, Option<i32>)],
    }

    /// Tables `python3.15` compiled (functions of a small test source and the smallest
    /// stdlib function with a no-columns entry); together they use every entry kind (short
    /// forms 0 to 2, one-line forms 0 to 2, no columns, long, none).
    const FIXTURES: &[Fixture] = &[
        // `multiline`
        Fixture {
            table: &[
                0x81, 0x00, 0xd8, 0x09, 0x0a, 0xd8, 0x09, 0x0a, 0xf5, 0x03, 0x01, 0x0a, 0x0b, 0x80,
                0x41, 0xf4, 0x06, 0x00, 0x0d, 0x12, 0x90, 0x21, 0x8b, 0x48, 0xf3, 0x03, 0x01, 0x0c,
                0x16, 0xdb, 0x0c, 0x14, 0xf0, 0x03, 0x00, 0x13, 0x14, 0x8a, 0x41, 0xd9, 0x0c, 0x14,
                0xf1, 0x03, 0x01, 0x0c, 0x16, 0xf0, 0x00, 0x01, 0x05, 0x16, 0xf9, 0xf2, 0x00, 0x01,
                0x0c, 0x16,
            ],
            firstlineno: 5,
            code_bytes: 86,
            positions: &[
                [Some(5), Some(5), Some(0), Some(0)],
                [Some(5), Some(5), Some(0), Some(0)],
                [Some(6), Some(6), Some(9), Some(10)],
                [Some(7), Some(7), Some(9), Some(10)],
                [Some(6), Some(7), Some(9), Some(10)],
                [Some(6), Some(7), Some(9), Some(10)],
                [Some(6), Some(7), Some(9), Some(10)],
                [Some(6), Some(7), Some(9), Some(10)],
                [Some(6), Some(7), Some(9), Some(10)],
                [Some(6), Some(7), Some(9), Some(10)],
                [Some(6), Some(6), Some(4), Some(5)],
                [Some(9), Some(9), Some(12), Some(17)],
                [Some(9), Some(9), Some(12), Some(17)],
                [Some(9), Some(9), Some(12), Some(17)],
                [Some(9), Some(9), Some(12), Some(17)],
                [Some(9), Some(9), Some(12), Some(17)],
                [Some(9), Some(9), Some(18), Some(19)],
                [Some(9), Some(9), Some(12), Some(20)],
                [Some(9), Some(9), Some(12), Some(20)],
                [Some(9), Some(9), Some(12), Some(20)],
                [Some(9), Some(9), Some(12), Some(20)],
                [Some(8), Some(9), Some(11), Some(21)],
                [Some(8), Some(9), Some(11), Some(21)],
                [Some(8), Some(9), Some(11), Some(21)],
                [Some(8), Some(9), Some(11), Some(21)],
                [Some(9), Some(9), Some(12), Some(20)],
                [Some(9), Some(9), Some(12), Some(20)],
                [Some(9), Some(9), Some(12), Some(20)],
                [Some(9), Some(9), Some(12), Some(20)],
                [Some(8), Some(8), Some(18), Some(19)],
                [Some(8), Some(8), Some(12), Some(13)],
                [Some(8), Some(8), Some(12), Some(13)],
                [Some(8), Some(8), Some(12), Some(13)],
                [Some(9), Some(9), Some(12), Some(20)],
                [Some(9), Some(9), Some(12), Some(20)],
                [Some(8), Some(9), Some(11), Some(21)],
                [Some(8), Some(9), Some(11), Some(21)],
                [Some(8), Some(9), Some(4), Some(21)],
                [None, None, None, None],
                [None, None, None, None],
                [Some(8), Some(9), Some(11), Some(21)],
                [Some(8), Some(9), Some(11), Some(21)],
                [Some(8), Some(9), Some(11), Some(21)],
            ],
            lines: &[
                (0, 4, Some(5)),
                (4, 6, Some(6)),
                (6, 8, Some(7)),
                (8, 22, Some(6)),
                (22, 42, Some(9)),
                (42, 50, Some(8)),
                (50, 58, Some(9)),
                (58, 66, Some(8)),
                (66, 70, Some(9)),
                (70, 76, Some(8)),
                (76, 80, None),
                (80, 86, Some(8)),
            ],
        },
        // `wide`
        Fixture {
            table: &[
                0x81, 0x00, 0xf0, 0x02, 0x00, 0x0c, 0x5c, 0x02, 0xf7, 0x00, 0x00, 0x0c, 0x40, 0x03,
                0xf1, 0x00, 0x00, 0x0c, 0x40, 0x03, 0xf0, 0x00, 0x00, 0x05, 0x40, 0x03,
            ],
            firstlineno: 11,
            code_bytes: 28,
            positions: &[
                [Some(11), Some(11), Some(0), Some(0)],
                [Some(11), Some(11), Some(0), Some(0)],
                [Some(12), Some(12), Some(11), Some(155)],
                [Some(12), Some(12), Some(11), Some(191)],
                [Some(12), Some(12), Some(11), Some(191)],
                [Some(12), Some(12), Some(11), Some(191)],
                [Some(12), Some(12), Some(11), Some(191)],
                [Some(12), Some(12), Some(11), Some(191)],
                [Some(12), Some(12), Some(11), Some(191)],
                [Some(12), Some(12), Some(11), Some(191)],
                [Some(12), Some(12), Some(11), Some(191)],
                [Some(12), Some(12), Some(11), Some(191)],
                [Some(12), Some(12), Some(11), Some(191)],
                [Some(12), Some(12), Some(4), Some(191)],
            ],
            lines: &[(0, 4, Some(11)), (4, 28, Some(12))],
        },
        // `gaps`
        Fixture {
            table: &[
                0x81, 0x00, 0xd8, 0x08, 0x09, 0x80, 0x41, 0xe0, 0x08, 0x09, 0x80, 0x41, 0xd8, 0x0c,
                0x0d, 0xd0, 0x0b, 0x61, 0xd0, 0x04, 0x61,
            ],
            firstlineno: 14,
            code_bytes: 18,
            positions: &[
                [Some(14), Some(14), Some(0), Some(0)],
                [Some(14), Some(14), Some(0), Some(0)],
                [Some(15), Some(15), Some(8), Some(9)],
                [Some(15), Some(15), Some(4), Some(5)],
                [Some(17), Some(17), Some(8), Some(9)],
                [Some(17), Some(17), Some(4), Some(5)],
                [Some(18), Some(18), Some(12), Some(13)],
                [Some(18), Some(18), Some(11), Some(97)],
                [Some(18), Some(18), Some(4), Some(97)],
            ],
            lines: &[
                (0, 4, Some(14)),
                (4, 8, Some(15)),
                (8, 12, Some(17)),
                (12, 18, Some(18)),
            ],
        },
        // `outer`
        Fixture {
            table: &[
                0xf8, 0x81, 0x00, 0xd8, 0x08, 0x09, 0x80, 0x41, 0xf5, 0x02, 0x01, 0x05, 0x11, 0xf0,
                0x04, 0x08, 0x05, 0x0e, 0xd8, 0x08, 0x0c, 0xf0, 0x0a, 0x00, 0x10, 0x15, 0x88, 0x0c,
                0xf8, 0xdc, 0x0b, 0x15, 0xf4, 0x00, 0x01, 0x05, 0x0e, 0xd8, 0x08, 0x0d, 0xf0, 0x03,
                0x01, 0x05, 0x0e, 0xfa,
            ],
            firstlineno: 20,
            code_bytes: 62,
            positions: &[
                [None, None, None, None],
                [Some(20), Some(20), Some(0), Some(0)],
                [Some(20), Some(20), Some(0), Some(0)],
                [Some(21), Some(21), Some(8), Some(9)],
                [Some(21), Some(21), Some(4), Some(5)],
                [Some(22), Some(23), Some(4), Some(16)],
                [Some(22), Some(23), Some(4), Some(16)],
                [Some(22), Some(23), Some(4), Some(16)],
                [Some(22), Some(23), Some(4), Some(16)],
                [Some(22), Some(23), Some(4), Some(16)],
                [Some(22), Some(23), Some(4), Some(16)],
                [Some(24), Some(32), Some(4), Some(13)],
                [Some(25), Some(25), Some(8), Some(12)],
                [Some(30), Some(30), Some(15), Some(20)],
                [Some(30), Some(30), Some(8), Some(20)],
                [None, None, None, None],
                [Some(31), Some(31), Some(11), Some(21)],
                [Some(31), Some(31), Some(11), Some(21)],
                [Some(31), Some(31), Some(11), Some(21)],
                [Some(31), Some(31), Some(11), Some(21)],
                [Some(31), Some(31), Some(11), Some(21)],
                [Some(31), Some(32), Some(4), Some(13)],
                [Some(31), Some(32), Some(4), Some(13)],
                [Some(31), Some(32), Some(4), Some(13)],
                [Some(31), Some(32), Some(4), Some(13)],
                [Some(31), Some(32), Some(4), Some(13)],
                [Some(32), Some(32), Some(8), Some(13)],
                [Some(31), Some(32), Some(4), Some(13)],
                [None, None, None, None],
                [None, None, None, None],
                [None, None, None, None],
            ],
            lines: &[
                (0, 2, None),
                (2, 6, Some(20)),
                (6, 10, Some(21)),
                (10, 22, Some(22)),
                (22, 24, Some(24)),
                (24, 26, Some(25)),
                (26, 30, Some(30)),
                (30, 32, None),
                (32, 52, Some(31)),
                (52, 54, Some(32)),
                (54, 56, Some(31)),
                (56, 62, None),
            ],
        },
        // `outer.<locals>.inner`
        Fixture {
            table: &[0xf8, 0x81, 0x00, 0xd8, 0x0f, 0x10, 0x88, 0x08],
            firstlineno: 22,
            code_bytes: 10,
            positions: &[
                [None, None, None, None],
                [Some(22), Some(22), Some(0), Some(0)],
                [Some(22), Some(22), Some(0), Some(0)],
                [Some(23), Some(23), Some(15), Some(16)],
                [Some(23), Some(23), Some(8), Some(16)],
            ],
            lines: &[(0, 2, None), (2, 6, Some(22)), (6, 10, Some(23))],
        },
        // `_c`
        Fixture {
            table: &[0xe9, 0x00, 0x81, 0x00, 0x91, 0x44, 0xf9],
            firstlineno: 33,
            code_bytes: 16,
            positions: &[
                [Some(33), Some(33), None, None],
                [Some(33), Some(33), None, None],
                [Some(33), Some(33), Some(0), Some(0)],
                [Some(33), Some(33), Some(0), Some(0)],
                [Some(33), Some(33), Some(20), Some(24)],
                [Some(33), Some(33), Some(20), Some(24)],
                [None, None, None, None],
                [None, None, None, None],
            ],
            lines: &[(0, 12, Some(33)), (12, 16, None)],
        },
    ];

    /// `positions` yields what `co_positions()` does.
    #[test]
    fn positions_match_cpython() {
        for fixture in FIXTURES {
            let got = positions(fixture.table, fixture.firstlineno, fixture.code_bytes / 2);
            assert_eq!(got, fixture.positions);
        }
    }

    /// `lines` yields what `co_lines()` does.
    #[test]
    fn lines_match_cpython() {
        for fixture in FIXTURES {
            let got = lines(fixture.table, fixture.firstlineno, fixture.code_bytes);
            assert_eq!(got, fixture.lines);
        }
    }

    /// The encoder rebuilds each table from its decoded locations, as the assembler writes
    /// runs of code units that share a location.
    #[test]
    fn encoder_round_trips() {
        for fixture in FIXTURES {
            let loc = |p: &[Option<i32>; 4]| Loc {
                line: p[0].unwrap_or(-1),
                end_line: p[1].unwrap_or(-1),
                col: p[2].unwrap_or(-1),
                end_col: p[3].unwrap_or(-1),
            };
            let mut writer = Writer::new(fixture.firstlineno);
            let mut current = Loc::NONE;
            let mut size = 0;
            for position in fixture.positions {
                if loc(position) != current {
                    writer.emit_location(current, size);
                    current = loc(position);
                    size = 0;
                }
                size += 1;
            }
            writer.emit_location(current, size);
            assert_eq!(writer.finish(), fixture.table);
        }
    }

    /// Truncated or garbled tables end the decoding instead of panicking.
    #[test]
    fn malformed_tables_stop_decoding() {
        // A long-form entry cut off inside its varints, then a continuation byte without a
        // start byte.
        assert_eq!(
            positions(&[0xf0, 0x02], 1, 4),
            Vec::<[Option<i32>; 4]>::new()
        );
        assert_eq!(lines(&[0x00, 0x01], 1, 4), Vec::new());
        let truncated = &FIXTURES[0].table[..FIXTURES[0].table.len() - 1];
        assert!(positions(truncated, FIXTURES[0].firstlineno, 1000).len() < 1000);
    }
}
