# tier: 4
# features: py315, threading, sys, faulthandler
# expect: stdout
# sys._current_frames / _current_exceptions and faulthandler.dump_traceback(all_threads=True)
# see every thread.
import sys, threading, faulthandler, tempfile, re, os
ev = threading.Event(); go = threading.Event()
def inner():
    try:
        raise KeyError("x")
    except KeyError:
        go.set(); ev.wait()
def worker(): inner()
t = threading.Thread(target=worker, name="Worker"); t.start(); go.wait()
fr = sys._current_frames()
print(sorted(fr) == sorted([threading.main_thread().ident, t.ident]))
f = fr[t.ident]; names = []
while f:
    if f.f_code.co_filename == __file__:
        names.append((f.f_code.co_name, f.f_lineno))
    f = f.f_back
print(names)
print(fr[threading.get_ident()].f_code.co_name, fr[threading.get_ident()].f_lineno)
ex = sys._current_exceptions()
print(sorted((k == t.ident, repr(v)) for k, v in ex.items()))
print(len(threading.enumerate()), threading.active_count())
with tempfile.TemporaryFile("w+") as out:
    faulthandler.dump_traceback(file=out, all_threads=True)
    out.seek(0)
    for line in out.read().splitlines():
        if line.startswith(("Thread", "Current")):
            print(re.sub(r"0x[0-9a-f]+", "0x?", re.sub(r"^(Current thread \S+) \[.*?\]", r"\1", line)))
        elif os.path.basename(__file__) in line:
            print(line.replace(__file__, "FILE"))
    out.seek(0); out.truncate()
    faulthandler.dump_traceback(file=out, all_threads=False)
    out.seek(0)
    print(out.read().splitlines()[:2] == ["Stack (most recent call first):", f'  File "{__file__}", line 36 in <module>'])
ev.set(); t.join()
print(sorted(sys._current_frames()) == [threading.get_ident()])
print(list(sys._current_exceptions().values()))
