# tier: 3
# features: raise
# expect: stdout
import traceback


def native_raises(n):
    lookup = {0: 3, 2: 5}
    seen = set()
    total = 0
    for i in range(n):
        try:
            total += lookup[i % 4]
        except KeyError as error:
            frames = traceback.extract_tb(error.__traceback__)
            seen.add(("KeyError", error.args, len(frames), frames[0].line))
        iterator = iter((i % 5,))
        while True:
            try:
                total += next(iterator)
            except StopIteration as stop:
                frames = traceback.extract_tb(stop.__traceback__)
                seen.add(("StopIteration", stop.args, len(frames), frames[0].line,
                          stop.__context__ is None))
                break
    return total, sorted(seen, key=repr)


print(native_raises(3000))
