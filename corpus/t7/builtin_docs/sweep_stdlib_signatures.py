# tier: 7
# features: stdlib, introspection, docstrings
# expect: stdout
# __text_signature__ and __doc__ of every attribute that both CPython 3.15.2 and x2 define
# natively on the native types of the stdlib modules (by tp_name). Not Pickler.persistent_id
# and Unpickler.persistent_load: getsets in x2, methods in CPython (docs/builtin-attribute-gaps.md).
import importlib

HEAP_TYPE = 1 << 9
MODULES = (
    '_abc _blake2 _contextvars _csv _hashlib _io _json _md5 _multibytecodec '
    '_pickle _queue _sha1 _sha2 _sha3 _socket _sre _struct _thread _tokenize array '
    'collections functools grp itertools mmap operator os pickle posix pwd pyexpat re '
    'resource select string.templatelib sys time unicodedata weakref zlib'
)
for module in MODULES.split():
    importlib.import_module(module)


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
    'Token.MISSING': '__repr__',
    '_abc._abc_data': '__new__',
    '_blake2.blake2b': '__new__ block_size copy digest digest_size hexdigest name update',
    '_blake2.blake2s': '__new__ block_size copy digest digest_size hexdigest name update',
    '_contextvars.Context': (
        '__contains__ __eq__ __ge__ __getitem__ __gt__ __iter__ __le__ __len__ __lt__ '
        '__ne__ __new__ copy get items keys run values'
    ),
    '_contextvars.ContextVar': '__class_getitem__ __hash__ __new__ __repr__ get name reset set',
    '_contextvars.Token': '__class_getitem__ __enter__ __exit__ __new__ __repr__ old_value var',
    '_csv.Dialect': (
        '__new__ __reduce__ __reduce_ex__ delimiter doublequote escapechar lineterminator '
        'quotechar quoting skipinitialspace strict'
    ),
    '_csv.reader': '__iter__ __next__ dialect line_num',
    '_csv.writer': 'dialect writerow writerows',
    '_hashlib.HASH': '__repr__ block_size copy digest digest_size hexdigest name update',
    '_hashlib.HASHXOF': 'digest hexdigest',
    '_hashlib.HMAC': '__repr__ block_size copy digest digest_size hexdigest name update',
    '_io.BufferedRWPair': (
        '__init__ close closed flush isatty peek read read1 readable readinto readinto1 '
        'writable write'
    ),
    '_io.BufferedRandom': (
        '__init__ __repr__ __sizeof__ _dealloc_warn _finalizing close closed detach '
        'fileno flush isatty mode name peek raw read read1 readable readinto readinto1 '
        'seek seekable tell truncate writable write'
    ),
    '_io.BufferedReader': (
        '__init__ __repr__ __sizeof__ _dealloc_warn _finalizing close closed detach '
        'fileno flush isatty mode name peek raw read read1 readable readinto readinto1 '
        'seek seekable tell truncate'
    ),
    '_io.BufferedWriter': (
        '__init__ __repr__ __sizeof__ _dealloc_warn _finalizing close closed detach '
        'fileno flush isatty mode name raw seek seekable tell truncate writable write'
    ),
    '_io.BytesIO': (
        '__getstate__ __init__ __new__ __setstate__ __sizeof__ close closed flush '
        'getbuffer getvalue isatty read read1 readable readinto readline seek seekable '
        'tell truncate writable write'
    ),
    '_io.FileIO': (
        '__getstate__ __init__ __new__ __repr__ _blksize _dealloc_warn _finalizing '
        '_isatty_open_only close closed closefd fileno isatty mode read readable readall '
        'readinto seek seekable tell truncate writable write'
    ),
    '_io.IncrementalNewlineDecoder': '__init__ decode getstate newlines reset setstate',
    '_io.StringIO': (
        '__getstate__ __init__ __new__ __setstate__ close closed getvalue line_buffering '
        'newlines read readable readline seek seekable tell truncate writable write'
    ),
    '_io.TextIOWrapper': (
        '_CHUNK_SIZE __getstate__ __init__ __next__ __repr__ _finalizing buffer close '
        'closed detach encoding errors fileno flush isatty line_buffering name newlines '
        'read readable readline reconfigure seek seekable tell truncate writable write '
        'write_through'
    ),
    '_io._BufferedIOBase': 'detach read read1 readinto readinto1 write',
    '_io._BytesIOBuffer': '__buffer__ __release_buffer__',
    '_io._IOBase': (
        '__del__ __dict__ __enter__ __exit__ __iter__ __next__ _checkClosed '
        '_checkReadable _checkSeekable _checkWritable close closed fileno flush isatty '
        'readable readline readlines seek seekable tell truncate writable writelines'
    ),
    '_io._RawIOBase': 'read readall readinto write',
    '_io._TextIOBase': 'detach encoding errors newlines read readline write',
    '_json.Encoder': (
        '__call__ __new__ default encoder indent item_separator key_separator markers '
        'skipkeys sort_keys'
    ),
    '_json.Scanner': (
        '__call__ __new__ array_hook object_hook object_pairs_hook parse_constant '
        'parse_float parse_int strict'
    ),
    '_md5.md5': 'block_size copy digest digest_size hexdigest name update',
    '_multibytecodec.MultibyteCodec': 'decode encode',
    '_multibytecodec.MultibyteIncrementalDecoder': '__init__ __new__ decode errors getstate reset setstate',
    '_multibytecodec.MultibyteIncrementalEncoder': '__init__ __new__ encode errors getstate reset setstate',
    '_multibytecodec.MultibyteStreamReader': '__init__ __new__ errors read readline readlines reset stream',
    '_multibytecodec.MultibyteStreamWriter': '__init__ __new__ errors reset stream write writelines',
    '_pickle.Pickler': '__init__ __new__ __sizeof__ bin clear_memo dispatch_table dump fast memo',
    '_pickle.PicklerMemoProxy': '__reduce__ clear copy',
    '_pickle.Unpickler': '__init__ __new__ __sizeof__ find_class load memo',
    '_pickle.UnpicklerMemoProxy': '__reduce__ clear copy',
    '_queue.SimpleQueue': '__class_getitem__ __new__ __sizeof__ empty get get_nowait put put_nowait qsize',
    '_sha1.sha1': 'block_size copy digest digest_size hexdigest name update',
    '_sha2.SHA224Type': 'block_size copy digest digest_size hexdigest name update',
    '_sha2.SHA256Type': 'block_size copy digest digest_size hexdigest name update',
    '_sha2.SHA384Type': 'block_size copy digest digest_size hexdigest name update',
    '_sha2.SHA512Type': 'block_size copy digest digest_size hexdigest name update',
    '_sha3.sha3_224': (
        '__new__ _capacity_bits _rate_bits _suffix block_size copy digest digest_size '
        'hexdigest name update'
    ),
    '_sha3.sha3_256': (
        '__new__ _capacity_bits _rate_bits _suffix block_size copy digest digest_size '
        'hexdigest name update'
    ),
    '_sha3.sha3_384': (
        '__new__ _capacity_bits _rate_bits _suffix block_size copy digest digest_size '
        'hexdigest name update'
    ),
    '_sha3.sha3_512': (
        '__new__ _capacity_bits _rate_bits _suffix block_size copy digest digest_size '
        'hexdigest name update'
    ),
    '_sha3.shake_128': (
        '__new__ _capacity_bits _rate_bits _suffix block_size copy digest digest_size '
        'hexdigest name update'
    ),
    '_sha3.shake_256': (
        '__new__ _capacity_bits _rate_bits _suffix block_size copy digest digest_size '
        'hexdigest name update'
    ),
    '_socket.socket': (
        '__del__ __init__ __new__ __repr__ _accept bind close connect connect_ex detach '
        'family fileno getblocking getpeername getsockname getsockopt gettimeout listen '
        'proto recv recv_into recvfrom recvfrom_into recvmsg recvmsg_into send sendall '
        'sendmsg sendto setblocking setsockopt settimeout shutdown timeout type'
    ),
    '_sre.SRE_Scanner': 'match pattern prefixmatch search',
    '_struct.Struct': (
        '__init__ __new__ __repr__ __sizeof__ format iter_unpack pack pack_into size '
        'unpack unpack_from'
    ),
    '_struct.unpack_iterator': '__iter__ __length_hint__ __next__',
    '_thread.RLock': (
        '__enter__ __exit__ __new__ __repr__ _acquire_restore _at_fork_reinit _is_owned '
        '_recursion_count _release_save acquire locked release'
    ),
    '_thread._ExceptHookArgs': '__new__ __reduce__ __replace__ __repr__ exc_traceback exc_type exc_value thread',
    '_thread._ThreadHandle': '__new__ __repr__ _set_done ident is_done join',
    '_thread._local': '__new__',
    '_thread.lock': (
        '__enter__ __exit__ __new__ __repr__ _at_fork_reinit acquire acquire_lock locked '
        'locked_lock release release_lock'
    ),
    '_tokenize.TokenizerIter': '__iter__ __new__ __next__',
    'array.array': (
        '__add__ __class_getitem__ __contains__ __copy__ __deepcopy__ __delitem__ __eq__ '
        '__ge__ __getitem__ __gt__ __iadd__ __imul__ __iter__ __le__ __len__ __lt__ '
        '__mul__ __ne__ __new__ __reduce_ex__ __repr__ __rmul__ __setitem__ __sizeof__ '
        'append buffer_info byteswap clear count extend frombytes fromfile fromlist '
        'fromunicode index insert itemsize pop remove reverse tobytes tofile tolist '
        'tounicode typecode'
    ),
    'array.arrayiterator': '__iter__ __next__ __reduce__ __setstate__',
    'collections.OrderedDict': (
        '__delitem__ __dict__ __eq__ __ge__ __gt__ __init__ __ior__ __iter__ __le__ '
        '__lt__ __ne__ __or__ __reduce__ __repr__ __reversed__ __ror__ __setitem__ '
        '__sizeof__ clear copy fromkeys items keys move_to_end pop popitem setdefault '
        'update values'
    ),
    'collections._deque_iterator': '__iter__ __length_hint__ __new__ __next__ __reduce__',
    'collections._deque_reverse_iterator': '__iter__ __length_hint__ __new__ __next__ __reduce__',
    'collections._tuplegetter': '__delete__ __doc__ __get__ __new__ __reduce__ __repr__ __set__',
    'collections.defaultdict': (
        '__class_getitem__ __copy__ __init__ __missing__ __or__ __reduce__ __repr__ '
        '__ror__ copy default_factory'
    ),
    'collections.deque': (
        '__add__ __class_getitem__ __contains__ __copy__ __delitem__ __eq__ __ge__ '
        '__getitem__ __gt__ __iadd__ __imul__ __init__ __iter__ __le__ __len__ __lt__ '
        '__mul__ __ne__ __new__ __reduce__ __repr__ __reversed__ __rmul__ __setitem__ '
        '__sizeof__ append appendleft clear copy count extend extendleft index insert '
        'maxlen pop popleft remove reverse rotate'
    ),
    'functools.KeyWrapper': (
        '__call__ __eq__ __ge__ __getattribute__ __gt__ __le__ __lt__ __ne__ '
        '__text_signature__ obj'
    ),
    'functools._PlaceholderType': '__new__ __reduce__ __repr__',
    'functools._lru_cache_wrapper': (
        '__call__ __copy__ __deepcopy__ __dict__ __get__ __new__ __reduce__ cache_clear '
        'cache_info'
    ),
    'functools.partial': (
        '__call__ __class_getitem__ __delattr__ __dict__ __get__ __getattribute__ __new__ '
        '__reduce__ __repr__ __setattr__ __setstate__ args func keywords'
    ),
    'grp.struct_group': '__new__ __reduce__ __replace__ __repr__ gr_gid gr_mem gr_name gr_passwd',
    'itertools._grouper': '__iter__ __new__ __next__',
    'itertools._tee': '__copy__ __iter__ __new__ __next__',
    'itertools._tee_dataobject': '__new__',
    'itertools.accumulate': '__iter__ __new__ __next__',
    'itertools.batched': '__iter__ __new__ __next__',
    'itertools.chain': '__class_getitem__ __iter__ __new__ __next__ from_iterable',
    'itertools.combinations': '__iter__ __new__ __next__',
    'itertools.combinations_with_replacement': '__iter__ __new__ __next__',
    'itertools.compress': '__iter__ __new__ __next__',
    'itertools.count': '__iter__ __new__ __next__ __repr__',
    'itertools.cycle': '__iter__ __new__ __next__',
    'itertools.dropwhile': '__iter__ __new__ __next__',
    'itertools.filterfalse': '__iter__ __new__ __next__',
    'itertools.groupby': '__iter__ __new__ __next__',
    'itertools.islice': '__iter__ __new__ __next__',
    'itertools.pairwise': '__iter__ __new__ __next__',
    'itertools.permutations': '__iter__ __new__ __next__',
    'itertools.product': '__iter__ __new__ __next__',
    'itertools.repeat': '__iter__ __length_hint__ __new__ __next__ __repr__',
    'itertools.starmap': '__iter__ __new__ __next__',
    'itertools.takewhile': '__iter__ __new__ __next__',
    'itertools.zip_longest': '__iter__ __new__ __next__',
    'mmap.mmap': (
        '__buffer__ __delitem__ __enter__ __exit__ __getitem__ __len__ __new__ '
        '__release_buffer__ __repr__ __setitem__ close closed find flush madvise move '
        'read read_byte readline rfind seek seekable set_name size tell write write_byte'
    ),
    'operator.attrgetter': (
        '__call__ __getattribute__ __new__ __reduce__ __repr__ __text_signature__ '
        '__vectorcalloffset__'
    ),
    'operator.itemgetter': (
        '__call__ __getattribute__ __new__ __reduce__ __repr__ __text_signature__ '
        '__vectorcalloffset__'
    ),
    'operator.methodcaller': (
        '__call__ __getattribute__ __new__ __reduce__ __repr__ __text_signature__ '
        '__vectorcalloffset__'
    ),
    'os.stat_result': (
        '__new__ __reduce__ __replace__ __repr__ st_atime st_atime_ns st_birthtime '
        'st_blksize st_blocks st_ctime st_ctime_ns st_dev st_flags st_gen st_gid st_ino '
        'st_mode st_mtime st_mtime_ns st_nlink st_rdev st_size st_uid'
    ),
    'os.statvfs_result': (
        '__new__ __reduce__ __replace__ __repr__ f_bavail f_bfree f_blocks f_bsize '
        'f_favail f_ffree f_files f_flag f_frsize f_fsid f_namemax'
    ),
    'os.terminal_size': '__new__ __reduce__ __replace__ __repr__ columns lines',
    'pickle.PickleBuffer': '__buffer__ __new__ __release_buffer__ raw release',
    'posix.DirEntry': (
        '__class_getitem__ __fspath__ __repr__ inode is_dir is_file is_junction '
        'is_symlink name path stat'
    ),
    'posix.ScandirIterator': '__del__ __enter__ __exit__ __iter__ __next__ close',
    'posix.times_result': (
        '__new__ __reduce__ __replace__ __repr__ children_system children_user elapsed '
        'system user'
    ),
    'posix.uname_result': '__new__ __reduce__ __replace__ __repr__ machine nodename release sysname version',
    'posix.waitid_result': '__new__ __reduce__ __replace__ __repr__ si_code si_pid si_signo si_status si_uid',
    'pwd.struct_passwd': (
        '__new__ __reduce__ __replace__ __repr__ pw_dir pw_gecos pw_gid pw_name pw_passwd '
        'pw_shell pw_uid'
    ),
    'pyexpat.xmlparser': (
        'AttlistDeclHandler CharacterDataHandler CommentHandler CurrentByteIndex '
        'CurrentColumnNumber CurrentLineNumber DefaultHandler DefaultHandlerExpand '
        'ElementDeclHandler EndCdataSectionHandler EndDoctypeDeclHandler '
        'EndElementHandler EndNamespaceDeclHandler EntityDeclHandler ErrorByteIndex '
        'ErrorCode ErrorColumnNumber ErrorLineNumber ExternalEntityParserCreate '
        'ExternalEntityRefHandler GetBase GetInputContext GetReparseDeferralEnabled '
        'NotStandaloneHandler NotationDeclHandler Parse ParseFile '
        'ProcessingInstructionHandler SetAllocTrackerActivationThreshold '
        'SetAllocTrackerMaximumAmplification SetBase '
        'SetBillionLaughsAttackProtectionActivationThreshold '
        'SetBillionLaughsAttackProtectionMaximumAmplification SetParamEntityParsing '
        'SetReparseDeferralEnabled SkippedEntityHandler StartCdataSectionHandler '
        'StartDoctypeDeclHandler StartElementHandler StartNamespaceDeclHandler '
        'UnparsedEntityDeclHandler UseForeignDTD XmlDeclHandler buffer_size buffer_text '
        'buffer_used intern namespace_prefixes ordered_attributes specified_attributes'
    ),
    're.Match': (
        '__class_getitem__ __copy__ __deepcopy__ __getitem__ __repr__ end endpos expand '
        'group groupdict groups lastgroup lastindex pos re regs span start string'
    ),
    're.Pattern': (
        '__class_getitem__ __copy__ __deepcopy__ __eq__ __hash__ __ne__ __repr__ findall '
        'finditer flags fullmatch groupindex groups match pattern prefixmatch scanner '
        'search split sub subn'
    ),
    'resource.struct_rusage': (
        '__new__ __reduce__ __replace__ __repr__ ru_idrss ru_inblock ru_isrss ru_ixrss '
        'ru_majflt ru_maxrss ru_minflt ru_msgrcv ru_msgsnd ru_nivcsw ru_nsignals ru_nswap '
        'ru_nvcsw ru_oublock ru_stime ru_utime'
    ),
    'select.kevent': (
        '__eq__ __ge__ __gt__ __init__ __le__ __lt__ __ne__ __new__ __repr__ data fflags '
        'filter flags ident udata'
    ),
    'select.kqueue': '__new__ close closed control fileno fromfd',
    'select.poll': 'modify poll register unregister',
    'string.templatelib.Interpolation': '__class_getitem__ __new__ __repr__ conversion expression format_spec value',
    'string.templatelib.Template': (
        '__add__ __class_getitem__ __iter__ __new__ __repr__ interpolations strings '
        'values'
    ),
    'string.templatelib.TemplateIter': '__iter__ __next__',
    'sys.flags': (
        '__reduce__ __replace__ __repr__ bytes_warning context_aware_warnings debug '
        'dev_mode dont_write_bytecode gil hash_randomization ignore_environment inspect '
        'int_max_str_digits interactive isolated lazy_imports no_site no_user_site '
        'optimize quiet safe_path thread_inherit_context utf8_mode verbose '
        'warn_default_encoding'
    ),
    'sys.float_info': (
        '__new__ __reduce__ __replace__ __repr__ dig epsilon mant_dig max max_10_exp '
        'max_exp min min_10_exp min_exp radix rounds'
    ),
    'sys.hash_info': (
        '__new__ __reduce__ __replace__ __repr__ algorithm cutoff hash_bits imag inf '
        'modulus nan seed_bits width'
    ),
    'sys.int_info': (
        '__new__ __reduce__ __replace__ __repr__ bits_per_digit default_max_str_digits '
        'sizeof_digit str_digits_check_threshold'
    ),
    'sys.thread_info': '__new__ __reduce__ __replace__ __repr__ lock name version',
    'sys.version_info': '__reduce__ __replace__ __repr__ major micro minor releaselevel serial',
    'time.struct_time': (
        '__new__ __reduce__ __replace__ __repr__ tm_gmtoff tm_hour tm_isdst tm_mday '
        'tm_min tm_mon tm_sec tm_wday tm_yday tm_year tm_zone'
    ),
    'unicodedata.GraphemeBreakIterator': '__iter__ __next__',
    'unicodedata.Segment': '__repr__ __str__ end start',
    'unicodedata.UCD': (
        'bidirectional category combining decimal decomposition digit east_asian_width '
        'is_normalized lookup mirrored name normalize numeric unidata_version'
    ),
    'weakref.CallableProxyType': (
        '__abs__ __add__ __and__ __bool__ __call__ __contains__ __delattr__ __delitem__ '
        '__divmod__ __eq__ __float__ __floordiv__ __ge__ __getattribute__ __getitem__ '
        '__gt__ __iadd__ __iand__ __ifloordiv__ __ilshift__ __imatmul__ __imod__ __imul__ '
        '__index__ __int__ __invert__ __ior__ __ipow__ __irshift__ __isub__ __iter__ '
        '__itruediv__ __ixor__ __le__ __len__ __lshift__ __lt__ __matmul__ __mod__ '
        '__mul__ __ne__ __neg__ __next__ __or__ __pos__ __pow__ __radd__ __rand__ '
        '__rdivmod__ __repr__ __rfloordiv__ __rlshift__ __rmatmul__ __rmod__ __rmul__ '
        '__ror__ __rpow__ __rrshift__ __rshift__ __rsub__ __rtruediv__ __rxor__ '
        '__setattr__ __setitem__ __str__ __sub__ __truediv__ __xor__'
    ),
    'weakref.ProxyType': (
        '__abs__ __add__ __and__ __bool__ __bytes__ __contains__ __delattr__ __delitem__ '
        '__divmod__ __eq__ __float__ __floordiv__ __ge__ __getattribute__ __getitem__ '
        '__gt__ __iadd__ __iand__ __ifloordiv__ __ilshift__ __imatmul__ __imod__ __imul__ '
        '__index__ __int__ __invert__ __ior__ __ipow__ __irshift__ __isub__ __iter__ '
        '__itruediv__ __ixor__ __le__ __len__ __lshift__ __lt__ __matmul__ __mod__ '
        '__mul__ __ne__ __neg__ __next__ __or__ __pos__ __pow__ __radd__ __rand__ '
        '__rdivmod__ __repr__ __reversed__ __rfloordiv__ __rlshift__ __rmatmul__ __rmod__ '
        '__rmul__ __ror__ __rpow__ __rrshift__ __rshift__ __rsub__ __rtruediv__ __rxor__ '
        '__setattr__ __setitem__ __str__ __sub__ __truediv__ __xor__'
    ),
    'weakref.ReferenceType': (
        '__call__ __callback__ __class_getitem__ __eq__ __ge__ __gt__ __hash__ __init__ '
        '__le__ __lt__ __ne__ __new__ __repr__'
    ),
    'zlib.Compress': '__copy__ __deepcopy__ compress copy flush',
    'zlib.Decompress': '__copy__ __deepcopy__ copy decompress eof flush unconsumed_tail unused_data',
    'zlib._ZlibDecompressor': '__new__ decompress eof needs_input unused_data',
}

types = native_types()
for name, attributes in PAIRS.items():
    # A type or member missing here is macOS-only (select.kqueue, os.stat_result.st_birthtime).
    namespace = vars(types[name]) if name in types else {}
    for attribute in attributes.split():
        if attribute in namespace:
            show(f"{name}.{attribute}", namespace[attribute])
