# tier: 7
# features: stdlib, introspection, docstrings, module_docstrings
# expect: stdout
# __text_signature__ and __doc__ of every builtin function that both CPython 3.15.2 and x2
# define in a native module (and its submodules: math.integer, sys.monitoring, sys._jit); the
# builtins module's functions are in sweep_signatures.py. CPython functions x2 lacks are in
# docs/builtin-attribute-gaps.md. Then the views IPython's `?` and help() build from them.
import importlib
import inspect
import math
import os
import sys

MODULE_FUNCTIONS = {
    '_abc': (
        '_abc_init _abc_instancecheck _abc_register _abc_subclasscheck _get_dump _reset_caches '
        '_reset_registry get_cache_token'
    ),
    '_ast': '_is_abstract',
    '_bisect': 'bisect_left bisect_right insort_left insort_right',
    '_codecs': (
        '_normalize_encoding _unregister_error ascii_decode ascii_encode charmap_build '
        'charmap_decode charmap_encode decode encode escape_decode escape_encode latin_1_decode '
        'latin_1_encode lookup lookup_error raw_unicode_escape_decode raw_unicode_escape_encode '
        'readbuffer_encode register register_error unicode_escape_decode unicode_escape_encode '
        'unregister utf_16_be_decode utf_16_be_encode utf_16_decode utf_16_encode '
        'utf_16_ex_decode utf_16_le_decode utf_16_le_encode utf_32_be_decode utf_32_be_encode '
        'utf_32_decode utf_32_encode utf_32_ex_decode utf_32_le_decode utf_32_le_encode '
        'utf_7_decode utf_7_encode utf_8_decode utf_8_encode'
    ),
    '_codecs_cn': 'getcodec',
    '_codecs_hk': 'getcodec',
    '_codecs_iso2022': 'getcodec',
    '_codecs_jp': 'getcodec',
    '_codecs_kr': 'getcodec',
    '_codecs_tw': 'getcodec',
    '_collections': '_count_elements',
    '_contextvars': 'copy_context',
    '_csv': (
        'field_size_limit get_dialect list_dialects reader register_dialect unregister_dialect '
        'writer'
    ),
    '_ctypes': (
        'PyObj_FromPtr Py_DECREF Py_INCREF __getattr__ _dyld_shared_cache_contains_path '
        '_unpickle addressof alignment buffer_info byref call_cdeclfunction call_function '
        'dlclose dlopen dlsym get_errno resize set_errno sizeof'
    ),
    '_functools': 'cmp_to_key reduce',
    '_hashlib': (
        'compare_digest get_fips_mode hmac_digest hmac_new new openssl_md5 openssl_sha1 '
        'openssl_sha224 openssl_sha256 openssl_sha384 openssl_sha3_224 openssl_sha3_256 '
        'openssl_sha3_384 openssl_sha3_512 openssl_sha512 openssl_shake_128 openssl_shake_256 '
        'pbkdf2_hmac scrypt'
    ),
    '_heapq': (
        'heapify heapify_max heappop heappop_max heappush heappush_max heappushpop '
        'heappushpop_max heapreplace heapreplace_max'
    ),
    '_hmac': (
        'compute_blake2b_32 compute_blake2s_32 compute_digest compute_md5 compute_sha1 '
        'compute_sha224 compute_sha256 compute_sha384 compute_sha3_224 compute_sha3_256 '
        'compute_sha3_384 compute_sha3_512 compute_sha512 new'
    ),
    '_imp': (
        '_fix_co_filename _frozen_module_names _override_frozen_modules_for_tests '
        '_override_multi_interp_extensions_check _set_lazy_attributes acquire_lock '
        'create_builtin create_dynamic exec_builtin exec_dynamic extension_suffixes find_frozen '
        'get_frozen_object init_frozen is_builtin is_frozen is_frozen_package lock_held '
        'release_lock source_hash'
    ),
    '_io': 'open open_code text_encoding',
    '_json': 'encode_basestring encode_basestring_ascii scanstring',
    '_locale': 'getencoding localeconv nl_langinfo setlocale strcoll strxfrm',
    '_lzma': '_decode_filter_properties _encode_filter_properties is_check_supported',
    '_math_integer': 'comb factorial gcd isqrt lcm perm',
    '_md5': 'md5',
    '_multibytecodec': '__create_codec',
    '_multiprocessing': 'sem_unlink',
    '_opcode': (
        'get_executor get_intrinsic1_descs get_intrinsic2_descs get_nb_ops '
        'get_special_method_names get_specialization_stats has_arg has_const has_exc has_free '
        'has_jump has_local has_name is_valid stack_effect'
    ),
    '_operator': (
        '_compare_digest abs add and_ call concat contains countOf delitem eq floordiv ge '
        'getitem gt iadd iand iconcat ifloordiv ilshift imatmul imod imul index indexOf inv '
        'invert ior ipow irshift is_ is_none is_not is_not_none isub itruediv ixor le '
        'length_hint lshift lt matmul mod mul ne neg not_ or_ pos pow rshift setitem sub '
        'truediv truth xor'
    ),
    '_pickle': 'dump dumps load loads',
    '_posixshmem': 'shm_open shm_unlink',
    '_posixsubprocess': 'fork_exec',
    '_scproxy': '_get_proxies _get_proxy_settings',
    '_sha1': 'sha1',
    '_sha2': 'sha224 sha256 sha384 sha512',
    '_signal': (
        'alarm default_int_handler getitimer getsignal pause pthread_kill pthread_sigmask '
        'raise_signal set_wakeup_fd setitimer siginterrupt signal sigpending sigwait strsignal '
        'valid_signals'
    ),
    '_socket': (
        'CMSG_LEN CMSG_SPACE close dup getaddrinfo getdefaulttimeout gethostbyaddr '
        'gethostbyname gethostbyname_ex gethostname getnameinfo getprotobyname getservbyname '
        'getservbyport htonl htons if_indextoname if_nameindex if_nametoindex inet_aton '
        'inet_ntoa inet_ntop inet_pton ntohl ntohs setdefaulttimeout sethostname socketpair'
    ),
    '_sre': (
        'ascii_iscased ascii_tolower compile getcodesize template unicode_iscased '
        'unicode_tolower'
    ),
    '_stat': (
        'S_IFMT S_IMODE S_ISBLK S_ISCHR S_ISDIR S_ISDOOR S_ISFIFO S_ISLNK S_ISPORT S_ISREG '
        'S_ISSOCK S_ISWHT filemode'
    ),
    '_statistics': '_normal_dist_inv_cdf',
    '_string': 'formatter_field_name_split formatter_parser',
    '_struct': '_clearcache calcsize iter_unpack pack pack_into unpack unpack_from',
    '_suggestions': '_generate_suggestions',
    '_thread': (
        '_count _excepthook _get_main_thread_ident _get_name _is_main_interpreter '
        '_make_thread_handle _shutdown allocate allocate_lock daemon_threads_allowed exit '
        'exit_thread get_ident get_native_id interrupt_main set_name stack_size '
        'start_joinable_thread start_new start_new_thread'
    ),
    '_tracemalloc': (
        '_get_object_traceback _get_traces clear_traces get_traceback_limit get_traced_memory '
        'get_tracemalloc_memory is_tracing reset_peak start stop'
    ),
    '_typing': '_idfunc',
    '_uuid': 'generate_time_safe',
    '_warnings': '_acquire_lock _filters_mutated_lock_held _release_lock warn warn_explicit',
    '_weakref': '_remove_dead_weakref getweakrefcount getweakrefs proxy',
    'array': '_array_reconstructor',
    'atexit': '_clear _ncallbacks _run_exitfuncs register unregister',
    'binascii': (
        'a2b_ascii85 a2b_base32 a2b_base64 a2b_base85 a2b_hex a2b_qp a2b_uu b2a_ascii85 '
        'b2a_base32 b2a_base64 b2a_base85 b2a_hex b2a_qp b2a_uu crc32 crc_hqx hexlify unhexlify'
    ),
    'cmath': (
        'acos acosh asin asinh atan atanh cos cosh exp isclose isfinite isinf isnan log log10 '
        'phase polar rect sin sinh sqrt tan tanh'
    ),
    'faulthandler': (
        '_sigabrt _sigfpe _sigsegv cancel_dump_traceback_later disable dump_c_stack '
        'dump_traceback dump_traceback_later enable is_enabled register unregister'
    ),
    'fcntl': 'fcntl flock ioctl lockf',
    'gc': (
        'collect disable enable freeze get_count get_debug get_freeze_count get_objects '
        'get_referents get_referrers get_stats get_threshold is_finalized is_tracked isenabled '
        'set_debug set_threshold unfreeze'
    ),
    'grp': 'getgrall getgrgid getgrnam',
    'itertools': 'tee',
    'marshal': 'dump dumps load loads',
    'math': (
        'acos acosh asin asinh atan atan2 atanh cbrt ceil comb copysign cos cosh degrees dist '
        'erf erfc exp exp2 expm1 fabs factorial floor fma fmax fmin fmod frexp fsum gamma gcd '
        'hypot isclose isfinite isinf isnan isnormal isqrt issubnormal lcm ldexp lgamma log '
        'log10 log1p log2 modf nextafter perm pow prod radians remainder signbit sin sinh sqrt '
        'sumprod tan tanh trunc ulp'
    ),
    'math.integer': 'comb factorial gcd isqrt lcm perm',
    'posix': (
        'WCOREDUMP WEXITSTATUS WIFCONTINUED WIFEXITED WIFSIGNALED WIFSTOPPED WSTOPSIG WTERMSIG '
        '_create_environ _exit _fcopyfile _inputhook _is_inputhook_installed _path_normpath '
        '_path_splitroot_ex abort access chdir chflags chmod chown chroot close closerange '
        'confstr cpu_count ctermid device_encoding dup dup2 execv execve fchdir fchmod fchown '
        'fork forkpty fpathconf fspath fstat fstatvfs fsync ftruncate get_blocking '
        'get_inheritable get_terminal_size getcwd getcwdb getegid geteuid getgid getgrouplist '
        'getgroups getloadavg getlogin getpgid getpgrp getpid getppid getpriority getsid getuid '
        'grantpt initgroups isatty kill killpg lchflags lchmod lchown link listdir lockf '
        'login_tty lseek lstat major makedev minor mkdir mkfifo mknod nice open openpty '
        'pathconf pipe posix_openpt posix_spawn posix_spawnp pread preadv ptsname putenv pwrite '
        'pwritev read readinto readlink readv register_at_fork remove rename replace rmdir '
        'scandir sched_get_priority_max sched_get_priority_min sched_yield sendfile '
        'set_blocking set_inheritable setegid seteuid setgid setgroups setpgid setpgrp '
        'setpriority setregid setreuid setsid setuid stat statvfs strerror symlink sync sysconf '
        'system tcgetpgrp tcsetpgrp times truncate ttyname umask uname unlink unlockpt unsetenv '
        'urandom utime wait wait3 wait4 waitid waitpid waitstatus_to_exitcode write writev'
    ),
    'pwd': 'getpwall getpwnam getpwuid',
    'pyexpat': 'ErrorString ParserCreate',
    'resource': 'getpagesize getrlimit getrusage setrlimit',
    'select': 'poll select',
    'sys': (
        '__breakpointhook__ __displayhook__ __excepthook__ __unraisablehook__ _baserepl '
        '_clear_internal_caches _clear_type_cache _current_exceptions _current_frames '
        '_debugmallocstats _dump_tracelets _get_cpu_count_config _getframe _getframemodulename '
        '_is_gil_enabled _is_immortal _is_interned _setprofileallthreads _settraceallthreads '
        'activate_stack_trampoline addaudithook audit breakpointhook call_tracing '
        'deactivate_stack_trampoline displayhook exc_info excepthook exception exit '
        'get_asyncgen_hooks get_coroutine_origin_tracking_depth get_int_max_str_digits '
        'get_lazy_imports get_lazy_imports_filter getallocatedblocks getdefaultencoding '
        'getdlopenflags getfilesystemencodeerrors getfilesystemencoding getprofile '
        'getrecursionlimit getrefcount getsizeof getswitchinterval gettrace '
        'getunicodeinternedsize intern is_finalizing is_remote_debug_enabled '
        'is_stack_trampoline_active set_asyncgen_hooks set_coroutine_origin_tracking_depth '
        'set_int_max_str_digits set_lazy_imports set_lazy_imports_filter setdlopenflags '
        'setprofile setrecursionlimit setswitchinterval settrace unraisablehook'
    ),
    'sys._jit': 'is_active is_available is_enabled',
    'sys.monitoring': (
        '_all_events clear_tool_id free_tool_id get_events get_local_events get_tool '
        'register_callback restart_events set_events set_local_events use_tool_id'
    ),
    'syslog': 'LOG_MASK LOG_UPTO closelog openlog setlogmask syslog',
    'termios': 'tcdrain tcflow tcflush tcgetattr tcgetwinsize tcsendbreak tcsetattr tcsetwinsize',
    'time': (
        'asctime clock_getres clock_gettime clock_gettime_ns clock_settime clock_settime_ns '
        'ctime get_clock_info gmtime localtime mktime monotonic monotonic_ns perf_counter '
        'perf_counter_ns process_time process_time_ns sleep strftime strptime thread_time '
        'thread_time_ns time time_ns tzset'
    ),
    'unicodedata': (
        'bidirectional block category combining decimal decomposition digit east_asian_width '
        'extended_pictographic grapheme_cluster_break indic_conjunct_break is_normalized '
        'isxidcontinue isxidstart iter_graphemes lookup mirrored name normalize numeric'
    ),
    'zlib': (
        '__getattr__ adler32 adler32_combine compress compressobj crc32 crc32_combine '
        'decompress decompressobj'
    ),
}


def module(name):
    if name in sys.modules:
        return sys.modules[name]
    if "." in name:
        parent, _, child = name.rpartition(".")
        return getattr(module(parent), child)
    return importlib.import_module(name)


for name, functions in MODULE_FUNCTIONS.items():
    try:
        namespace = module(name)
    except ImportError:  # a macOS-only module (_scproxy)
        continue
    for function in functions.split():
        value = getattr(namespace, function, None)
        if value is not None:  # None: macOS-only (such as _ctypes._dyld_shared_cache_contains_path)
            print(f"{name}.{function}", repr(value.__text_signature__), repr(value.__doc__))

SIGNATURES = 'math.sqrt posix.getcwd time.sleep sys.getrefcount math.gcd math.log'
for path in SIGNATURES.split():
    name, _, attribute = path.rpartition(".")
    function = getattr(module(name), attribute)
    try:
        signature = str(inspect.signature(function))
    except ValueError as error:
        signature = f"ValueError: {error}"
    print(function.__name__, signature)
help(os.getcwd)
help(math.sqrt)
