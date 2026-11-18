# tier: 6
# features: threading, _thread, signal
# expect: stdout
# Python signal handlers run on the main thread, and interrupt its waits. The SIGINT handler
# is set explicitly (a shell's background job inherits SIGINT ignored, and then
# `interrupt_main` does nothing), and the main thread waits in short slices: CPython runs the
# handler between them, while a wait without a timeout would not wake for `interrupt_main`.
import threading
import _thread
import signal

signal.signal(signal.SIGINT, signal.default_int_handler)
ev = threading.Event()
t = threading.Thread(target=_thread.interrupt_main)
try:
    t.start()
    while not ev.wait(0.01):
        pass
except KeyboardInterrupt:
    print("interrupted")
t.join()
hits = []
signal.signal(signal.SIGUSR1, lambda s, f: hits.append(threading.current_thread() is threading.main_thread()))
t = threading.Thread(target=signal.pthread_kill, args=(threading.main_thread().ident, signal.SIGUSR1))
t.start()
t.join()
print(hits)
errors = []


def try_signal():
    try:
        signal.signal(signal.SIGUSR1, signal.SIG_DFL)
    except ValueError as e:
        errors.append(str(e))


t = threading.Thread(target=try_signal)
t.start()
t.join()
print(errors)
