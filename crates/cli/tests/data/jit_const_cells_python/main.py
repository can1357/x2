# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --jit-hotloop=3 %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 %s
# RUN: --jit=on --jit-stress %s
# STDOUT: const cells ok

# A loop trace holds the `const` binding's contents as a constant; a store into the cell
# from Python (outside the bytecode) must reach every later run.
import const_user as user

for _ in range(30):
    assert user.weighted(100) == 3 * 4950
cell = dict(zip(user.reader.__code__.co_freevars, user.reader.__closure__))["factor"]
cell.cell_contents = 5
for _ in range(30):
    assert user.weighted(100) == 5 * 4950, user.weighted(100)
assert user.reader() == 5
print("const cells ok")
