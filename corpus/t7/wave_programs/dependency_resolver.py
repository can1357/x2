# tier: 7
# features: programs, sets, dicts, graphs
# expect: stdout
"""Topological ordering of package dependencies with cycle and missing-node detection."""


class CycleError(Exception):
    def __init__(self, cycle):
        super().__init__(" -> ".join(cycle))
        self.cycle = cycle


class MissingError(Exception):
    pass


def parse(spec):
    graph = {}
    for line in spec.strip().splitlines():
        line = line.split("#")[0].strip()
        if not line:
            continue
        name, _, deps = line.partition(":")
        name = name.strip()
        if name in graph:
            raise ValueError(f"duplicate package {name!r}")
        graph[name] = {d.strip() for d in deps.split(",") if d.strip()}
    return graph


def check_missing(graph):
    missing = set()
    for deps in graph.values():
        missing |= deps - graph.keys()
    if missing:
        raise MissingError("missing: " + ", ".join(sorted(missing)))


def order(graph):
    check_missing(graph)
    indegree = {name: len(deps) for name, deps in graph.items()}
    users = {name: set() for name in graph}
    for name, deps in graph.items():
        for dep in deps:
            users[dep].add(name)
    ready = sorted(name for name, count in indegree.items() if count == 0)
    result = []
    while ready:
        name = ready.pop(0)
        result.append(name)
        for user in sorted(users[name]):
            indegree[user] -= 1
            if indegree[user] == 0:
                ready.append(user)
                ready.sort()
    if len(result) != len(graph):
        raise CycleError(find_cycle(graph, set(graph) - set(result)))
    return result


def find_cycle(graph, nodes):
    start = min(nodes)
    path, seen = [start], {start: 0}
    while True:
        nxt = min(d for d in graph[path[-1]] if d in nodes)
        if nxt in seen:
            return path[seen[nxt]:] + [nxt]
        seen[nxt] = len(path)
        path.append(nxt)


def levels(graph):
    depth = {}
    for name in order(graph):
        depth[name] = 1 + max((depth[d] for d in graph[name]), default=-1)
    grouped = {}
    for name, level in depth.items():
        grouped.setdefault(level, set()).add(name)
    return [sorted(grouped[k]) for k in sorted(grouped)]


SPEC = """
app: web, db, auth   # top level
web: http, templates
auth: db, crypto
db: driver
http: sockets
templates:
crypto:
driver: sockets
sockets:
"""

graph = parse(SPEC)
print(order(graph))
for i, group in enumerate(levels(graph)):
    print("level", i, group)
transitive = {}
for name in order(graph):
    transitive[name] = set(graph[name]).union(*(transitive[d] for d in graph[name]))
print(sorted(transitive["app"]), len(transitive["sockets"]))
print(sorted(n for n, deps in graph.items() if "db" in deps), sorted(set(graph) - transitive["app"]))
cyclic = parse("a: b\nb: c\nc: a, d\nd:\ne: a")
try:
    order(cyclic)
except CycleError as error:
    print("CycleError:", error, error.cycle)
for bad in ["x: y", "a:\na: b"]:
    try:
        order(parse(bad))
    except (MissingError, ValueError) as error:
        print(type(error).__name__ + ":", error)
