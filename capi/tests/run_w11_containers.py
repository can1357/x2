import gc
import sys

sys.path.insert(0, sys.argv[1])
import w11_containers as m

N = m.NULL


def unraisable(info):
    print("unraisable:", info.err_msg, "|", type(info.exc_value).__name__, info.exc_value)


sys.unraisablehook = unraisable


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


class Payload:
    def __init__(self, n):
        self.n = n

    def __repr__(self):
        return f"Payload({self.n})"


class SubTuple(tuple):
    pass


class SubList(list):
    pass


class SubDict(dict):
    pass


class Unhashable:
    __hash__ = None


# tuples
show("tuple_new_filled 3", lambda: m.tuple_new_filled(3, "x"))
show("tuple_new_filled 0", lambda: m.tuple_new_filled(0, "x"))
show("tuple_new_null 4", lambda: m.tuple_new_null(4))
show("tuple_new_null -1", lambda: m.tuple_new_null(-1))
show("tuple_size", lambda: m.tuple_size((1, 2, 3)))
show("tuple_size sub", lambda: m.tuple_size(SubTuple((1, 2))))
show("tuple_size list", lambda: m.tuple_size([1]))
show("tuple_getitem", lambda: m.tuple_getitem((1, 2.5, "c"), 1))
show("tuple_getitem -1", lambda: m.tuple_getitem((1, 2), -1))
show("tuple_getitem 2", lambda: m.tuple_getitem((1, 2), 2))
show("tuple_getitem list", lambda: m.tuple_getitem([1, 2], 0))
show("tuple_setitem_fresh", lambda: m.tuple_setitem_fresh((1, 2, 3), 1, "new"))
show("tuple_setitem_fresh index", lambda: m.tuple_setitem_fresh((1, 2), 5, "new"))
show("tuple_setitem_fresh neg", lambda: m.tuple_setitem_fresh((1, 2), -1, "new"))
show("tuple_setitem_fresh list", lambda: m.tuple_setitem_fresh([1, 2], 0, "new"))
show("tuple_setitem_shared", lambda: m.tuple_setitem_shared((1, 2), 0, "x"))
show("tuple_getslice", lambda: m.tuple_getslice((0, 1, 2, 3, 4), 1, 3))
show("tuple_getslice clamp", lambda: m.tuple_getslice((0, 1, 2, 3, 4), -5, 99))
show("tuple_getslice whole", lambda: m.tuple_getslice((0, 1, 2), 0, 3))
show("tuple_getslice whole sub", lambda: m.tuple_getslice(SubTuple((0, 1, 2)), 0, 3))
show("tuple_getslice empty", lambda: m.tuple_getslice((0, 1, 2), 2, 1))
show("tuple_getslice list", lambda: m.tuple_getslice([0, 1], 0, 1))
show("tuple_pack3", lambda: m.tuple_pack3(1, "two", 3.0))
show("tuple_fromarray", lambda: m.tuple_fromarray([1, (2,), "three"]))
show("tuple_fromarray empty", lambda: m.tuple_fromarray([]))
show("tuple_resize grow", lambda: m.tuple_resize((1, 2), 4))
show("tuple_resize shrink", lambda: m.tuple_resize((1, 2, 3, 4), 2))
show("tuple_resize zero", lambda: m.tuple_resize((1, 2, 3), 0))
show("tuple_resize from empty", lambda: m.tuple_resize((), 2))
show("tuple_resize shared", lambda: m.tuple_resize_shared((1, 2)))
show("tuple_resize list", lambda: m.tuple_resize_shared([1, 2]))
deep = ()
for i in range(100000):
    deep = (deep, i)
show("tuple_nested deep", lambda: m.tuple_nested(deep)[0])
del deep

# struct sequences
p = m.structseq_make(1, 2.5, "z", "hidden")
show("Point", lambda: p)
show("Point fields", lambda: (p.x, p.y, p[2], p.label, len(p), type(p).__name__,
                              type(p).__module__, type(p).n_fields,
                              type(p).n_sequence_fields, type(p).n_unnamed_fields))
show("Point items", lambda: m.structseq_items(p))
show("Point match_args", lambda: type(p).__match_args__)
show("Point doc", lambda: type(p).__doc__)
show("Point isinstance", lambda: isinstance(p, tuple))
show("Point reduce", lambda: p.__reduce__())
show("Point new", lambda: type(p)((1, 2, 3)))
show("Point new hidden", lambda: type(p)((1, 2, 3, "h")).label)
show("Point new short", lambda: type(p)((1, 2)))
show("Pair", lambda: m.structseq_pair("a", ["b"]))
show("Pair type", lambda: (m.Pair.__name__, m.Pair.__module__, m.Pair.n_fields,
                           m.Pair.__doc__))
show("unnamed field", lambda: m.structseq_unnamed())

# lists
show("list_new_items 3", lambda: m.list_new_items(3))
show("list_new_items 0", lambda: m.list_new_items(0))
show("list_new_items -1", lambda: m.list_new_items(-1))
show("list_size", lambda: m.list_size([1, 2, 3]))
show("list_size sub", lambda: m.list_size(SubList([1])))
show("list_size tuple", lambda: m.list_size((1,)))
show("list_getitem", lambda: m.list_getitem([1, 2.5, "c"], 1))
show("list_getitem -1", lambda: m.list_getitem([1], -1))
show("list_getitem 1", lambda: m.list_getitem([1], 1))
show("list_getitem tuple", lambda: m.list_getitem((1,), 0))
show("list_getitemref", lambda: m.list_getitemref([1, 2.5], 1))
show("list_getitemref 5", lambda: m.list_getitemref([1], 5))
show("list_getitemref tuple", lambda: m.list_getitemref((1,), 0))
l = [1, 2, 3]
show("list_setitem", lambda: (m.list_setitem(l, 1, "two"), l))
show("list_setitem index", lambda: m.list_setitem(l, 3, "x"))
show("list_setitem neg", lambda: m.list_setitem(l, -1, "x"))
show("list_setitem tuple", lambda: m.list_setitem((1,), 0, "x"))
l = [1, 2, 3]
show("list_insert", lambda: (m.list_insert(l, 1, "a"), m.list_insert(l, -1, "b"),
                             m.list_insert(l, 100, "c"), m.list_insert(l, -100, "d"), l))
show("list_insert tuple", lambda: m.list_insert((1,), 0, 1))
show("list_append", lambda: (m.list_append(l, 9), l[-1]))
show("list_append tuple", lambda: m.list_append((1,), 1))
show("list_append sub", lambda: (lambda s: (m.list_append(s, 2), s))(SubList([1])))
l = list(range(6))
show("list_getslice", lambda: m.list_getslice(l, 1, 4))
show("list_getslice clamp", lambda: m.list_getslice(l, -3, 100))
show("list_getslice reversed", lambda: m.list_getslice(l, 4, 1))
show("list_getslice tuple", lambda: m.list_getslice((1,), 0, 1))
show("list_setslice", lambda: (m.list_setslice(l, 1, 3, ["a", "b", "c"]), l))
show("list_setslice del", lambda: (m.list_setslice(l, 0, 2, N), l))
show("list_setslice neg", lambda: (m.list_setslice(l, -2, 1, ["z"]), l))
show("list_setslice iter", lambda: (m.list_setslice(l, 0, 0, iter((7, 8))), l))
show("list_setslice bad", lambda: m.list_setslice(l, 0, 1, 5))
show("list_setslice tuple", lambda: m.list_setslice((1,), 0, 1, []))
l = [3, 1, 2]
show("list_sort", lambda: (m.list_sort(l), l))
show("list_sort mixed", lambda: m.list_sort([1, "a"]))
show("list_sort tuple", lambda: m.list_sort((1,)))
show("list_reverse", lambda: (m.list_reverse(l), l))
show("list_reverse tuple", lambda: m.list_reverse((1,)))
show("list_astuple", lambda: m.list_astuple([1, [2]]))
show("list_astuple tuple", lambda: m.list_astuple((1,)))
show("list_extend", lambda: (m.list_extend(l, range(2)), l))
show("list_extend bad", lambda: m.list_extend(l, 5))
show("list_extend tuple", lambda: m.list_extend((1,), [1]))
show("list_clear", lambda: (m.list_clear(l), l))
show("list_clear tuple", lambda: m.list_clear((1,)))
l = [Payload(1), Payload(2)]
show("list SET_ITEM old", lambda: (m.list_set_item_macro(l, 0, Payload(9)), l))

# dicts
d = {"a": 1, 2: "b", (3,): [3], 4.5: 4.5}
show("dict_getitem", lambda: m.dict_getitem(d, "a"))
show("dict_getitem missing", lambda: m.dict_getitem(d, "zz"))
show("dict_getitem unhashable", lambda: m.dict_getitem(d, []))
show("dict_getitem list", lambda: m.dict_getitem([], "a"))
show("dict_getitemwitherror", lambda: m.dict_getitemwitherror(d, (3,)))
show("dict_getitemwitherror missing", lambda: m.dict_getitemwitherror(d, "zz"))
show("dict_getitemwitherror unhashable", lambda: m.dict_getitemwitherror(d, []))
show("dict_getitemwitherror list", lambda: m.dict_getitemwitherror([], "a"))
show("dict_getitemref", lambda: m.dict_getitemref(d, 4.5))
show("dict_getitemref missing", lambda: m.dict_getitemref(d, "zz"))
show("dict_getitemref unhashable", lambda: m.dict_getitemref(d, []))
show("dict_getitemref list", lambda: m.dict_getitemref([], "a"))
show("dict_getitemstring", lambda: m.dict_getitemstring(d, "a"))
show("dict_getitemstring missing", lambda: m.dict_getitemstring(d, "q"))
show("dict_getitemstring bad utf8", lambda: m.dict_getitemstring(d, "\udc80"))
show("dict_getitemstringref", lambda: m.dict_getitemstringref(d, "a"))
show("dict_getitemstringref missing", lambda: m.dict_getitemstringref(d, "q"))
show("dict_knownhash", lambda: m.dict_knownhash(d, 2))
show("dict_knownhash missing", lambda: m.dict_knownhash(d, 99))
show("dict_knownhash list", lambda: m.dict_knownhash([], 1))
show("dict_getitem sub missing", lambda: m.dict_getitem(SubDict(a=1), "zz"))
e = {}
show("dict_setitem", lambda: (m.dict_setitem(e, "k", 1), e))
show("dict_setitem unhashable", lambda: m.dict_setitem(e, [], 1))
show("dict_setitem list", lambda: m.dict_setitem([], "k", 1))
show("dict_setitemstring", lambda: (m.dict_setitemstring(e, "s", 2), e))
show("dict_delitem", lambda: (m.dict_delitem(e, "k"), e))
show("dict_delitem missing", lambda: m.dict_delitem(e, "k"))
show("dict_delitem unhashable", lambda: m.dict_delitem(e, []))
show("dict_delitem list", lambda: m.dict_delitem([], "k"))
show("dict_delitemstring", lambda: (m.dict_delitemstring(e, "s"), e))
show("dict_delitemstring missing", lambda: m.dict_delitemstring(e, "s"))
show("dict_contains", lambda: (m.dict_contains(d, "a"), m.dict_contains(d, "q")))
show("dict_contains unhashable", lambda: m.dict_contains(d, []))
show("dict_contains list", lambda: m.dict_contains([], "a"))
show("dict_containsstring", lambda: (m.dict_containsstring(d, "a"),
                                     m.dict_containsstring(d, "q")))
show("dict_size", lambda: m.dict_size(d))
show("dict_size list", lambda: m.dict_size([]))
show("dict_clear", lambda: (lambda c: (m.dict_clear(c), c))({"x": 1}))
show("dict_clear list", lambda: m.dict_clear([1]))
show("dict_next", lambda: m.dict_next({"a": 1.5, "b": 2**70, "c": "s", 4: (4,)}))
show("dict_next empty", lambda: m.dict_next({}))
deleted = {i: i * 0.5 for i in range(6)}
del deleted[1], deleted[3]
show("dict_next holes", lambda: m.dict_next(deleted))
show("dict_next_null", lambda: m.dict_next_null({1: 2, 3: 4}))
show("dict_next_null list", lambda: m.dict_next_null([1]))
show("dict_keys", lambda: m.dict_keys(d))
show("dict_values", lambda: m.dict_values(d))
show("dict_items", lambda: m.dict_items(d))
show("dict_keys list", lambda: m.dict_keys([]))
show("dict_values list", lambda: m.dict_values([]))
show("dict_items list", lambda: m.dict_items([]))
show("dict_copy", lambda: m.dict_copy(d))
show("dict_copy sub", lambda: type(m.dict_copy(SubDict(a=1))).__name__)
show("dict_copy list", lambda: m.dict_copy([]))
u = {"a": 1}
show("dict_update", lambda: (m.dict_update(u, {"a": 2, "b": 3}), u))
show("dict_update mapping", lambda: (m.dict_update(u, SubDict(c=4)), u))
show("dict_update pairs", lambda: m.dict_update(u, [("x", 1)]))
show("dict_update bad", lambda: m.dict_update(u, 5))
show("dict_update list", lambda: m.dict_update([], {}))
u = {"a": 1}
show("dict_merge override", lambda: (m.dict_merge(u, {"a": 2, "b": 3}, 1), u))
show("dict_merge keep", lambda: (m.dict_merge(u, {"a": 9, "c": 4}, 0), u))


class Mapping:
    def keys(self):
        return ["k1", "a"]

    def __getitem__(self, key):
        return key.upper()


show("dict_merge mapping keep", lambda: (m.dict_merge(u, Mapping(), 0), u))
show("dict_merge mapping override", lambda: (m.dict_merge(u, Mapping(), 1), u))
show("dict_merge bad", lambda: m.dict_merge(u, 5, 1))
u = {"a": 1}
show("dict_mergefromseq2", lambda: (m.dict_mergefromseq2(u, [("a", 2), ["b", 3]], 1), u))
show("dict_mergefromseq2 keep", lambda: (m.dict_mergefromseq2(u, [("a", 9), ("c", 4)], 0), u))
show("dict_mergefromseq2 bad elem", lambda: m.dict_mergefromseq2(u, [("a", 1), 5], 1))
show("dict_mergefromseq2 bad len", lambda: m.dict_mergefromseq2(u, [("a", 1, 2)], 1))
show("dict_mergefromseq2 not iterable", lambda: m.dict_mergefromseq2(u, 5, 1))
show("dict_mergefromseq2 str pair", lambda: (m.dict_mergefromseq2(u, ["xy"], 1), u))
s = {"a": 1}
show("dict_setdefault", lambda: (m.dict_setdefault(s, "a", 2), m.dict_setdefault(s, "b", 3), s))
show("dict_setdefault unhashable", lambda: m.dict_setdefault(s, [], 1))
show("dict_setdefault list", lambda: m.dict_setdefault([], 1, 1))
show("dict_setdefaultref", lambda: (m.dict_setdefaultref(s, "a", 5),
                                    m.dict_setdefaultref(s, "c", 6), s))
show("dict_setdefaultref list", lambda: m.dict_setdefaultref([], 1, 1))
s = {"a": 1, "b": 2}
show("dict_pop", lambda: (m.dict_pop(s, "a"), m.dict_pop(s, "a"), s))
show("dict_pop unhashable", lambda: m.dict_pop(s, []))
show("dict_pop list", lambda: m.dict_pop([], 1))
show("dict_popstring", lambda: (m.dict_popstring(s, "b"), m.dict_popstring(s, "b"), s))
show("dict_presized", lambda: m.dict_presized(100))
show("frozendict_new", lambda: m.frozendict_new({"a": 1}))
show("frozendict_new pairs", lambda: m.frozendict_new([("b", 2)]))
show("frozendict_new NULL", lambda: m.frozendict_new(N))
show("frozendict_new bad", lambda: m.frozendict_new(5))
show("dict_checks", lambda: [m.dict_checks(x) for x in ({}, SubDict(), frozendict(), [])])
show("dict_watch_events", lambda: m.dict_watch_events({"pre": 0}))
show("dict_watch_errors list", lambda: m.dict_watch_errors([], 0))
show("dict_watch_errors id", lambda: m.dict_watch_errors({}, 8))
show("dict_watch_errors neg", lambda: m.dict_watch_errors({}, -1))
show("dict_watch_errors unset", lambda: m.dict_watch_errors({}, 5))

# sets
show("set_new", lambda: sorted(m.set_new([3, 1, 3])))
show("set_new NULL", lambda: m.set_new(N))
show("set_new bad", lambda: m.set_new(5))
show("set_new unhashable", lambda: m.set_new([[1]]))
show("frozenset_new", lambda: sorted(m.frozenset_new("aba")))
show("frozenset_new NULL", lambda: m.frozenset_new(N))
show("frozenset_new bad", lambda: m.frozenset_new(5))
st = {1}
show("set_add", lambda: (m.set_add(st, 2), sorted(st)))
show("set_add unhashable", lambda: m.set_add(st, []))
show("frozenset_fill", lambda: m.frozenset_fill("k"))
show("set_add list", lambda: m.set_add([], 1))
show("set_discard", lambda: (m.set_discard(st, 1), m.set_discard(st, 7), sorted(st)))
show("set_discard unhashable", lambda: m.set_discard(st, []))
show("set_discard set key", lambda: m.set_discard(st, {1}))
show("set_discard frozenset", lambda: m.set_discard(frozenset([1]), 1))
show("set_contains", lambda: (m.set_contains(st, 2), m.set_contains(frozenset([5]), 5),
                              m.set_contains(st, 9)))
show("set_contains unhashable", lambda: m.set_contains(st, []))
show("set_contains set key", lambda: m.set_contains({frozenset([1])}, {1}))
show("set_contains list", lambda: m.set_contains([], 1))
show("set_pop", lambda: (m.set_pop({4}), m.set_pop(set())))
show("set_pop frozenset", lambda: m.set_pop(frozenset([1])))
show("set_clear", lambda: (lambda c: (m.set_clear(c), c))({1, 2}))
show("set_clear frozenset", lambda: m.set_clear(frozenset([1])))
show("_PySet_Update", lambda: (lambda s: (m.set_update(s, [3, 1, (2,)]), sorted(s, key=repr)))({1}))
show("_PySet_Update iterator", lambda: (lambda s: (m.set_update(s, iter("ab")), sorted(s)))(set()))
show("_PySet_Update frozenset", lambda: m.set_update(frozenset(), [1]))
show("_PySet_Update unhashable", lambda: m.set_update(set(), [[]]))
show("set_size", lambda: (m.set_size({1, 2}), m.set_size(frozenset())))
show("set_size list", lambda: m.set_size([]))
show("set_checks", lambda: [m.set_checks(x) for x in (set(), frozenset(), [])])

# cells
show("cell_roundtrip", lambda: m.cell_roundtrip(Payload(5)))
show("cell_roundtrip empty", lambda: m.cell_roundtrip(N))
show("cell_errors", lambda: m.cell_errors([1]))


def outer():
    value = 7

    def inner():
        return value

    return inner


show("cell_of_closure", lambda: m.cell_of_closure(outer()))

# borrowed-reference survival
show("survive_list", lambda: m.survive_list())
show("survive_dict", lambda: m.survive_dict())
show("survive_tuple", lambda: m.survive_tuple((1.25, Payload(4), 2**80)))
for _ in range(3):
    gc.collect()
show("survive_list again", lambda: m.survive_list())
