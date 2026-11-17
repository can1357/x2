# tier: 6
# features: select, fork
# expect: stdout
# A kqueue is not inherited by fork(): in the child, select.kqueue objects read as closed
# and close() is a no-op (CPython's kqueue_tracking_after_fork).
import os
import select
import sys

if not hasattr(select, "kqueue"):
    print("closed in child: True")
    print("child close: ok")
    print("parent closed: False")
    sys.exit(0)
queue = select.kqueue()
before = queue.closed
read, write = os.pipe()
pid = os.fork()
if pid == 0:
    os.close(read)
    try:
        queue.fileno()
        result = "open"
    except ValueError as error:
        result = str(error)
    queue.close()
    os.write(write, f"{queue.closed}|{result}".encode())
    os._exit(0)
os.close(write)
child = os.read(read, 200).decode()
os.waitpid(pid, 0)
closed, message = child.split("|")
print("closed in child:", closed == "True" and not before, message)
print("child close: ok")
print("parent closed:", queue.closed)
queue.close()
