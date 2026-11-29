# RUN: --gc-stress --gc-verify --jit=on --jit-hotloop=3 --baseline=off %s
# ENV: X2_JIT_TRACEMAX=0
# STDOUT: recorded_slice.py.out

# The recorder may allocate its constant slice before BUILD_SLICE has run.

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
print(siter1())
