# tier: 6
# features: csv
# expect: stdout
import csv, io
out = io.StringIO()
w = csv.writer(out, lineterminator="\n")
w.writerow(["plain", "with,comma", 'with "quote"', "", None, 1.5, "line\nbreak"])
w = csv.writer(out, quoting=csv.QUOTE_ALL, lineterminator="\n")
w.writerow(["a", 1])
w = csv.writer(out, quoting=csv.QUOTE_NONNUMERIC, lineterminator="\n")
w.writerow(["a", 1, 2.5])
w = csv.writer(out, quoting=csv.QUOTE_NONE, escapechar="\\", lineterminator="\n")
w.writerow(["a,b", "c"])
print(out.getvalue())
try:
    csv.writer(io.StringIO(), quoting=csv.QUOTE_NONE).writerow(["a,b"])
except csv.Error as error:
    print("Error:", error)
d = csv.DictWriter(out, ["x", "y"], lineterminator="\n")
try:
    d.writerow({"x": 1, "z": 2})
except ValueError as error:
    print("ValueError:", error)
