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


refusal(interp, 'import signal\nsignal.signal(signal.SIGINT, signal.SIG_IGN)')
refusal(interp, 'import signal\nsignal.set_wakeup_fd(-1)')
refusal(interp, 'import faulthandler')
refusal(interp, 'import tracemalloc')
refusal(interp, 'import syslog\nsyslog.openlog("x")')
refusal(interp, 'import syslog\nsyslog.closelog()')
refusal(interp, 'import os\nos.fork()')
refusal(interp, 'import os\nos.execv("/bin/true", ["true"])')
refusal(interp, 'import threading\nthreading.Thread(target=print, daemon=True).start()')
refusal(interp, 'import _thread\nassert not _thread._is_main_interpreter() and not _thread.daemon_threads_allowed()')
refusal(legacy, 'import _thread\nassert not _thread._is_main_interpreter() and _thread.daemon_threads_allowed()')
refusal(legacy, 'import faulthandler\nassert not faulthandler.is_enabled()')
refusal(legacy, 'import tracemalloc')
refusal(interp, 'import json, collections, re, itertools, functools, math, struct, array, binascii')
import _thread
print(_thread._is_main_interpreter(), _thread.daemon_threads_allowed())
I.destroy(interp)
I.destroy(legacy)
Q.destroy(out)
