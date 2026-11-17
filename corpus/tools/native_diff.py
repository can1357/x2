"""Compare the native (built-in) modules of two Python implementations by name.

Usage:
  native_diff.py dump [--list] [--range a-l] [MODULE ...]
      Print a JSON description of each module: every name in dir(module) with its kind,
      __text_signature__, first doc line, constant value, and for classes the same for each
      entry of the class namespace. Without modules: every native module of the running
      interpreter (sys.builtin_module_names plus lib-dynload extensions). --list prints only
      the module names. Runs under any interpreter (CPython, x2): it imports only sys.
  native_diff.py diff [--doc] [--kinds] [--sig] [--range a-l] OLD.json NEW.json
      Print, per module, the names NEW lacks (missing) and adds (extra), and changed
      signatures and constant values (--kinds: kind changes, --doc: doc changes). A signature
      only one side has is shown with --sig.
  native_diff.py compare [--doc] [--kinds] [--sig] [--range a-l] OLD_PY NEW_PY [MODULE ...]
      Dump under both interpreters (each a command line, e.g. "x2 -S"; the union of their
      native modules by default) and diff the dumps.

--range X-Y keeps modules whose name, ignoring leading underscores, starts with a letter
from X to Y inclusive.
"""

import sys

SKIP_MODULE_NAMES = {"__file__", "__loader__", "__spec__", "__cached__", "__path__"}
SKIP_MEMBER_NAMES = {"__doc__"}
CONSTANT_TYPES = (bool, int, float, complex, str, bytes, type(None))


def native_modules():
    names = set(sys.builtin_module_names)
    for entry in sys.path:
        if not entry.endswith("lib-dynload"):
            continue
        try:
            import os
            files = os.listdir(entry)
        except Exception:
            continue
        for file in files:
            if file.endswith(".so") or file.endswith(".pyd"):
                names.add(file.split(".", 1)[0])
    return sorted(names)


def in_range(module, letters):
    if letters is None:
        return True
    first = module.lstrip("_")[:1].lower()
    return letters[0] <= first <= letters[1]


def parse_range(text):
    low, _, high = text.partition("-")
    if len(low) != 1 or len(high) != 1:
        raise SystemExit("--range takes X-Y with single letters")
    return low.lower(), high.lower()


def first_doc_line(obj):
    try:
        doc = obj.__doc__
    except Exception:
        return None
    if not isinstance(doc, str):
        return None
    for line in doc.strip().splitlines():
        if line.strip():
            return line.strip()
    return ""


def constant_repr(value):
    if isinstance(value, CONSTANT_TYPES):
        text = repr(value)
    elif isinstance(value, (tuple, frozenset)) and all(
        isinstance(item, CONSTANT_TYPES) for item in value
    ):
        text = repr(tuple(sorted(value, key=repr)) if isinstance(value, frozenset) else value)
    else:
        return None
    return text if len(text) <= 200 else text[:200] + "..."


def text_signature(obj):
    try:
        signature = obj.__text_signature__
    except Exception:
        return None
    return signature if isinstance(signature, str) else None


def describe(value, with_members):
    entry = {"kind": "class" if isinstance(value, type) else type(value).__name__}
    if callable(value):
        signature = text_signature(value)
        if signature is not None:
            entry["sig"] = signature
        doc = first_doc_line(value)
        if doc is not None:
            entry["doc"] = doc
    else:
        constant = constant_repr(value)
        if constant is not None:
            entry["value"] = constant
    if with_members and isinstance(value, type):
        members = {}
        try:
            namespace = dict(vars(value))
        except Exception:
            namespace = {}
        for name in sorted(namespace):
            if name in SKIP_MEMBER_NAMES:
                continue
            members[name] = describe(namespace[name], False)
        entry["members"] = members
    return entry


def describe_module(name):
    try:
        module = __import__(name)
        for part in name.split(".")[1:]:
            module = getattr(module, part)
    except BaseException as error:
        return {"error": "%s: %s" % (type(error).__name__, error)}
    names = {}
    for attribute in sorted(dir(module)):
        if attribute in SKIP_MODULE_NAMES:
            continue
        try:
            value = getattr(module, attribute)
        except BaseException as error:
            names[attribute] = {"kind": "<getattr %s>" % type(error).__name__}
            continue
        names[attribute] = describe(value, True)
    return {"names": names}


def json_string(text):
    out = ['"']
    for char in text:
        code = ord(char)
        if char == '"':
            out.append('\\"')
        elif char == "\\":
            out.append("\\\\")
        elif 0x20 <= code < 0x7F:
            out.append(char)
        elif code < 0x10000:
            out.append("\\u%04x" % code)
        else:
            code -= 0x10000
            out.append("\\u%04x\\u%04x" % (0xD800 + (code >> 10), 0xDC00 + (code & 0x3FF)))
    out.append('"')
    return "".join(out)


def to_json(value):
    if isinstance(value, dict):
        return "{" + ",".join(
            json_string(key) + ":" + to_json(item) for key, item in value.items()
        ) + "}"
    if isinstance(value, list):
        return "[" + ",".join(to_json(item) for item in value) + "]"
    if isinstance(value, str):
        return json_string(value)
    if value is None:
        return "null"
    raise TypeError("cannot encode %r" % (value,))


def take_option(args, flag):
    if flag in args:
        args.remove(flag)
        return True
    return False


def take_range(args):
    if "--range" not in args:
        return None
    index = args.index("--range")
    if index + 1 >= len(args):
        raise SystemExit("--range needs a value")
    letters = parse_range(args[index + 1])
    del args[index:index + 2]
    return letters


def dump(args):
    list_only = take_option(args, "--list")
    letters = take_range(args)
    modules = args or native_modules()
    modules = [module for module in modules if in_range(module, letters)]
    if list_only:
        sys.stdout.write("\n".join(modules) + "\n")
        return
    sys.stdout.write(to_json({module: describe_module(module) for module in modules}) + "\n")


def describe_change(entry_old, entry_new, options):
    changes = []
    if "kinds" in options and entry_old.get("kind") != entry_new.get("kind"):
        changes.append("kind %s -> %s" % (entry_old.get("kind"), entry_new.get("kind")))
    for key in ("sig", "value") + (("doc",) if "doc" in options else ()):
        old, new = entry_old.get(key), entry_new.get(key)
        if old == new:
            continue
        if key == "sig" and (old is None or new is None) and "sig" not in options:
            continue
        changes.append("%s %s -> %s" % (key, old, new))
    return changes


def diff_names(old, new, options, lines, indent):
    missing = sorted(set(old) - set(new))
    extra = sorted(set(new) - set(old))
    if missing:
        lines.append("%smissing: %s" % (indent, " ".join(missing)))
    if extra:
        lines.append("%sextra: %s" % (indent, " ".join(extra)))
    for name in sorted(set(old) & set(new)):
        entry_old, entry_new = old[name], new[name]
        for change in describe_change(entry_old, entry_new, options):
            lines.append("%s%s: %s" % (indent, name, change))
        if "members" in entry_old or "members" in entry_new:
            sub = []
            diff_names(entry_old.get("members", {}), entry_new.get("members", {}),
                       options, sub, indent + "    ")
            if sub:
                lines.append("%sclass %s:" % (indent, name))
                lines.extend(sub)


def diff_dumps(old, new, options, letters):
    for module in sorted(set(old) | set(new)):
        if not in_range(module, letters):
            continue
        lines = []
        if module not in new or "error" in new[module]:
            lines.append("  module missing" + (": " + new[module]["error"] if module in new else ""))
        elif module not in old or "error" in old[module]:
            lines.append("  module extra")
        else:
            diff_names(old[module]["names"], new[module]["names"], options, lines, "  ")
        if lines:
            print("== " + module)
            for line in lines:
                print(line)


def load(path):
    import json
    with open(path, encoding="utf-8") as file:
        return json.load(file)


def run_dump(command, extra):
    import shlex
    import subprocess
    result = subprocess.run(shlex.split(command) + [__file__, "dump"] + extra,
                            capture_output=True, text=True)
    if result.returncode != 0:
        raise SystemExit("%s failed:\n%s" % (command, result.stderr))
    return result.stdout


def main(argv):
    if not argv or argv[0] not in ("dump", "diff", "compare"):
        raise SystemExit(__doc__)
    mode, args = argv[0], argv[1:]
    if mode == "dump":
        dump(args)
        return
    options = {flag for flag in ("doc", "kinds", "sig") if take_option(args, "--" + flag)}
    letters = take_range(args)
    if mode == "diff":
        if len(args) != 2:
            raise SystemExit(__doc__)
        diff_dumps(load(args[0]), load(args[1]), options, letters)
        return
    import json
    if len(args) < 2:
        raise SystemExit(__doc__)
    old_command, new_command, modules = args[0], args[1], args[2:]
    if not modules:
        listed = set()
        for command in (old_command, new_command):
            listed.update(run_dump(command, ["--list"]).split())
        modules = sorted(listed)
    modules = [module for module in modules if in_range(module, letters)]
    old = json.loads(run_dump(old_command, modules))
    new = json.loads(run_dump(new_command, modules))
    diff_dumps(old, new, options, letters)


if __name__ == "__main__":
    main(sys.argv[1:])
