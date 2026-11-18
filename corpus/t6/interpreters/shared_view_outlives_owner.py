# tier: 6
# features: py315, interpreters
# expect: stdout
# A memoryview shared from a subinterpreter stays valid after that interpreter is closed: its
# memory lives on, as CPython keeps objects other interpreters still reference.
from concurrent import interpreters

queue = interpreters.create_queue()
interp = interpreters.create()
interp.prepare_main(queue=queue)
interp.exec("data = bytearray(b'hello world'); queue.put(memoryview(data))")
view = queue.get()
print(bytes(view), type(view.obj).__name__)
interp.exec("data[0] = 72")
print(bytes(view))
interp.close()
print(bytes(view))
view[0] = 74
print(bytes(view), view.tolist()[:3])

other = interpreters.create()
other.prepare_main(queue=queue)
other.exec("queue.put(memoryview(b'immutable bytes'))")
frozen = queue.get()
other.close()
print(bytes(frozen), frozen.readonly)
del view, frozen
print("done")
