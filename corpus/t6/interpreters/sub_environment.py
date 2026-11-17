# tier: 6
# features: py315, interpreters
# expect: stdout
import socket
import sys

import _interpqueues as Q
import _interpreters as I

out = Q.create(0)
interp = I.create()
legacy = I.create('legacy')
I.set___main___attrs(interp, {'out': out})
I.set___main___attrs(legacy, {'out': out})


def run(target, source):
    info = I.exec(target, 'import _interpqueues as Q\n' + source)
    if info is not None:
        print('failed:', info.formatted)
    items = []
    while Q.get_count(out):
        items.append(Q.get(out)[0])
    return items


def refusal(target, source):
    info = I.exec(target, source)
    print(repr(source.splitlines()[-1]), '->', None if info is None else info.formatted)


print(run(interp, '''
import sys
Q.put(out, sys.argv == sys.argv[:1] + sys.argv[1:])
Q.put(out, 'site' in sys.modules)
Q.put(out, sys.flags.no_site)
Q.put(out, sys.getrecursionlimit())
Q.put(out, type(__builtins__).__name__)
Q.put(out, __loader__.__name__)
Q.put(out, sys.modules['__main__'].__dict__ is globals())
import threading
Q.put(out, threading.current_thread() is threading.main_thread())
'''))
print(sys.getrecursionlimit())
print(run(interp, 'import sys\nQ.put(out, tuple(sys.argv))') == [tuple(sys.argv)])
print(run(interp, 'import sys\nQ.put(out, tuple(sys.path))') == [tuple(sys.path)])

socket.setdefaulttimeout(5)
print(run(interp, 'import socket\nQ.put(out, socket.getdefaulttimeout())'))
print(run(interp, 'import socket\nsocket.setdefaulttimeout(2.5)\nQ.put(out, socket.getdefaulttimeout())'))
print(socket.getdefaulttimeout())
socket.setdefaulttimeout(None)

I.destroy(interp)
I.destroy(legacy)
Q.destroy(out)
