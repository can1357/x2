# RUN: --jit=off --baseline=off --gc-verify %s

from backings import backings
mapping, members = backings()
hash_calls = equal_calls = 0

class Key:
    def __hash__(self):
        global hash_calls
        hash_calls += 1
        return 8125

    def __eq__(self, other):
        global equal_calls
        equal_calls += 1
        return isinstance(other, Key)

left, right = Key(), Key()
assert mapping.set(left, 7, "ignored") is mapping
hash_calls = equal_calls = 0
assert mapping.delete(right, "ignored") is False
assert mapping.get(left) == 7 and mapping.delete(left) is True
assert (hash_calls, equal_calls) == (0, 0)
assert members.add(left) is members
hash_calls = equal_calls = 0
assert members.add(right, "ignored") is members and members.size == 2
assert members.has(left) is True and members.has(right) is True
assert (hash_calls, equal_calls) == (0, 0)
# STDOUT: collection interop ok
print("collection interop ok")
