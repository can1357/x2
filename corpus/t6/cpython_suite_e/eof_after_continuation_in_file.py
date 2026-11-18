# tier: 6
# features: syntax_error, tokenizer, subprocess, cpython_suite
# expect: stdout
# A script whose last line is a `\` continuing into the end of the file: CPython's file
# tokenizer has no token on that line, so the error has offset 0 (no caret) and its text is
# the line without an added newline; compile() of the same text points after the `\`
# (test_eof bpo2180).
import os
import subprocess
import sys
import tempfile

sources = ["\\", "ä = 6\\", "x = 1\n\\", "  \\", "\\\n"]
with tempfile.TemporaryDirectory() as directory:
    for index, source in enumerate(sources):
        path = os.path.join(directory, f"s{index}.py")
        with open(path, "w", encoding="utf-8") as file:
            file.write(source)
        result = subprocess.run([sys.executable, "-X", "utf8", path], capture_output=True)
        lines = result.stderr.decode("utf-8").splitlines()
        print(repr(source), result.returncode, lines[-3:] if "^" in lines[-2] else lines[-2:])
        try:
            compile(source, "<s>", "exec")
        except SyntaxError as error:
            print("   compile:", error.lineno, error.offset, repr(error.text), error.end_offset)
