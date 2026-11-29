# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: jit_str_calls_shape.py.out

# One loop per fused group: `sep.join(s.split(old))` and `len(s.encode())`/`len(s.encode("utf-8"))`.


def split_join(n):
    s = "alpha,beta,gamma,delta"
    old = ","
    sep = " | "
    total = 0
    for i in range(n):
        total += len(sep.join(s.split(old)))
    return total


def encoded(n):
    texts = ["caf\xe9 \u20ac", "plain ascii", "\U0001f600!"]
    total = 0
    for i in range(n):
        t = texts[i % 3]
        total += len(t.encode()) + len(t.encode("utf-8"))
    return total


print(split_join(3000), encoded(3000))
