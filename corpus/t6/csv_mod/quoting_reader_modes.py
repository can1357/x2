# tier: 6
# features: csv
# expect: stdout
import csv, io
data = 'a,"1",2.5,,"x"\n'
for quoting in [csv.QUOTE_MINIMAL, csv.QUOTE_NONNUMERIC, csv.QUOTE_STRINGS, csv.QUOTE_NOTNULL]:
    try:
        print(quoting, list(csv.reader(io.StringIO(data), quoting=quoting)))
    except ValueError as error:
        print(quoting, "ValueError:", error)
print(list(csv.reader(["a\\,b,c"], escapechar="\\")), list(csv.reader(['a,"b""c"'], doublequote=True)))
print(list(csv.reader(["x\ty"], dialect="excel-tab")), list(csv.reader([""])), list(csv.reader(["\n"])))
try:
    csv.reader([], delimiter="ab")
except TypeError as error:
    print("TypeError:", error)
