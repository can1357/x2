# cython: language_level=3
"""A cdef class with typed attributes, properties, special methods and inheritance."""

cdef class Point:
    cdef public double x
    cdef public double y
    cdef readonly int tag
    cdef object _label

    def __init__(self, double x=0.0, double y=0.0, label=None):
        self.x = x
        self.y = y
        self.tag = 7
        self._label = label

    property label:
        def __get__(self):
            return self._label
        def __set__(self, value):
            if not isinstance(value, str):
                raise TypeError("label must be str")
            self._label = value

    cpdef double norm2(self):
        return self.x * self.x + self.y * self.y

    def scaled(self, double k):
        return Point(self.x * k, self.y * k, self._label)

    def __add__(self, other):
        if not isinstance(other, Point):
            return NotImplemented
        return Point(self.x + (<Point>other).x, self.y + (<Point>other).y)

    def __eq__(self, other):
        return isinstance(other, Point) and self.x == other.x and self.y == other.y

    def __hash__(self):
        return hash((self.x, self.y))

    def __repr__(self):
        return f"Point({self.x!r}, {self.y!r})"

    def __len__(self):
        return 2

    def __getitem__(self, i):
        if i == 0:
            return self.x
        if i == 1:
            return self.y
        raise IndexError("Point index out of range")

    def __reduce__(self):
        return (Point, (self.x, self.y, self._label))


cdef class Point3(Point):
    cdef public double z

    def __init__(self, x=0.0, y=0.0, z=0.0):
        super().__init__(x, y)
        self.z = z

    cpdef double norm2(self):
        return Point.norm2(self) + self.z * self.z

    def __repr__(self):
        return f"Point3({self.x!r}, {self.y!r}, {self.z!r})"


cdef class Counter:
    cdef dict counts
    cdef Py_ssize_t total

    def __cinit__(self):
        self.counts = {}
        self.total = 0

    def add(self, key, Py_ssize_t n=1):
        self.counts[key] = self.counts.get(key, 0) + n
        self.total += n

    @property
    def total(self):
        return self.total

    def most_common(self):
        return sorted(self.counts.items(), key=lambda kv: (-kv[1], kv[0]))

    def __iter__(self):
        return iter(sorted(self.counts))

    def __contains__(self, key):
        return key in self.counts


def total_norm(points):
    cdef double acc = 0
    cdef Point p
    for p in points:
        acc += p.norm2()
    return acc
