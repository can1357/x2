# tier: 6
# features: csv
# expect: stdout
import csv, io
rows = [{"name": "ann", "age": 3, "note": "a, b"}, {"name": "bo", "age": 10, "note": 'say "hi"'}]
out = io.StringIO()
writer = csv.DictWriter(out, fieldnames=["name", "age", "note"], lineterminator="\n")
writer.writeheader()
writer.writerows(rows)
print(out.getvalue())
back = list(csv.DictReader(io.StringIO(out.getvalue())))
print(back)
print([r["age"] for r in back] == ["3", "10"])
print(csv.list_dialects()[:0], csv.field_size_limit() > 0)
