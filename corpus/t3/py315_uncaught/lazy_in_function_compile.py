# tier: 3
# features: py315, syntaxerror, uncaught
# expect: error: SyntaxError
# compile() rejects a lazy import inside a function body.
source = "def load():\n    lazy import json\n"
print("compiling")
compile(source, "<lazy-in-function>", "exec")
