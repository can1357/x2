# tier: 7
# features: kernel, math, classes, operators
# expect: stdout
import math


class Vector:
    def __init__(self, x, y, z):
        self.x, self.y, self.z = x, y, z

    def __add__(self, other):
        return Vector(self.x + other.x, self.y + other.y, self.z + other.z)

    def __sub__(self, other):
        return Vector(self.x - other.x, self.y - other.y, self.z - other.z)

    def __mul__(self, scale):
        return Vector(self.x * scale, self.y * scale, self.z * scale)

    def dot(self, other):
        return self.x * other.x + self.y * other.y + self.z * other.z

    def unit(self):
        return self * (1 / math.sqrt(self.dot(self)))


class Sphere:
    def __init__(self, center, radius, color):
        self.center, self.radius, self.color = center, radius, color

    def intersect(self, origin, direction):
        offset = origin - self.center
        b = offset.dot(direction)
        disc = b * b - offset.dot(offset) + self.radius * self.radius
        if disc < 0:
            return None
        t = -b - math.sqrt(disc)
        return t if t > .0001 else None

    def normal(self, point):
        return (point - self.center).unit()


class Plane:
    def __init__(self):
        self.color = Vector(.7, .7, .7)

    def intersect(self, origin, direction):
        if abs(direction.y) < .000001:
            return None
        t = (-1 - origin.y) / direction.y
        return t if t > .0001 else None

    def normal(self, point):
        return Vector(0, 1, 0)


def trace(origin, direction, objects, light):
    nearest = 1e30
    hit = None
    for obj in objects:
        distance = obj.intersect(origin, direction)
        if distance is not None and distance < nearest:
            nearest, hit = distance, obj
    if hit is None:
        return Vector(.1, .15, .25)
    point = origin + direction * nearest
    normal = hit.normal(point)
    to_light = light - point
    light_distance = math.sqrt(to_light.dot(to_light))
    illumination = to_light.unit()
    shade = max(0.0, normal.dot(illumination))
    for obj in objects:
        distance = obj.intersect(point + normal * .001, illumination)
        if distance is not None and distance < light_distance:
            shade = 0.0
            break
    color = hit.color
    if isinstance(hit, Plane) and (math.floor(point.x) + math.floor(point.z)) % 2:
        color = color * .4
    return color * (.15 + .85 * shade)


def main():
    objects = [Sphere(Vector(-.9, 0, 3), 1, Vector(.9, .2, .1)),
               Sphere(Vector(1.1, -.2, 4), .8, Vector(.1, .4, .9)), Plane()]
    origin = Vector(0, .5, -4)
    light = Vector(-3, 6, -2)
    pixels = []
    size = 10
    for y in range(size):
        for x in range(size):
            direction = Vector((x + .5) / size * 2 - 1, 1 - (y + .5) / size * 2, 2).unit()
            color = trace(origin, direction, objects, light)
            pixels.extend([int(min(1., channel) * 255) for channel in (color.x, color.y, color.z)])
    print(sum(pixels))
    print(sum((i % 251 + 1) * value for i, value in enumerate(pixels)))


main()
