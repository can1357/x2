import array
import gc
import sys

sys.path.insert(0, sys.argv[1])
import w12_text as m

N = m.NULL


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


def label(value):
    if isinstance(value, (bytes, bytearray, str, int, type(None))):
        return repr(value)
    if isinstance(value, list):
        return "[" + ", ".join(label(item) for item in value) + "]"
    return type(value).__name__


def collect():
    for _ in range(3):
        gc.collect()


class S(str):
    def __str__(self):
        return "overridden"


# str basics
for text in ("", "abc", "h\xe9llo", "\u20ac\u4e2d", "x\U0001f600y"):
    show(f"u_info {text!r}", lambda: m.u_info(text))
show("u_length int", lambda: m.u_length(5))
show("u_asutf8 int", lambda: m.u_asutf8(5))
show("u_asutf8 surrogate", lambda: m.u_asutf8("a\udc80"))
show("u_from_string_and_size", lambda: m.u_from_string_and_size(b"hello", 3))
show("u_from_string_and_size neg", lambda: m.u_from_string_and_size(b"hello", -1))
show("u_from_string_and_size null", lambda: m.u_from_string_and_size(None, 2))
show("u_from_string_and_size null0", lambda: m.u_from_string_and_size(None, 0))
show("u_from_string_and_size bad", lambda: m.u_from_string_and_size(b"\xff", 1))
show("u_new_fill", lambda: m.u_new_fill(3, 127, ord("x")))
show("u_new_fill ucs2", lambda: m.u_new_fill(2, 0xFFFF, 0x20AC))
show("u_new_fill too big", lambda: m.u_new_fill(2, 127, 0x20AC))
show("u_new_fill neg", lambda: m.u_new_fill(-1, 127, 0))
show("u_new_fill bad max", lambda: m.u_new_fill(1, 0x110000, 0))
show("u_write_char", lambda: m.u_write_char(3, 1, ord("Q")))
show("u_write_char index", lambda: m.u_write_char(3, 3, ord("Q")))
show("u_write_char range", lambda: m.u_write_char(3, 0, 0x20AC))
show("u_write_shared", lambda: m.u_write_shared("shared literal"))
show("u_copy_characters", lambda: m.u_copy_characters(5, 127, 1, "abc", 0, 3))
show("u_copy_characters clip", lambda: m.u_copy_characters(5, 127, 3, "abcdef", 1, 10))
show("u_copy_characters overflow", lambda: m.u_copy_characters(3, 127, 0, "abcdef", 0, 6))
show("u_copy_characters kind", lambda: m.u_copy_characters(3, 127, 0, "\u20ac", 0, 1))
show("u_from_kind_and_data 1", lambda: m.u_from_kind_and_data(1, b"ab\xe9", 3))
show("u_from_kind_and_data 2", lambda: m.u_from_kind_and_data(2, "\u20aca".encode("utf-16-le"), 2))
show("u_from_kind_and_data 4", lambda: m.u_from_kind_and_data(4, "\U0001f600".encode("utf-32-le"), 1))
show("u_from_kind_and_data bad kind", lambda: m.u_from_kind_and_data(3, b"abc", 1))
show("u_from_kind_and_data neg", lambda: m.u_from_kind_and_data(1, b"abc", -1))
show("u_from_kind_and_data big", lambda: m.u_from_kind_and_data(4, (0x110000).to_bytes(4, "little"), 1))
show("u_from_ordinal", lambda: m.u_from_ordinal(0x20AC))
show("u_from_ordinal bad", lambda: m.u_from_ordinal(0x110000))
show("u_from_object", lambda: m.u_from_object(S("sub")))
show("u_from_object type", lambda: type(m.u_from_object(S("sub"))).__name__)
show("u_from_object int", lambda: m.u_from_object(5))
show("u_from_encoded", lambda: m.u_from_encoded(b"caf\xc3\xa9", b"utf-8", None))
show("u_from_encoded latin", lambda: m.u_from_encoded(bytearray(b"\xe9"), b"latin-1", b"strict"))
show("u_from_encoded str", lambda: m.u_from_encoded("x", None, None))
show("u_from_encoded int", lambda: m.u_from_encoded(5, None, None))

ops = [
    ("concat", "ab", "cd"), ("concat", "ab", 5), ("concat", 5, "ab"),
    ("compare", "a", "b"), ("compare", "b", "b"), ("compare", 5, "b"),
    ("equal", "a", "a"), ("equal", 5, "a"), ("equal", "a", 5),
    ("contains", "abc", "b"), ("contains", "abc", 5), ("contains", 5, "a"),
    ("join", "-", ["a", "b"]), ("join", "-", ["solo"]), ("join", N, ["a", "b"]),
    ("join", None, ["a"]), ("join", "-", 5), ("join", "-", [1]),
    ("split", "a b  c", N), ("split", "a,b,,c", ","), ("rsplit", "a,b,c", ","),
    ("partition", "a=b=c", "="), ("rpartition", "a=b=c", "="), ("partition", "abc", ""),
    ("count", "banana", "an"), ("find", "banana", "an"), ("rfind", "banana", "an"),
    ("find", "banana", "zz"), ("startswith", "banana", "ban"), ("endswith", "banana", "nab"),
    ("format", "%s-%d", ("x", 3)), ("format", "%d", "x"),
    ("richcompare", "a", "b"), ("richcompare", "a", 5),
    ("equal_utf8", "caf\xe9", "caf\xe9".encode()), ("equal_utf8", "a\udc80", b"a\xed\xb2\x80"),
    ("compare_ascii", "abc", b"abd"), ("compare_ascii", "abc", b"abc"), ("compare_ascii", "abcd", b"abc"),
]
for op, a, b in ops:
    show(f"u_binary {op} {a!r} {b!r}" if a is not N and b is not N else f"u_binary {op} NULL",
         lambda: m.u_binary(op, a, b))
show("u_replace", lambda: m.u_replace("aaaa", "a", "b", 2))
show("u_replace all", lambda: m.u_replace("aaaa", "a", "bc", -1))
show("u_replace int", lambda: m.u_replace("aaaa", 1, "b", -1))
show("u_substring", lambda: m.u_substring("hello", 1, 3))
show("u_substring clip", lambda: m.u_substring("hello", 3, 99))
show("u_substring empty", lambda: m.u_substring("hello", 4, 2))
show("u_substring neg", lambda: m.u_substring("hello", -1, 2))
show("u_splitlines", lambda: m.u_splitlines("a\nb\r\nc", 0))
show("u_splitlines keep", lambda: m.u_splitlines("a\nb\r\nc", 1))
show("u_as_ucs4", lambda: m.u_as_ucs4("ab\u20ac", 8, 1))
show("u_as_ucs4 nonull", lambda: m.u_as_ucs4("ab\u20ac", 8, 0))
show("u_as_ucs4 short", lambda: m.u_as_ucs4("ab\u20ac", 3, 1))
show("u_as_ucs4 shorter", lambda: m.u_as_ucs4("ab\u20ac", 2, 0))
show("u_wide_roundtrip", lambda: m.u_wide_roundtrip("w\xe9\U0001f600!"))
show("u_wide_roundtrip null", lambda: m.u_wide_roundtrip("a\0b"))
show("u_from_wide", lambda: m.u_from_wide(0x20AC))
show("u_from_wide bad", lambda: m.u_from_wide(0x110000))

codec_cases = [
    ("decode_utf8", b"caf\xc3\xa9", None), ("decode_utf8", b"a\xffb", None),
    ("decode_utf8", b"a\xffb", b"replace"), ("decode_utf8", b"a\xffb", b"surrogateescape"),
    ("decode_utf8_stateful", b"ab\xe2\x82", None), ("decode_latin1", b"\xe9\xff", None),
    ("decode_ascii", b"ab\x80", None), ("decode_ascii", b"ab\x80", b"ignore"),
    ("decode_utf16", "\ufeffhi".encode("utf-16-le"), None), ("decode_utf32", "hi".encode("utf-32"), None),
    ("decode_escape", b"a\\n\\u20ac", None), ("decode_escape", b"\\x4", None),
    ("decode_raw_escape", b"a\\n\\u20ac", None),
    ("utf8", "caf\xe9", None), ("utf8", "a\udc80", None), ("utf8", 5, None),
    ("latin1", "caf\xe9", None), ("latin1", "\u20ac", None), ("ascii", "abc", None),
    ("ascii", "\xe9", None), ("utf16", "hi", None), ("utf32", "hi", None),
    ("escape", "a\n\u20ac", None), ("raw_escape", "a\n\u20ac", None),
    ("decode_locale", b"caf\xc3\xa9", None), ("decode_locale", b"a\xff", b"surrogateescape"),
    ("decode_locale", b"a\xff", b"strict"), ("decode_locale", b"ab\xed\xa0\x80", None), ("decode_locale", b"a", b"replace"),
    ("encode_locale", "caf\xe9", None), ("encode_locale", "a\udcff", b"surrogateescape"),
    ("encode_locale", "a\0b", None), ("encode_locale", "a\udcff", None), ("decode_fs", b"f\xc3\xa9", None), ("encode_fs", "f\xe9", None),
]
for op, value, errors in codec_cases:
    show(f"u_codec {op} {value!r} {errors!r}" if value is not N else f"u_codec {op} NULL",
         lambda: m.u_codec(op, value, errors))
show("u_encoded", lambda: m.u_encoded("caf\xe9", b"latin-1", None))
show("u_encoded default", lambda: m.u_encoded("caf\xe9", None, None))
show("u_encoded bogus", lambda: m.u_encoded("x", b"bogus", None))
show("u_encoded rot13", lambda: m.u_encoded("x", b"rot13", None))
show("u_encoded errors", lambda: m.u_encoded("\xe9", b"ascii", b"nope"))
show("u_decode", lambda: m.u_decode(b"\xe9", b"latin-1", None))
show("u_decode default", lambda: m.u_decode(b"\xc3\xa9", None, None))
show("u_decode bogus", lambda: m.u_decode(b"x", b"bogus", None))
show("u_fs converter str", lambda: m.u_fs("converter", "path"))
show("u_fs converter bytes", lambda: m.u_fs("converter", b"path"))
show("u_fs converter bytearray", lambda: m.u_fs("converter", bytearray(b"p")))
show("u_fs converter int", lambda: m.u_fs("converter", 5))
show("u_fs converter null", lambda: m.u_fs("converter", "a\0b"))
show("u_fs decoder bytes", lambda: m.u_fs("decoder", b"p\xc3\xa9"))
show("u_fs decoder str", lambda: m.u_fs("decoder", "p"))
show("u_fs decoder int", lambda: m.u_fs("decoder", 5))
show("u_fs decoder null", lambda: m.u_fs("decoder", "a\0b"))
show("u_intern", lambda: m.u_intern(b"w12_interned_name"))
show("u_codec_registry known", lambda: m.u_codec_registry("known", "utf-8"))
show("u_codec_registry unknown", lambda: m.u_codec_registry("known", "bogus"))
show("u_codec_registry error", lambda: m.u_codec_registry("error", "strict"))
show("u_codec_registry error bad", lambda: m.u_codec_registry("error", "nope"))
show("u_codec_registry encode", lambda: m.u_codec_registry("encode", "rot13"))
show("u_codec_registry text_encode", lambda: m.u_codec_registry("text_encode", "rot13"))

show("u_writer", lambda: m.u_writer([
    ("char", 0x41), ("str", S("x")), ("repr", "q"), ("utf8", b"\xc3\xa9"),
    ("ascii", b"asc"), ("substring", "hello", 1, 3), ("ucs4", "\u20ac\U0001f600"),
    ("wide", "w\xe9"), ("decode", b"ok\xff"), ("format", 7),
]))
show("u_writer char range", lambda: m.u_writer([("char", 0x110000)]))
show("u_writer substring bad", lambda: m.u_writer([("substring", "abc", 2, 1)]))
show("u_writer substring end", lambda: m.u_writer([("substring", "abc", 0, 9)]))
show("u_writer utf8 bad", lambda: m.u_writer([("utf8", b"\xff")]))
show("u_writer empty", lambda: m.u_writer([]))

# bytes
show("b_from_string_and_size", lambda: m.b_from_string_and_size(b"hello", 3))
show("b_from_string_and_size null", lambda: m.b_from_string_and_size(None, 4))
show("b_from_string_and_size neg", lambda: m.b_from_string_and_size(b"x", -1))
show("b_info", lambda: m.b_info(b"abc"))
show("b_info int", lambda: m.b_info(5))
show("b_as_string_nul", lambda: m.b_as_string_nul(b"ab"))
show("b_as_string_nul embedded", lambda: m.b_as_string_nul(b"a\0b"))
for op, a, b in [
    ("concat", b"ab", b"cd"), ("concat", b"ab", bytearray(b"!")), ("concat", b"ab", 5),
    ("concat", b"ab", "s"), ("join", b"-", [b"a", bytearray(b"b"), memoryview(b"c")]),
    ("join", b"-", [b"a", 1]), ("join", 5, [b"a"]), ("repr", b"a'b\n\x80", True),
    ("repr", b"a'b\"", True), ("repr", b"q", False), ("from_object", [1, 2, 3], None),
    ("from_object", bytearray(b"x"), None), ("from_object", "s", None),
    ("from_object", 5, None), ("from_object", iter([65]), None),
    ("decode_escape", b"a\\x41\\n", None), ("decode_escape", b"\\x4", None),
    ("ba_concat", bytearray(b"a"), b"b"), ("ba_concat", b"a", memoryview(b"b")),
    ("ba_concat", b"a", 5), ("ba_from_object", b"xy", None), ("ba_from_object", None, None),
]:
    show(f"b_binary {op} {label(a)} {label(b)}", lambda: m.b_binary(op, a, b))
show("b_resize grow", lambda: m.b_resize(b"abc", 5)[:3])
show("b_resize shrink", lambda: m.b_resize(b"abcdef", 2))
show("b_resize neg", lambda: m.b_resize(b"abc", -1))
show("b_writer", lambda: m.b_writer(3, [b"xy", 12, b"z"]))
show("b_writer neg", lambda: m.b_writer(-1, []))
show("ba_ops", lambda: m.ba_ops(b"hello", 5))
show("ba_ops null", lambda: m.ba_ops(None, 3))
show("ba_ops neg", lambda: m.ba_ops(b"x", -1))
show("ba_resize neg", lambda: m.ba_resize(bytearray(b"ab"), -1))
show("ba_resize exported", lambda: (lambda ba, v: m.ba_resize(ba, 9))(*(lambda ba: (ba, memoryview(ba)))(bytearray(b"ab"))))

# buffers
PyBUF_SIMPLE, PyBUF_WRITABLE, PyBUF_FORMAT, PyBUF_ND = 0, 1, 4, 8
PyBUF_STRIDES, PyBUF_FULL_RO, PyBUF_FULL, PyBUF_RECORDS_RO = 0x18, 0x11C, 0x11D, 0x1C
grid = memoryview(array.array("i", range(12))).cast("B").cast("i", (3, 4))
for name, obj, flags in [
    ("bytes simple", b"abc", PyBUF_SIMPLE), ("bytes full_ro", b"abc", PyBUF_FULL_RO),
    ("bytes writable", b"abc", PyBUF_WRITABLE), ("bytearray full", bytearray(b"xy"), PyBUF_FULL),
    ("array full_ro", array.array("h", [1, -2]), PyBUF_FULL_RO),
    ("array nd", array.array("d", [1.5]), PyBUF_ND | PyBUF_FORMAT),
    ("grid full_ro", grid, PyBUF_FULL_RO), ("grid transposed", grid[::2], PyBUF_RECORDS_RO),
    ("grid transposed simple", grid[::2], PyBUF_SIMPLE), ("int", 5, PyBUF_SIMPLE),
    ("str", "s", PyBUF_SIMPLE), ("memoryview bytes", memoryview(b"mv"), PyBUF_STRIDES),
]:
    show(f"buf_get {name}", lambda: m.buf_get(obj, flags))
show("buf_check", lambda: [m.buf_check(x) for x in (b"", bytearray(), memoryview(b""), array.array("b"), "s", 5)])
target = bytearray(b"abc")
show("buf_write_first", lambda: (m.buf_write_first(target, 90), target)[1])
show("buf_write_first bytes", lambda: m.buf_write_first(b"abc", 90))
dest = bytearray(5)
show("buf_copy_data", lambda: (m.buf_copy_data(dest, b"hey"), dest)[1])
show("buf_copy_data strided", lambda: (m.buf_copy_data(dest, memoryview(b"0123456789")[::2]), dest)[1])
show("buf_copy_data small", lambda: m.buf_copy_data(bytearray(1), b"hey"))
show("buf_copy_data readonly", lambda: m.buf_copy_data(b"xxxx", b"hey"))
show("buf_copy_data int", lambda: m.buf_copy_data(5, b"hey"))
show("buf_size_from_format", lambda: [m.buf_size_from_format(f) for f in (b"B", b"3i", b"<hq")])
show("buf_size_from_format bad", lambda: m.buf_size_from_format(b"!!z"))
show("buf_fill_info", lambda: m.buf_fill_info(1, PyBUF_FULL_RO, 0))
show("buf_fill_info simple", lambda: m.buf_fill_info(0, PyBUF_SIMPLE, 0))
show("buf_fill_info writable", lambda: m.buf_fill_info(1, PyBUF_WRITABLE, 0))
show("buf_fill_info null", lambda: m.buf_fill_info(0, PyBUF_SIMPLE, 1))
show("buf_fill_info read flag", lambda: m.buf_fill_info(0, 0x100, 0))
show("buf_to_contiguous_bad", lambda: m.buf_to_contiguous_bad(b"abc"))
show("buf_fill_strides", lambda: (m.buf_fill_strides("C"), m.buf_fill_strides("F")))

# memoryview
show("mv_from_object", lambda: m.mv_from_object(b"abc"))
show("mv_from_object array", lambda: m.mv_from_object(array.array("i", [1, 2])))
show("mv_from_object int", lambda: m.mv_from_object(5))
show("mv_from_memory read", lambda: (lambda r: (bytes(r[0]), r[0].readonly, r[0].obj, r[1]))(m.mv_from_memory(0x100)))
show("mv_from_memory write", lambda: (lambda r: (r[0].__setitem__(0, ord("R")), m.mv_raw(), r[0].readonly))(m.mv_from_memory(0x200)))
show("mv_from_buffer", lambda: (lambda v: (v.tolist(), v.format, v.shape, v.strides, v.obj))(m.mv_from_buffer(True)))
show("mv_from_buffer null", lambda: m.mv_from_buffer(False))
show("mv_contiguous", lambda: m.mv_contiguous(b"abc", 0x100, "C"))
show("mv_contiguous strided", lambda: m.mv_contiguous(memoryview(b"abcdef")[::2], 0x100, "C"))
show("mv_contiguous grid F", lambda: m.mv_contiguous(grid, 0x100, "F"))
show("mv_contiguous write bytes", lambda: m.mv_contiguous(b"abc", 0x200, "C"))
show("mv_contiguous write strided", lambda: m.mv_contiguous(memoryview(bytearray(b"abcd"))[::2], 0x200, "C"))
show("mv_contiguous bad order", lambda: m.mv_contiguous(bytearray(b"ab"), 0x100, "Z"))

# capsules
cap = m.cap_new(b"w12.cap", 0, 1)
show("cap type", lambda: (type(cap).__name__, type(cap).__module__, type(cap) is type(m.api)))
show("cap repr", lambda: repr(cap).split(" at ")[0])
show("cap repr null", lambda: repr(m.cap_new(None, 0, 0)).split(" at ")[0])
show("cap_new null", lambda: m.cap_new(b"x", 1, 0))
show("cap_get", lambda: m.cap_get(cap, b"w12.cap"))
show("cap_get wrong", lambda: m.cap_get(cap, b"other"))
show("cap_get none", lambda: m.cap_get(cap, None))
show("cap_get unnamed", lambda: m.cap_get(m.cap_new(None, 0, 0), None))
show("cap_get int", lambda: m.cap_get(5, b"x"))
show("cap_valid", lambda: (m.cap_valid(cap, b"w12.cap"), m.cap_valid(cap, b"no"), m.cap_valid(5, b"x")))
show("cap_fields", lambda: m.cap_fields(cap))
show("cap_errors", lambda: m.cap_errors(m.cap_new(b"w12.err", 0, 0)))
show("cap_errors int", lambda: m.cap_errors(5))
show("cap new type", lambda: type(cap)())
show("cap pickle", lambda: __import__("pickle").dumps(cap))
show("cap_import", lambda: m.cap_import(b"w12_text.api"))
show("cap_import attr", lambda: m.cap_import(b"datetime.nothere"))
show("cap_import invalid", lambda: m.cap_import(b"os.sep"))
show("cap_import module", lambda: m.cap_import(b"nomodule_zz.api"))
show("cap_import datetime", lambda: m.cap_import(b"datetime.datetime_CAPI"))
del cap
collect()
show("cap destructor runs", lambda: m.cap_destructor_runs())
