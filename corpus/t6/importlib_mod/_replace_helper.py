"""Shared by the importlib_mod tests that replace methods of the import system's classes."""
import os
import sys
import tempfile

calls = []


def replace(cls, name, record, called_on_class=False):
    """Wraps the method `name` of `cls` (wherever its MRO defines it) in a recording wrapper on
    `cls`, a static method for the classes the import system calls directly (the built-in
    importer, the path finder); returns the function that undoes it."""
    own = cls.__dict__.get(name)
    previous = getattr(cls, name)

    if called_on_class:
        def wrapper(*args):
            calls.append((cls.__name__, name, record(*args)))
            return previous(*args)
        setattr(cls, name, staticmethod(wrapper))
    else:
        def wrapper(self, *args):
            calls.append((cls.__name__, name, record(*args)))
            return previous(self, *args)
        setattr(cls, name, wrapper)

    def restore():
        if own is None:
            delattr(cls, name)
        else:
            setattr(cls, name, own)
    return restore


def report(label):
    print(label, calls)
    calls.clear()


def module_directory(*names):
    """A new directory, first on sys.path, holding the modules `names` (`VALUE = 'original
    <name>'` each)."""
    directory = tempfile.mkdtemp()
    for name in names:
        with open(os.path.join(directory, name + ".py"), "w") as file:
            file.write("VALUE = %r\n" % ("original " + name))
    sys.path.insert(0, directory)
    return directory


def replaced_code(loader, name):
    """A `get_code` replacement: records the call, compiles different source."""
    calls.append(("get_code", name))
    return compile("VALUE = 'replaced %s'" % name, loader.path, "exec")
