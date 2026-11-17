# tier: 7
# features: program, generators, jit
# expect: stdout
# Native consumers fed by generators, run often enough for the JIT to compile the generator
# loops: results and exceptions must match the interpreter exactly.


def squares(n):
    for i in range(n):
        yield i * i


def floats(n):
    for i in range(n):
        yield i * 0.1


class Boom(Exception):
    pass


def failing(n, at):
    for i in range(n):
        if i == at:
            raise Boom(i)
        yield i


closed = []


def tracked(n):
    try:
        for i in range(n):
            yield i
    finally:
        closed.append(n)


def run():
    total = 0
    for k in range(60):
        n = 20 + k % 7
        total += sum(squares(n))
        total += sum(x for x in range(n) if x % 3)
        total += int(sum(floats(n)) * 1000)
        total += len(list(squares(n))) + len(tuple(squares(n)))
        total += len(set(i % 5 for i in range(n)))
        total += len(dict((i, i * 2) for i in range(n)))
        total += min(squares(n)) + max(squares(n))
        total += sorted(i * 7 % n for i in range(n))[n // 2]
        total += len("".join(str(i) for i in range(n)))
        total += any(x > 50 for x in squares(n))
        total += all(x < 1000 for x in squares(n))
        total += sum(sum(j for j in range(i)) for i in range(n))
        total += sum(x + 1 for x in squares(n))
    print("total", total)

    # Early stop: any/all stop the feed, the generator stays suspended until closed.
    del closed[:]
    stopped = 0
    for k in range(40):
        gen = tracked(10 + k)
        stopped += any(x == 3 for x in gen)
        stopped += next(gen)
        gen.close()
        gen = tracked(10 + k)
        stopped += all(x < 2 for x in gen)
        stopped += next(gen)
        gen.close()
    print("closed", stopped, len(closed), closed[:4])

    # A generator raising mid-way inside a consumer.
    caught = 0
    for k in range(40):
        try:
            sum(failing(30, 10 + k % 5))
        except Boom as error:
            caught += error.args[0]
    print("generator raised", caught)

    # A consumer raising mid-way (str items into sum).
    errors = 0
    for k in range(40):
        try:
            sum((i if i < 15 else "x") for i in range(20 + k % 3))
        except TypeError as error:
            errors += 1
            message = str(error)
    print("consumer raised", errors, message)

    # The same generator object first fed, then iterated by a for loop, and the reverse.
    mixed = 0
    for k in range(40):
        gen = squares(30)
        first = next(gen)
        mixed += first + sum(x for x, _ in zip(gen, range(10)))
        for x in gen:
            mixed += x
        gen = squares(30)
        for x in gen:
            mixed += x
            if x > 100:
                break
        mixed += sum(gen)
    print("mixed", mixed)


run()
