# tier: 7
# features: program, jit, generators, gc
# expect: stdout
# `ast.NodeVisitor` walks over stdlib modules: `generic_visit` iterates the generator
# `ast.iter_fields(node)`, which its trace creates and runs inline; a guard on the node's
# class exits inside that body and suspends the fresh generator at a live image top above the
# slots the trace wrote. Those image slots must hold values: `--gc-stress --jit on` collected
# uninitialised words of the image as objects (numpy's `test_warnings` read them as fields).
import ast
import os

MODULES = [
    "__future__.py", "__hello__.py", "_aix_support.py", "_android_support.py",
    "_apple_support.py", "_ast_unparse.py", "_collections_abc.py", "_colorize.py",
    "_compat_pickle.py", "_ios_support.py", "_markupbase.py", "_missing_stdlib_info.py",
    "_opcode_metadata.py", "_osx_support.py", "_py_abc.py",
]


class Names(ast.NodeVisitor):
    def __init__(self):
        self.n = 0

    def visit_Name(self, node):
        self.n += 1

    def visit_Attribute(self, node):
        ast.NodeVisitor.generic_visit(self, node)
        self.n += 1


class Calls(ast.NodeVisitor):
    def __init__(self):
        self.n = 0
        self.calls = 0

    def visit_Call(self, node):
        names = Names()
        names.visit(node.func)
        ast.NodeVisitor.generic_visit(self, node)
        self.n += names.n
        self.calls += 1


lib = os.path.dirname(os.__file__)
names = calls = 0
for module in MODULES:
    path = os.path.join(lib, module)
    if not os.path.exists(path):
        continue
    with open(path, encoding="utf-8") as file:
        tree = ast.parse(file.read())
    visitor = Calls()
    visitor.visit(tree)
    names += visitor.n
    calls += visitor.calls
print(names, calls)
