//! `bun:ffi`'s type tags (`FFIType`): the numeric codes, the names `args`/`returns` accept,
//! and how each type is spelled in C and in `bun:ffi`'s messages.

/// One FFI type; the discriminant is the `FFIType` code (Bun's `ABIType`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(super) enum FfiType {
    Char = 0,
    I8 = 1,
    U8 = 2,
    I16 = 3,
    U16 = 4,
    I32 = 5,
    U32 = 6,
    I64 = 7,
    U64 = 8,
    F64 = 9,
    F32 = 10,
    Bool = 11,
    Ptr = 12,
    Void = 13,
    CString = 14,
    I64Fast = 15,
    U64Fast = 16,
    Function = 17,
    NapiEnv = 18,
    NapiValue = 19,
    Buffer = 20,
    BufferLength = 21,
}

impl FfiType {
    /// Largest code a number may name (`napi_value`, as Bun's `ABIType.max`).
    const MAX_CODE: i32 = Self::NapiValue as i32;

    /// The type a numeric tag names (0 through 19, as Bun accepts them).
    pub(super) const fn from_code(code: i32) -> Option<Self> {
        if code < 0 || code > Self::MAX_CODE {
            return None;
        }
        Some(match code {
            0 => Self::Char,
            1 => Self::I8,
            2 => Self::U8,
            3 => Self::I16,
            4 => Self::U16,
            5 => Self::I32,
            6 => Self::U32,
            7 => Self::I64,
            8 => Self::U64,
            9 => Self::F64,
            10 => Self::F32,
            11 => Self::Bool,
            12 => Self::Ptr,
            13 => Self::Void,
            14 => Self::CString,
            15 => Self::I64Fast,
            16 => Self::U64Fast,
            17 => Self::Function,
            18 => Self::NapiEnv,
            _ => Self::NapiValue,
        })
    }

    /// The type of any code, `buffer` and `buffer_length` included (codes the runtime itself
    /// wrote into generated code).
    pub(super) const fn from_tag(tag: u8) -> Self {
        match tag {
            20 => Self::Buffer,
            21 => Self::BufferLength,
            _ => match Self::from_code(tag as i32) {
                Some(ty) => ty,
                None => Self::Void,
            },
        }
    }

    /// The type a name in `args`/`returns` names.
    pub(super) fn from_label(label: &str) -> Option<Self> {
        Some(match label {
            "bool" => Self::Bool,
            "c_int" | "i32" | "int" | "int32_t" => Self::I32,
            "c_uint" | "u32" | "uint32_t" => Self::U32,
            "char" => Self::Char,
            "char*" | "void*" | "ptr" | "pointer" => Self::Ptr,
            "double" | "f64" => Self::F64,
            "f32" | "float" => Self::F32,
            "i16" | "int16_t" => Self::I16,
            "i64" | "int64_t" | "isize" => Self::I64,
            "i8" | "int8_t" => Self::I8,
            "u16" | "uint16_t" => Self::U16,
            "u64" | "uint64_t" | "usize" | "size_t" => Self::U64,
            "u8" | "uint8_t" => Self::U8,
            "buffer" => Self::Buffer,
            "buffer_length" | "buffer_bytelength" => Self::BufferLength,
            "void" => Self::Void,
            "cstring" => Self::CString,
            "i64_fast" => Self::I64Fast,
            "u64_fast" => Self::U64Fast,
            "function" | "callback" | "fn" => Self::Function,
            "napi_env" => Self::NapiEnv,
            "napi_value" => Self::NapiValue,
            _ => return None,
        })
    }

    /// The name conversion errors use (`bun:ffi cannot convert argument to 'i32'`).
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Char => "char",
            Self::I8 => "i8",
            Self::U8 => "u8",
            Self::I16 => "i16",
            Self::U16 => "u16",
            Self::I32 => "i32",
            Self::U32 => "u32",
            Self::I64 => "i64",
            Self::U64 => "u64",
            Self::F64 => "f64",
            Self::F32 => "f32",
            Self::Bool => "bool",
            Self::Ptr => "ptr",
            Self::Void => "void",
            Self::CString => "cstring",
            Self::I64Fast => "i64_fast",
            Self::U64Fast => "u64_fast",
            Self::Function => "function",
            Self::NapiEnv => "invalid",
            Self::NapiValue => "jsvalue",
            Self::Buffer => "buffer",
            Self::BufferLength => "buffer_length",
        }
    }

    /// The C type of an argument or result of this type in generated code.
    pub(super) const fn c_type(self) -> &'static str {
        match self {
            Self::Char => "char",
            Self::I8 => "int8_t",
            Self::U8 => "uint8_t",
            Self::I16 => "int16_t",
            Self::U16 => "uint16_t",
            Self::I32 => "int32_t",
            Self::U32 => "uint32_t",
            Self::I64 | Self::I64Fast => "int64_t",
            Self::U64 | Self::U64Fast | Self::BufferLength => "uint64_t",
            Self::F64 => "double",
            Self::F32 => "float",
            Self::Bool => "bool",
            Self::Ptr | Self::CString | Self::Function | Self::Buffer => "void*",
            Self::Void => "void",
            Self::NapiEnv => "napi_env",
            Self::NapiValue => "napi_value",
        }
    }

    /// Whether the argument is converted as a pointer (Bun's `writePointerSlot`).
    pub(super) const fn is_pointer(self) -> bool {
        matches!(self, Self::Ptr | Self::CString | Self::Function | Self::Buffer)
    }

    /// The `FFIType` code.
    pub(super) const fn code(self) -> u8 {
        self as u8
    }
}

/// A parsed `{ args, returns }` declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Signature {
    pub(super) args: Vec<FfiType>,
    pub(super) returns: FfiType,
    pub(super) threadsafe: bool,
}

impl Signature {
    /// Bun's engine limit on declared arguments (`FFI::Signature::maxArguments`).
    pub(super) const MAX_ARGUMENTS: usize = 32;

    /// Whether it declares a `napi_env` or `napi_value` argument (Bun's `needsNapiEnv`).
    pub(super) fn needs_napi_env(&self) -> bool {
        self.args.iter().any(|&arg| matches!(arg, FfiType::NapiEnv | FfiType::NapiValue))
    }

    /// Whether a call runs inside a Node-API handle scope (Bun's `needsHandleScope`): it
    /// takes or returns Node-API values.
    pub(super) fn needs_handle_scope(&self) -> bool {
        self.needs_napi_env() || self.returns == FfiType::NapiValue
    }

    /// Whether `dlopen`/`linkSymbols`/`CFunction`/`JSCallback` must refuse it for its N-API
    /// types (Bun's `rejectNapiTypes`).
    pub(super) fn uses_napi(&self) -> bool {
        self.needs_napi_env() || self.returns == FfiType::NapiValue
    }

    /// Whether it uses `buffer_length`, which `cc`, `viewSource` and `JSCallback` refuse.
    pub(super) fn uses_buffer_length(&self) -> bool {
        self.args.contains(&FfiType::BufferLength) || self.returns == FfiType::BufferLength
    }

    /// Whether the engine's signature check (`FFI::Signature::tryCreate`) accepts it for a
    /// function called from JavaScript: at most 32 arguments, none `void`.
    pub(super) fn engine_valid(&self) -> bool {
        self.args.len() <= Self::MAX_ARGUMENTS && !self.args.contains(&FfiType::Void)
    }
}
