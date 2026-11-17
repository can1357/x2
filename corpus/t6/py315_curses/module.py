# tier: 6
# features: curses
# expect: stdout
import curses
import curses.panel
import _curses
import _curses_panel

print(curses.error is _curses.error, curses.error.__mro__)
print(_curses.window, _curses_panel.panel, curses.panel.error)
version = curses.ncurses_version
print(type(version).__name__, len(version), version.n_fields, version[0] == version.major)
print(curses.version, curses.KEY_MIN, curses.A_BOLD, curses.COLOR_RED, curses.BUTTON1_CLICKED)
for make in (lambda: type(curses.ncurses_version)(), lambda: _curses.window(),
             lambda: _curses_panel.panel()):
    try:
        make()
    except TypeError as error:
        print(type(error).__name__, error)
for call in (curses.cbreak, curses.noecho, curses.start_color, curses.has_colors,
             lambda: curses.newwin(1, 1), curses.doupdate, curses.curs_set,
             curses.panel.update_panels):
    try:
        call()
    except (curses.error, TypeError) as error:
        print(type(error).__name__, error)
print(curses.isendwin.__doc__)
print(curses.window.addstr.__text_signature__, curses.window.getch.__doc__.splitlines()[0])
