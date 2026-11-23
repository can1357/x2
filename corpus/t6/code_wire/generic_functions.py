# tier: 6
# features: code
# expect: stdout

from _wire import run_calls


def make_generic(value):
    def echo[T](item: T) -> T:
        return T.__name__, item

    return echo.__type_params__[0].__name__, echo(value)


run_calls((make_generic, ('value',), {}, None))
