# tier: 6
# features: io, print
# expect: stdout
import io
import sys

# print() finds sys.stdout again after every rebinding, deletion and re-creation of the
# name, and after other names come and go in sys, in a loop the tracing tiers compile.
saved = sys.stdout
sinks = [io.StringIO() for _ in range(3)]
for i in range(300):
    sys.stdout = sinks[i % 3]
    print(i, "to", i % 3)
    if i % 50 == 0:
        sys.extra_name = i
        del sys.extra_name
sys.stdout = saved
print([len(sink.getvalue().splitlines()) for sink in sinks])
del sys.stdout
try:
    print("nowhere")
except RuntimeError as error:
    print("RuntimeError", error, file=sys.stderr)
    caught = str(error)
sys.stdout = None
print("dropped")
sys.stdout = saved
print(caught)
for i in range(100):
    print("back", i) if i % 25 == 0 else None
