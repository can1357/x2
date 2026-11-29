# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s

def values():
    for i in range(500):
        sent = yield i
        assert sent is None
it = values()
# STDOUT: 124750 True
print(sum(it), next(it, None) is None)
