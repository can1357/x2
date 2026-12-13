# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s

# Indices that fall as a counter rises (`seq[last - i]`): a loop trace checks the first index
# and, once before the loop, that the counter's limit keeps the last one nonnegative. Python
# reads from the end at a negative index, which such a loop reaches when its limit passes
# `last + 1`. Values are CPython's.


def backwards(seq, start, stop, last):
    total = 0
    i = start
    while i < stop:
        total = total * 3 + seq[last - i] & 0xFFFFFFF
        i += 1
    return total


def backwards_by_two(seq, start, stop, last):
    total = 0
    i = start
    while i < stop:
        total += seq[last - i - 1] * i
        i += 2
    return total


items = [(k * 7919) % 1000 for k in range(300)]
data = bytes((k * 31) & 255 for k in range(300))
digest = 0
for rnd in range(40):
    last = 299 - rnd % 3
    start = rnd % 5
    stop = last + 1 - rnd % 7 if rnd < 30 else last + 1 + rnd % 4
    for seq in (items, data):
        digest = (digest * 31 + backwards(seq, start, stop, last)) % 1000000007
        digest = (digest * 31 + backwards_by_two(seq, start, stop, last)) % 1000000007
print(digest)

# Past the start of a short sequence the index wraps more than once: an IndexError.
try:
    print(backwards(items[:5], 0, 20, 4))
except IndexError as error:
    print("IndexError", error)

# STDOUT: 308026670
# STDOUT: IndexError list index out of range
