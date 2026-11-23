# tier: 6
# features: code
# expect: stdout

from _wire import run_calls


def guarded(divisor):
    trace = ['start']
    try:
        trace.append(12 // divisor)
    except ZeroDivisionError:
        trace.append('zero')
    finally:
        trace.append('finally')
    return trace


def containers(count):
    squares = {x: x * x for x in range(count) if x % 2}
    labels = {'squares': squares, 'even': [x for x in range(count) if x % 2 == 0]}
    return labels, sorted({count, count - 1, 0} | {x * 2 for x in squares})


def classify(value):
    match value:
        case int(number):
            return 'integer', number
        case complex(real=real, imag=imag):
            return 'complex', real, imag
        case {'kind': 'point', 'x': x, **rest}:
            return 'mapping', x, rest
        case _:
            return 'other', value


run_calls(
    (guarded, (3,), {}, None),
    (guarded, (0,), {}, None),
    (containers, (6,), {}, None),
    (classify, (7,), {}, None),
    (classify, (2 + 3j,), {}, None),
    (classify, ({'kind': 'point', 'x': 4, 'y': 5},), {}, None),
    (classify, ('?',), {}, None),
)
