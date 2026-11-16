//! The docstrings and text signatures of the builtin types, as CPython 3.14 reports them
//! (`__doc__`, `__text_signature__`). Generated from the reference interpreter.

use crate::registry::BuiltinType;

/// A builtin type's documentation.
#[derive(Clone, Copy, Debug)]
pub struct TypeDoc {
    /// `__doc__`, without the signature header.
    pub doc: Option<&'static str>,
    /// `__text_signature__`.
    pub signature: Option<&'static str>,
}

/// The documentation of `builtin`.
pub const fn builtin_doc(builtin: BuiltinType) -> TypeDoc {
    match builtin {
        BuiltinType::Object => TypeDoc {
            doc: Some(
                "The base class of the class hierarchy.\n\nWhen called, it accepts no arguments and returns a new featureless\ninstance that has no instance attributes and cannot be given any.\n",
            ),
            signature: Some("()"),
        },
        BuiltinType::Type => TypeDoc {
            doc: Some(
                "type(object) -> the object's type\ntype(name, bases, dict, **kwds) -> a new type",
            ),
            signature: None,
        },
        BuiltinType::Int => TypeDoc {
            doc: Some(
                "int([x]) -> integer\nint(x, base=10) -> integer\n\nConvert a number or string to an integer, or return 0 if no arguments\nare given.  If x is a number, return x.__int__().  For floating-point\nnumbers, this truncates towards zero.\n\nIf x is not a number or if base is given, then x must be a string,\nbytes, or bytearray instance representing an integer literal in the\ngiven base.  The literal can be preceded by '+' or '-' and be surrounded\nby whitespace.  The base defaults to 10.  Valid bases are 0 and 2-36.\nBase 0 means to interpret the base from the string as an integer\niteral.\n>>> int('0b100', base=0)\n4",
            ),
            signature: None,
        },
        BuiltinType::Bool => TypeDoc {
            doc: Some(
                "Returns True when the argument is true, False otherwise.\nThe builtins True and False are the only two instances of the class bool.\nThe class bool is a subclass of the class int, and cannot be subclassed.",
            ),
            signature: Some("(object=False, /)"),
        },
        BuiltinType::Float => TypeDoc {
            doc: Some("Convert a string or number to a floating-point number, if possible."),
            signature: Some("(x=0, /)"),
        },
        BuiltinType::Complex => TypeDoc {
            doc: Some(
                "Create a complex number from a string or numbers.\n\nIf a string is given, parse it as a complex number.\nIf a single number is given, convert it to a complex number.\nIf the 'real' or 'imag' arguments are given, create a complex number\nwith the specified real and imaginary components.",
            ),
            signature: Some("(real=0, imag=0)"),
        },
        BuiltinType::Str => TypeDoc {
            doc: Some(
                "str(object='') -> str\nstr(bytes_or_buffer[, encoding[, errors]]) -> str\n\nCreate a new string object from the given object. If encoding or\nerrors is specified, then the object must expose a data buffer\nthat will be decoded using the given encoding and error handler.\nOtherwise, returns the result of object.__str__() (if defined)\nor repr(object).\nencoding defaults to 'utf-8'.\nerrors defaults to 'strict'.",
            ),
            signature: None,
        },
        BuiltinType::Bytes => TypeDoc {
            doc: Some(
                "bytes(iterable_of_ints) -> bytes\nbytes(string, encoding[, errors]) -> bytes\nbytes(bytes_or_buffer) -> immutable copy of bytes_or_buffer\nbytes(int) -> bytes object of size given by the parameter initialized with null bytes\nbytes() -> empty bytes object\n\nConstruct an immutable array of bytes from:\n  - an iterable yielding integers in range(256)\n  - a text string encoded using the specified encoding\n  - any object implementing the buffer API.\n  - an integer",
            ),
            signature: None,
        },
        BuiltinType::ByteArray => TypeDoc {
            doc: Some(
                "bytearray(iterable_of_ints) -> bytearray\nbytearray(string, encoding[, errors]) -> bytearray\nbytearray(bytes_or_buffer) -> mutable copy of bytes_or_buffer\nbytearray(int) -> bytes array of size given by the parameter initialized with null bytes\nbytearray() -> empty bytes array\n\nConstruct a mutable bytearray object from:\n  - an iterable yielding integers in range(256)\n  - a text string encoded using the specified encoding\n  - a bytes or a buffer object\n  - any object implementing the buffer API.\n  - an integer",
            ),
            signature: None,
        },
        BuiltinType::List => TypeDoc {
            doc: Some(
                "Built-in mutable sequence.\n\nIf no argument is given, the constructor creates a new empty list.\nThe argument must be an iterable if specified.",
            ),
            signature: Some("(iterable=(), /)"),
        },
        BuiltinType::Tuple => TypeDoc {
            doc: Some(
                "Built-in immutable sequence.\n\nIf no argument is given, the constructor returns an empty tuple.\nIf iterable is specified the tuple is initialized from iterable's items.\n\nIf the argument is a tuple, the return value is the same object.",
            ),
            signature: Some("(iterable=(), /)"),
        },
        BuiltinType::Dict => TypeDoc {
            doc: Some(
                "dict() -> new empty dictionary\ndict(mapping) -> new dictionary initialized from a mapping object's\n    (key, value) pairs\ndict(iterable) -> new dictionary initialized as if via:\n    d = {}\n    for k, v in iterable:\n        d[k] = v\ndict(**kwargs) -> new dictionary initialized with the name=value pairs\n    in the keyword argument list.  For example:  dict(one=1, two=2)",
            ),
            signature: None,
        },
        BuiltinType::Set => TypeDoc {
            doc: Some("Build an unordered collection of unique elements."),
            signature: Some("(iterable=(), /)"),
        },
        BuiltinType::FrozenSet => TypeDoc {
            doc: Some("Build an immutable unordered collection of unique elements."),
            signature: Some("(iterable=(), /)"),
        },
        BuiltinType::Range => TypeDoc {
            doc: Some(
                "range(stop) -> range object\nrange(start, stop[, step]) -> range object\n\nReturn an object that produces a sequence of integers from start (inclusive)\nto stop (exclusive) by step.  range(i, j) produces i, i+1, i+2, ..., j-1.\nstart defaults to 0, and stop is omitted!  range(4) produces 0, 1, 2, 3.\nThese are exactly the valid indices for a list of 4 elements.\nWhen step is given, it specifies the increment (or decrement).",
            ),
            signature: None,
        },
        BuiltinType::Slice => TypeDoc {
            doc: Some(
                "slice(stop)\nslice(start, stop[, step])\n\nCreate a slice object.\n\nThis is used for extended slicing (e.g. a[0:10:2]).",
            ),
            signature: None,
        },
        BuiltinType::NoneType => TypeDoc {
            doc: Some("The type of the None singleton."),
            signature: Some("()"),
        },
        BuiltinType::NotImplementedType => TypeDoc {
            doc: Some("The type of the NotImplemented singleton."),
            signature: Some("()"),
        },
        BuiltinType::Ellipsis => TypeDoc {
            doc: Some("The type of the Ellipsis singleton."),
            signature: Some("()"),
        },
        BuiltinType::Function => TypeDoc {
            doc: Some(
                "Create a function object.\n\n  code\n    a code object\n  globals\n    the globals dictionary\n  name\n    a string that overrides the name from the code object\n  argdefs\n    a tuple that specifies the default argument values\n  closure\n    a tuple that supplies the bindings for free variables\n  kwdefaults\n    a dictionary that specifies the default keyword argument values",
            ),
            signature: Some(
                "(code, globals, name=None, argdefs=None, closure=None,\n         kwdefaults=None)",
            ),
        },
        BuiltinType::Method => TypeDoc {
            doc: Some("Create a bound instance method object."),
            signature: Some("(function, instance, /)"),
        },
        BuiltinType::ClassMethod => TypeDoc {
            doc: Some(
                "Convert a function to be a class method.\n\nA class method receives the class as implicit first argument,\njust like an instance method receives the instance.\nTo declare a class method, use this idiom:\n\n  class C:\n      @classmethod\n      def f(cls, arg1, arg2, argN):\n          ...\n\nIt can be called either on the class (e.g. C.f()) or on an instance\n(e.g. C().f()).  The instance is ignored except for its class.\nIf a class method is called for a derived class, the derived class\nobject is passed as the implied first argument.\n\nClass methods are different than C++ or Java static methods.\nIf you want those, see the staticmethod builtin.",
            ),
            signature: Some("(function, /)"),
        },
        BuiltinType::StaticMethod => TypeDoc {
            doc: Some(
                "Convert a function to be a static method.\n\nA static method does not receive an implicit first argument.\nTo declare a static method, use this idiom:\n\n     class C:\n         @staticmethod\n         def f(arg1, arg2, argN):\n             ...\n\nIt can be called either on the class (e.g. C.f()) or on an instance\n(e.g. C().f()). Both the class and the instance are ignored, and\nneither is passed implicitly as the first argument to the method.\n\nStatic methods in Python are similar to those found in Java or C++.\nFor a more advanced concept, see the classmethod builtin.",
            ),
            signature: Some("(function, /)"),
        },
        BuiltinType::Property => TypeDoc {
            doc: Some(
                "Property attribute.\n\n  fget\n    function to be used for getting an attribute value\n  fset\n    function to be used for setting an attribute value\n  fdel\n    function to be used for del'ing an attribute\n  doc\n    docstring\n\nTypical use is to define a managed attribute x:\n\nclass C(object):\n    def getx(self): return self._x\n    def setx(self, value): self._x = value\n    def delx(self): del self._x\n    x = property(getx, setx, delx, \"I'm the 'x' property.\")\n\nDecorators make defining new properties or modifying existing ones easy:\n\nclass C(object):\n    @property\n    def x(self):\n        \"I am the 'x' property.\"\n        return self._x\n    @x.setter\n    def x(self, value):\n        self._x = value\n    @x.deleter\n    def x(self):\n        del self._x",
            ),
            signature: Some("(fget=None, fset=None, fdel=None, doc=None)"),
        },
        BuiltinType::Super => TypeDoc {
            doc: Some(
                "super() -> same as super(__class__, <first argument>)\nsuper(type) -> unbound super object\nsuper(type, obj) -> bound super object; requires isinstance(obj, type)\nsuper(type, type2) -> bound super object; requires\n    issubclass(type2, type)\nTypical use to call a cooperative superclass method:\nclass C(B):\n    def meth(self, arg):\n        super().meth(arg)\nThis works for class methods too:\nclass C(B):\n    @classmethod\n    def cmeth(cls, arg):\n        super().cmeth(arg)\n",
            ),
            signature: None,
        },
        BuiltinType::Cell => TypeDoc {
            doc: Some(
                "Create a new cell object.\n\n  contents\n    the contents of the cell. If not specified, the cell will be empty,\n    and \n further attempts to access its cell_contents attribute will\n    raise a ValueError.",
            ),
            signature: Some("([contents])"),
        },
        BuiltinType::Code => TypeDoc {
            doc: Some("Create a code object.  Not for the faint of heart."),
            signature: Some(
                "(argcount, posonlyargcount, kwonlyargcount, nlocals, stacksize,\n     flags, codestring, constants, names, varnames, filename, name,\n     qualname, firstlineno, linetable, exceptiontable, freevars=(),\n     cellvars=(), /)",
            ),
        },
        BuiltinType::Module => TypeDoc {
            doc: Some(
                "Create a module object.\n\nThe name must be a string; the optional doc argument can have any type.",
            ),
            signature: Some("(name, doc=None)"),
        },
        BuiltinType::MappingProxy => TypeDoc {
            doc: Some("Read-only proxy of a mapping."),
            signature: Some("(mapping)"),
        },
        BuiltinType::BaseException => TypeDoc {
            doc: Some("Common base class for all exceptions"),
            signature: None,
        },
        BuiltinType::Exception => TypeDoc {
            doc: Some("Common base class for all non-exit exceptions."),
            signature: None,
        },
        BuiltinType::BaseExceptionGroup => TypeDoc {
            doc: Some("A combination of multiple unrelated exceptions."),
            signature: None,
        },
        BuiltinType::GeneratorExit => TypeDoc {
            doc: Some("Request that a generator exit."),
            signature: None,
        },
        BuiltinType::KeyboardInterrupt => TypeDoc {
            doc: Some("Program interrupted by user."),
            signature: None,
        },
        BuiltinType::SystemExit => TypeDoc {
            doc: Some("Request to exit from the interpreter."),
            signature: None,
        },
        BuiltinType::ArithmeticError => TypeDoc {
            doc: Some("Base class for arithmetic errors."),
            signature: None,
        },
        BuiltinType::FloatingPointError => TypeDoc {
            doc: Some("Floating-point operation failed."),
            signature: None,
        },
        BuiltinType::OverflowError => TypeDoc {
            doc: Some("Result too large to be represented."),
            signature: None,
        },
        BuiltinType::ZeroDivisionError => TypeDoc {
            doc: Some("Second argument to a division or modulo operation was zero."),
            signature: None,
        },
        BuiltinType::AssertionError => TypeDoc {
            doc: Some("Assertion failed."),
            signature: None,
        },
        BuiltinType::AttributeError => TypeDoc {
            doc: Some("Attribute not found."),
            signature: None,
        },
        BuiltinType::BufferError => TypeDoc {
            doc: Some("Buffer error."),
            signature: None,
        },
        BuiltinType::EOFError => TypeDoc {
            doc: Some("Read beyond end of file."),
            signature: None,
        },
        BuiltinType::ImportError => TypeDoc {
            doc: Some("Import can't find module, or can't find name in module."),
            signature: None,
        },
        BuiltinType::ModuleNotFoundError => TypeDoc {
            doc: Some("Module not found."),
            signature: None,
        },
        BuiltinType::LookupError => TypeDoc {
            doc: Some("Base class for lookup errors."),
            signature: None,
        },
        BuiltinType::IndexError => TypeDoc {
            doc: Some("Sequence index out of range."),
            signature: None,
        },
        BuiltinType::KeyError => TypeDoc {
            doc: Some("Mapping key not found."),
            signature: None,
        },
        BuiltinType::MemoryError => TypeDoc {
            doc: Some("Out of memory."),
            signature: None,
        },
        BuiltinType::NameError => TypeDoc {
            doc: Some("Name not found globally."),
            signature: None,
        },
        BuiltinType::UnboundLocalError => TypeDoc {
            doc: Some("Local name referenced but not bound to a value."),
            signature: None,
        },
        BuiltinType::OSError => TypeDoc {
            doc: Some("Base class for I/O related errors."),
            signature: None,
        },
        BuiltinType::BlockingIOError => TypeDoc {
            doc: Some("I/O operation would block."),
            signature: None,
        },
        BuiltinType::ChildProcessError => TypeDoc {
            doc: Some("Child process error."),
            signature: None,
        },
        BuiltinType::ConnectionError => TypeDoc {
            doc: Some("Connection error."),
            signature: None,
        },
        BuiltinType::BrokenPipeError => TypeDoc {
            doc: Some("Broken pipe."),
            signature: None,
        },
        BuiltinType::ConnectionAbortedError => TypeDoc {
            doc: Some("Connection aborted."),
            signature: None,
        },
        BuiltinType::ConnectionRefusedError => TypeDoc {
            doc: Some("Connection refused."),
            signature: None,
        },
        BuiltinType::ConnectionResetError => TypeDoc {
            doc: Some("Connection reset."),
            signature: None,
        },
        BuiltinType::FileExistsError => TypeDoc {
            doc: Some("File already exists."),
            signature: None,
        },
        BuiltinType::FileNotFoundError => TypeDoc {
            doc: Some("File not found."),
            signature: None,
        },
        BuiltinType::InterruptedError => TypeDoc {
            doc: Some("Interrupted by signal."),
            signature: None,
        },
        BuiltinType::IsADirectoryError => TypeDoc {
            doc: Some("Operation doesn't work on directories."),
            signature: None,
        },
        BuiltinType::NotADirectoryError => TypeDoc {
            doc: Some("Operation only works on directories."),
            signature: None,
        },
        BuiltinType::PermissionError => TypeDoc {
            doc: Some("Not enough permissions."),
            signature: None,
        },
        BuiltinType::ProcessLookupError => TypeDoc {
            doc: Some("Process not found."),
            signature: None,
        },
        BuiltinType::TimeoutError => TypeDoc {
            doc: Some("Timeout expired."),
            signature: None,
        },
        BuiltinType::ReferenceError => TypeDoc {
            doc: Some("Weak ref proxy used after referent went away."),
            signature: None,
        },
        BuiltinType::RuntimeError => TypeDoc {
            doc: Some("Unspecified run-time error."),
            signature: None,
        },
        BuiltinType::NotImplementedError => TypeDoc {
            doc: Some("Method or function hasn't been implemented yet."),
            signature: None,
        },
        BuiltinType::PythonFinalizationError => TypeDoc {
            doc: Some("Operation blocked during Python finalization."),
            signature: None,
        },
        BuiltinType::RecursionError => TypeDoc {
            doc: Some("Recursion limit exceeded."),
            signature: None,
        },
        BuiltinType::StopAsyncIteration => TypeDoc {
            doc: Some("Signal the end from iterator.__anext__()."),
            signature: None,
        },
        BuiltinType::StopIteration => TypeDoc {
            doc: Some("Signal the end from iterator.__next__()."),
            signature: None,
        },
        BuiltinType::SyntaxError => TypeDoc {
            doc: Some("Invalid syntax."),
            signature: None,
        },
        BuiltinType::IndentationError => TypeDoc {
            doc: Some("Improper indentation."),
            signature: None,
        },
        BuiltinType::TabError => TypeDoc {
            doc: Some("Improper mixture of spaces and tabs."),
            signature: None,
        },
        BuiltinType::IncompleteInputError => TypeDoc {
            doc: Some("incomplete input."),
            signature: None,
        },
        BuiltinType::SystemError => TypeDoc {
            doc: Some(
                "Internal error in the Python interpreter.\n\nPlease report this to the Python maintainer, along with the traceback,\nthe Python version, and the hardware/OS platform and version.",
            ),
            signature: None,
        },
        BuiltinType::TypeError => TypeDoc {
            doc: Some("Inappropriate argument type."),
            signature: None,
        },
        BuiltinType::ValueError => TypeDoc {
            doc: Some("Inappropriate argument value (of correct type)."),
            signature: None,
        },
        BuiltinType::UnicodeError => TypeDoc {
            doc: Some("Unicode related error."),
            signature: None,
        },
        BuiltinType::UnicodeDecodeError => TypeDoc {
            doc: Some("Unicode decoding error."),
            signature: None,
        },
        BuiltinType::UnicodeEncodeError => TypeDoc {
            doc: Some("Unicode encoding error."),
            signature: None,
        },
        BuiltinType::UnicodeTranslateError => TypeDoc {
            doc: Some("Unicode translation error."),
            signature: None,
        },
        BuiltinType::Warning => TypeDoc {
            doc: Some("Base class for warning categories."),
            signature: None,
        },
        BuiltinType::BytesWarning => TypeDoc {
            doc: Some(
                "Base class for warnings about bytes and buffer related problems, mostly\nrelated to conversion from str or comparing to str.",
            ),
            signature: None,
        },
        BuiltinType::DeprecationWarning => TypeDoc {
            doc: Some("Base class for warnings about deprecated features."),
            signature: None,
        },
        BuiltinType::EncodingWarning => TypeDoc {
            doc: Some("Base class for warnings about encodings."),
            signature: None,
        },
        BuiltinType::FutureWarning => TypeDoc {
            doc: Some(
                "Base class for warnings about constructs that will change semantically\nin the future.",
            ),
            signature: None,
        },
        BuiltinType::ImportWarning => TypeDoc {
            doc: Some("Base class for warnings about probable mistakes in module imports"),
            signature: None,
        },
        BuiltinType::PendingDeprecationWarning => TypeDoc {
            doc: Some(
                "Base class for warnings about features which will be deprecated\nin the future.",
            ),
            signature: None,
        },
        BuiltinType::ResourceWarning => TypeDoc {
            doc: Some("Base class for warnings about resource usage."),
            signature: None,
        },
        BuiltinType::RuntimeWarning => TypeDoc {
            doc: Some("Base class for warnings about dubious runtime behavior."),
            signature: None,
        },
        BuiltinType::SyntaxWarning => TypeDoc {
            doc: Some("Base class for warnings about dubious syntax."),
            signature: None,
        },
        BuiltinType::UnicodeWarning => TypeDoc {
            doc: Some(
                "Base class for warnings about Unicode related problems, mostly\nrelated to conversion problems.",
            ),
            signature: None,
        },
        BuiltinType::UserWarning => TypeDoc {
            doc: Some("Base class for warnings generated by user code."),
            signature: None,
        },
        _ => TypeDoc {
            doc: None,
            signature: None,
        },
    }
}
