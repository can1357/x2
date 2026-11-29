class Vec:
    __slots__ = ('items',)
    def __init__(self, *items):
        self.items = items
    def __add__(self, k):
        return Vec(*(x + k for x in self.items))
    __radd__ = __add__
    def __truediv__(self, k):
        return Vec(*(x / k for x in self.items))
    def __neg__(self):
        return Vec(*(-x for x in self.items))
    def __str__(self):
        return f'Vec{self.items}'
