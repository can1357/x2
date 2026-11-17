# tier: 6
# features: curses
# expect: stdout
import os
import curses

fd = os.open(os.devnull, os.O_WRONLY)
curses.setupterm("xterm", fd)
print(curses.tigetstr("cup"), curses.tigetstr("clear"), curses.tigetstr("nonexistent"))
print(curses.tigetnum("cols") != -2, curses.tigetnum("nonexistent"))
print(curses.tigetflag("am"), curses.tigetflag("nonexistent"))
print(curses.tparm(curses.tigetstr("cup"), 5, 10))
print(curses.tparm(b"%p1%d|%p2%d", 3, 4))
try:
    curses.tparm(b"", *range(10))
except TypeError as error:
    print(type(error).__name__, error)
os.close(fd)
for call in (lambda: curses.keyname(65), lambda: curses.keyname(-1),
             lambda: curses.unctrl(1), lambda: curses.has_key(curses.KEY_LEFT)):
    try:
        print(call())
    except (curses.error, ValueError) as error:
        print(type(error).__name__, error)
