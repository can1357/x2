# tier: 7
# features: kernel, math, float, classes
# expect: stdout
import math


class Point:
    def __init__(self, i):
        self.x = math.sin(i)
        self.y = math.cos(i) * 3
        self.z = math.sin(i * i) / 2

    def normalize(self):
        norm = math.sqrt(self.x * self.x + self.y * self.y + self.z * self.z)
        self.x /= norm
        self.y /= norm
        self.z /= norm

    def maximize(self, other):
        self.x = max(self.x, other.x)
        self.y = max(self.y, other.y)
        self.z = max(self.z, other.z)


def main():
    checksum = 0.0
    for _ in range(2):
        points = [Point(i) for i in range(31)]
        maximum = Point(0)
        for point in points:
            point.normalize()
            maximum.maximize(point)
        checksum += maximum.x + maximum.y + maximum.z
    print('%.9f' % checksum)


main()
