import sys

sys.path.insert(0, sys.argv[1])
import t_args as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


class Index:
    def __index__(self):
        return 42


show("ints", lambda: m.parse_ints(255, 255, -32768, 65535, -2**31, 2**32 - 1, -2**63,
                                  2**64 - 1, -2**63, 2**64 - 1, 2**63 - 1))
show("ints wrap", lambda: m.parse_ints(1, 256 + 7, 0, -1, 0, -1, 0, -1, 0, -1, 0))
show("ints index", lambda: m.parse_ints(*([Index()] * 11)))
show("b overflow", lambda: m.parse_ints(128, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0))
show("b negative", lambda: m.parse_ints(-129, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0))
show("h overflow", lambda: m.parse_ints(0, 0, 2**15, 0, 0, 0, 0, 0, 0, 0, 0))
show("i overflow", lambda: m.parse_ints(0, 0, 0, 0, 2**31, 0, 0, 0, 0, 0, 0))
show("l overflow", lambda: m.parse_ints(0, 0, 0, 0, 0, 0, 2**63, 0, 0, 0, 0))
show("n overflow", lambda: m.parse_ints(0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2**63))
show("float for int", lambda: m.parse_ints(1.5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0))
show("too few", lambda: m.parse_ints(1))
show("too many", lambda: m.parse_ints(*range(12)))
show("floats", lambda: m.parse_floats(1.5, 2, 3 + 4j))
show("floats int", lambda: m.parse_floats(1, 2, 3))
show("floats bad", lambda: m.parse_floats("x", 1, 1))
show("complex bad", lambda: m.parse_floats(1, 1, "z"))
show("chars", lambda: m.parse_chars(b"x", "\u263a", []))
show("chars bytearray", lambda: m.parse_chars(bytearray(b"y"), "a", 7))
show("c too long", lambda: m.parse_chars(b"xy", "a", 0))
show("C too long", lambda: m.parse_chars(b"x", "ab", 0))
show("strings", lambda: m.parse_strings("abc", None, "d\u00e9", "q", b"y\x00z"))
show("strings z#None", lambda: m.parse_strings("abc", "z", "s", None, b""))
show("s embedded nul", lambda: m.parse_strings("a\x00b", None, "", None, b""))
show("s bytes", lambda: m.parse_strings(b"abc", None, "", None, b""))
show("y str", lambda: m.parse_strings("abc", None, "", None, "text"))
show("objects", lambda: m.parse_objects(1, [2], b"3", "4"))
show("O! wrong", lambda: m.parse_objects(1, (2,), b"3", "4"))
show("S wrong", lambda: m.parse_objects(1, [], "3", "4"))
show("U wrong", lambda: m.parse_objects(1, [], b"3", b"4"))
show("converter", lambda: m.parse_converter(2.25))
show("converter bad", lambda: m.parse_converter("x"))
show("buffer bytes", lambda: m.parse_buffer(b"abc"))
show("buffer memoryview", lambda: m.parse_buffer(memoryview(b"hello")[1:4]))
show("buffer str", lambda: m.parse_buffer("abc"))
data = bytearray(b"abc")
show("writable", lambda: m.parse_writable(data))
print("after writable", data)
show("writable bytes", lambda: m.parse_writable(b"abc"))
show("encoded", lambda: m.parse_encoded("caf\u00e9"))
show("encoded unencodable", lambda: m.parse_encoded("\u263a"))
show("nested", lambda: m.parse_nested((1, 2)))
show("nested full", lambda: m.parse_nested((1, 2), (3,), "name"))
show("nested wrong", lambda: m.parse_nested(1))
show("keywords", lambda: m.parse_keywords(1, "p"))
show("keywords all", lambda: m.parse_keywords(1, pos="p", opt=2, kwonly=[0]))
show("keywords posonly by name", lambda: m.parse_keywords(pos="p"))
show("keywords kwonly positional", lambda: m.parse_keywords(1, "p", 2.0, 3))
show("keywords unknown", lambda: m.parse_keywords(1, "p", nope=1))
show("keywords duplicate", lambda: m.parse_keywords(1, "p", pos="q"))
show("keywords missing", lambda: m.parse_keywords(1))
show("unpack 2", lambda: m.unpack(1, 2))
show("unpack 3", lambda: m.unpack(1, 2, 3))
show("unpack 1", lambda: m.unpack(1))
show("unpack 4", lambda: m.unpack(1, 2, 3, 4))
built = m.build_all()
for key in sorted(built):
    print("build", key, repr(built[key]))
show("shapes", lambda: m.build_shapes())
show("build bad utf8", lambda: m.build_error(0))
show("build NULL object", lambda: m.build_error(1))
show("build unterminated", lambda: m.build_error(2))
