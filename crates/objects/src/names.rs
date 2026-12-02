//! [`Name`]: the identifiers the runtime looks up by name, interned once at bootstrap, and
//! [`Slot`]: the special methods every type caches in its slot table.
//!
//! Both enums come from one table, so the first [`Slot::COUNT`] names are the slot dunders in
//! slot order and [`Slot::name`] is a cast. [`Rt::name`](crate::Rt::name) returns the
//! interned `str` for a name: pointer-equal to every other interned spelling, so dict probes
//! with it hit the identity fast path.

macro_rules! define_names {
    (
        slots { $($slot:ident = $slot_text:literal,)* }
        others { $($other:ident = $other_text:literal,)* }
    ) => {
        /// A special method a type caches in its slot table ([`Type::slots`](crate::Type)).
        ///
        /// A slot holds what an MRO lookup of the dunder finds on the type: the class
        /// attribute itself, or `Value::MISSING` when no class in the MRO defines it.
        #[repr(u8)]
        #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
        pub enum Slot {
            $(
                #[doc = concat!("`", $slot_text, "`")]
                $slot,
            )*
        }

        /// An identifier the runtime looks up by name; see [`Rt::name`](crate::Rt::name).
        #[repr(u16)]
        #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
        pub enum Name {
            $(
                #[doc = concat!("`", $slot_text, "`")]
                $slot,
            )*
            $(
                #[doc = concat!("`", $other_text, "`")]
                $other,
            )*
        }

        impl Slot {
            /// Every slot, in table order.
            pub const ALL: &'static [Self] = &[$(Self::$slot,)*];
            /// Number of slots: the length of every type's slot table.
            pub const COUNT: usize = Self::ALL.len();

            /// The interned-name id of this slot's dunder.
            #[inline]
            pub const fn name(self) -> Name {
                Name::ALL[self as usize]
            }

            /// The dunder spelling, for example `"__add__"`.
            #[inline]
            pub const fn dunder(self) -> &'static str {
                self.name().as_str()
            }

            /// The slot a dunder name fills, if it is one of the cached special methods.
            pub fn from_dunder(text: &str) -> Option<Self> {
                match text {
                    $($slot_text => Some(Self::$slot),)*
                    _ => None,
                }
            }
        }

        impl Name {
            /// Every name, slots first.
            pub const ALL: &'static [Self] = &[$(Self::$slot,)* $(Self::$other,)*];
            /// Number of names: the length of the runtime's interned-name table.
            pub const COUNT: usize = Self::ALL.len();

            /// The identifier text.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$slot => $slot_text,)*
                    $(Self::$other => $other_text,)*
                }
            }
        }
    };
}

define_names! {
    slots {
        New = "__new__",
        Init = "__init__",
        Del = "__del__",
        Repr = "__repr__",
        Str = "__str__",
        Bytes = "__bytes__",
        Hash = "__hash__",
        Bool = "__bool__",
        GetAttribute = "__getattribute__",
        GetAttr = "__getattr__",
        SetAttr = "__setattr__",
        DelAttr = "__delattr__",
        Get = "__get__",
        Set = "__set__",
        Delete = "__delete__",
        Call = "__call__",
        Lt = "__lt__",
        Le = "__le__",
        Eq = "__eq__",
        Ne = "__ne__",
        Gt = "__gt__",
        Ge = "__ge__",
        Len = "__len__",
        GetItem = "__getitem__",
        SetItem = "__setitem__",
        DelItem = "__delitem__",
        Missing = "__missing__",
        Iter = "__iter__",
        Next = "__next__",
        Contains = "__contains__",
        Add = "__add__",
        Sub = "__sub__",
        Mul = "__mul__",
        MatMul = "__matmul__",
        TrueDiv = "__truediv__",
        FloorDiv = "__floordiv__",
        Mod = "__mod__",
        DivMod = "__divmod__",
        Pow = "__pow__",
        LShift = "__lshift__",
        RShift = "__rshift__",
        And = "__and__",
        Xor = "__xor__",
        Or = "__or__",
        RAdd = "__radd__",
        RSub = "__rsub__",
        RMul = "__rmul__",
        RMatMul = "__rmatmul__",
        RTrueDiv = "__rtruediv__",
        RFloorDiv = "__rfloordiv__",
        RMod = "__rmod__",
        RDivMod = "__rdivmod__",
        RPow = "__rpow__",
        RLShift = "__rlshift__",
        RRShift = "__rrshift__",
        RAnd = "__rand__",
        RXor = "__rxor__",
        ROr = "__ror__",
        IAdd = "__iadd__",
        ISub = "__isub__",
        IMul = "__imul__",
        IMatMul = "__imatmul__",
        ITrueDiv = "__itruediv__",
        IFloorDiv = "__ifloordiv__",
        IMod = "__imod__",
        IPow = "__ipow__",
        ILShift = "__ilshift__",
        IRShift = "__irshift__",
        IAnd = "__iand__",
        IXor = "__ixor__",
        IOr = "__ior__",
        Neg = "__neg__",
        Pos = "__pos__",
        Abs = "__abs__",
        Invert = "__invert__",
        Complex = "__complex__",
        Int = "__int__",
        Float = "__float__",
        Index = "__index__",
        Enter = "__enter__",
        Exit = "__exit__",
        AEnter = "__aenter__",
        AExit = "__aexit__",
        Await = "__await__",
        AIter = "__aiter__",
        ANext = "__anext__",
    }
    others {
        Format = "__format__",
        LengthHint = "__length_hint__",
        Reversed = "__reversed__",
        Round = "__round__",
        Trunc = "__trunc__",
        Floor = "__floor__",
        Ceil = "__ceil__",
        InstanceCheck = "__instancecheck__",
        SubclassCheck = "__subclasscheck__",
        DunderName = "__name__",
        QualName = "__qualname__",
        Module = "__module__",
        Dict = "__dict__",
        Class = "__class__",
        Doc = "__doc__",
        Mro = "__mro__",
        Bases = "__bases__",
        Base = "__base__",
        Slots = "__slots__",
        Weakref = "__weakref__",
        Annotations = "__annotations__",
        Annotate = "__annotate__",
        Builtins = "__builtins__",
        SelfAttr = "__self__",
        Func = "__func__",
        Wrapped = "__wrapped__",
        SetName = "__set_name__",
        InitSubclass = "__init_subclass__",
        ClassGetItem = "__class_getitem__",
        MroEntries = "__mro_entries__",
        Prepare = "__prepare__",
        AbstractMethods = "__abstractmethods__",
        OrigBases = "__orig_bases__",
        TypeParams = "__type_params__",
        FirstLineNo = "__firstlineno__",
        StaticAttributes = "__static_attributes__",
        DataclassFields = "__dataclass_fields__",
        ClassCell = "__classcell__",
        ClassDictCell = "__classdictcell__",
        All = "__all__",
        Path = "__path__",
        File = "__file__",
        Spec = "__spec__",
        Loader = "__loader__",
        Package = "__package__",
        Main = "__main__",
        Dir = "__dir__",
        SizeOf = "__sizeof__",
        Reduce = "__reduce__",
        ReduceEx = "__reduce_ex__",
        GetState = "__getstate__",
        SetState = "__setstate__",
        GetNewArgs = "__getnewargs__",
        GetNewArgsEx = "__getnewargs_ex__",
        Copy = "__copy__",
        DeepCopy = "__deepcopy__",
        Fspath = "__fspath__",
        SubclassHook = "__subclasshook__",
        MatchArgs = "__match_args__",
        Notes = "__notes__",
        Traceback = "__traceback__",
        Cause = "__cause__",
        Context = "__context__",
        SuppressContext = "__suppress_context__",
        Args = "args",
        Keys = "keys",
        Items = "items",
        Values = "values",
        Send = "send",
        Throw = "throw",
        Close = "close",
        MroMethod = "mro",
        BuiltinsModule = "builtins",
        NoneText = "None",
        TrueText = "True",
        FalseText = "False",
        EllipsisText = "Ellipsis",
        NotImplementedText = "NotImplemented",
        UndefinedText = "undefined",
        Lambda = "<lambda>",
        ModuleCode = "<module>",
        Buffer = "__buffer__",
        ReleaseBuffer = "__release_buffer__",
        Prototype = "prototype",
        Closed = "closed",
        Flush = "flush",
    }
}
