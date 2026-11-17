# tier: 3
# features: py315, traceback, attributeerror
# expect: stdout
# 3.15 traceback hints for method names borrowed from other languages.
import traceback
def hint(thunk):
    try:
        thunk()
    except Exception as exc:
        print(traceback.format_exception_only(exc)[-1].rstrip())
hint(lambda: [].push(1))
hint(lambda: [].concat([2]))
hint(lambda: [].addAll([2]))
hint(lambda: [].contains(1))
hint(lambda: [].add(1))
hint(lambda: frozenset().add(1))
hint(lambda: "s".toUpperCase())
hint(lambda: "s".toLowerCase())
hint(lambda: "s".trimStart())
hint(lambda: "s".trimEnd())
hint(lambda: {}.keySet())
hint(lambda: {}.entrySet())
hint(lambda: {}.entries())
hint(lambda: {}.putAll({}))
hint(lambda: {}.put(1, 2))
hint(lambda: (1,).append(2))
hint(lambda: (1,).extend([2]))
hint(lambda: (1,).insert(0, 2))
hint(lambda: (1,).remove(1))
hint(lambda: frozenset().remove(1))
hint(lambda: frozenset().discard(1))
hint(lambda: frozenset().update({1}))
hint(lambda: frozendict().update(a=1))
class MyList(list):
    pass
hint(lambda: MyList().push(1))
