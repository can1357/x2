# tier: 6
# features: readline
# expect: stdout
import os
import readline
import tempfile

with tempfile.TemporaryDirectory() as directory:
    path = os.path.join(directory, "history")
    readline.clear_history()
    for line in ("alpha", "beta gamma", "x = 1"):
        readline.add_history(line)
    readline.write_history_file(path)
    with open(path, "rb") as stream:
        print(stream.read())
    readline.clear_history()
    readline.read_history_file(path)
    print(readline.get_current_history_length(), readline.get_history_item(2))
    readline.set_history_length(1)
    readline.write_history_file(path)
    readline.set_history_length(-1)
    with open(path, "rb") as stream:
        print(stream.read())
    print(hasattr(readline, "append_history_file"))
    for name in ("missing", ""):
        try:
            readline.read_history_file(os.path.join(directory, "no", name))
        except OSError as error:
            print(type(error).__name__, error.errno, error.filename)
    try:
        readline.read_init_file(os.path.join(directory, "missing-inputrc"))
    except OSError as error:
        print(type(error).__name__, error.errno)
