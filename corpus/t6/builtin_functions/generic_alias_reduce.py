# tier: 6
# features: builtins, pickle
# expect: stdout
# types.GenericAlias.__reduce__, plain and starred, and pickling aliases.
import copy
import pickle

alias = list[int]
print(alias.__reduce__())
print(pickle.loads(pickle.dumps(alias)), copy.deepcopy(dict[str, list[int]]))
starred = next(iter(tuple[int, str]))
func, (it,) = starred.__reduce__()
print(func is next, next(it))
print(pickle.loads(pickle.dumps(starred)))
