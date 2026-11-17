# tier: 4
# features: generators, builtins, exceptions
# expect: stdout
def gen(fail_at):
    for i in range(5):
        if i == fail_at:
            raise ValueError(f"fail at {i}")
        print("yield", i)
        yield i

for consumer in [list, tuple, sorted, sum, min, max, any, all, set, len]:
    try:
        result = consumer(gen(2)) if consumer is not len else len(list(gen(2)))
        print(consumer.__name__, result)
    except ValueError as error:
        print(consumer.__name__, "ValueError:", error)
print(any(gen(9)), all(x < 1 for x in gen(9)))
