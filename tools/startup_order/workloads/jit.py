# JIT workload for generate.py (ADR 0212): the first hot loops of a process, so the trace
# recorder, optimizer, assembler and installer run for the first time. Root traces over ints,
# floats, strings, lists and dicts; side traces from branches that turn after compilation;
# calls into functions with hot loops of their own.


def wrap(words, width):
    lines, current, size = [], [], 0
    for word in words:
        if size + len(word) > width and current:
            lines.append(" ".join(current))
            current, size = [], 0
        current.append(word)
        size += len(word) + 1
    return lines


def mixed(n):
    total, scale, counts = 0, 0.5, {}
    for i in range(n):
        if i < n // 2:
            total += i * 3
        else:
            # Turns hot only after the root trace exists: a side trace.
            scale = scale * 1.0001 + i % 7
        key = i & 15
        counts[key] = counts.get(key, 0) + 1
    return total, scale, len(counts)


class Point:
    def __init__(self, x, y):
        self.x, self.y = x, y

    def norm2(self):
        return self.x * self.x + self.y * self.y


def objects(n):
    points = [Point(i, -i) for i in range(n)]
    return sum(point.norm2() for point in points)


words = "the quick brown fox jumps over the lazy dog".split() * 40
print(len(wrap(words, 30)), mixed(4000), objects(2000))
