# tier: 6
# features: collections, array
# expect: stdout
# array.array is a registered MutableSequence
# (test_collections.test_MutableSequence).
import array
import collections.abc

print(issubclass(array.array, collections.abc.MutableSequence))
print(isinstance(array.array("b"), collections.abc.Sequence))
print(issubclass(array.array, collections.abc.MutableSet))
print(collections.abc.MutableSequence.__subclasshook__(array.array))
