# tier: 6
# features: py315, interpreters
# expect: stdout
import _interpchannels as C
import _interpqueues as Q
import _interpreters as I

buf = bytearray(b'spamspamspam')
cid = C.create(3)
C.send_buffer(cid, buf, blocking=False)
view, _ = C.recv(cid)
print(type(view).__name__, type(view.obj).__name__, type(view.obj).__module__)
print(view is buf, view == buf, view.readonly, view.nbytes, view.format)
buf[4:8] = b'eggs'
print(bytes(view), view == buf)
view[4:8] = b'ham.'
print(buf)
C.send_buffer(cid, b"frozen", blocking=False)
frozen, _ = C.recv(cid)
print(frozen.readonly, bytes(frozen))
try:
    frozen[0] = 1
except TypeError as exc:
    print('TypeError', exc)
try:
    type(view.obj)()
except TypeError as exc:
    print('TypeError', exc)

interp = I.create()
shared = bytearray(b'abcdef')
qid = Q.create(2, 3, 1)
I.set___main___attrs(interp, {'qid': qid})
Q.put(qid, memoryview(shared), 3, 1)
print(I.exec(interp, '''
import _interpqueues as Q
view, *_ = Q.get(qid)
assert type(view.obj).__name__ == 'CrossInterpreterBufferView'
view[0:3] = b'XYZ'
del view
'''))
print(shared)
del view, frozen
I.destroy(interp)
Q.destroy(qid)
print('done')
