# tier: 6
# features: source_encoding, cpython_suite
# expect: stdout
# Script-file decode errors: "(unicode error)" with the absolute position inside the
# cookie's lines, the codec's message counted from the cookie line's newline after them,
# "unknown encoding", non-text codecs (test_source_encoding).
import os, subprocess, sys, tempfile
sources = [
    b'#coding:ascii \xc3\xa4\nraise RuntimeError\n',
    b'#!/usr/bin/python\n#coding:ascii \xc3\xa4\nraise RuntimeError\n',
    b'#!/home/\xc3\xa4/bin/python\n#coding:ascii\nraise RuntimeError\n',
    b'#coding: utf8\n#second\n#third\xa4\nraise RuntimeError\n',
    b'# coding: shift-jis\nprint("\xc4\x85")\n',
    b'# coding: hex_codec\nprint("eggs")\n',
    b'# coding: c1252\nprint("Hi!")\n',
    b'#coding:cp1252\nx="\x81"\n',
    b'#coding:ascii\nx="\xff"\n',
]
with tempfile.TemporaryDirectory() as tmp:
    path = os.path.join(tmp, 'case.py')
    for src in sources:
        with open(path, 'wb') as f:
            f.write(src)
        r = subprocess.run([sys.executable, path], capture_output=True)
        lines = r.stderr.decode('utf-8', 'replace').replace(tmp, 'TMP').splitlines()
        print(r.returncode, lines[0] if len(lines) > 1 else '', '|', lines[-1])
