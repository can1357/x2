# Vec equality returns an elementwise mask: a single element has a truth value;
# asking for the truth of multiple elements raises ValueError.
class Mask:
    __slots__ = ('same',)
    def __init__(self, same):
        self.same = same
    def __bool__(self):
        if len(self.same) > 1:
            raise ValueError('ambiguous')
        return all(self.same)

class Vec:
    __slots__ = ('items',)
    def __init__(self, *items):
        self.items = items
    def __eq__(self, other):
        return Mask([a == b for a, b in zip(self.items, other.items)])
