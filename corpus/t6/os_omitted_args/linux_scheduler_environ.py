# tier: 6
# features: os, posix, time, subprocess
# expect: stdout
# Scheduling policy and parameters, os.environ.clear() through _clearenv, a thread's CPU clock
# (Linux-only functions: elsewhere their absence is printed) and posix_spawn's environment
# conversion (FSConverter: "embedded null byte" for str too; a leading '=' is part of a name).
import os
import sys
import threading
import time


def attempt(label, action):
    try:
        print(label, repr(action()))
    except (OSError, TypeError, ValueError, OverflowError) as error:
        print(label, type(error).__name__, error)


names = ("sched_getscheduler", "sched_setscheduler", "sched_getparam", "sched_setparam",
         "sched_rr_get_interval", "_clearenv")
print([name for name in names if hasattr(os, name)], hasattr(time, "pthread_getcpuclockid"))
if hasattr(os, "sched_getscheduler"):
    policy = os.sched_getscheduler(0)
    attempt("getscheduler", lambda: policy == os.SCHED_OTHER)
    attempt("getscheduler bad pid", lambda: os.sched_getscheduler(-1))
    attempt("getscheduler float", lambda: os.sched_getscheduler(1.5))
    attempt("getparam", lambda: os.sched_getparam(0))
    attempt("setparam", lambda: os.sched_setparam(0, os.sched_param(0)))
    attempt("setparam tuple", lambda: os.sched_setparam(0, (0,)))
    attempt("setparam range", lambda: os.sched_setparam(0, os.sched_param(2**40)))
    attempt("setparam huge", lambda: os.sched_setparam(0, os.sched_param(2**70)))
    attempt("setparam float", lambda: os.sched_setparam(0, os.sched_param(1.5)))
    attempt("setscheduler", lambda: os.sched_setscheduler(0, policy, os.sched_param(0)))
    attempt("setscheduler bad", lambda: os.sched_setscheduler(0, 99, os.sched_param(0)))
    attempt("setscheduler arity", lambda: os.sched_setscheduler(0, policy))
    attempt("getscheduler arity", lambda: os.sched_getscheduler())
    attempt("rr interval", lambda: os.sched_rr_get_interval(0) >= 0)
    attempt("_clearenv arity", lambda: os._clearenv(1))
if hasattr(time, "pthread_getcpuclockid"):
    clock = time.pthread_getcpuclockid(threading.get_ident())
    attempt("cpuclock", lambda: (type(clock).__name__, clock < 0))
    attempt("cpuclock float", lambda: time.pthread_getcpuclockid(1.5))
    attempt("cpuclock arity", lambda: time.pthread_getcpuclockid())
os.environ["X2_CLEAR_PROBE"] = "1"
saved = dict(os.environ)
os.environ.clear()
print(os.getenv("X2_CLEAR_PROBE"), len(os.environ))
os.environ.update(saved)
for env in ({"A\0B": "x"}, {"A": "x\0y"}, {b"A\0B": b"x"}, {"A=B": "x"}, {"": "x"}):
    attempt("spawn env", lambda: os.posix_spawn(sys.executable, [sys.executable, "-c", "pass"], env))
attempt("spawn argv", lambda: os.posix_spawn(sys.executable, [sys.executable, "-c", "pa\0ss"], {}))
pid = os.posix_spawn(sys.executable, [sys.executable, "-c", "pass"], {"=A": "leading"})
print(os.waitpid(pid, 0)[1])
