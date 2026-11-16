# tier: 7
# features: kernel, classes, property, inheritance
# expect: stdout
class Base:
    scale = 3


class Point(Base):
    def __init__(self, x, y):
        self.x = x
        self.y = y

    @property
    def weight(self):
        return self.x + self.y

    @weight.setter
    def weight(self, value):
        self.y = value - self.x


class Counter:
    def __init__(self):
        self.value = 0


def main():
    point = Point(1, 2)
    other = Point(3, 4)
    counter = Counter()
    total = 0
    for i in range(193):
        point.x = i % 97
        point.weight = point.x + other.y
        other.y = point.y + point.scale
        counter.value = other.y % 101
        total += point.weight + counter.value + other.x
        other.y = counter.value
    print(total, point.x, point.y, counter.value)


main()
