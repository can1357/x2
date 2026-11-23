# tier: 6
# features: code
# expect: stdout

from _wire import run_calls


def collect(functions):
    return [function(10) for function in functions] + [functions[0](20)]


# Distinct code objects and constants, not many closures sharing one __code__.
functions = [eval(f'lambda x: x + {n}') for n in range(80)]
assert len({function.__code__.co_consts for function in functions}) == 80
run_calls((collect, (functions,), {}, None))
