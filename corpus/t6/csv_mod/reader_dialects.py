# tier: 6
# features: csv
# expect: stdout
import csv, io
text = 'a,b,c\n1,"two, three",4\n"quote ""inside""",,end\n'
print(list(csv.reader(io.StringIO(text))))
print(list(csv.reader(["x;y;'z;w'"], delimiter=";", quotechar="'")))
print(list(csv.reader(["  a,  b"], skipinitialspace=True)))
print(list(csv.DictReader(io.StringIO("k,v\n1,2\n3\n"), restval="?")))
try:
    list(csv.reader(['a,"b'], strict=True))
except csv.Error as error:
    print("Error:", error)
print(list(csv.reader(['"a"b,c'])))
dialect = csv.Sniffer().sniff("x|y|z\n1|2|3\n")
print(dialect.delimiter)
