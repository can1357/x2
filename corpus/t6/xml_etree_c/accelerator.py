# tier: 6
# features: xml, elementtree
# expect: stdout
# xml.etree.ElementTree runs on the C accelerator (_elementtree) with the bundled expat.
import xml.etree.ElementTree as ET

print(ET.Element.__module__, ET.Element.__qualname__, ET.XMLParser.__module__)
print(type(ET.Element).__name__, ET.Element is ET.SubElement, ET.TreeBuilder.__module__)
root = ET.fromstring('<a x="1" y="2"><b>text<c/>tail</b><!-- skip --><?pi data?><d/></a>')
print(root.tag, sorted(root.attrib.items()), len(root), [c.tag for c in root.iter()])
b = root[0]
print(repr(b.text), repr(b[0].tail), b.find("c") is b[0], root.findtext("b"), root.get("z", "-"))
e = ET.Element("e", {"k": "v"}, extra="1")
ET.SubElement(e, "f").text = "&<>"
print(ET.tostring(e), ET.tostring(e, encoding="unicode", method="text"))
e.set("k", "w"); e.append(ET.Element("g")); e.insert(0, ET.Element("h"))
print([c.tag for c in e], e.keys(), e.items())
del e[1]
print([c.tag for c in e], list(e.itertext()))
for doc in ["<a><b></a>", "<a>", "<a></a><b/>", "<a>&undefined;</a>", "", "<a x='1' x='2'/>"]:
    try:
        ET.fromstring(doc)
    except ET.ParseError as err:
        print("ParseError", err, err.code, err.position)
parser = ET.XMLParser(target=ET.TreeBuilder())
parser.feed("<r><s n='1'/>")
parser.feed("<s n='2'/></r>")
tree = parser.close()
print(tree.tag, [s.get("n") for s in tree])
events = [(ev, el.tag) for ev, el in ET.iterparse(__import__("io").BytesIO(b"<a><b/><c><d/></c></a>"), ("start", "end"))]
print(events)
try:
    ET.Element("a").append("not an element")
except TypeError as err:
    print("TypeError", err)
try:
    ET.Element(1).tag.upper()
except AttributeError as err:
    print("AttributeError", err)
print(ET.fromstring(b'<?xml version="1.0" encoding="latin-1"?><a>\xe9</a>').text)
