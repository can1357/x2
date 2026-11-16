# tier: 7
# features: program, generators, str, exceptions
# expect: stdout
def encode(values):
    iterator = iter(values)
    try:
        previous = next(iterator)
    except StopIteration:
        return
    count = 1
    for value in iterator:
        if value == previous:
            count += 1
        else:
            yield previous, count
            previous, count = value, 1
    yield previous, count

def decode(groups):
    for value, count in groups:
        if not isinstance(count, int):
            raise TypeError('count')
        if count <= 0:
            raise ValueError('count')
        for _ in range(count):
            yield value

for text in ('', 'a', 'aaabbcaa', 'éé😀😀😀é', '111222000', 'ababab'):
    packed = list(encode(iter(text)))
    unpacked = ''.join(decode(packed))
    print(repr(text), packed, unpacked == text)
values = [None, None, 0, False, 1, 1]
packed = list(encode(values))
print('equality groups', packed, list(decode(packed)))
for count in (0, -1, 1.5):
    try:
        print(list(decode([('x', count)])))
    except (ValueError, TypeError) as error:
        print(count, type(error).__name__)
print('lazy', next(decode([('a', 2), ('b', -1)])))
