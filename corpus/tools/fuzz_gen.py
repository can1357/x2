"""A seeded, bounded Python grammar for differential fuzzing.

Levels are cumulative: 1 scalars/control flow; 2 containers/text; 3 calls and
closures; 4 classes/protocols; 5 caught errors; 6 generators/iterators. Each
program contains a production from every enabled level and 20–80 source lines.
Only the generator uses randomness; generated programs need no imports or seed.
"""

import random


INTEGERS = (0, 1, -1, 2, -7, 2**46 - 1, 2**46, 2**46 + 1,
            -2**46, -2**46 - 1, 2**63 - 1, 2**63, -2**63 - 1,
            2**64 + 1, 2**80 + 17, -2**96)
STRINGS = ("", "abc", "a b", "héλ", "a\nb", "banana", "\x00x")


class Grammar:
    """Generate typed expressions and independently bounded statement blocks."""

    def __init__(self, seed: int):
        self.rng = random.Random(seed)
        self.serial = 0

    def integer(self, depth: int = 2) -> str:
        """An integer expression with bounded size and no exceptional operands."""
        if depth == 0 or self.rng.randrange(3) == 0:
            return repr(self.rng.choice(INTEGERS))
        left = self.integer(depth - 1)
        op = self.rng.choice(("+", "-", "*", "//", "%", "&", "|", "^", "<<", ">>"))
        right = str(self.rng.randint(1, 7)) if op in ("//", "%", "<<", ">>") else self.integer(depth - 1)
        return f"({left} {op} {right})"

    def scalar(self) -> str:
        """A printable scalar expression selected from the four base types."""
        kind = self.rng.randrange(4)
        if kind == 0:
            return self.integer()
        if kind == 1:
            left = self.rng.choice(("0.0", "-0.0", "0.5", "-2.75", "1e20", "1e-20"))
            return f"({left} {self.rng.choice(('+', '-', '*', '/'))} {self.rng.randint(1, 9)}.0)"
        if kind == 2:
            op = self.rng.choice(("<", "<=", "==", "!=", ">", ">="))
            return f"(not ({self.integer(1)} {op} {self.integer(1)}) or False)"
        text = repr(self.rng.choice(STRINGS))
        return f"({text} * {self.rng.randrange(4)} + {repr(self.rng.choice(STRINGS))})"

    def block(self, level: int) -> list[str]:
        """Expand one level-specific statement production with fresh local names."""
        self.serial += 1
        name = f"v{self.serial}"
        n = self.rng.randint(1, 5)
        value = self.integer(1)
        variant = self.rng.randrange(4)
        if level == 1:
            if variant == 0:
                text = f"""{name} = {value}
if {name} {self.rng.choice(('<', '>=', '!=', '=='))} {self.integer(0)}:
    print('if', {name}, {self.scalar()})
else:
    print('else', {name}, {self.scalar()})"""
            elif variant == 1:
                text = f"""{name} = 0
while {name} < {n}:
    print('while', {name}, {value} + {name})
    {name} += 1
print('done', {name})"""
            elif variant == 2:
                text = f"""{name} = {value}
for i{self.serial} in range({-n}, {n}, {self.rng.randint(1, 3)}):
    {name} += i{self.serial}
    print('for', i{self.serial}, {name})
print('sum', {name})"""
            else:
                text = f"""{name} = {self.scalar()}
print('scalar', {name})
print('compare', {value} < {self.integer(0)}, {value} == float({value}))"""
        elif level == 2:
            if variant == 0:
                text = f"""{name} = [{self.integer(0)}, {value}, {n}, -1]
{name}.append({n + 1})
{name}[1] = {n}
print('list', {name}, {name}[{self.rng.choice(('', '1', '-3'))}::{self.rng.choice((-2, -1, 1, 2))}])
print('tuple', tuple({name}), tuple({name})[-2:])"""
            elif variant == 1:
                text = f"""{name} = {{'a': {value}, 'b': {n}}}
{name}['c'] = {n + 1}
{name}['a'] += 1
print('dict', {name}, {name}.get('absent', -1))
print('items', list({name}.items()), list({name}.values()))"""
            elif variant == 2:
                text = f"""{name} = {repr(self.rng.choice(STRINGS))}
print('text', {name}.upper(), {name}.replace('a', 'xy'), {name}.split('b'))
print('slice', {name}[::-1], {name}[1:4])
print(f'text={{len({name}):03d}}:{{{name}!r}}:{{{n} / 3:.3f}}')"""
            else:
                text = f"""{name} = [j * {n} for j in range({n + 2}) if j % 2 == 0]
print('comp', {name})
print('dictcomp', {{j: j + {n} for j in range({n})}})
print('nested', [(a, b) for a in range(2) for b in range({n})])"""
        elif level == 3:
            if variant == 0:
                text = f"""def {name}(a, b={n}, *args, scale=2, **kwargs):
    print('bind', a, b, args, scale, kwargs)
    return (a + b + sum(args) + sum(kwargs.values())) * scale
print('call', {name}({n}), {name}(b={n + 1}, a=3))
print('unpack', {name}(*({n}, 2, 3), **{{'scale': 3, 'extra': 4}}))"""
            elif variant == 1:
                text = f"""def {name}(start={n}):
    value = start
    def inner(delta=1):
        nonlocal value
        value += delta
        print('cell', value)
        return value
    return inner
c{self.serial} = {name}()
print('closure', c{self.serial}(), c{self.serial}(2), c{self.serial}(-1))"""
            elif variant == 2:
                text = f"""def {name}(depth, value={n}):
    print('recur', depth, value)
    if depth <= 0:
        return value
    return {name}(depth - 1, value + depth)
print('recursion', {name}({n}))"""
            else:
                text = f"""def {name}(offset):
    return lambda value, scale=2: (value + offset) * scale
f{self.serial} = {name}({n})
print('lambda', f{self.serial}(3), f{self.serial}(4, scale=3))
print('map', list(map(f{self.serial}, range({n}))))"""
        elif level == 4:
            if variant in (0, 1):
                text = f"""class B{self.serial}:
    def __init__(self, value):
        self.value = value
    def score(self):
        return self.value + {n}
class {name}(B{self.serial}):
    def score(self):
        return super().score() * 2
    @property
    def doubled(self):
        return self.value * 2
obj{self.serial} = {name}({n + 1})
print('class', obj{self.serial}.score(), obj{self.serial}.doubled, isinstance(obj{self.serial}, B{self.serial}))"""
            else:
                text = f"""class {name}:
    def __init__(self, value):
        self.value = value
    def __add__(self, other):
        return {name}(self.value + other.value)
    def __eq__(self, other):
        return self.value == other.value
    def __str__(self):
        return 'box:' + str(self.value)
obj{self.serial} = {name}({n}) + {name}({n + 1})
print('dunder', str(obj{self.serial}), obj{self.serial} == {name}({2 * n + 1}))"""
        elif level == 5:
            if variant == 0:
                text = f"""class E{self.serial}(Exception):
    pass
try:
    raise E{self.serial}('custom', {n})
except E{self.serial} as error:
    print('custom', type(error).__name__, error.args)
finally:
    print('finally', {n})"""
            else:
                invalid = self.rng.choice(("1 / 0", "1 // 0", "[1][9]", "{}['absent']",
                                           "1 + 'x'", "len(3)", "int('not-a-number')"))
                if variant == 3:
                    invalid = f"raise {self.rng.choice(('ValueError', 'TypeError', 'RuntimeError'))}('raised')"
                text = f"""try:
    {invalid}
except Exception as error:
    print('error', type(error).__name__)
finally:
    print('finally', {n})"""
        else:
            if variant in (0, 1):
                text = f"""def {name}(count):
    for j in range(count):
        print('yielding', j)
        yield j * {n}
    return {n + 1}
def outer{self.serial}():
    result = yield from {name}({n})
    print('returned', result)
    yield -1
print('generator', list(outer{self.serial}()))"""
            elif variant == 2:
                text = f"""class {name}:
    def __init__(self):
        self.left = {n}
    def __iter__(self):
        return self
    def __next__(self):
        if self.left <= 0:
            raise StopIteration
        self.left -= 1
        return self.left
print('iterator', list({name}()))"""
            else:
                text = f"""def {name}():
    value = yield {n}
    print('sent', value)
    yield value + 1
g{self.serial} = {name}()
print('next', next(g{self.serial}))
print('send', g{self.serial}.send({n + 2}))
print('exhausted', next(g{self.serial}, 'stop'))
print('genexpr', tuple(j * j for j in range({n})))"""
        return text.splitlines()


def generate(seed: int, level: int) -> str:
    """Expand the grammar into a deterministic, terminating 20–80-line program."""
    grammar = Grammar(seed)
    lines = [f"# fuzz seed={seed} level={level}",
             f"a = {grammar.rng.choice(INTEGERS)}",
             f"b = {grammar.rng.choice(INTEGERS)}",
             "print('boundary', a, b, a + b, a - b, a * b)",
             f"print('float', {grammar.scalar()}, {grammar.scalar()})",
             f"print('boolstr', bool(a), a < b, {repr(grammar.rng.choice(STRINGS))})"]
    for enabled in range(1, level + 1):
        lines.extend(grammar.block(enabled))
    target = grammar.rng.randint(max(20, len(lines)), 80)
    while len(lines) < target:
        block = grammar.block(grammar.rng.randint(1, level))
        if len(lines) + len(block) <= target:
            lines.extend(block)
        else:
            lines.append(f"print('value', {grammar.scalar()})")
    return "\n".join(lines) + "\n"
