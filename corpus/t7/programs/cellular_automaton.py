# tier: 7
# features: program, set, dict, comprehensions, iteration
# expect: stdout
def step(live):
    neighbors = {}
    for row, col in sorted(live):
        for dr in (-1, 0, 1):
            for dc in (-1, 0, 1):
                if dr or dc:
                    point = row + dr, col + dc
                    neighbors[point] = neighbors.get(point, 0) + 1
    return {point for point, count in neighbors.items()
            if count == 3 or count == 2 and point in live}

def render(live, size):
    return [''.join('#' if (row, col) in live else '.' for col in range(size))
            for row in range(size)]

blinker = {(2, 1), (2, 2), (2, 3)}
initial = blinker.copy()
for generation in range(3):
    print('blinker', generation, sorted(blinker), render(blinker, 5))
    blinker = step(blinker)
print('period two', step(step(initial)) == initial)
glider = {(0, 1), (1, 2), (2, 0), (2, 1), (2, 2)}
original = glider.copy()
for generation in range(5):
    print('glider', generation, sorted(glider))
    if generation < 4:
        glider = step(glider)
print('translation', glider == {(r + 1, c + 1) for r, c in sorted(original)})
print('empty', sorted(step(set())))
print('single', sorted(step({(0, 0)})))
block = {(0, 0), (0, 1), (1, 0), (1, 1)}
print('still life', step(block) == block, sorted(block))
