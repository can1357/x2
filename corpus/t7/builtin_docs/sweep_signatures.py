# tier: 7
# features: builtins, introspection, docstrings
# expect: stdout
# __text_signature__ and __doc__ of every attribute that both CPython 3.15.2 and x2 define
# natively on the core types (by tp_name), and of the builtins functions. Not
# code._varname_from_oparg: ADR 0011 makes it a getter that refuses CPython bytecode.
import builtins
import codecs  # noqa: F401 (so the codec types exist)
import collections  # noqa: F401 (so the OrderedDict types exist)

HEAP_TYPE = 1 << 9


def tp_name(cls):
    return cls.__name__ if cls.__module__ == "builtins" else f"{cls.__module__}.{cls.__name__}"


def native_types():
    found = {}
    stack, seen = [object], []
    while stack:
        cls = stack.pop()
        if cls in seen:
            continue
        seen.append(cls)
        try:
            stack.extend(type.__subclasses__(cls))
        except TypeError:
            pass
        name = tp_name(cls)
        if name not in found or not cls.__flags__ & HEAP_TYPE:
            found[name] = cls
    return found


def show(label, value):
    if type(value).__name__ == "staticmethod":
        value = value.__func__
    print(label, repr(getattr(value, "__text_signature__", "-")), repr(value.__doc__))


PAIRS = {
    'ArithmeticError': '__new__',
    'AssertionError': '__new__',
    'AttributeError': '__getstate__ __init__ __reduce__ name obj',
    'BaseException': (
        '__cause__ __context__ __dict__ __init__ __new__ __reduce__ __repr__ __setstate__ '
        '__str__ __suppress_context__ __traceback__ add_note args with_traceback'
    ),
    'BaseExceptionGroup': (
        '__class_getitem__ __init__ __new__ __str__ derive exceptions message split '
        'subgroup'
    ),
    'BufferError': '__new__',
    'BytesWarning': '__new__',
    'DeprecationWarning': '__new__',
    'EOFError': '__new__',
    'EncodingMap': 'size',
    'EncodingWarning': '__new__',
    'Exception': '__new__',
    'FloatingPointError': '__new__',
    'FrameLocalsProxy': (
        '__contains__ __delitem__ __eq__ __ge__ __getitem__ __gt__ __ior__ __iter__ '
        '__le__ __len__ __lt__ __ne__ __new__ __or__ __repr__ __reversed__ __ror__ '
        '__setitem__ copy get items keys pop setdefault update values'
    ),
    'FutureWarning': '__new__',
    'GeneratorExit': '__new__',
    'ImportError': '__init__ __reduce__ __repr__ __str__ msg name name_from path',
    'ImportWarning': '__new__',
    'IndexError': '__new__',
    'KeyError': '__str__',
    'KeyboardInterrupt': '__new__',
    'LookupError': '__new__',
    'MemoryError': '__new__',
    'NameError': '__init__ name',
    'NoneType': '__bool__ __eq__ __ge__ __gt__ __hash__ __le__ __lt__ __ne__ __new__ __repr__',
    'NotImplementedError': '__new__',
    'NotImplementedType': '__bool__ __new__ __reduce__ __repr__',
    'OSError': (
        '__init__ __new__ __reduce__ __str__ characters_written errno filename filename2 '
        'strerror'
    ),
    'OverflowError': '__new__',
    'PendingDeprecationWarning': '__new__',
    'PythonFinalizationError': '__new__',
    'RecursionError': '__new__',
    'ReferenceError': '__new__',
    'ResourceWarning': '__new__',
    'RuntimeError': '__new__',
    'RuntimeWarning': '__new__',
    'StopAsyncIteration': '__new__',
    'StopIteration': '__init__ value',
    'SyntaxError': (
        '__init__ __str__ _metadata end_lineno end_offset filename lineno msg offset '
        'print_file_and_line text'
    ),
    'SyntaxWarning': '__new__',
    'SystemError': '__new__',
    'SystemExit': '__init__ code',
    'TypeError': '__new__',
    'UnicodeDecodeError': '__init__ __new__ __str__ encoding end object reason start',
    'UnicodeEncodeError': '__init__ __new__ __str__ encoding end object reason start',
    'UnicodeError': '__new__',
    'UnicodeTranslateError': '__init__ __new__ __str__ encoding end object reason start',
    'UnicodeWarning': '__new__',
    'UserWarning': '__new__',
    'ValueError': '__new__',
    'Warning': '__new__',
    'ZeroDivisionError': '__new__',
    'anext_awaitable': '__await__ __iter__ __next__ close send throw',
    'async_generator': (
        '__aiter__ __anext__ __class_getitem__ __name__ __qualname__ __repr__ aclose '
        'ag_await ag_code ag_frame ag_running ag_state ag_suspended asend athrow'
    ),
    'async_generator_asend': '__await__ __del__ __iter__ __next__ close send throw',
    'async_generator_athrow': '__await__ __del__ __iter__ __next__ close send throw',
    'asyncgen_hooks': '__new__ __reduce__ __replace__ __repr__ finalizer firstiter',
    'bool': '__and__ __invert__ __new__ __or__ __rand__ __repr__ __ror__ __rxor__ __xor__',
    'builtin_function_or_method': (
        '__call__ __doc__ __eq__ __ge__ __gt__ __hash__ __le__ __lt__ __module__ __name__ '
        '__ne__ __qualname__ __reduce__ __repr__ __self__ __text_signature__'
    ),
    'bytearray': (
        '__add__ __alloc__ __buffer__ __contains__ __delitem__ __eq__ __ge__ __getitem__ '
        '__gt__ __iadd__ __imul__ __init__ __iter__ __le__ __len__ __lt__ __mod__ __mul__ '
        '__ne__ __new__ __reduce__ __reduce_ex__ __release_buffer__ __repr__ __rmod__ '
        '__rmul__ __setitem__ __str__ append capitalize center clear copy count decode '
        'endswith expandtabs extend find fromhex hex index insert isalnum isalpha isascii '
        'isdigit islower isspace istitle isupper join ljust lower lstrip maketrans '
        'partition pop remove removeprefix removesuffix replace resize reverse rfind '
        'rindex rjust rpartition rsplit rstrip split splitlines startswith strip swapcase '
        'take_bytes title translate upper zfill'
    ),
    'bytearray_iterator': '__iter__ __length_hint__ __next__ __reduce__ __setstate__',
    'bytes': (
        '__add__ __buffer__ __bytes__ __contains__ __eq__ __ge__ __getitem__ '
        '__getnewargs__ __gt__ __hash__ __iter__ __le__ __len__ __lt__ __mod__ __mul__ '
        '__ne__ __new__ __repr__ __rmod__ __rmul__ __str__ capitalize center count decode '
        'endswith expandtabs find fromhex hex index isalnum isalpha isascii isdigit '
        'islower isspace istitle isupper join ljust lower lstrip maketrans partition '
        'removeprefix removesuffix replace rfind rindex rjust rpartition rsplit rstrip '
        'split splitlines startswith strip swapcase title translate upper zfill'
    ),
    'bytes_iterator': '__iter__ __length_hint__ __next__ __reduce__ __setstate__',
    'callable_iterator': '__iter__ __next__ __reduce__',
    'cell': '__eq__ __ge__ __gt__ __le__ __lt__ __ne__ __new__ __repr__ cell_contents',
    'classmethod': (
        '__annotate__ __annotations__ __class_getitem__ __dict__ __func__ __get__ '
        '__init__ __isabstractmethod__ __new__ __repr__ __wrapped__'
    ),
    'classmethod_descriptor': (
        '__call__ __doc__ __get__ __name__ __objclass__ __qualname__ __repr__ '
        '__text_signature__'
    ),
    'code': (
        '__new__ __replace__ __repr__ _co_code_adaptive co_argcount '
        'co_cellvars co_code co_consts co_exceptiontable co_filename co_firstlineno '
        'co_flags co_freevars co_kwonlyargcount co_lines co_linetable co_name co_names '
        'co_nlocals co_positions co_posonlyargcount co_qualname co_stacksize co_varnames '
        'replace'
    ),
    'complex': (
        '__abs__ __add__ __bool__ __complex__ __eq__ __format__ __ge__ __getnewargs__ '
        '__gt__ __hash__ __le__ __lt__ __mul__ __ne__ __neg__ __new__ __pos__ __pow__ '
        '__radd__ __repr__ __rmul__ __rpow__ __rsub__ __rtruediv__ __sub__ __truediv__ '
        'conjugate from_number imag real'
    ),
    'coroutine': (
        '__await__ __class_getitem__ __name__ __qualname__ __repr__ close cr_await '
        'cr_code cr_frame cr_origin cr_running cr_state cr_suspended send throw'
    ),
    'coroutine_wrapper': '__iter__ __next__ close send throw',
    'dict': (
        '__class_getitem__ __contains__ __delitem__ __eq__ __ge__ __getitem__ __gt__ '
        '__init__ __ior__ __iter__ __le__ __len__ __lt__ __ne__ __new__ __or__ __repr__ '
        '__reversed__ __ror__ __setitem__ __sizeof__ clear copy fromkeys get items keys '
        'pop popitem setdefault update values'
    ),
    'dict_itemiterator': '__iter__ __length_hint__ __next__ __reduce__',
    'dict_items': (
        '__and__ __contains__ __eq__ __ge__ __gt__ __iter__ __le__ __len__ __lt__ __ne__ '
        '__or__ __rand__ __repr__ __reversed__ __ror__ __rsub__ __rxor__ __sub__ __xor__ '
        'isdisjoint mapping'
    ),
    'dict_keyiterator': '__iter__ __length_hint__ __next__ __reduce__',
    'dict_keys': (
        '__and__ __contains__ __eq__ __ge__ __gt__ __iter__ __le__ __len__ __lt__ __ne__ '
        '__or__ __rand__ __repr__ __reversed__ __ror__ __rsub__ __rxor__ __sub__ __xor__ '
        'isdisjoint mapping'
    ),
    'dict_reverseitemiterator': '__iter__ __length_hint__ __next__ __reduce__',
    'dict_reversekeyiterator': '__iter__ __length_hint__ __next__ __reduce__',
    'dict_reversevalueiterator': '__iter__ __length_hint__ __next__ __reduce__',
    'dict_valueiterator': '__iter__ __length_hint__ __next__ __reduce__',
    'dict_values': '__iter__ __len__ __repr__ __reversed__ mapping',
    'ellipsis': '__new__ __reduce__ __repr__',
    'enumerate': '__class_getitem__ __iter__ __new__ __next__',
    'filter': '__iter__ __new__ __next__',
    'float': (
        '__abs__ __add__ __bool__ __ceil__ __divmod__ __eq__ __float__ __floor__ '
        '__floordiv__ __format__ __ge__ __getformat__ __getnewargs__ __gt__ __hash__ '
        '__int__ __le__ __lt__ __mod__ __mul__ __ne__ __neg__ __new__ __pos__ __pow__ '
        '__radd__ __rdivmod__ __repr__ __rfloordiv__ __rmod__ __rmul__ __round__ __rpow__ '
        '__rsub__ __rtruediv__ __sub__ __truediv__ __trunc__ as_integer_ratio conjugate '
        'from_number fromhex hex imag is_integer real'
    ),
    'frame': (
        '__repr__ clear f_back f_builtins f_code f_globals f_lasti f_lineno f_locals '
        'f_trace f_trace_lines f_trace_opcodes'
    ),
    'frozendict': (
        '__class_getitem__ __contains__ __eq__ __ge__ __getitem__ __getnewargs__ __gt__ '
        '__hash__ __iter__ __le__ __len__ __lt__ __ne__ __new__ __or__ __repr__ '
        '__reversed__ __ror__ __sizeof__ copy fromkeys get items keys values'
    ),
    'frozenset': (
        '__and__ __class_getitem__ __contains__ __eq__ __ge__ __gt__ __hash__ __iter__ '
        '__le__ __len__ __lt__ __ne__ __new__ __or__ __rand__ __reduce__ __repr__ __ror__ '
        '__rsub__ __rxor__ __sizeof__ __sub__ __xor__ copy difference intersection '
        'isdisjoint issubset issuperset symmetric_difference union'
    ),
    'function': (
        '__annotate__ __annotations__ __builtins__ __call__ __closure__ __code__ '
        '__defaults__ __dict__ __doc__ __get__ __globals__ __kwdefaults__ __module__ '
        '__name__ __new__ __qualname__ __repr__ __type_params__'
    ),
    'generator': (
        '__class_getitem__ __iter__ __name__ __next__ __qualname__ __repr__ close gi_code '
        'gi_frame gi_running gi_state gi_suspended gi_yieldfrom send throw'
    ),
    'getset_descriptor': '__delete__ __doc__ __get__ __name__ __objclass__ __qualname__ __repr__ __set__',
    'int': (
        '__abs__ __add__ __and__ __bool__ __ceil__ __divmod__ __eq__ __float__ __floor__ '
        '__floordiv__ __format__ __ge__ __getnewargs__ __gt__ __hash__ __index__ __int__ '
        '__invert__ __le__ __lshift__ __lt__ __mod__ __mul__ __ne__ __neg__ __new__ '
        '__or__ __pos__ __pow__ __radd__ __rand__ __rdivmod__ __repr__ __rfloordiv__ '
        '__rlshift__ __rmod__ __rmul__ __ror__ __round__ __rpow__ __rrshift__ __rshift__ '
        '__rsub__ __rtruediv__ __rxor__ __sizeof__ __sub__ __truediv__ __trunc__ __xor__ '
        'as_integer_ratio bit_count bit_length conjugate denominator from_bytes imag '
        'is_integer numerator real to_bytes'
    ),
    'iterator': '__iter__ __length_hint__ __next__ __reduce__ __setstate__',
    'lazy_import': '__getattribute__ __repr__ resolve',
    'list': (
        '__add__ __class_getitem__ __contains__ __delitem__ __eq__ __ge__ __getitem__ '
        '__gt__ __iadd__ __imul__ __init__ __iter__ __le__ __len__ __lt__ __mul__ __ne__ '
        '__new__ __repr__ __reversed__ __rmul__ __setitem__ __sizeof__ append clear copy '
        'count extend index insert pop remove reverse sort'
    ),
    'list_iterator': '__iter__ __length_hint__ __next__ __reduce__ __setstate__',
    'list_reverseiterator': '__iter__ __length_hint__ __next__ __reduce__ __setstate__',
    'longrange_iterator': '__iter__ __length_hint__ __next__ __reduce__ __setstate__',
    'map': '__iter__ __new__ __next__',
    'mappingproxy': (
        '__class_getitem__ __contains__ __eq__ __ge__ __getitem__ __gt__ __hash__ __ior__ '
        '__iter__ __le__ __len__ __lt__ __ne__ __new__ __or__ __repr__ __reversed__ '
        '__ror__ __str__ copy get items keys values'
    ),
    'member_descriptor': (
        '__delete__ __doc__ __get__ __name__ __objclass__ __qualname__ __reduce__ '
        '__repr__ __set__'
    ),
    'memoryview': (
        '__buffer__ __class_getitem__ __delitem__ __enter__ __eq__ __exit__ __ge__ '
        '__getitem__ __gt__ __hash__ __iter__ __le__ __len__ __lt__ __ne__ __new__ '
        '__release_buffer__ __repr__ __setitem__ c_contiguous cast contiguous count '
        'f_contiguous format hex index itemsize nbytes ndim obj readonly release shape '
        'strides suboffsets tobytes tolist toreadonly'
    ),
    'method': (
        '__call__ __doc__ __eq__ __func__ __ge__ __get__ __getattribute__ __gt__ __hash__ '
        '__le__ __lt__ __ne__ __new__ __reduce__ __repr__ __self__'
    ),
    'method-wrapper': (
        '__call__ __doc__ __eq__ __ge__ __gt__ __hash__ __le__ __lt__ __name__ __ne__ '
        '__objclass__ __qualname__ __reduce__ __repr__ __self__ __text_signature__'
    ),
    'method_descriptor': (
        '__call__ __doc__ __get__ __name__ __objclass__ __qualname__ __reduce__ __repr__ '
        '__text_signature__'
    ),
    'module': (
        '__annotate__ __annotations__ __dict__ __dir__ __getattribute__ __init__ __new__ '
        '__repr__'
    ),
    'object': (
        '__class__ __delattr__ __dir__ __eq__ __format__ __ge__ __getattribute__ '
        '__getstate__ __gt__ __hash__ __init__ __init_subclass__ __le__ __lt__ __ne__ '
        '__new__ __reduce__ __reduce_ex__ __repr__ __setattr__ __sizeof__ __str__ '
        '__subclasshook__'
    ),
    'odict_items': '__iter__ __reversed__',
    'odict_iterator': '__iter__ __next__ __reduce__',
    'odict_keys': '__iter__ __reversed__',
    'odict_values': '__iter__ __reversed__',
    'property': (
        '__delete__ __doc__ __get__ __init__ __isabstractmethod__ __name__ __new__ '
        '__set__ __set_name__ deleter fdel fget fset getter setter'
    ),
    'range': (
        '__bool__ __contains__ __eq__ __ge__ __getitem__ __gt__ __hash__ __iter__ __le__ '
        '__len__ __lt__ __ne__ __new__ __reduce__ __repr__ __reversed__ count index start '
        'step stop'
    ),
    'range_iterator': '__iter__ __length_hint__ __next__ __reduce__ __setstate__',
    'reversed': '__iter__ __length_hint__ __new__ __next__',
    'sentinel': (
        '__copy__ __deepcopy__ __eq__ __ge__ __gt__ __hash__ __le__ __lt__ __module__ '
        '__name__ __ne__ __new__ __or__ __reduce__ __repr__ __ror__'
    ),
    'set': (
        '__and__ __class_getitem__ __contains__ __eq__ __ge__ __gt__ __iand__ __init__ '
        '__ior__ __isub__ __iter__ __ixor__ __le__ __len__ __lt__ __ne__ __new__ __or__ '
        '__rand__ __reduce__ __repr__ __ror__ __rsub__ __rxor__ __sizeof__ __sub__ '
        '__xor__ add clear copy difference difference_update discard intersection '
        'intersection_update isdisjoint issubset issuperset pop remove '
        'symmetric_difference symmetric_difference_update union update'
    ),
    'set_iterator': '__iter__ __length_hint__ __next__ __reduce__',
    'slice': (
        '__class_getitem__ __eq__ __ge__ __gt__ __hash__ __le__ __lt__ __ne__ __new__ '
        '__reduce__ __repr__ indices start step stop'
    ),
    'staticmethod': (
        '__annotate__ __annotations__ __call__ __class_getitem__ __dict__ __func__ '
        '__get__ __init__ __isabstractmethod__ __new__ __repr__ __wrapped__'
    ),
    'str': (
        '__add__ __contains__ __eq__ __format__ __ge__ __getitem__ __getnewargs__ __gt__ '
        '__hash__ __iter__ __le__ __len__ __lt__ __mod__ __mul__ __ne__ __new__ __repr__ '
        '__rmod__ __rmul__ __sizeof__ __str__ capitalize casefold center count encode '
        'endswith expandtabs find format format_map index isalnum isalpha isascii '
        'isdecimal isdigit isidentifier islower isnumeric isprintable isspace istitle '
        'isupper join ljust lower lstrip maketrans partition removeprefix removesuffix '
        'replace rfind rindex rjust rpartition rsplit rstrip split splitlines startswith '
        'strip swapcase title translate upper zfill'
    ),
    'str_ascii_iterator': '__iter__ __length_hint__ __next__ __reduce__ __setstate__',
    'str_iterator': '__iter__ __length_hint__ __next__ __reduce__ __setstate__',
    'super': (
        '__get__ __getattribute__ __init__ __new__ __repr__ __self__ __self_class__ '
        '__thisclass__'
    ),
    'traceback': '__new__ tb_frame tb_lasti tb_lineno tb_next',
    'tuple': (
        '__add__ __class_getitem__ __contains__ __eq__ __ge__ __getitem__ __getnewargs__ '
        '__gt__ __hash__ __iter__ __le__ __len__ __lt__ __mul__ __ne__ __new__ __repr__ '
        '__rmul__ count index'
    ),
    'tuple_iterator': '__iter__ __length_hint__ __next__ __reduce__ __setstate__',
    'type': (
        '__abstractmethods__ __annotate__ __annotations__ __base__ __bases__ '
        '__basicsize__ __call__ __delattr__ __dict__ __dictoffset__ __dir__ __doc__ '
        '__flags__ __getattribute__ __init__ __instancecheck__ __itemsize__ __module__ '
        '__mro__ __name__ __new__ __or__ __prepare__ __qualname__ __repr__ __ror__ '
        '__setattr__ __subclasscheck__ __subclasses__ __text_signature__ __type_params__ '
        '__weakrefoffset__ mro'
    ),
    'types.GenericAlias': (
        '__args__ __call__ __dir__ __eq__ __getattribute__ __getitem__ __hash__ '
        '__instancecheck__ __iter__ __mro_entries__ __ne__ __new__ __or__ __origin__ '
        '__parameters__ __repr__ __ror__ __subclasscheck__ __typing_unpacked_tuple_args__ '
        '__unpacked__'
    ),
    'types.SimpleNamespace': (
        '__dict__ __eq__ __ge__ __gt__ __init__ __le__ __lt__ __ne__ __new__ __reduce__ '
        '__replace__ __repr__'
    ),
    'typing.ParamSpec': (
        '__bound__ __contravariant__ __covariant__ __default__ __infer_variance__ '
        '__name__ __new__ __or__ __repr__ __ror__ __typing_prepare_subst__ '
        '__typing_subst__ args evaluate_default has_default kwargs'
    ),
    'typing.ParamSpecArgs': '__eq__ __new__ __origin__ __repr__',
    'typing.ParamSpecKwargs': '__eq__ __new__ __origin__ __repr__',
    'typing.TypeAliasType': (
        '__getitem__ __module__ __name__ __new__ __or__ __parameters__ __qualname__ '
        '__repr__ __ror__ __type_params__ __value__ evaluate_value'
    ),
    'typing.TypeVar': (
        '__bound__ __constraints__ __contravariant__ __covariant__ __default__ '
        '__infer_variance__ __name__ __new__ __or__ __repr__ __ror__ '
        '__typing_prepare_subst__ __typing_subst__ evaluate_bound evaluate_constraints '
        'evaluate_default has_default'
    ),
    'typing.TypeVarTuple': (
        '__bound__ __contravariant__ __covariant__ __default__ __infer_variance__ '
        '__iter__ __name__ __new__ __repr__ __typing_prepare_subst__ __typing_subst__ '
        'evaluate_default has_default'
    ),
    'typing.Union': (
        '__args__ __class_getitem__ __eq__ __getitem__ __hash__ __mro_entries__ __name__ '
        '__ne__ __or__ __origin__ __parameters__ __qualname__ __repr__ __ror__'
    ),
    'wrapper_descriptor': (
        '__call__ __doc__ __get__ __name__ __objclass__ __qualname__ __reduce__ __repr__ '
        '__text_signature__'
    ),
    'zip': '__iter__ __new__ __next__',
}
FUNCTIONS = (
    '__build_class__ __import__ __lazy_import__ abs aiter all anext any ascii bin '
    'breakpoint callable chr compile delattr dir divmod eval exec format getattr '
    'globals hasattr hash hex id input isinstance issubclass iter len locals max min '
    'next oct open ord pow print repr round setattr sorted sum vars'
)

types = native_types()
for name, attributes in PAIRS.items():
    namespace = vars(types[name])
    for attribute in attributes.split():
        show(f"{name}.{attribute}", namespace[attribute])
for name in FUNCTIONS.split():
    show(name, vars(builtins)[name])
