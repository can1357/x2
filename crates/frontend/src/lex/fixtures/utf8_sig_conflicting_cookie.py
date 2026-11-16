# tier: 4
# coding: utf-8-sig
# features: source_encoding, compile, exec, exceptions
# expect: stdout
source = b"\xef\xbb\xbf# coding: latin-1\nx = 1\n"
try:
    compile(source, '<bom-conflict>', 'exec')
except SyntaxError as error:
    print(error.msg, error.lineno)
try:
    exec(source)
except SyntaxError as error:
    print(error.msg, error.lineno)
