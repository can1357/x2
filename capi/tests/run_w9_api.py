import gc
import sys

sys.path.insert(0, sys.argv[1])
import w9_api as m

N = m.NULL


def show(label, thunk):
    try:
        result = thunk()
        print(label, "->", repr(result))
    except BaseException as error:
        print(label, "!!", type(error).__name__ + ":", error)


def unraisable(hook_args):
    print("  unraisable:", type(hook_args.exc_value).__name__ + ":", hook_args.exc_value,
          "|", hook_args.err_msg)


sys.unraisablehook = unraisable


class Plain:
    def __repr__(self):
        return "Plain()"


class Attrs:
    cls_attr = 7

    def __init__(self):
        self.x = 1

    def __repr__(self):
        return "Attrs()"


class Fallback:
    def __getattr__(self, name):
        if name == "boom":
            raise ValueError("boom")
        if name == "missing":
            raise AttributeError(name)
        return "fallback:" + name

    def __repr__(self):
        return "Fallback()"


class NoSet:
    __slots__ = ()

    def __repr__(self):
        return "NoSet()"


class Cmp:
    def __init__(self, v):
        self.v = v

    def __eq__(self, other):
        return "eq-result"

    def __lt__(self, other):
        raise ValueError("lt failed")

    def __bool__(self):
        raise RuntimeError("no bool")

    __hash__ = None

    def __repr__(self):
        return "Cmp()"


class BadHash:
    def __hash__(self):
        return "nope"


class BigHash:
    def __hash__(self):
        return 2 ** 70


class NegHash:
    def __hash__(self):
        return -1


class Seq:
    def __len__(self):
        return 3

    def __getitem__(self, i):
        if isinstance(i, slice):
            return ("slice", i.start, i.stop, i.step)
        if not 0 <= i < 3:
            raise IndexError(i)
        return i * 10

    def __setitem__(self, i, v):
        print("  Seq.__setitem__", i, v)

    def __delitem__(self, i):
        print("  Seq.__delitem__", i)

    def __repr__(self):
        return "Seq()"


class OnlyGetItem:
    def __getitem__(self, i):
        if i >= 2:
            raise IndexError(i)
        return i

    def __repr__(self):
        return "OnlyGetItem()"


class Mapping:
    def __init__(self):
        self.d = {"a": 1, "b": 2}

    def __getitem__(self, k):
        if k == "err":
            raise ValueError("bad key")
        return self.d[k]

    def __len__(self):
        return len(self.d)

    def keys(self):
        return iter(self.d.keys())

    def values(self):
        return list(self.d.values())

    def items(self):
        return 5

    def __repr__(self):
        return "Mapping()"


class BadLen:
    def __len__(self):
        return -1


class Hint:
    def __init__(self, h):
        self.h = h

    def __length_hint__(self):
        return self.h


class FileLike:
    def __init__(self, fd):
        self.fd = fd

    def fileno(self):
        return self.fd


class WithBytes:
    def __bytes__(self):
        return b"wb"


class BadBytes:
    def __bytes__(self):
        return "str"


class Meta(type):
    def __instancecheck__(cls, obj):
        return obj == 42

    def __subclasscheck__(cls, sub):
        return sub is int


class Checked(metaclass=Meta):
    pass


class WithDir:
    def __dir__(self):
        return ["b", "a"]


class BadDir:
    def __dir__(self):
        return 3


def gen():
    received = yield 1
    print("  gen received", received)
    yield 2
    return "done"


print("== attributes")
a = Attrs()
show("getattr x", lambda: m.getattr(a, "x"))
show("getattr cls", lambda: m.getattr(a, "cls_attr"))
show("getattr missing", lambda: m.getattr(a, "nope"))
show("getattr type missing", lambda: m.getattr(Attrs, "nope"))
show("getattr nonstr", lambda: m.getattr(a, 5))
show("getattr fallback", lambda: m.getattr(Fallback(), "q"))
show("getattr_s x", lambda: m.getattr_s(a, "x"))
show("getattr_s missing", lambda: m.getattr_s(a, "nope"))
show("getattr_s utf8", lambda: m.getattr_s(a, "\u00e9t\u00e9"))
show("getoptattr x", lambda: m.getoptattr(a, "x"))
show("getoptattr missing", lambda: m.getoptattr(a, "nope"))
show("getoptattr fallback missing", lambda: m.getoptattr(Fallback(), "missing"))
show("getoptattr fallback boom", lambda: m.getoptattr(Fallback(), "boom"))
show("getoptattr nonstr", lambda: m.getoptattr(a, 5))
show("getoptattr_s x", lambda: m.getoptattr_s(a, "x"))
show("getoptattr_s missing", lambda: m.getoptattr_s(a, "nope"))
show("setattr y", lambda: (m.setattr(a, "y", 2), a.y))
show("setattr NULL deletes", lambda: (m.setattr(a, "y", N), hasattr(a, "y")))
show("setattr NULL missing", lambda: m.setattr(a, "y", N))
show("setattr nonstr", lambda: m.setattr(a, 5, 1))
show("setattr int", lambda: m.setattr(5, "real", 1))
show("setattr slots", lambda: m.setattr(NoSet(), "z", 1))
show("setattr_s", lambda: (m.setattr_s(a, "w", 3), a.w))
show("setattr_s NULL", lambda: (m.setattr_s(a, "w", N), hasattr(a, "w")))
show("delattr x", lambda: (m.delattr(a, "x"), hasattr(a, "x")))
show("delattr missing", lambda: m.delattr(a, "x"))
show("delattr_s missing", lambda: m.delattr_s(a, "x"))
show("delattr type", lambda: m.delattr(int, "real"))
show("hasattr yes", lambda: m.hasattr(a, "cls_attr"))
show("hasattr no", lambda: m.hasattr(a, "nope"))
show("hasattr boom", lambda: m.hasattr(Fallback(), "boom"))
show("hasattr nonstr", lambda: m.hasattr(a, 5))
show("hasattr_s yes", lambda: m.hasattr_s(a, "cls_attr"))
show("hasattr_s boom", lambda: m.hasattr_s(Fallback(), "boom"))
show("hasattr_we yes", lambda: m.hasattr_we(a, "cls_attr"))
show("hasattr_we no", lambda: m.hasattr_we(a, "nope"))
show("hasattr_we boom", lambda: m.hasattr_we(Fallback(), "boom"))
show("hasattr_s_we no", lambda: m.hasattr_s_we(a, "nope"))
show("hasattr_s_we boom", lambda: m.hasattr_s_we(Fallback(), "boom"))
show("generic_getattr", lambda: m.generic_getattr(a, "cls_attr"))
show("generic_getattr skips __getattr__", lambda: m.generic_getattr(Fallback(), "q"))
show("generic_getattr nonstr", lambda: m.generic_getattr(a, 5))
show("generic_setattr", lambda: (m.generic_setattr(a, "g", 9), a.g))
show("generic_setattr del", lambda: (m.generic_setattr(a, "g", N), hasattr(a, "g")))
show("generic_setattr int", lambda: m.generic_setattr(5, "g", 1))
show("generic_setattr nonstr", lambda: m.generic_setattr(a, 5, 1))
show("attr survives gc", lambda: m.attr_survives(a, "cls_attr"))

print("== comparison and hashing")
for op in range(6):
    show(f"richcmp 1 2 op{op}", lambda: m.richcmp(1, 2, op))
show("richcmp str", lambda: m.richcmp("a", "b", 0))
show("richcmp Cmp eq", lambda: m.richcmp(Cmp(1), 3, 2))
show("richcmp Cmp lt", lambda: m.richcmp(Cmp(1), 3, 0))
show("richcmp unorderable", lambda: m.richcmp(1, "a", 0))
show("richcmp NULL", lambda: m.richcmp(N, 2, 2))
show("richcmp_bool identity", lambda: m.richcmp_bool(float("nan"), float("nan"), 2))
c = Cmp(1)
show("richcmp_bool same Cmp eq", lambda: m.richcmp_bool(c, c, 2))
show("richcmp_bool same Cmp ne", lambda: m.richcmp_bool(c, c, 3))
show("richcmp_bool Cmp truthiness", lambda: m.richcmp_bool(Cmp(1), Cmp(2), 2))
show("richcmp_bool lt", lambda: m.richcmp_bool(1, 2, 0))
show("richcmp_bool unorderable", lambda: m.richcmp_bool(1, "a", 4))
show("hash int", lambda: m.hash(12345))
show("hash -1", lambda: m.hash(-1))
show("hash str", lambda: m.hash("") )
show("hash tuple", lambda: m.hash((1, 2)))
show("hash list", lambda: m.hash([]))
show("hash Cmp", lambda: m.hash(Cmp(1)))
show("hash bad", lambda: m.hash(BadHash()))
show("hash big", lambda: m.hash(BigHash()))
show("hash neg", lambda: m.hash(NegHash()))
show("hash float", lambda: m.hash(1.5))
show("hash_ni", lambda: m.hash_ni(Plain()))
show("hash_ni list", lambda: m.hash_ni([1]))

print("== conversions")
show("repr", lambda: m.repr([1, "a"]))
show("repr NULL", lambda: m.repr(N))
show("str", lambda: m.str(3.5))
show("str NULL", lambda: m.str(N))
show("ascii", lambda: m.ascii("\u00e9\U0001f600"))
show("ascii NULL", lambda: m.ascii(N))
show("bytes bytes", lambda: m.bytes(b"x"))
show("bytes list", lambda: m.bytes([65, 66]))
show("bytes int", lambda: m.bytes(3))
show("bytes str", lambda: m.bytes("abc"))
show("bytes dunder", lambda: m.bytes(WithBytes()))
show("bytes bad dunder", lambda: m.bytes(BadBytes()))
show("bytes NULL", lambda: m.bytes(N))
show("bytes bytearray", lambda: m.bytes(bytearray(b"ba")))
show("bytes memoryview", lambda: m.bytes(memoryview(b"mv")))
show("format", lambda: m.format(3.14159, ".2f"))
show("format NULL spec", lambda: m.format(42, N))
show("format str empty", lambda: m.format("s", ""))
show("format bad spec", lambda: m.format(42, 5))
show("format bad", lambda: m.format(Plain(), "x"))
show("istrue 0", lambda: m.istrue(0))
show("istrue list", lambda: m.istrue([1]))
show("istrue Cmp", lambda: m.istrue(Cmp(1)))
show("not 0", lambda: m.not_(0))
show("not Cmp", lambda: m.not_(Cmp(1)))
show("type", lambda: m.type(5))
show("type NULL", lambda: m.type(N))
show("isinstance", lambda: m.isinstance(True, int))
show("isinstance tuple", lambda: m.isinstance("s", (int, (bytes, str))))
show("isinstance meta", lambda: m.isinstance(42, Checked))
show("isinstance bad", lambda: m.isinstance(1, 2))
show("isinstance union", lambda: m.isinstance(1, int | str))
show("issubclass", lambda: m.issubclass(bool, int))
show("issubclass meta", lambda: m.issubclass(int, Checked))
show("issubclass bad cls", lambda: m.issubclass(int, 2))
show("issubclass bad sub", lambda: m.issubclass(2, int))
show("dir", lambda: [x for x in m.dir(Attrs()) if not x.startswith("__")])
show("dir dunder", lambda: m.dir(WithDir()))
show("dir bad", lambda: m.dir(BadDir()))
sys.stdout.flush()
show("print repr", lambda: m.print("t\u00e9xt", 0))
sys.stdout.flush()
show("print raw", lambda: m.print("t\u00e9xt", 1))
sys.stdout.flush()
show("print NULL", lambda: m.print(N, 0))
sys.stdout.flush()
show("print error", lambda: m.print(Cmp(1), 1))
sys.stdout.flush()
show("asfd int", lambda: m.asfd(1))
show("asfd fileno", lambda: m.asfd(FileLike(2)))
show("asfd negative", lambda: m.asfd(-3))
show("asfd fileno negative", lambda: m.asfd(FileLike(-3)))
show("asfd fileno str", lambda: m.asfd(FileLike("x")))
show("asfd big", lambda: m.asfd(2 ** 40))
show("asfd bad", lambda: m.asfd("x"))
show("asfd bool", lambda: m.asfd(True))
show("selfiter", lambda: m.selfiter(5))

print("== iteration")
it = m.getiter([1, 2])
show("getiter type", lambda: type(it).__name__)
show("iter_next", lambda: m.iter_next(it))
show("iter_nextitem", lambda: m.iter_nextitem(it))
show("iter_nextitem done", lambda: m.iter_nextitem(it))
show("iter_next done", lambda: m.iter_next(it))
show("iter_nextitem noniter", lambda: m.iter_nextitem([1]))
show("getiter int", lambda: m.getiter(5))
show("getiter getitem", lambda: list(m.getiter(OnlyGetItem())))
show("iter_check", lambda: (m.iter_check(iter([])), m.iter_check([]), m.iter_check(gen())))
show("aiter_check", lambda: m.aiter_check(5))
show("getaiter", lambda: m.getaiter(5))
show("iter_next generator error", lambda: m.iter_next(map(lambda x: 1 / x, [0])))
g = gen()
show("send first", lambda: m.iter_send(g, None))
show("send value", lambda: m.iter_send(g, "v"))
show("send return", lambda: m.iter_send(g, None))
show("send exhausted", lambda: m.iter_send(g, None))
show("send iter", lambda: m.iter_send(iter([5]), None))
show("send iter done", lambda: m.iter_send(iter([]), None))
show("send iter value", lambda: m.iter_send(iter([5]), 3))
show("send int", lambda: m.iter_send(5, None))
show("seqiter", lambda: list(m.seqiter_new(OnlyGetItem())))
show("seqiter type", lambda: type(m.seqiter_new([1])).__name__)
values = iter([1, 2, 3, 0, 9])
show("calliter", lambda: list(m.calliter_new(lambda: next(values), 0)))
show("calliter type", lambda: type(m.calliter_new(len, 0)).__name__)

print("== lengths and items")
show("size list", lambda: m.size([1, 2]))
show("size int", lambda: m.size(5))
show("size NULL", lambda: m.size(N))
show("size bad", lambda: m.size(BadLen()))
show("length", lambda: m.length("abc"))
show("length_hint list", lambda: m.length_hint([1], 9))
show("length_hint hint", lambda: m.length_hint(Hint(4), 9))
show("length_hint NotImplemented", lambda: m.length_hint(Hint(NotImplemented), 9))
show("length_hint neg", lambda: m.length_hint(Hint(-2), 9))
show("length_hint str", lambda: m.length_hint(Hint("x"), 9))
show("length_hint none", lambda: m.length_hint(5, -4))
show("getitem", lambda: m.getitem({"k": 1}, "k"))
show("getitem missing", lambda: m.getitem({}, "k"))
show("getitem int", lambda: m.getitem(5, 0))
show("getitem class", lambda: m.getitem(list, int))
show("getitem type", lambda: m.getitem(Plain, int))
show("getitem NULL", lambda: m.getitem(N, 1))
show("setitem", lambda: m.setitem(Seq(), 1, "v"))
show("setitem tuple", lambda: m.setitem((1,), 0, 2))
show("setitem NULL value", lambda: m.setitem({}, 1, N))
show("delitem", lambda: m.delitem(Seq(), 2))
show("delitem tuple", lambda: m.delitem((1,), 0))
show("delitem tuple str", lambda: m.delitem((1,), "a"))
d = {"k": 1}
show("delitem_s", lambda: (m.delitem_s(d, "k"), d))
show("delitem_s missing", lambda: m.delitem_s(d, "k"))
show("delitem_s NULL", lambda: m.delitem_s(d, None))

print("== sequences")
show("seq_check", lambda: [m.seq_check(x) for x in ([], (), "", {}, Seq(), OnlyGetItem(), Mapping(), 5, range(2), memoryview(b""), set())])
show("seq_size", lambda: m.seq_size([1, 2]))
show("seq_size dict", lambda: m.seq_size({}))
show("seq_size int", lambda: m.seq_size(5))
show("seq_size Seq", lambda: m.seq_size(Seq()))
show("seq_size NULL", lambda: m.seq_size(N))
show("seq_length", lambda: m.seq_length("ab"))
show("seq_concat", lambda: m.seq_concat([1], [2]))
show("seq_concat tuple list", lambda: m.seq_concat((1,), [2]))
show("seq_concat int", lambda: m.seq_concat(1, 2))
show("seq_concat dict", lambda: m.seq_concat({}, {}))
show("seq_repeat", lambda: m.seq_repeat("ab", 3))
show("seq_repeat neg", lambda: m.seq_repeat([1], -1))
show("seq_repeat int", lambda: m.seq_repeat(5, 2))
l1 = [1]
show("seq_iconcat", lambda: (m.seq_iconcat(l1, (2,)) is l1, l1))
show("seq_iconcat tuple", lambda: m.seq_iconcat((1,), (2,)))
show("seq_iconcat int", lambda: m.seq_iconcat(1, (2,)))
show("seq_irepeat", lambda: (m.seq_irepeat(l1, 2) is l1, l1))
show("seq_irepeat str", lambda: m.seq_irepeat("x", 2))
show("seq_irepeat int", lambda: m.seq_irepeat(1, 2))
show("seq_getitem", lambda: m.seq_getitem([1, 2, 3], -1))
show("seq_getitem oob", lambda: m.seq_getitem([1, 2, 3], 5))
show("seq_getitem Seq neg", lambda: m.seq_getitem(Seq(), -1))
show("seq_getitem OnlyGetItem neg", lambda: m.seq_getitem(OnlyGetItem(), -1))
show("seq_getitem dict", lambda: m.seq_getitem({}, 0))
show("seq_getitem int", lambda: m.seq_getitem(5, 0))
show("seq_getslice", lambda: m.seq_getslice([1, 2, 3, 4], 1, -1))
show("seq_getslice Seq", lambda: m.seq_getslice(Seq(), 1, 2))
show("seq_getslice dict", lambda: m.seq_getslice({}, 1, 2))
show("seq_getslice int", lambda: m.seq_getslice(5, 1, 2))
l2 = [1, 2, 3]
show("seq_setitem", lambda: (m.seq_setitem(l2, -1, "z"), l2))
show("seq_setitem oob", lambda: m.seq_setitem(l2, 9, "z"))
show("seq_setitem Seq neg", lambda: m.seq_setitem(Seq(), -1, "z"))
show("seq_setitem NULL", lambda: (m.seq_setitem(l2, 0, N), l2))
show("seq_setitem tuple", lambda: m.seq_setitem((1,), 0, 1))
show("seq_setitem dict", lambda: m.seq_setitem({}, 0, 1))
show("seq_delitem", lambda: (m.seq_delitem(l2, 0), l2))
show("seq_delitem tuple", lambda: m.seq_delitem((1,), 0))
show("seq_delitem dict", lambda: m.seq_delitem({}, 0))
l3 = [1, 2, 3, 4]
show("seq_setslice", lambda: (m.seq_setslice(l3, 1, 3, ("a",)), l3))
show("seq_setslice NULL", lambda: (m.seq_setslice(l3, 0, 1, N), l3))
show("seq_setslice tuple", lambda: m.seq_setslice((1,), 0, 1, ()))
show("seq_setslice int", lambda: m.seq_setslice(5, 0, 1, ()))
show("seq_delslice", lambda: (m.seq_delslice(l3, 0, 1), l3))
show("seq_delslice tuple", lambda: m.seq_delslice((1,), 0, 1))
show("seq_tuple", lambda: m.seq_tuple([1, 2]))
t0 = (1, 2)
show("seq_tuple same", lambda: m.seq_tuple(t0) is t0)
show("seq_tuple gen", lambda: m.seq_tuple(x for x in "ab"))
show("seq_tuple int", lambda: m.seq_tuple(5))
show("seq_list", lambda: m.seq_list((1, 2)))
show("seq_list int", lambda: m.seq_list(5))
show("seq_list NULL", lambda: m.seq_list(N))
show("seq_fast list", lambda: m.seq_fast([1, 2], "msg"))
show("seq_fast tuple", lambda: m.seq_fast((1,), "msg"))
show("seq_fast str", lambda: m.seq_fast("ab", "msg"))
show("seq_fast int", lambda: m.seq_fast(5, "custom message"))
show("seq_fast gen error", lambda: m.seq_fast(map(lambda x: 1 / x, [0]), "msg"))
show("seq_count", lambda: m.seq_count([1, 2, 1, 1.0], 1))
show("seq_count int", lambda: m.seq_count(5, 1))
show("seq_contains", lambda: m.seq_contains([1, 2], 2))
show("seq_contains int", lambda: m.seq_contains(5, 1))
show("seq_contains OnlyGetItem", lambda: m.seq_contains(OnlyGetItem(), 1))
show("seq_in", lambda: m.seq_in("abc", "b"))
show("seq_in str int", lambda: m.seq_in("abc", 1))
show("seq_index", lambda: m.seq_index([5, 6, 7], 7))
show("seq_index missing", lambda: m.seq_index([5, 6, 7], 8))
show("seq_index int", lambda: m.seq_index(5, 8))

print("== mappings")
show("map_check", lambda: [m.map_check(x) for x in ([], (), "", {}, Seq(), Mapping(), 5, set())])
show("map_size", lambda: m.map_size({"a": 1}))
show("map_size list", lambda: m.map_size([1]))
show("map_size int", lambda: m.map_size(5))
show("map_size Mapping", lambda: m.map_size(Mapping()))
show("map_length", lambda: m.map_length({}))
show("map_haskey", lambda: m.map_haskey({"a": 1}, "a"))
show("map_haskey no", lambda: m.map_haskey({"a": 1}, "b"))
show("map_haskey unhashable", lambda: m.map_haskey({"a": 1}, []))
show("map_haskey err", lambda: m.map_haskey(Mapping(), "err"))
show("map_haskey_s", lambda: m.map_haskey_s({"a": 1}, "a"))
show("map_haskey_s err", lambda: m.map_haskey_s(Mapping(), "err"))
show("map_haskey_we", lambda: m.map_haskey_we(Mapping(), "a"))
show("map_haskey_we no", lambda: m.map_haskey_we(Mapping(), "zz"))
show("map_haskey_we err", lambda: m.map_haskey_we(Mapping(), "err"))
show("map_haskey_we list", lambda: m.map_haskey_we([1], 0))
show("map_haskey_we list oob", lambda: m.map_haskey_we([1], 5))
show("map_haskey_s_we err", lambda: m.map_haskey_s_we(Mapping(), "err"))
show("map_keys", lambda: m.map_keys({"a": 1, "b": 2}))
show("map_values", lambda: m.map_values({"a": 1}))
show("map_items", lambda: m.map_items({"a": 1}))
show("map_keys Mapping", lambda: m.map_keys(Mapping()))
show("map_values Mapping", lambda: m.map_values(Mapping()))
show("map_items Mapping", lambda: m.map_items(Mapping()))
show("map_keys int", lambda: m.map_keys(5))
show("map_keys NULL", lambda: m.map_keys(N))
show("map_getitem_s", lambda: m.map_getitem_s({"a": 1}, "a"))
show("map_getitem_s missing", lambda: m.map_getitem_s({"a": 1}, "b"))
show("map_getitem_s NULL", lambda: m.map_getitem_s({"a": 1}, None))
d2 = {}
show("map_setitem_s", lambda: (m.map_setitem_s(d2, "k", 1), d2))
show("map_setitem_s NULL key", lambda: m.map_setitem_s(d2, None, 1))
show("map_setitem_s NULL value", lambda: m.map_setitem_s(d2, "k", N))
show("map_getoptitem", lambda: m.map_getoptitem({"a": 1}, "a"))
show("map_getoptitem missing", lambda: m.map_getoptitem({"a": 1}, "b"))
show("map_getoptitem unhashable", lambda: m.map_getoptitem({"a": 1}, []))
show("map_getoptitem Mapping err", lambda: m.map_getoptitem(Mapping(), "err"))
show("map_getoptitem Mapping missing", lambda: m.map_getoptitem(Mapping(), "zz"))
show("map_getoptitem list", lambda: m.map_getoptitem([1], 3))
show("map_getoptitem_s", lambda: m.map_getoptitem_s({"a": 1}, "a"))
show("map_getoptitem_s missing", lambda: m.map_getoptitem_s({"a": 1}, "b"))

print("== slices")
s = m.slice_new(1, 10, 2)
show("slice_new", lambda: s)
show("slice_new NULLs", lambda: m.slice_new(N, N, N))
show("slice_new objects", lambda: m.slice_new("a", None, 3.5))
show("slice_fields", lambda: m.slice_fields(slice(1, None, "x")))
show("slice_fields new", lambda: m.slice_fields(m.slice_new(N, 2, N)))
show("getindices", lambda: m.slice_getindices(slice(1, 8, 2), 5))
show("getindices neg", lambda: m.slice_getindices(slice(-2, None), 5))
show("getindices step0", lambda: m.slice_getindices(slice(None, None, 0), 5))
show("getindices nonint", lambda: m.slice_getindices(slice("a", None), 5))
show("getindicesex", lambda: m.slice_getindicesex(slice(1, 8, 2), 5))
show("getindicesex neg step", lambda: m.slice_getindicesex(slice(None, None, -1), 5))
show("getindicesex huge", lambda: m.slice_getindicesex(slice(-2 ** 70, 2 ** 70, 2 ** 70), 5))
show("getindicesex step0", lambda: m.slice_getindicesex(slice(None, None, 0), 5))
show("getindicesex nonint", lambda: m.slice_getindicesex(slice("a", None), 5))
show("unpack", lambda: m.slice_unpack(slice(None, None, None)))
show("unpack neg step", lambda: m.slice_unpack(slice(None, None, -2)))
show("unpack min step", lambda: m.slice_unpack(slice(None, None, -2 ** 70)))
show("unpack huge", lambda: m.slice_unpack(slice(-2 ** 70, 2 ** 70, 2 ** 70)))
show("unpack step0", lambda: m.slice_unpack(slice(None, None, 0)))
show("unpack nonint", lambda: m.slice_unpack(slice(1, "b")))
show("adjust", lambda: m.slice_adjust(10, -3, 100, 1))
show("adjust neg", lambda: m.slice_adjust(10, 100, -100, -2))
show("adjust empty", lambda: m.slice_adjust(10, 5, 2, 1))
show("type names", lambda: m.type_names())

print("== C-defined types")
so, mo = m.SeqOnly(), m.MapOnly()
show("SeqOnly checks", lambda: (m.seq_check(so), m.map_check(so), m.iter_check(so)))
show("MapOnly checks", lambda: (m.seq_check(mo), m.map_check(mo)))
show("SeqOnly size", lambda: (m.size(so), m.seq_size(so)))
show("SeqOnly map_size", lambda: m.map_size(so))
show("MapOnly size", lambda: (m.size(mo), m.map_size(mo)))
show("MapOnly seq_size", lambda: m.seq_size(mo))
show("SeqOnly getitem -1", lambda: m.seq_getitem(so, -1))
show("SeqOnly getitem 5", lambda: m.seq_getitem(so, 5))
show("SeqOnly getitem key", lambda: m.getitem(so, 1))
show("SeqOnly getitem str key", lambda: m.getitem(so, "x"))
show("SeqOnly slice", lambda: m.seq_getslice(so, 0, 1))
show("SeqOnly setitem -1", lambda: m.seq_setitem(so, -1, 7))
show("SeqOnly delitem -2", lambda: m.seq_delitem(so, -2))
show("SeqOnly contains", lambda: (m.seq_contains(so, 100), m.seq_contains(so, 5)))
show("SeqOnly index", lambda: m.seq_index(so, 200))
show("SeqOnly tuple", lambda: m.seq_tuple(so))
show("SeqOnly iter", lambda: list(m.getiter(so)))
show("MapOnly getitem", lambda: m.getitem(mo, "k"))
show("MapOnly seq_getitem", lambda: m.seq_getitem(mo, 0))
show("MapOnly slice", lambda: m.seq_getslice(mo, 1, 2))
show("MapOnly setslice", lambda: m.seq_setslice(mo, 1, 2, ()))
show("MapOnly delslice", lambda: m.seq_delslice(mo, 1, 2))
show("MapOnly setitem", lambda: m.setitem(mo, "k", 1))
show("MapOnly delitem", lambda: m.delitem(mo, "k"))
show("MapOnly seq_setitem", lambda: m.seq_setitem(mo, 0, 1))
show("MapOnly getoptitem", lambda: m.map_getoptitem(mo, "z"))
show("MapOnly iter", lambda: m.getiter(mo))
c1 = m.Counter()
show("Counter check", lambda: (m.iter_check(c1), m.getiter(c1) is c1))
show("Counter next", lambda: m.iter_next(c1))
show("Counter nextitem", lambda: m.iter_nextitem(c1))
show("Counter send None", lambda: m.iter_send(c1, None))
show("Counter send done", lambda: m.iter_send(c1, None))
show("Counter send value", lambda: m.iter_send(m.Counter(), 5))
show("Counter exhausted", lambda: (m.iter_next(c1), m.iter_nextitem(c1)))
show("Counter list", lambda: m.seq_list(m.Counter()))

print("== misc")
show("generic alias", lambda: m.generic_alias(list, int))
show("generic alias tuple", lambda: m.generic_alias(dict, (str, int)))
show("repr enter leave", lambda: m.repr_enter_leave([]))
gc.collect()
print("done")
