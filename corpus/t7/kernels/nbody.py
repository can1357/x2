# tier: 7
# features: kernel, math, float, list
# expect: stdout
import math


def advance(bodies, dt):
    for i in range(len(bodies)):
        a = bodies[i]
        for b in bodies[i + 1:]:
            dx, dy, dz = a[0] - b[0], a[1] - b[1], a[2] - b[2]
            mag = dt / (dx * dx + dy * dy + dz * dz) ** 1.5
            for k, d in enumerate((dx, dy, dz)):
                a[k + 3] -= d * b[6] * mag
                b[k + 3] += d * a[6] * mag
    for b in bodies:
        for k in range(3):
            b[k] += dt * b[k + 3]


def energy(bodies):
    value = 0.0
    for i, a in enumerate(bodies):
        value += a[6] * sum(v * v for v in a[3:6]) / 2
        for b in bodies[i + 1:]:
            value -= a[6] * b[6] / math.sqrt(sum((a[k] - b[k]) ** 2 for k in range(3)))
    return value


def main():
    solar = 4 * math.pi * math.pi
    year = 365.24
    bodies = [
        [0., 0., 0., 0., 0., 0., 1.],
        [4.841431442464721, -1.1603200440274284, -.10362204447112311, .001660076642744037, .007699011184197404, -.0000690460016972063, .0009547919384243266],
        [8.34336671824458, 4.124798564124305, -.4035234171143214, -.002767425107268624, .004998528012349172, .00002304172975737639, .0002858859806661308],
        [12.894369562139131, -15.111151401698631, -.22330757889265573, .002964601375647616, .0023784717395948095, -.000029658956854023756, .00004366244043351563],
        [15.379697114850917, -25.919314609987964, .17925877295037118, .0026806777249038932, .001628241700382423, -.00009515922545197159, .000051513890204661145],
    ]
    for b in bodies:
        b[6] *= solar
        for k in range(3, 6):
            b[k] *= year
    for k in range(3, 6):
        bodies[0][k] = -sum(b[k] * b[6] for b in bodies[1:]) / solar
    print('%.9f' % energy(bodies))
    for _ in range(13):
        advance(bodies, .01)
    print('%.9f' % energy(bodies))


main()
