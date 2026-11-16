# tier: 1
# features: sets, set
# expect: stdout
s = {1, 2}
s.add(2)
s.update([3, 4])
s.discard(9)
s.remove(1)
print(sorted(s))
s.intersection_update([2, 3])
s.symmetric_difference_update([3, 5])
print(sorted(s))
s.difference_update([2])
print(sorted(s))
