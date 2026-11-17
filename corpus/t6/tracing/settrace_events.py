# tier: 6
# features: sys, settrace
# expect: stdout
import sys
events = []
def tracer(frame, event, arg):
    if frame.f_code.co_name in ("work", "helper"):
        events.append((event, frame.f_code.co_name, frame.f_lineno - frame.f_code.co_firstlineno))
    return tracer

def helper(x):
    return x * 2

def work(n):
    total = 0
    for i in range(n):
        total += helper(i)
    return total

sys.settrace(tracer)
work(2)
sys.settrace(None)
for event in events:
    print(*event)
