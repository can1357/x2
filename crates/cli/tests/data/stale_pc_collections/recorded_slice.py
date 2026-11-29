# RUN: --gc-verify --jit=on --jit-hotloop=3 --baseline=off %s
# ENV: X2_JIT_TRACEMAX=0

# The recorder may allocate its constant slice before BUILD_SLICE has run. Every
# allocation from here on collects (`--gc-stress` would also collect through start-up).
import gc
gc.set_threshold(1)

def siter1():
    s = "banana" * 1
    cnt = 0
    for rep in range(8):
        for ch in s[::-1]:
            cnt = (cnt * 31 + ord(ch)) % 1000003
        for ch in s:
            if ch == ' ':
                continue
            if ch == 'Z':
                break
            cnt += 1
        else:
            cnt += 7
        it = iter(s)
        for ch in it:
            if ch == ' ':
                break
            cnt += ord(ch) % 11
        rest = ''.join(it)
        tail = next(it, None)
        cnt += len(list(it))
    return cnt
# STDOUT: 570721
print(siter1())
