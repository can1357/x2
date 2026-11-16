# tier: 4
# coding: cp1252
# features: source_encoding, compile, exec
# expect: stdout
café = "€"
print(café, ord(café), len(café))
raw = b"# coding: cp1252\nvalue = '\x80'\n"
namespace = {}
exec(compile(raw, '<cp1252>', 'exec'), namespace)
print(namespace['value'])
exec(raw, namespace)
print(namespace['value'])
