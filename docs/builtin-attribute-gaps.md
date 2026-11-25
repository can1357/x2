# Builtin attribute gaps between x2 and CPython 3.15.2

Attributes of the native core types (by `tp_name`) that only one of x2 and CPython 3.15.2
defines in the type's own namespace, or that each defines with a different descriptor kind.
The list was measured with `vars(type)` on both interpreters, over the types that
`crates/objects/tools/builtin_docs.py` covers. Docstrings and text signatures come from that
script's generated table (`crates/objects/src/typeops/builtin_docs.rs`). An attribute that
only x2 defines gets the docstring CPython shows for the same lookup through the MRO.
`corpus/t7/builtin_docs/sweep_signatures.py` (core types) and `sweep_stdlib_signatures.py`
(stdlib module types) check every attribute that both define.

Recorded deviation: `_pickle.Pickler.persistent_id` and `_pickle.Unpickler.persistent_load`
are getset descriptors in x2 (the per-instance override is stored behind the getset), and
method descriptors in CPython (which lets instances override them without a `__dict__`).
The behaviour is the same, but the getsets have no `__text_signature__`, so the stdlib
sweep skips them.

Recorded deviation: `code._varname_from_oparg` is a getter that raises
`NotImplementedError` (ADR 0011: no CPython bytecode on code objects), not a method, so its
`__text_signature__` is absent.

- Builtins functions only in x2: none
- Builtins functions only in CPython: none
- Types not reachable in x2 without importing their module: fieldnameiterator formatteriterator items keys values

## Attributes only in x2 (type.attr)

- `EncodingMap.__new__` (builtin_function_or_method)
- `ExceptionGroup.__class_getitem__` (classmethod_descriptor)
- `PyCapsule.__new__` (builtin_function_or_method)
- `anext_awaitable.__new__` (builtin_function_or_method)
- `async_generator.__new__` (builtin_function_or_method)
- `async_generator_asend.__new__` (builtin_function_or_method)
- `async_generator_athrow.__new__` (builtin_function_or_method)
- `bytearray_iterator.__new__` (builtin_function_or_method)
- `bytes_iterator.__new__` (builtin_function_or_method)
- `callable_iterator.__new__` (builtin_function_or_method)
- `coroutine.__new__` (builtin_function_or_method)
- `coroutine_wrapper.__new__` (builtin_function_or_method)
- `dict_items.__new__` (builtin_function_or_method)
- `dict_keys.__new__` (builtin_function_or_method)
- `dict_values.__new__` (builtin_function_or_method)
- `generator.__new__` (builtin_function_or_method)
- `iterator.__new__` (builtin_function_or_method)
- `list_iterator.__new__` (builtin_function_or_method)
- `list_reverseiterator.__new__` (builtin_function_or_method)
- `longrange_iterator.__new__` (builtin_function_or_method)
- `range_iterator.__new__` (builtin_function_or_method)
- `str_ascii_iterator.__new__` (builtin_function_or_method)
- `str_iterator.__new__` (builtin_function_or_method)
- `tuple_iterator.__new__` (builtin_function_or_method)
- `typing.Union.__instancecheck__` (method_descriptor)
- `typing.Union.__new__` (builtin_function_or_method)
- `typing.Union.__subclasscheck__` (method_descriptor)

## Attributes only in CPython (type.attr)

Why each remaining entry differs (re-measure with `target/scratch/LangGaps/gaps.py` style
`vars(type)` dumps on both interpreters):

- `__sizeof__` (async_generator, bytearray, code, coroutine, frame, generator, type): x2
  objects have no CPython memory layout; `object.__sizeof__` reports x2's header size.
- `__del__` (async_generator, coroutine, generator): x2 finalizes suspended generators in
  the collector, not through a `tp_finalize` slot, so there is no wrapper to expose.
- `code.co_branches`: it yields CPython bytecode offsets, which x2 code does not have
  (ADR 0011).
- `memoryview._from_flags`: a CPython-internal constructor used only by its own test suite.
- Rich-comparison wrappers that only return `NotImplemented` (`__lt__`/`__le__`/`__gt__`/
  `__ge__`, and `__ne__` where `__eq__` is defined) on `types.GenericAlias`, `typing.Union`,
  `typing.ParamSpecArgs`/`ParamSpecKwargs`, and `__getattribute__`/`__repr__`/`__dir__`/
  `__weakref__` that CPython exposes because its C type fills the slot with a generic
  function: x2 types expose only the dunders they implement, and lookup falls back to
  `object`'s with the same result.
- `code.__lt__`/`__le__`/`__gt__`/`__ge__`: CPython's only return `NotImplemented`.
  `code.__eq__`/`__ne__`/`__hash__` compare fields as CPython's do: `co_name`, the argument
  counts, `co_flags`, `co_firstlineno`, `co_names`, the local names, `co_consts` by constant
  key (types, float signs; nested code by fields), and the line table. Residual difference:
  x2's opaque bytecode (instructions, frame layout, cells, exception table; ADR 0011) and its
  position table (line and column per instruction) stand in for `co_code`,
  `co_exceptiontable` and `co_linetable`. Code that compiles to the same CPython bytecode but
  different x2 instructions, or the reverse, compares differently, and `code.replace` cannot
  change bytecode on x2.

- `instancemethod` (rich comparisons, `__hash__ = None`) and `stderrprinter` (`write`, `flush`,
  `fileno`, ...): C API placeholder types in `crates/capi/src/types/builtin.rs` that exist only
  so `PyInstanceMethod_Type`/`PyStdPrinter_Type` resolve; x2 creates no `stderrprinter`
  instance (re-measured on build w11, Nov 17).

- `BaseExceptionGroup.__repr__` (wrapper_descriptor)
- `ExceptionGroup.__weakref__` (getset_descriptor)
- `PyCapsule.__repr__` (wrapper_descriptor)
- `async_generator.__del__` (wrapper_descriptor)
- `async_generator.__sizeof__` (method_descriptor)
- `bytearray.__sizeof__` (method_descriptor)
- `code.__eq__` (wrapper_descriptor)
- `code.__ge__` (wrapper_descriptor)
- `code.__gt__` (wrapper_descriptor)
- `code.__hash__` (wrapper_descriptor)
- `code.__le__` (wrapper_descriptor)
- `code.__lt__` (wrapper_descriptor)
- `code.__ne__` (wrapper_descriptor)
- `code.__sizeof__` (method_descriptor)
- `code.co_branches` (method_descriptor)
- `coroutine.__del__` (wrapper_descriptor)
- `coroutine.__sizeof__` (method_descriptor)
- `frame.__sizeof__` (method_descriptor)
- `generator.__del__` (wrapper_descriptor)
- `generator.__sizeof__` (method_descriptor)
- `memoryview._from_flags` (classmethod_descriptor)
- `traceback.__dir__` (method_descriptor)
- `type.__sizeof__` (method_descriptor)
- `types.GenericAlias.__ge__` (wrapper_descriptor)
- `types.GenericAlias.__gt__` (wrapper_descriptor)
- `types.GenericAlias.__le__` (wrapper_descriptor)
- `types.GenericAlias.__lt__` (wrapper_descriptor)
- `typing.ParamSpecArgs.__ge__` (wrapper_descriptor)
- `typing.ParamSpecArgs.__gt__` (wrapper_descriptor)
- `typing.ParamSpecArgs.__le__` (wrapper_descriptor)
- `typing.ParamSpecArgs.__lt__` (wrapper_descriptor)
- `typing.ParamSpecArgs.__ne__` (wrapper_descriptor)
- `typing.ParamSpecKwargs.__ge__` (wrapper_descriptor)
- `typing.ParamSpecKwargs.__gt__` (wrapper_descriptor)
- `typing.ParamSpecKwargs.__le__` (wrapper_descriptor)
- `typing.ParamSpecKwargs.__lt__` (wrapper_descriptor)
- `typing.ParamSpecKwargs.__ne__` (wrapper_descriptor)
- `typing.Union.__ge__` (wrapper_descriptor)
- `typing.Union.__getattribute__` (wrapper_descriptor)
- `typing.Union.__gt__` (wrapper_descriptor)
- `typing.Union.__le__` (wrapper_descriptor)
- `typing.Union.__lt__` (wrapper_descriptor)
- `instancemethod.__eq__`, `__ne__`, `__lt__`, `__le__`, `__gt__`, `__ge__` (wrapper_descriptor), `instancemethod.__hash__` (NoneType)
- `stderrprinter.__repr__`, `close`, `closed`, `encoding`, `fileno`, `flush`, `isatty`, `mode`, `write`

## Descriptor kind differs (CPython -> x2)

- `FrameLocalsProxy.__contains__`: method_descriptor -> wrapper_descriptor
- `FrameLocalsProxy.__getitem__`: method_descriptor -> wrapper_descriptor
- `async_generator.ag_running`: member_descriptor -> getset_descriptor
- `code._varname_from_oparg`: method_descriptor -> getset_descriptor
- `code.co_argcount`: member_descriptor -> getset_descriptor
- `code.co_consts`: member_descriptor -> getset_descriptor
- `code.co_exceptiontable`: member_descriptor -> getset_descriptor
- `code.co_filename`: member_descriptor -> getset_descriptor
- `code.co_firstlineno`: member_descriptor -> getset_descriptor
- `code.co_flags`: member_descriptor -> getset_descriptor
- `code.co_kwonlyargcount`: member_descriptor -> getset_descriptor
- `code.co_linetable`: member_descriptor -> getset_descriptor
- `code.co_name`: member_descriptor -> getset_descriptor
- `code.co_names`: member_descriptor -> getset_descriptor
- `code.co_nlocals`: member_descriptor -> getset_descriptor
- `code.co_posonlyargcount`: member_descriptor -> getset_descriptor
- `code.co_qualname`: member_descriptor -> getset_descriptor
- `code.co_stacksize`: member_descriptor -> getset_descriptor
- `coroutine.cr_origin`: member_descriptor -> getset_descriptor
- `frame.f_trace_lines`: member_descriptor -> getset_descriptor
- `function.__builtins__`: member_descriptor -> getset_descriptor
- `function.__closure__`: member_descriptor -> getset_descriptor
- `function.__globals__`: member_descriptor -> getset_descriptor
- `module.__dict__`: member_descriptor -> getset_descriptor
- `traceback.tb_frame`: member_descriptor -> getset_descriptor
- `traceback.tb_lasti`: member_descriptor -> getset_descriptor
- `types.GenericAlias.__args__`: member_descriptor -> getset_descriptor
- `types.GenericAlias.__origin__`: member_descriptor -> getset_descriptor
- `types.GenericAlias.__unpacked__`: member_descriptor -> getset_descriptor
- `types.SimpleNamespace.__dict__`: member_descriptor -> getset_descriptor
- `typing.ParamSpec.__bound__`: member_descriptor -> getset_descriptor
- `typing.ParamSpec.__contravariant__`: member_descriptor -> getset_descriptor
- `typing.ParamSpec.__covariant__`: member_descriptor -> getset_descriptor
- `typing.ParamSpec.__infer_variance__`: member_descriptor -> getset_descriptor
- `typing.ParamSpec.__name__`: member_descriptor -> getset_descriptor
- `typing.ParamSpecArgs.__origin__`: member_descriptor -> getset_descriptor
- `typing.ParamSpecKwargs.__origin__`: member_descriptor -> getset_descriptor
- `typing.TypeAliasType.__name__`: member_descriptor -> getset_descriptor
- `typing.TypeAliasType.__qualname__`: member_descriptor -> getset_descriptor
- `typing.TypeVar.__contravariant__`: member_descriptor -> getset_descriptor
- `typing.TypeVar.__covariant__`: member_descriptor -> getset_descriptor
- `typing.TypeVar.__infer_variance__`: member_descriptor -> getset_descriptor
- `typing.TypeVar.__name__`: member_descriptor -> getset_descriptor
- `typing.TypeVarTuple.__name__`: member_descriptor -> getset_descriptor
- `typing.Union.__args__`: member_descriptor -> getset_descriptor

## Stdlib native types

The same comparison over the native types of the stdlib modules (`sweep_stdlib_signatures.py`).

- Types not reachable in x2 after importing their module: io.UnsupportedOperation signal.ItimerError
- Types only x2 defines natively: _sre.SRE_Template

### Attributes only in x2 (type.attr)

- `Token.MISSING.__new__` (builtin_function_or_method)
- `_blake2.blake2b.__reduce__` (method_descriptor)
- `_blake2.blake2b.__reduce_ex__` (method_descriptor)
- `_blake2.blake2s.__reduce__` (method_descriptor)
- `_blake2.blake2s.__reduce_ex__` (method_descriptor)
- `_io.BufferedRWPair.__del__` (wrapper_descriptor)
- `_io.BufferedRWPair.__new__` (builtin_function_or_method)
- `_io.BufferedRWPair.__sizeof__` (method_descriptor)
- `_io.BufferedRandom.__new__` (builtin_function_or_method)
- `_io.BufferedReader.__new__` (builtin_function_or_method)
- `_io.BufferedWriter.__new__` (builtin_function_or_method)
- `_io.BytesIO.readinto1` (method_descriptor)
- `_io.IncrementalNewlineDecoder.__new__` (builtin_function_or_method)
- `_io.StringIO.flush` (method_descriptor)
- `_io.TextIOWrapper.__new__` (builtin_function_or_method)
- `_io._BytesIOBuffer.__new__` (builtin_function_or_method)
- `_io._IOBase.__new__` (builtin_function_or_method)
- `_md5.md5.__new__` (builtin_function_or_method)
- `_md5.md5.__reduce__` (method_descriptor)
- `_md5.md5.__reduce_ex__` (method_descriptor)
- `_multibytecodec.MultibyteCodec.__new__` (builtin_function_or_method)
- `_sha1.sha1.__new__` (builtin_function_or_method)
- `_sha1.sha1.__reduce__` (method_descriptor)
- `_sha1.sha1.__reduce_ex__` (method_descriptor)
- `_sha2.SHA224Type.__new__` (builtin_function_or_method)
- `_sha2.SHA224Type.__reduce__` (method_descriptor)
- `_sha2.SHA224Type.__reduce_ex__` (method_descriptor)
- `_sha2.SHA256Type.__new__` (builtin_function_or_method)
- `_sha2.SHA256Type.__reduce__` (method_descriptor)
- `_sha2.SHA256Type.__reduce_ex__` (method_descriptor)
- `_sha2.SHA384Type.__new__` (builtin_function_or_method)
- `_sha2.SHA384Type.__reduce__` (method_descriptor)
- `_sha2.SHA384Type.__reduce_ex__` (method_descriptor)
- `_sha2.SHA512Type.__new__` (builtin_function_or_method)
- `_sha2.SHA512Type.__reduce__` (method_descriptor)
- `_sha2.SHA512Type.__reduce_ex__` (method_descriptor)
- `_sha3.sha3_224.__reduce__` (method_descriptor)
- `_sha3.sha3_224.__reduce_ex__` (method_descriptor)
- `_sha3.sha3_256.__reduce__` (method_descriptor)
- `_sha3.sha3_256.__reduce_ex__` (method_descriptor)
- `_sha3.sha3_384.__reduce__` (method_descriptor)
- `_sha3.sha3_384.__reduce_ex__` (method_descriptor)
- `_sha3.sha3_512.__reduce__` (method_descriptor)
- `_sha3.sha3_512.__reduce_ex__` (method_descriptor)
- `_sha3.shake_128.__reduce__` (method_descriptor)
- `_sha3.shake_128.__reduce_ex__` (method_descriptor)
- `_sha3.shake_256.__reduce__` (method_descriptor)
- `_sha3.shake_256.__reduce_ex__` (method_descriptor)
- `_sre.SRE_Scanner.__new__` (builtin_function_or_method)
- `_struct.unpack_iterator.__new__` (builtin_function_or_method)
- `_thread._local.__dict__` (getset_descriptor)
- `array.arrayiterator.__new__` (builtin_function_or_method)
- `mmap.mmap.__iter__` (wrapper_descriptor)
- `posix.DirEntry.__new__` (builtin_function_or_method)
- `posix.ScandirIterator.__new__` (builtin_function_or_method)
- `re.Match.__new__` (builtin_function_or_method)
- `re.Pattern.__new__` (builtin_function_or_method)
- `string.templatelib.TemplateIter.__new__` (builtin_function_or_method)
- `weakref.CallableProxyType.__bytes__` (method_descriptor)
- `weakref.CallableProxyType.__new__` (builtin_function_or_method)
- `weakref.CallableProxyType.__reversed__` (method_descriptor)
- `weakref.ProxyType.__new__` (builtin_function_or_method)
- `zlib.Compress.__new__` (builtin_function_or_method)
- `zlib.Decompress.__new__` (builtin_function_or_method)

### Attributes only in CPython (type.attr)

- `_hashlib.HASHXOF.digest_size` (getset_descriptor)
- `_io.BufferedRandom.__getstate__` (method_descriptor)
- `_io.BufferedRandom.__next__` (wrapper_descriptor)
- `_io.BufferedRandom.readline` (method_descriptor)
- `_io.BufferedReader.__getstate__` (method_descriptor)
- `_io.BufferedReader.__next__` (wrapper_descriptor)
- `_io.BufferedReader.readline` (method_descriptor)
- `_io.BufferedWriter.__getstate__` (method_descriptor)
- `_io.BytesIO.__iter__` (wrapper_descriptor)
- `_io.BytesIO.__next__` (wrapper_descriptor)
- `_io.BytesIO.readlines` (method_descriptor)
- `_io.BytesIO.writelines` (method_descriptor)
- `_io.StringIO.__next__` (wrapper_descriptor)
- `_multibytecodec.MultibyteCodec.__getattribute__` (wrapper_descriptor)
- `_multibytecodec.MultibyteIncrementalDecoder.__getattribute__` (wrapper_descriptor)
- `_multibytecodec.MultibyteIncrementalEncoder.__getattribute__` (wrapper_descriptor)
- `_multibytecodec.MultibyteStreamReader.__getattribute__` (wrapper_descriptor)
- `_multibytecodec.MultibyteStreamWriter.__getattribute__` (wrapper_descriptor)
- `_pickle.Pickler.__delattr__` (wrapper_descriptor)
- `_pickle.Pickler.__getattribute__` (wrapper_descriptor)
- `_pickle.Pickler.__setattr__` (wrapper_descriptor)
- `_pickle.Unpickler.__delattr__` (wrapper_descriptor)
- `_pickle.Unpickler.__getattribute__` (wrapper_descriptor)
- `_pickle.Unpickler.__setattr__` (wrapper_descriptor)
- `_struct.Struct.__delattr__` (wrapper_descriptor)
- `_struct.Struct.__getattribute__` (wrapper_descriptor)
- `_struct.Struct.__setattr__` (wrapper_descriptor)
- `_struct.unpack_iterator.__getattribute__` (wrapper_descriptor)
- `_thread._local.__delattr__` (wrapper_descriptor)
- `_thread._local.__getattribute__` (wrapper_descriptor)
- `_thread._local.__setattr__` (wrapper_descriptor)
- `_tokenize.TokenizerIter.__getattribute__` (wrapper_descriptor)
- `array.array.__getattribute__` (wrapper_descriptor)
- `array.arrayiterator.__getattribute__` (wrapper_descriptor)
- `collections._deque_iterator.__getattribute__` (wrapper_descriptor)
- `collections._deque_reverse_iterator.__getattribute__` (wrapper_descriptor)
- `collections.defaultdict.__getattribute__` (wrapper_descriptor)
- `collections.deque.__getattribute__` (wrapper_descriptor)
- `functools.partial.__vectorcalloffset__` (member_descriptor)
- `itertools._grouper.__getattribute__` (wrapper_descriptor)
- `itertools._tee_dataobject.__getattribute__` (wrapper_descriptor)
- `itertools.accumulate.__getattribute__` (wrapper_descriptor)
- `itertools.batched.__getattribute__` (wrapper_descriptor)
- `itertools.chain.__getattribute__` (wrapper_descriptor)
- `itertools.combinations.__getattribute__` (wrapper_descriptor)
- `itertools.combinations.__sizeof__` (method_descriptor)
- `itertools.combinations_with_replacement.__getattribute__` (wrapper_descriptor)
- `itertools.combinations_with_replacement.__sizeof__` (method_descriptor)
- `itertools.compress.__getattribute__` (wrapper_descriptor)
- `itertools.count.__getattribute__` (wrapper_descriptor)
- `itertools.cycle.__getattribute__` (wrapper_descriptor)
- `itertools.dropwhile.__getattribute__` (wrapper_descriptor)
- `itertools.filterfalse.__getattribute__` (wrapper_descriptor)
- `itertools.groupby.__getattribute__` (wrapper_descriptor)
- `itertools.islice.__getattribute__` (wrapper_descriptor)
- `itertools.pairwise.__getattribute__` (wrapper_descriptor)
- `itertools.permutations.__getattribute__` (wrapper_descriptor)
- `itertools.permutations.__sizeof__` (method_descriptor)
- `itertools.product.__getattribute__` (wrapper_descriptor)
- `itertools.product.__sizeof__` (method_descriptor)
- `itertools.repeat.__getattribute__` (wrapper_descriptor)
- `itertools.starmap.__getattribute__` (wrapper_descriptor)
- `itertools.takewhile.__getattribute__` (wrapper_descriptor)
- `itertools.zip_longest.__getattribute__` (wrapper_descriptor)
- `mmap.mmap.__getattribute__` (wrapper_descriptor)
- `re.Pattern.__ge__` (wrapper_descriptor)
- `re.Pattern.__gt__` (wrapper_descriptor)
- `re.Pattern.__le__` (wrapper_descriptor)
- `re.Pattern.__lt__` (wrapper_descriptor)
- `select.kqueue.__del__` (wrapper_descriptor)
- `unicodedata.UCD.__getattribute__` (wrapper_descriptor)

### Descriptor kind differs (CPython -> x2)

- `_contextvars.ContextVar.name`: member_descriptor -> getset_descriptor
- `_io.BufferedRandom._finalizing`: member_descriptor -> getset_descriptor
- `_io.BufferedRandom.raw`: member_descriptor -> getset_descriptor
- `_io.BufferedReader._finalizing`: member_descriptor -> getset_descriptor
- `_io.BufferedReader.raw`: member_descriptor -> getset_descriptor
- `_io.BufferedWriter._finalizing`: member_descriptor -> getset_descriptor
- `_io.BufferedWriter.raw`: member_descriptor -> getset_descriptor
- `_io.FileIO._finalizing`: member_descriptor -> getset_descriptor
- `_io.TextIOWrapper._finalizing`: member_descriptor -> getset_descriptor
- `_io.TextIOWrapper.encoding`: member_descriptor -> getset_descriptor
- `_io.TextIOWrapper.line_buffering`: member_descriptor -> getset_descriptor
- `_io.TextIOWrapper.write_through`: member_descriptor -> getset_descriptor
- `_multibytecodec.MultibyteStreamReader.stream`: member_descriptor -> getset_descriptor
- `_multibytecodec.MultibyteStreamWriter.stream`: member_descriptor -> getset_descriptor
- `_pickle.Pickler.bin`: member_descriptor -> getset_descriptor
- `_pickle.Pickler.dispatch_table`: member_descriptor -> getset_descriptor
- `_pickle.Pickler.fast`: member_descriptor -> getset_descriptor
- `_pickle.Pickler.persistent_id`: method_descriptor -> getset_descriptor
- `_pickle.Unpickler.persistent_load`: method_descriptor -> getset_descriptor
- `_socket.socket.family`: member_descriptor -> getset_descriptor
- `_socket.socket.proto`: member_descriptor -> getset_descriptor
- `_socket.socket.type`: member_descriptor -> getset_descriptor
- `_sre.SRE_Scanner.pattern`: member_descriptor -> getset_descriptor
- `collections._tuplegetter.__doc__`: member_descriptor -> getset_descriptor
- `collections.defaultdict.default_factory`: member_descriptor -> getset_descriptor
- `posix.DirEntry.name`: member_descriptor -> getset_descriptor
- `posix.DirEntry.path`: member_descriptor -> getset_descriptor
- `pyexpat.xmlparser.intern`: member_descriptor -> getset_descriptor
- `re.Match.endpos`: member_descriptor -> getset_descriptor
- `re.Match.pos`: member_descriptor -> getset_descriptor
- `re.Match.re`: member_descriptor -> getset_descriptor
- `re.Match.string`: member_descriptor -> getset_descriptor
- `re.Pattern.flags`: member_descriptor -> getset_descriptor
- `re.Pattern.groups`: member_descriptor -> getset_descriptor
- `re.Pattern.pattern`: member_descriptor -> getset_descriptor
- `select.kevent.data`: member_descriptor -> getset_descriptor
- `select.kevent.fflags`: member_descriptor -> getset_descriptor
- `select.kevent.filter`: member_descriptor -> getset_descriptor
- `select.kevent.flags`: member_descriptor -> getset_descriptor
- `select.kevent.ident`: member_descriptor -> getset_descriptor
- `select.kevent.udata`: member_descriptor -> getset_descriptor
- `string.templatelib.Interpolation.conversion`: member_descriptor -> getset_descriptor
- `string.templatelib.Interpolation.expression`: member_descriptor -> getset_descriptor
- `string.templatelib.Interpolation.format_spec`: member_descriptor -> getset_descriptor
- `string.templatelib.Interpolation.value`: member_descriptor -> getset_descriptor
- `string.templatelib.Template.interpolations`: member_descriptor -> getset_descriptor
- `string.templatelib.Template.strings`: member_descriptor -> getset_descriptor
- `weakref.ReferenceType.__callback__`: member_descriptor -> getset_descriptor

## Native module functions

The builtin functions of the native modules (`sys.builtin_module_names`) and of their
submodules (`math.integer`, `sys.monitoring`, `sys._jit`), measured with `vars(module)` on both
interpreters. Their docstrings and text signatures come from the same generated table, keyed by
the `__name__` of the module a function is bound to; `sweep_module_functions.py` checks every
function that both define.

- Modules only x2 defines natively: `_jit`, `_x2` (their functions keep their own docstrings)
- Functions only in x2: none
- Functions only in CPython: `faulthandler._fatal_error_c_thread`, `faulthandler._stack_overflow`
  (`sys.remote_exec` exists since ADR 0122)

Recorded deviation: `_io.open` (also `builtins.open`) is bound to the `builtins` module in x2
and to `_io` in CPython, so its `__self__` and `__module__` differ; its docstring and text
signature are CPython's.
