# tier: 6
# features: readline
# expect: stdout
import readline

print(repr(readline.get_completer_delims()))
readline.set_completer_delims(" \t\n=")
print(repr(readline.get_completer_delims()))
print(readline.get_completer())
def complete(text, state):
    return None
readline.set_completer(complete)
print(readline.get_completer() is complete)
readline.set_completer(None)
print(readline.get_completer())
for call, args in ((readline.set_completer, (1,)),
                   (readline.set_startup_hook, ("x",)),
                   (readline.set_pre_input_hook, (2,)),
                   (readline.set_completion_display_matches_hook, (3,)),
                   (readline.set_completer_delims, (b" ",))):
    try:
        call(*args)
    except TypeError as error:
        print(type(error).__name__, error)
readline.set_startup_hook(None)
readline.set_pre_input_hook()
readline.set_completion_display_matches_hook(None)
print(readline.get_begidx(), readline.get_endidx(), repr(readline.get_line_buffer()))
print(readline.get_completion_type())
readline.parse_and_bind("bind ^I rl_complete")
import rlcompleter
completer = rlcompleter.Completer({"spam": 1, "spaghetti": 2})
print([completer.complete("spa", i) for i in range(3)])
