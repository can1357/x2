# tier: 4
# features: generators, yield_from, jit
# expect: stdout
# A generator calling next() on itself mid-way through a hot consumer loop.


def run(n, at):
    def body():
        for i in range(n):
            if i == at:
                try:
                    next(me)
                except ValueError as error:
                    yield str(error)
                    continue
            yield i

    me = body()
    total = 0
    message = None
    for value in me:
        if isinstance(value, str):
            message = value
        else:
            total += value
    print("reentrant", total, message, me.gi_running, me.gi_frame is None)


run(30_000, 17_000)
run(30_000, 2)
