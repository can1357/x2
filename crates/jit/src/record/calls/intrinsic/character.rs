//! Single-character strings from the runtime's immutable Latin-1 table.

use core::ops::Range;

use objects::string::{self, Str};
use objects::{Gc, Intrinsic};

use super::{Input, RecResult, Recorder};
use crate::ir::ops::conv_mode;
use crate::ir::{IrOp, IrRef, IrType};
use crate::record::{access, join};

/// Fetch the cached character after guarding that the integer is a Latin-1 code unit.
pub(super) fn byte_character(rec: &mut Recorder, int: IrRef) -> RecResult<IrRef> {
    let unit = rec.emit(IrOp::CONV, IrType::I64, int.0, conv_mode(IrType::INT, IrType::I64))?;
    let limit = rec.ki64(256)?;
    rec.guard(IrOp::ABC, limit, unit)?;
    access::cached_latin1_char(rec, unit)
}

pub(super) fn lower(
    rec: &mut Recorder,
    kind: Intrinsic,
    first: Input,
    mut args: Range<usize>,
) -> RecResult<Option<IrRef>> {
    let value = first.value(rec);
    match kind {
        Intrinsic::ByteCharacter if args.is_empty() && value.is_int() && u8::try_from(value.as_int()).is_ok() => {
            let int = first.get(rec)?;
            if rec.ty(int) != IrType::INT {
                return Ok(None);
            }
            byte_character(rec, int).map(Some)
        }
        Intrinsic::StringAt => {
            let Some(text) = Gc::<Str>::exact(value) else { return Ok(None) };
            let Some(slot) = args.next() else { return Ok(None) };
            let index = rec.value(slot);
            if !text.has_inline_units() || string::unit_width(text) != 1 || !index.is_int()
                || access::position(index.as_int(), string::len(text)).is_none()
            {
                return Ok(None);
            }
            let receiver = first.get(rec)?;
            let key = rec.get(slot)?;
            if rec.ty(receiver) != IrType::STR || rec.ty(key) != IrType::INT {
                return Ok(None);
            }
            let source = join::contents(rec, receiver);
            let key = access::Key::Slot { key, negative: index.as_int() < 0 };
            access::latin1_str_item(rec, source, key).map(Some)
        }
        _ => Ok(None),
    }
}
