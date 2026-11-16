# tier: 7
# features: program, heapq, dict, graph
# expect: stdout
from heapq import heappush, heappop

def shortest(graph, start):
    distance = {start: 0}
    previous = {}
    pending = [(0, start)]
    settled = []
    while pending:
        cost, node = heappop(pending)
        if cost != distance[node]:
            print('stale', node, cost)
            continue
        settled.append(node)
        for neighbor, weight in graph[node]:
            candidate = cost + weight
            if neighbor not in distance or candidate < distance[neighbor]:
                distance[neighbor] = candidate
                previous[neighbor] = node
                heappush(pending, (candidate, neighbor))
    return distance, previous, settled

graph = {'a': [('b', 9), ('c', 2)], 'b': [('d', 1)],
         'c': [('b', 2), ('d', 8), ('e', 0)], 'd': [('a', 7)],
         'e': [('d', 1)], 'isolated': []}
distance, previous, settled = shortest(graph, 'a')
print('distance', sorted(distance.items()))
print('settled', settled)
for target in ('a', 'b', 'd', 'isolated'):
    if target not in distance:
        print(target, 'unreachable')
        continue
    path = [target]
    while path[-1] != 'a':
        path.append(previous[path[-1]])
    print(target, list(reversed(path)), distance[target])
print(shortest(graph, 'isolated'))
