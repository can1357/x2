# tier: 7
# features: jit, dict, match
# expect: stdout


def inspect_pair(d, alias, n):
    if n == 257:
        assert alias is d
        assert list(alias.items()) == [('x', n), ('y', 3)]
        del d['x']
        alias['x'] = 11
        assert list(d) == ['y', 'x']
    return d['x'] + alias['y']


def matched(d):
    match d:
        case {'missing': x, 'x': y}:
            return -100
        case {'y': y, 'x': x}:
            return x + y
    return -1


def kw(n, **fields):
    if n == 257:
        assert list(fields) == ['y', 'x']
    return matched(fields)


def loop(count):
    total = 0
    for n in range(count):
        pair = {'x': -1, 'y': 3, 'x': n}
        total += inspect_pair(pair, pair, n)
        total += kw(n, y=3, **{'x': n})
        total += kw(n, y=3, x=n)
    return total


assert loop(400) == sum(3 * (i + 3) for i in range(400)) - 257 + 11


def overwrite(box, n):
    box[0]['x'] = n + 17


def escape(count):
    saved = []
    for n in range(count):
        d = {'y': n + 1, 'x': n}
        saved.append(d)
        overwrite([d], n)
        assert d['x'] == n + 17
    assert saved[0] is not saved[1]
    assert list(saved[-1].items()) == [('y', count), ('x', count + 16)]


escape(400)


def literal_key_identity(count):
    import sys
    key = 'a key with spaces!'
    # If an equal string is already canonical, substituting it loses the literal's
    # identity. Nor may merely tracing a display make its literal key interned.
    canonical = sys.intern((':' + key)[1:])
    was_interned = sys._is_interned(key)
    saved = []
    for n in range(count):
        saved.append({'a key with spaces!': n, 'tail': n + 1})
    assert sys._is_interned(key) == was_interned
    for n in (0, count - 1):
        first, last = saved[n]
        assert first is key and last == 'tail'
        assert saved[n][canonical] == n


literal_key_identity(400)


def replaced_literal():
    import marshal
    import types

    def build(value):
        return {'left !': value(1), 'right !': value(2)}

    code = build.__code__
    left = code.co_consts.index('left !')
    right = code.co_consts.index('right !')

    def change(code, a, b):
        constants = list(code.co_consts)
        constants[left], constants[right] = a, b
        return code.replace(co_consts=tuple(constants))

    # Equal rewritten keys collapse at insertion, not while evaluating the display.
    # A second replacement still addresses the two original pool indices separately.
    alias = change(code, 'same key !', 'same key !')
    for copy in (alias, marshal.loads(marshal.dumps(alias))):
        assert types.FunctionType(copy, globals())(int) == {'same key !': 2}
        split = change(copy, 3, 'other')
        assert list(types.FunctionType(split, globals())(int).items()) == [(3, 1), ('other', 2)]

    events = []

    class Key:
        def __hash__(self):
            events.append('hash')
            raise LookupError

    changed = change(code, Key(), 'right !')
    assert not events
    try:
        types.FunctionType(changed, globals())(events.append)
    except LookupError:
        pass
    else:
        raise AssertionError('replacement key was not hashed')
    assert events == [1, 2, 'hash']


replaced_literal()


def noted(events, label, value):
    events.append(label)
    return value


def duplicate(n):
    events = []
    try:
        kw(0, x=n, **{'z': noted(events, 'z', 3), 'x': noted(events, 'x', 1)},
           **noted(events, 'late', {'q': 0}))
    except TypeError as error:
        assert 'multiple values' in str(error) and "'x'" in str(error)
    else:
        raise AssertionError('duplicate keyword accepted')
    assert events == ['z', 'x']


for n in range(150):
    duplicate(n)
print('fixed dictionary fields ok')
