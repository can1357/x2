# tier: 6
# features: frozendict, hash, recursion
# expect: stdout
# Hashing a frozendict nested through its values raises RecursionError
# instead of overflowing the stack (test_dict.test_hash_deeply_nested).
fd = frozendict({0: 0})
for _ in range(500_000):
    fd = frozendict({0: fd})
try:
    print(hash(fd) == 0)
except RecursionError as error:
    print("RecursionError", str(error).endswith("while hashing a frozendict"))

shallow = frozendict({0: frozendict({1: frozendict({2: 3})})})
print(hash(shallow) == hash(frozendict({0: frozendict({1: frozendict({2: 3})})})))
