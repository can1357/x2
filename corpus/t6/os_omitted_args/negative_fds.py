# tier: 6
# features: os
# expect: stdout
# Python 3.15: a negative or closed file descriptor passed where a path may be an fd is
# a real descriptor (EBADF), no longer the "no descriptor" sentinel (-1 used to give EFAULT).
import errno
import os

closed = os.open(os.devnull, os.O_RDONLY)
os.close(closed)
calls = [(os.stat, ()), (os.chdir, ()), (os.chmod, (0o777,)), (os.chown, (0, 0)), (os.listdir, ()),
         (os.utime, ((0, 0),)), (os.truncate, (0,)), (os.statvfs, ()), (os.pathconf, ("PC_NAME_MAX",)),
         (os.scandir, ())]
for fd in (-1, -5, closed):
    for function, extra in calls:
        try:
            function(fd, *extra)
            print(function.__name__, "ok")
        except OSError as exc:
            shown = "fd" if exc.filename == fd else exc.filename
            print(function.__name__, errno.errorcode[exc.errno], shown)
