//! Field ids of `FLOAD`/`FREF` (jit-ir.md §4): byte offsets into x2's `#[repr(C)]` objects and
//! into `abi::Thread`.

use crate::ir::IrType;

/// How a field's bytes are read.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum FieldKind {
    /// A `Value`: typed and guarded loads are allowed.
    Val,
    /// A `usize`, read as `i64`.
    U64,
    /// A `u32`.
    U32,
    /// A `u16`.
    U16,
    /// A `u8`.
    U8,
    /// A raw pointer.
    Ptr,
}

impl FieldKind {
    /// The IR type of a plain load of this kind (`val` for `Value` fields).
    pub const fn ir_type(self) -> IrType {
        match self {
            Self::Val => IrType::VAL,
            Self::U64 => IrType::I64,
            Self::U32 => IrType::U32,
            Self::U16 => IrType::U16,
            Self::U8 => IrType::U8,
            Self::Ptr => IrType::PTR,
        }
    }

    /// Width in bytes.
    pub const fn width(self) -> u32 {
        match self {
            Self::Val | Self::U64 | Self::Ptr => 8,
            Self::U32 => 4,
            Self::U16 => 2,
            Self::U8 => 1,
        }
    }
}

impl Field {
    /// Raw geometry initialized only on a fresh `NEWTYPED`.
    pub const fn typed_view_init(self) -> bool {
        matches!(self, Self::JsTaLength | Self::JsTaByteEnd | Self::JsTaInlineByteLength | Self::JsTaInlineStorage)
    }

    /// Index of a raw payload word initialized only on a fresh `NEWSTRJOIN`.
    pub const fn str_join_word(self) -> Option<u16> {
        let index = (self as u16).wrapping_sub(Self::StrJoinWord0 as u16);
        if index < 5 { Some(index) } else { None }
    }

    /// These scalar updates accompany a list or dict entry write whose own barrier already
    /// ran on trace. Restoring them on exit must not upgrade its card to a full-owner scan.
    pub(crate) const fn is_item_metadata(self) -> bool {
        matches!(self, Self::ListLen | Self::DictMutations)
    }
}

/// Generates [`Field`] from the field table.
macro_rules! fields {
    ($( $(#[$attr:meta])* $num:literal $name:ident $text:literal $offset:tt $kind:ident $ro:literal ),* $(,)?) => {
        /// A field id (op2 of `FLOAD`/`FREF`).
        #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
        #[repr(u16)]
        pub enum Field {
            $( $(#[$attr])* $name = $num, )*
        }

        impl Field {
            /// Every field in numeric order.
            pub const ALL: [Self; Self::COUNT] = [$(Self::$name,)*];
            /// Number of fields.
            pub const COUNT: usize = [$($text,)*].len();

            /// The field numbered `id`.
            pub const fn from_u16(id: u16) -> Option<Self> {
                match id {
                    $( $num => Some(Self::$name), )*
                    _ => None,
                }
            }

            /// The dump name (`list.len`).
            pub const fn name(self) -> &'static str {
                match self {
                    $( Self::$name => $text, )*
                }
            }

            /// Byte offset from the object's (or thread's) address.
            pub const fn offset(self) -> u32 {
                match self {
                    $( Self::$name => $offset, )*
                }
            }

            /// How the field is read.
            pub const fn kind(self) -> FieldKind {
                match self {
                    $( Self::$name => FieldKind::$kind, )*
                }
            }

            /// True when traces never write the field.
            pub const fn readonly(self) -> bool {
                match self {
                    $( Self::$name => $ro, )*
                }
            }
        }
    };
}

/// Offsets of the `Code` members in the table.
const CODE_ENTRY: u32 = vm::code::Code::ENTRY_OFFSET as u32;
const CODE_ARGCOUNT: u32 = vm::code::Code::ARGCOUNT_OFFSET as u32;

fields! {
    /// The object's type pointer (`GcHeader::TY_OFFSET`).
    0 HdrType "hdr.type" 0 Ptr false,
    /// The collector's flag byte (`GcHeader::GC_OFFSET`); bit 0 is `WATCH`.
    1 HdrGc "hdr.gc" 8 U8 true,
    /// The type-local `aux` word (`GcHeader::AUX_OFFSET`).
    2 HdrAux "hdr.aux" 12 U32 false,
    /// `Type.version`.
    3 TypeVersion "type.version" 16 U32 true,
    /// `List.len`.
    4 ListLen "list.len" 16 U64 false,
    /// `List.cap`.
    5 ListCap "list.cap" 24 U64 false,
    /// `List.items`.
    6 ListItems "list.items" 32 Ptr false,
    /// `Tuple.len`.
    7 TupleLen "tuple.len" 16 U64 true,
    /// The first inline item of a tuple.
    8 TupleItem0 "tuple.item0" 24 Val true,
    /// `Dict.used`.
    9 DictUsed "dict.used" 24 U64 false,
    /// `Dict.keys_version`: deletion of a key invalidates it.
    10 DictKeysVersion "dict.keys_version" 20 U32 false,
    /// `Function.kbase`: its code's `KBASE` once linked, the unlinked header's before.
    11 FuncKbase "func.kbase" 48 Ptr true,
    /// `Code.words`, from a code pointer (`func.code`): its entry word, null until prepared.
    12 CodeEntry "code.entry" CODE_ENTRY Ptr true,
    /// `Function.code`.
    13 FuncCode "func.code" 16 Ptr true,
    /// `Function.version`: the header's `aux` word.
    14 FuncVersion "func.version" 12 U32 true,
    /// `Code.argcount`, from a code pointer (`func.code`).
    15 CodeArgcount "code.argcount" CODE_ARGCOUNT U32 true,
    /// `Function.globals`.
    16 FuncGlobals "func.globals" 24 Val true,
    /// `Function.builtins`.
    17 FuncBuiltins "func.builtins" 32 Val true,
    /// `__defaults__` in a full function's tail; a compact function has no such word
    /// (`vm::function::is_compact`), so no trace loads it.
    18 FuncDefaults "func.defaults" 72 Val true,
    /// `__kwdefaults__` in a full function's tail, as [`Field::FuncDefaults`].
    19 FuncKwdefaults "func.kwdefaults" 80 Val true,
    /// `Function.closure`.
    20 FuncClosure "func.closure" 40 Val true,
    /// `ClosureCell.contents`.
    21 CellContents "cell.contents" 16 Val false,
    /// `RangeIter.current`.
    22 RangeItCurrent "rangeit.current" 16 Val false,
    /// `RangeIter.step`.
    23 RangeItStep "rangeit.step" 24 Val true,
    /// `RangeIter.remaining`.
    24 RangeItRemaining "rangeit.remaining" 32 Val false,
    /// `SeqIter.sequence` (`None` once exhausted).
    25 SeqItSequence "seqit.sequence" 16 Val false,
    /// `SeqIter.index`.
    26 SeqItIndex "seqit.index" 24 U64 false,
    /// `Thread.pc`.
    27 ThPc "th.pc" 0 Ptr false,
    /// `Thread.base`.
    28 ThBase "th.base" 8 Ptr false,
    /// `Thread.poll` (volatile).
    29 ThPoll "th.poll" 16 U32 true,
    /// `Thread.depth`.
    30 ThDepth "th.depth" 20 U32 false,
    /// `Thread.exc`.
    31 ThExc "th.exc" 24 Val false,
    /// `Thread.stack_end`.
    32 ThStackEnd "th.stack_end" 40 Ptr true,
    /// `Thread.high_water`.
    33 ThHighWater "th.high_water" 48 Ptr false,
    /// `Thread.recursion_limit`.
    34 ThRecursionLimit "th.recursion_limit" 56 U32 true,
    /// `BoundMethod.function` (`__func__`).
    35 MethodFunc "method.func" 16 Val true,
    /// `BoundMethod.receiver` (`__self__`).
    36 MethodSelf "method.self" 24 Val true,
    /// `GenCore.state` (`GenState`: 0 created, 1 suspended, 2 running, 3 finished).
    37 GenState "gen.state" 16 U8 false,
    /// `GenCore.pc`: the resume pc (word offset).
    38 GenPc "gen.pc" 24 U32 false,
    /// `GenCore.yield_pc`.
    39 GenYieldPc "gen.yield_pc" 28 U32 false,
    /// `GenCore.image_top`.
    40 GenImageTop "gen.image_top" 40 U32 false,
    /// `GenCore.func`.
    41 GenFunc "gen.func" 48 Val true,
    /// The first slot of a generator's inline slot image (`FREF` base for `AREF`, like
    /// `tuple.item0`).
    42 GenImage "gen.image" 112 Val false,
    /// `GenCore.frame`: the cached `gi_frame` object, or `None`.
    43 GenFrame "gen.frame" 64 Val false,
    /// `Dict.slots`: the index table's size (a power of two, or 0).
    44 DictSlots "dict.slots" 56 U64 false,
    /// `Dict.indices`: the index table (entry numbers, `index_width(slots)` bytes each).
    45 DictIndices "dict.indices" 64 Ptr false,
    /// `Dict.entries`: the entry array (`[key, value]`, or `[hash, key, value]` in general mode).
    46 DictEntries "dict.entries" 72 Ptr false,
    /// `Dict.mode`: bit 0 general (entries carry hashes), bit 1 watched.
    47 DictMode "dict.mode" 16 U8 false,
    /// `Dict.mutations`: bumped by every change; lookups restart when it moves.
    48 DictMutations "dict.mutations" 80 U64 false,
    /// `Str.hash`: the cached hash, `-1` until computed.
    49 StrHash "str.hash" 16 U64 true,
    /// `GenCore.send_slot`: the register a resume writes the sent value to (the suspending
    /// `YIELD`'s B), or `NO_SEND_SLOT`.
    50 GenSendSlot "gen.send_slot" 32 U32 false,
    /// `GenCore.flags`: `ASYNC_RUNNING`, `ASYNC_HOOKS_INITED`, `FINALIZER_REGISTERED`, ….
    51 GenFlags "gen.flags" 20 U32 false,
    /// `Str.length`: the code-point count.
    52 StrLength "str.length" 24 U64 true,
    /// `Str.state`: bits 0-2 the code-unit width (1, 2 or 4; 0 reads as 1).
    53 StrState "str.state" 32 U32 true,
    /// First payload byte (zero for the empty str). Indexed `FREF` loads beyond this
    /// first byte require the inline-storage guard; a prefix descriptor keeps only byte 0.
    54 StrData "str.data" 40 U8 true,
    /// Immutable byte count and first payload byte.
    55 BytesLen "bytes.len" 24 U64 true,
    /// First immutable payload byte.
    56 BytesData "bytes.data" 32 U8 true,
    /// Live bytearray length and window (both may change on a mutation).
    57 ByteArrayLen "bytearray.len" 16 U64 false,
    /// Base of the current live window.
    58 ByteArrayData "bytearray.data" 40 Ptr false,
    /// The element count of a `set` or `frozenset` (`len()`).
    59 SetUsed "set.used" 32 U64 false,
    /// A set's `[hash, key]` bucket array.
    60 SetEntries "set.entries" 16 Ptr false,
    /// The size of the array (zero or a power of two).
    61 SetCap "set.cap" 24 U64 false,
    /// Occupied buckets, live keys and dummies alike.
    62 SetFilled "set.filled" 40 U64 false,
    /// Bumped by every modification; a reentrant lookup restarts when it moves.
    63 SetMutations "set.mutations" 48 U64 false,
    /// The handled exception of a generator's own entry (`GenCore.exc.value`): `None` unless
    /// the object was suspended inside an `except` clause.
    64 GenExc "gen.exc" 88 Val false,
    /// The list sort's mutation sentinel: stores must not bypass it while set.
    65 ListSorting "list.sorting" 40 U8 true,
    /// The start value of an exact slice.
    66 SliceStart "slice.start" 16 Val true,
    /// The stop value of an exact slice.
    67 SliceStop "slice.stop" 24 Val true,
    /// The step value of an exact slice.
    68 SliceStep "slice.step" 32 Val true,
    /// Shared layout of an exact literal dict; zero means no layout guarantee.
    69 DictShape "dict.shape" 18 U16 false,
    /// `Type.flags`, including the flag identifying lazy imports.
    70 TypeFlags "type.flags" 20 U32 false,
    /// First value in a compact dict's trailing array (`FREF` only, under a layout guard).
    71 DictInlineValues "dict.inline_values" 32 Val true,
    /// A typed array's `BackingCell` (`ViewCore.cell`, the first word of the native payload,
    /// which follows the 32-byte `Native` header). Promotion can replace it.
    72 JsTaCell "jsta.cell" 32 Ptr false,
    /// The view's byte offset into its buffer.
    73 JsTaByteOffset "jsta.byte_offset" 40 U64 true,
    /// The element count of a fixed-length view.
    74 JsTaLength "jsta.length" 48 U64 false,
    /// `byte_offset + length * width` of a fixed-length view.
    75 JsTaByteEnd "jsta.byte_end" 56 U64 false,
    /// `VIEW_LENGTH_TRACKING`, `VIEW_READONLY` and `VIEW_PENDING`.
    76 JsTaFlags "jsta.flags" 65 U8 true,
    /// The first visible byte of a `BackingCell` (a raw pointer operand): moved or dangling
    /// at calls that promote, resize, transfer or detach storage.
    77 BackingData "backing.data" 0 Ptr false,
    /// The visible byte length of a `BackingCell` (0 once detached).
    78 BackingByteLen "backing.byte_len" 8 U64 false,
    /// The low word of a heap integer's inline `i128` or two-limb magnitude. Written only
    /// right after its `NEWBIGINT`.
    79 IntLow "int.low" 16 U64 false,
    /// The high word of a heap integer's inline `i128` or two-limb magnitude. Written only
    /// right after its `NEWBIGINT`.
    80 IntHigh "int.high" 24 U64 false,
    /// Frozen key template of a compact dict. Shape transitions replace the owner.
    81 DictLiteralOwner "dict.literal_owner" 24 Val false,
    /// Low hash bits of a sealed template's string keys. A clear bit proves absence.
    82 FrozenKeyFilter "frozen.key_filter" 110 U16 true,
    /// Mutable prototype slot of an exact `JsProtoDict`, after the dictionary content.
    83 DictPrototype "dict.prototype" 96 Val false,
    /// The native callable's definition; a library's `close()` can replace it.
    84 NativeDef "native.def" 16 Ptr true,
    /// An exact typed array's JS expando storage (`undefined` until created).
    85 JsTaExpandos "jsta.expandos" 80 Val false,
    /// Native function own JS property table, or undefined.
    86 NativeProperties "native.properties" 48 Val false,
    /// Simple UTF-16 layout: BMP (0), distance to sole astral from end, or unknown (MAX).
    87 StrUtf16Back "str.utf16_back" 36 U32 true,
    /// Shared string-entry positions of a materialized dict, only under `PLAIN_TABLE`.
    88 DictPlainLayout "dict.plain_layout" 17 U8 false,
    /// The owned value-buffer pointer of an external compact dict.
    89 DictExternalValues "dict.external_values" 32 Ptr false,
    /// The backing cell of an initialized `DataView`.
    90 JsDvCell "jsdv.cell" 32 Ptr true,
    /// The `DataView`'s start within the buffer.
    91 JsDvByteOffset "jsdv.byte_offset" 40 U64 true,
    /// The byte length of a fixed-length `DataView`.
    92 JsDvByteLength "jsdv.byte_length" 48 U64 true,
    /// The `DataView`'s fixed end within the buffer.
    93 JsDvByteEnd "jsdv.byte_end" 56 U64 true,
    /// The `DataView`'s length-tracking, read-only and pending flags.
    94 JsDvFlags "jsdv.flags" 65 U8 true,
    /// The ordinary own-property storage, also holding any prototype override.
    95 JsDvExpandos "jsdv.expandos" 80 Val false,
    /// The backing-cell pointer of an exact `ArrayBuffer`, fixed on construction.
    96 JsAbCell "jsab.cell" 32 Ptr true,
    /// The backing cell's live/private/detached state byte.
    97 BackingState "backing.state" 16 U8 false,
    /// The first xorshift state word in `RtShared`; `FREF` names the two-word region.
    98 RealmRandomState "realm.random_state" (core::mem::offset_of!(objects::RtShared, js_random_state) as u32) U64 false,
    /// Canonical buffer, published on demand for a privately backed typed array.
    99 JsTaBuffer "jsta.buffer" 72 Val false,
    /// The backing-cell length word, only used to initialize a `NEWTYPED`.
    100 JsTaInlineByteLength "jsta.inline_byte_length" 96 U64 false,
    /// The storage tag and capacity word, only used to initialize a `NEWTYPED`.
    101 JsTaInlineStorage "jsta.inline_storage" 120 U64 false,
    /// The first payload word of a `NEWSTRJOIN`.
    102 StrJoinWord0 "str.join_word0" 40 U64 false,
    /// The second payload word of a `NEWSTRJOIN`.
    103 StrJoinWord1 "str.join_word1" 48 U64 false,
    /// The third payload word of a `NEWSTRJOIN`.
    104 StrJoinWord2 "str.join_word2" 56 U64 false,
    /// The fourth payload word of a `NEWSTRJOIN`.
    105 StrJoinWord3 "str.join_word3" 64 U64 false,
    /// The fifth payload word of a `NEWSTRJOIN`.
    106 StrJoinWord4 "str.join_word4" 72 U64 false,
    /// `Dict.entries_len`: the end of the initialized entries of an embedded table.
    107 DictEntriesLen "dict.entries_len" 32 U64 false,
    /// A detached dict's table pointer (`Dict::DETACHED_TABLE_OFFSET`): the buffer that
    /// starts with the table's metadata, null after a clear. Base of `AREF`: the entries
    /// follow `Dict::DETACHED_ENTRIES_OFFSET` bytes in. The word is `dict.used` on an
    /// embedded table and `dict.literal_owner` on a compact dict.
    108 DictTable "dict.table" 24 Ptr false,
    /// `GenCore.image_capacity`: the slots the object's inline image holds.
    109 GenImageCapacity "gen.image_capacity" 44 U32 true,
}

const _: () = {
    use objects::bytes::{ByteArray, Bytes};

    assert!(Field::StrUtf16Back.offset() as usize == objects::string::Str::UTF16_BACK_OFFSET);
    assert!(Field::StrJoinWord0.offset() as usize == objects::string::Str::DATA_OFFSET);
    assert!(Field::StrJoinWord4.offset() as usize == objects::string::Str::DATA_OFFSET + 32);

    assert!(Field::NativeDef.offset() as usize == objects::descr::NativeFunction::DEF_OFFSET);
    assert!(Field::NativeProperties.offset() as usize == objects::descr::NativeFunction::JS_PROPERTIES_OFFSET);
    assert!(Field::DictShape.offset() as usize == objects::dict::Dict::SHAPE_OFFSET);
    assert!(Field::DictPlainLayout.offset() as usize == objects::dict::Dict::PLAIN_LAYOUT_OFFSET);
    assert!(Field::IntLow.offset() as usize == objects::int::INLINE_PAYLOAD_OFFSET);
    assert!(Field::IntHigh.offset() as usize == objects::int::INLINE_PAYLOAD_OFFSET + 8);
    assert!(Field::DictInlineValues.offset() as usize == objects::dict::Dict::INLINE_VALUES_OFFSET);
    assert!(Field::DictExternalValues.offset() as usize == objects::dict::Dict::EXTERNAL_VALUES_OFFSET);
    assert!(Field::DictLiteralOwner.offset() as usize == objects::dict::Dict::LITERAL_OWNER_OFFSET);
    assert!(Field::DictPrototype.offset() as usize == objects::layout::fields_offset(objects::dict::Dict::ORDINARY_SIZE)
        + vm::js_runtime::PROTO_FIELD as usize * size_of::<abi::Value>());
    assert!(Field::FrozenKeyFilter.offset() as usize == objects::dict::FrozenDict::KEY_FILTER_OFFSET);
    assert!(Field::DictUsed.offset() as usize == objects::dict::Dict::USED_OFFSET);
    assert!(Field::DictEntriesLen.offset() as usize == objects::dict::Dict::ENTRIES_LEN_OFFSET);
    assert!(Field::DictTable.offset() as usize == objects::dict::Dict::DETACHED_TABLE_OFFSET);
    assert!(
        Field::GenImageCapacity.offset() as usize == vm::generator::GenCore::IMAGE_CAPACITY_OFFSET
    );
    // jit-ir.md §4 cites the entries' distance from the table pointer.
    assert!(objects::dict::Dict::DETACHED_ENTRIES_OFFSET == 72);
    {
        use vm::function::Function;
        assert!(Field::FuncKbase.offset() as usize == Function::KBASE_OFFSET);
        assert!(Field::FuncCode.offset() as usize == Function::CODE_OFFSET);
        assert!(Field::FuncVersion.offset() as usize == Function::VERSION_OFFSET);
        assert!(Field::FuncGlobals.offset() as usize == Function::GLOBALS_OFFSET);
        assert!(Field::FuncBuiltins.offset() as usize == Function::BUILTINS_OFFSET);
        assert!(Field::FuncDefaults.offset() as usize == Function::DEFAULTS_OFFSET);
        assert!(Field::FuncKwdefaults.offset() as usize == Function::KWDEFAULTS_OFFSET);
        assert!(Field::FuncClosure.offset() as usize == Function::CLOSURE_OFFSET);
    }
    assert!(Field::TypeFlags.offset() as usize == core::mem::offset_of!(objects::Type, flags));
    assert!(Field::ListSorting.offset() as usize == objects::list::List::SORTING_OFFSET);
    assert!(Field::SliceStart.offset() as usize == objects::slice::Slice::START_OFFSET);
    assert!(Field::SliceStop.offset() as usize == objects::slice::Slice::STOP_OFFSET);
    assert!(Field::SliceStep.offset() as usize == objects::slice::Slice::STEP_OFFSET);
    assert!(Field::BytesLen.offset() as usize == Bytes::LEN_OFFSET);
    assert!(Field::BytesData.offset() as usize == Bytes::DATA_OFFSET);
    assert!(Field::ByteArrayLen.offset() as usize == ByteArray::LEN_OFFSET);
    assert!(Field::ByteArrayData.offset() as usize == ByteArray::DATA_OFFSET);
    assert!(Field::SetUsed.offset() as usize == objects::set::Set::USED_OFFSET);
    assert!(Field::SetUsed.offset() as usize == objects::set::FrozenSet::USED_OFFSET);
    assert!(Field::SetEntries.offset() as usize == objects::set::Set::ENTRIES_OFFSET);
    assert!(Field::SetCap.offset() as usize == objects::set::Set::CAP_OFFSET);
    assert!(Field::SetFilled.offset() as usize == objects::set::Set::FILLED_OFFSET);
    assert!(Field::SetMutations.offset() as usize == objects::set::Set::MUTATIONS_OFFSET);
    assert!(
        Field::GenExc.offset() as usize
            == vm::generator::GenCore::EXC_OFFSET + vm::state::ExcEntry::VALUE_OFFSET
    );
    // A typed array's payload follows the `Native` header without padding; `ViewCore` is its
    // first member and `vm` asserts that core's field offsets (cell 0, byte_offset 8,
    // length 16, byte_end 24, flags 33) and the `BackingCell` offsets (data 0, byte_len 8).
    {
        use vm::js_runtime::buffers::JsTypedArray;
        let payload = core::mem::size_of::<objects::native::Native>();
        assert!(core::mem::align_of::<JsTypedArray>() <= 8 && payload % 8 == 0);
        assert!(Field::JsTaCell.offset() as usize == payload);
        assert!(Field::JsTaByteOffset.offset() as usize == payload + 8);
        assert!(Field::JsTaLength.offset() as usize == payload + 16);
        assert!(Field::JsTaByteEnd.offset() as usize == payload + 24);
        assert!(Field::JsTaFlags.offset() as usize == payload + 33);
        assert!(Field::JsTaBuffer.offset() as usize == vm::js_runtime::buffers::JsTypedArray::BUFFER_OFFSET);
        assert!(Field::JsTaInlineByteLength.offset() as usize == vm::js_runtime::buffers::INLINE_TYPED_BYTE_LENGTH);
        assert!(Field::JsTaInlineStorage.offset() as usize == vm::js_runtime::buffers::INLINE_TYPED_STORAGE);
        assert!(Field::JsTaExpandos.offset() as usize == payload + JsTypedArray::EXPANDOS_OFFSET);
        // Both views start with the same `ViewCore`.
        assert!(Field::JsDvCell.offset() == Field::JsTaCell.offset());
        assert!(Field::JsDvByteOffset.offset() == Field::JsTaByteOffset.offset());
        assert!(Field::JsDvByteLength.offset() == Field::JsTaLength.offset());
        assert!(Field::JsDvByteEnd.offset() == Field::JsTaByteEnd.offset());
        assert!(Field::JsDvFlags.offset() == Field::JsTaFlags.offset());
        assert!(Field::JsDvExpandos.offset() as usize == payload + vm::js_runtime::buffers::JsDataView::EXPANDOS_OFFSET);
        assert!(Field::JsAbCell.offset() as usize == payload + vm::js_runtime::buffers::JsArrayBuffer::CELL_OFFSET);
        assert!(Field::BackingState.offset() as usize == vm::js_runtime::buffers::BackingCell::STATE_OFFSET);
    }
};

impl Field {
    /// The field named `name` in dumps.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|field| field.name() == name)
    }

    /// True for the `th.*` fields, whose object operand is `REF_TH`.
    pub const fn is_thread(self) -> bool {
        (self as u16).wrapping_sub(Self::ThPc as u16)
            <= Self::ThRecursionLimit as u16 - Self::ThPc as u16
    }
}

/// Byte offset of instance inline value `index` (`Instance` is a bare header followed by its
/// inline values).
pub const fn inline_value_offset(index: u16) -> u32 {
    abi::GcHeader::SIZE as u32 + 8 * index as u32
}

#[cfg(test)]
mod tests {
    use core::mem::offset_of;

    use super::*;

    #[test]
    fn numbering_and_names() {
        for (index, field) in Field::ALL.iter().enumerate() {
            assert_eq!(*field as usize, index);
            assert_eq!(Field::from_u16(index as u16), Some(*field));
            assert_eq!(Field::from_name(field.name()), Some(*field));
        }
        assert_eq!(Field::from_u16(Field::COUNT as u16), None);
    }

    #[test]
    fn offsets_match_public_layouts() {
        assert_eq!(Field::HdrType.offset() as usize, abi::GcHeader::TY_OFFSET);
        assert_eq!(Field::HdrGc.offset() as usize, abi::GcHeader::GC_OFFSET);
        assert_eq!(Field::HdrAux.offset() as usize, abi::GcHeader::AUX_OFFSET);
        assert_eq!(
            Field::TypeVersion.offset() as usize,
            offset_of!(objects::Type, version)
        );
        assert_eq!(
            Field::DictKeysVersion.offset() as usize,
            offset_of!(objects::dict::Dict, keys_version)
        );
        assert_eq!(Field::ThPc.offset() as usize, offset_of!(abi::Thread, pc));
        assert_eq!(
            Field::ThBase.offset() as usize,
            offset_of!(abi::Thread, base)
        );
        assert_eq!(
            Field::ThPoll.offset() as usize,
            offset_of!(abi::Thread, poll)
        );
        assert_eq!(
            Field::ThDepth.offset() as usize,
            offset_of!(abi::Thread, depth)
        );
        assert_eq!(Field::ThExc.offset() as usize, offset_of!(abi::Thread, exc));
        assert_eq!(
            Field::ThStackEnd.offset() as usize,
            offset_of!(abi::Thread, stack_end)
        );
        assert_eq!(
            Field::ThHighWater.offset() as usize,
            offset_of!(abi::Thread, high_water)
        );
        assert_eq!(
            Field::ThRecursionLimit.offset() as usize,
            offset_of!(abi::Thread, recursion_limit)
        );
        assert_eq!(inline_value_offset(2), 32);
        // `BoundMethod` is `#[repr(C)] { header, function, receiver }` with private fields: a
        // header and two 8-byte value cells, in that order.
        assert_eq!(abi::GcHeader::SIZE, 16);
        assert_eq!(core::mem::size_of::<objects::descr::BoundMethod>(), 32);
        assert_eq!(Field::MethodFunc.offset() as usize, abi::GcHeader::SIZE);
        assert_eq!(Field::MethodSelf.offset() as usize, abi::GcHeader::SIZE + 8);
        // `GenCore` exports its private fields' offsets; the slot image follows the core.
        assert_eq!(
            Field::GenState.offset() as usize,
            vm::generator::GenCore::STATE_OFFSET
        );
        assert_eq!(
            Field::GenPc.offset() as usize,
            vm::generator::GenCore::PC_OFFSET
        );
        assert_eq!(
            Field::GenYieldPc.offset() as usize,
            vm::generator::GenCore::YIELD_PC_OFFSET
        );
        assert_eq!(
            Field::GenImageTop.offset() as usize,
            vm::generator::GenCore::IMAGE_TOP_OFFSET
        );
        assert_eq!(
            Field::GenSendSlot.offset() as usize,
            vm::generator::GenCore::SEND_SLOT_OFFSET
        );
        assert_eq!(
            Field::GenFlags.offset() as usize,
            vm::generator::GenCore::FLAGS_OFFSET
        );
        assert_eq!(
            Field::GenFunc.offset() as usize,
            vm::generator::GenCore::FUNC_OFFSET
        );
        assert_eq!(
            Field::GenFrame.offset() as usize,
            vm::generator::GenCore::FRAME_OFFSET
        );
        assert_eq!(
            Field::GenImage.offset() as usize,
            vm::generator::GenCore::IMAGE_OFFSET
        );
        assert_eq!(
            Field::DictSlots.offset() as usize,
            objects::dict::Dict::SLOTS_OFFSET
        );
        assert_eq!(
            Field::DictIndices.offset() as usize,
            objects::dict::Dict::INDICES_OFFSET
        );
        assert_eq!(
            Field::DictEntries.offset() as usize,
            objects::dict::Dict::ENTRIES_OFFSET
        );
        assert_eq!(
            Field::DictMode.offset() as usize,
            objects::dict::Dict::MODE_OFFSET
        );
        assert_eq!(
            Field::DictMutations.offset() as usize,
            objects::dict::Dict::MUTATIONS_OFFSET
        );
        assert_eq!(
            Field::StrHash.offset() as usize,
            objects::string::Str::HASH_OFFSET
        );
        assert_eq!(
            Field::StrLength.offset() as usize,
            objects::string::Str::LENGTH_OFFSET
        );
        assert_eq!(
            Field::StrState.offset() as usize,
            objects::string::Str::STATE_OFFSET
        );
        assert_eq!(
            Field::StrData.offset() as usize,
            objects::string::Str::DATA_OFFSET
        );
    }

    #[test]
    fn kinds() {
        assert_eq!(Field::ListLen.kind().ir_type(), IrType::I64);
        assert_eq!(Field::RangeItCurrent.kind(), FieldKind::Val);
        assert_eq!(Field::DictShape.kind().width(), 2);
        assert!(Field::ThPoll.is_thread() && !Field::SeqItIndex.is_thread());
        assert!(Field::ThRecursionLimit.is_thread() && !Field::MethodFunc.is_thread());
    }
}
