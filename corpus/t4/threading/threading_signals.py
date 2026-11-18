# tier: 4
# features: py315, threading, signal
# expect: stdout
# Python signal handlers run on the main thread; pthread_kill, pthread_sigmask, sigwait and
# set_wakeup_fd with several threads.
import signal, threading, os, sys
got = []
def h(s, f): got.append((s, threading.current_thread() is threading.main_thread()))
signal.signal(signal.SIGUSR1, h)
t = threading.Thread(target=signal.raise_signal, args=(signal.SIGUSR1,)); t.start(); t.join()
print(got)
got.clear()
t = threading.Thread(target=signal.pthread_kill, args=(threading.main_thread().ident, signal.SIGUSR1)); t.start(); t.join()
print(got)
got.clear()
signal.pthread_kill(threading.main_thread().ident, signal.SIGUSR1); print(got)
def w2():
    try: signal.signal(signal.SIGUSR2, h)
    except ValueError as e: print("VE", e)
    try: signal.set_wakeup_fd(-1)
    except ValueError as e: print("VE", e)
    print(signal.getsignal(signal.SIGUSR1) is h)
t = threading.Thread(target=w2); t.start(); t.join()
old = signal.pthread_sigmask(signal.SIG_BLOCK, [signal.SIGUSR2])
print(sorted(old), signal.SIGUSR2 in signal.pthread_sigmask(signal.SIG_BLOCK, []))
res = []
def w3():
    res.append(signal.SIGUSR2 in signal.pthread_sigmask(signal.SIG_BLOCK, []))
    res.append(signal.sigwait([signal.SIGUSR2]))
t = threading.Thread(target=w3); t.start()
signal.pthread_kill(t.ident, signal.SIGUSR2); t.join(); print(res)
signal.pthread_kill(threading.get_ident(), signal.SIGUSR2)
print(signal.sigpending())
print(signal.sigwait([signal.SIGUSR2]), signal.sigpending())
signal.pthread_sigmask(signal.SIG_SETMASK, old)
r, wfd = os.pipe(); os.set_blocking(wfd, False)
got.clear()
print(signal.set_wakeup_fd(wfd))
t = threading.Thread(target=signal.raise_signal, args=(signal.SIGUSR1,)); t.start(); t.join()
print(os.read(r, 10), got)
print(signal.set_wakeup_fd(-1) == wfd)
if sys.platform != "linux":  # glibc dereferences the pthread_t 0: CPython crashes there
    try: signal.pthread_kill(0, 0)
    except Exception as e: print(type(e).__name__)
