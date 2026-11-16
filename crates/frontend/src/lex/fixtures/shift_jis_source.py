# tier: 4
# coding: shift_jis
# features: source_encoding, compile, exec
# expect: stdout
変数 = "日本"
print(変数, len(変数))
raw = b"# coding: shift_jis\nvalue = '\x93\xfa\x96\x7b'\n"
namespace = {}
exec(compile(raw, '<shift_jis>', 'exec'), namespace)
print(namespace['value'])
exec(raw, namespace)
print(namespace['value'])
