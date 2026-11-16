# tier: 6
# features: contextlib
# expect: stdout
from contextlib import ExitStack
with ExitStack() as stack:
    stack.callback(print, 'first')
    stack.callback(print, 'second')
    moved = stack.pop_all()
    print('moved')
print('outside')
moved.close()
moved.close()
