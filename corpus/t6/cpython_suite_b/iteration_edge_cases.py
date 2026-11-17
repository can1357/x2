# tier: 6
# features: iter, traceback, marshal, cpython_suite
# expect: stdout
# iter(callable, sentinel) exhausted reentrantly by its own callable stops (gh-101892); an
# error from __iter__/__next__ in a for loop points at the iterable (test_iter); marshal
# notices a set resized by an element's __buffer__ (test_marshal).
import marshal, traceback

def spam():
    if spam.inner:
        return 'done'
    spam.inner = True
    print('drained', list(spam.iterator))
    return 'value'
spam.inner = False
spam.iterator = iter(spam, 'done')
print(next(spam.iterator, 'stopped'), next(spam.iterator, 'stopped'))

class Broken:
    def __init__(self, where):
        self.where = where
    def __iter__(self):
        if self.where == 'iter':
            raise ValueError('iter')
        return self
    def __next__(self):
        raise ValueError('next')

def loop(where):
    try:
        for item in Broken(
                where):
            pass
    except ValueError as e:
        frame = traceback.extract_tb(e.__traceback__)[0]
        first = loop.__code__.co_firstlineno
        print(where, frame.lineno - first, frame.end_lineno - first, frame.colno, frame.end_colno)
loop('iter')
loop('next')

class Item:
    def __hash__(self):
        return 0
    def __buffer__(self, flags):
        change(sample)
        return memoryview(b'abc')
for change in (lambda s: s.update(range(1000, 1400)), lambda s: s.difference_update(range(1, 60))):
    sample = {Item()}
    sample.update(range(1, 60))
    try:
        marshal.dumps(sample)
        print('dumped')
    except RuntimeError as e:
        print('RuntimeError', e)
