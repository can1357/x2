# tier: 2
# features: basics
# expect: stdout
events = []
class C:
    events.append('body')
    x = 3
    y = x + 4
print(events, C.x, C.y)
