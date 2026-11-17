# tier: 6
# features: py315, interpreters
# expect: stdout
import _interpchannels as C
import _interpreters as I

cid = C.create(3)
interp = I.create()
I.set___main___attrs(interp, {'cid': cid})
print(I.exec(interp, '''
import _interpchannels as C
assert type(cid).__name__ == 'ChannelID', type(cid)
C.send(cid, ('from sub', 2 ** 40), blocking=False)
C.send(cid, {'pickled': [1, 2]}, blocking=False)
C.send(cid, 'remove me', 1, blocking=False)
C.send(cid, 'error me', 2, blocking=False)
'''))
print(C.list_interpreters(cid, send=True), C.list_interpreters(cid, send=False))
print(C.recv(cid), C.recv(cid))
print(C.get_info(cid).num_interp_send)
I.destroy(interp)
print(C.get_count(cid), C.recv(cid))
back = C.create(3)
sub = I.create()
I.set___main___attrs(sub, {'back': back})
C.send(back, 'to sub', blocking=False)
print(I.exec(sub, '''
import _interpchannels as C
obj, op = C.recv(back)
assert obj == 'to sub' and op is None, (obj, op)
C.send(back, obj.upper(), blocking=False)
'''))
print(C.recv(back))
I.destroy(sub)
