# tier: 7
# features: kernel, classes, float, arithmetic
# expect: stdout
class Point:
    def __init__(self, x, y):
        self.x = x
        self.y = y


class Spline:
    def __init__(self, points):
        self.points = points

    def evaluate(self, t):
        a, b, c, d = self.points
        s = 1.0 - t
        return Point(s ** 3 * a.x + 3 * s * s * t * b.x + 3 * s * t * t * c.x + t ** 3 * d.x,
                     s ** 3 * a.y + 3 * s * s * t * b.y + 3 * s * t * t * c.y + t ** 3 * d.y)


class Random:
    def __init__(self):
        self.state = 12345

    def next(self):
        self.state = (1664525 * self.state + 1013904223) % 4294967296
        return self.state


class Chaos:
    def __init__(self):
        self.splines = [Spline([Point(0, 0), Point(.2, 1), Point(.8, 1), Point(1, 0)]),
                        Spline([Point(0, 1), Point(.3, 0), Point(.7, 0), Point(1, 1)]),
                        Spline([Point(0, .5), Point(.4, .2), Point(.6, .8), Point(1, .5)])]
        self.random = Random()

    def draw(self, count):
        pixels = [0] * (16 * 16)
        p = Point(.5, .5)
        for _ in range(count):
            value = self.random.next()
            curve = self.splines[value % 3]
            q = curve.evaluate((value >> 8) / 16777216.0)
            p.x = (p.x + q.x) * .5
            p.y = (p.y + q.y) * .5
            pixels[int(p.y * 15) * 16 + int(p.x * 15)] += 1
        return sum((i + 1) * value for i, value in enumerate(pixels))


def main():
    print(Chaos().draw(193))


main()
