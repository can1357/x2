import sys

sys.path.insert(0, sys.argv[1])
import w8_format as m


class Thing:
    def __repr__(self):
        return "<Thing \u263a>"

    def __str__(self):
        return "thing-str"


for line in m.unicode_matrix(Thing(), "t\u00e9xt", dict):
    print(ascii(line))
for line in m.unicode_matrix(3.5, "", int):
    print(ascii(line))
print(m.pointer_format())
for line in m.bytes_matrix():
    print(line)
for line in m.snprintf_matrix():
    print(line)
try:
    m.err_format([1, "x"])
except ValueError as error:
    print("err_format", error)
