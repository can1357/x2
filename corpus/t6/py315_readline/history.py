# tier: 6
# features: readline
# expect: stdout
import readline

print(readline.backend, type(readline._READLINE_VERSION).__name__)
readline.clear_history()
for line in ("first", "second", "third"):
    readline.add_history(line)
print(readline.get_current_history_length())
print([readline.get_history_item(i) for i in range(5)])
readline.replace_history_item(1, "SECOND")
readline.remove_history_item(0)
print([readline.get_history_item(i) for i in range(4)])
for call, args in ((readline.replace_history_item, (99, "x")),
                   (readline.remove_history_item, (-1,)),
                   (readline.replace_history_item, (0, b"x")),
                   (readline.add_history, (1,))):
    try:
        call(*args)
    except (ValueError, TypeError) as error:
        print(type(error).__name__, error)
print(readline.get_history_length())
readline.set_history_length(2)
print(readline.get_history_length())
readline.set_history_length(-1)
readline.set_auto_history(False)
readline.set_auto_history(True)
readline.clear_history()
print(readline.get_current_history_length(), readline.get_history_item(1))
