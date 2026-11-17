# tier: 7
# features: py315, collections, frozendict, comprehensions, unpacking, pprint
# expect: stdout
# Warehouse inventory reconciliation with Counter symmetric difference,
# frozendict records and starred comprehensions.
from collections import Counter
import pprint

shipments = [
    frozendict(id="S1", items=(("bolt", 40), ("nut", 40), ("gear", 3))),
    frozendict(id="S2", items=(("bolt", 10), ("spring", 12))),
    frozendict(id="S3", items=(("gear", 2), ("nut", 5), ("washer", 100))),
]
orders = [
    frozendict(id="O1", items=(("bolt", 30), ("nut", 20))),
    frozendict(id="O2", items=(("gear", 4), ("spring", 12), ("bolt", 25))),
]
audit = Counter(bolt=0, nut=25, gear=1, washer=90, spring=1)

received = Counter()
for shipment in shipments:
    received.update(dict(shipment["items"]))
shipped = Counter()
for order in orders:
    shipped.update(dict(order["items"]))

expected = received - shipped
print("received:", sorted(received.items()))
print("shipped: ", sorted(shipped.items()))
print("expected:", sorted(expected.items()))
print("audit:   ", sorted(audit.items()))

discrepancy = expected ^ audit
print("discrepancy:", sorted(discrepancy.items()))
print("same as (p-q)|(q-p):", discrepancy == ((expected - audit) | (audit - expected)))

overs = audit - expected
unders = expected - audit
print("over:", sorted(overs.items()), "under:", sorted(unders.items()))

# All item names that appear anywhere, via a starred set comprehension.
names = {*(name for name, _ in record["items"]) for record in [*shipments, *orders]}
print("catalogue:", sorted(names))

# Line items flattened across shipments with their shipment id.
lines = [*((s["id"], n, q) for n, q in s["items"]) for s in shipments]
for line in lines:
    print("  line", line)

# Merge per-item metadata with a dict-unpacking comprehension.
metadata_layers = [
    {"bolt": frozendict(unit="pcs", bin="A1"), "nut": frozendict(unit="pcs", bin="A2")},
    {"gear": frozendict(unit="pcs", bin="B1")},
    {"bolt": frozendict(unit="box", bin="A1"), "washer": frozendict(unit="kg", bin="C3")},
]
metadata = frozendict({**layer for layer in metadata_layers})
pprint.pprint(metadata, width=60)

report = frozendict({
    name: frozendict(expected=expected[name], counted=audit[name], delta=audit[name] - expected[name],
                     bin=metadata.get(name, frozendict()).get("bin", "?"))
    for name in sorted(names)
})
pprint.pprint(report, expand=True, width=70)

# Running reconciliation with ^= as corrections arrive.
pending = Counter(discrepancy)
for correction in (Counter(washer=5), Counter(washer=5, nut=0), Counter(spring=1)):
    pending ^= correction
    print("after", sorted(correction.items()), "->", sorted(pending.items()))

snapshots = {frozendict(audit): "initial"}
audit["spring"] -= 1
snapshots[frozendict(audit)] = "adjusted"
print(len(snapshots), sorted(snapshots.values()))
print(sum(abs(v) for v in (expected ^ audit).values()), (expected ^ audit).total())

# Items whose discrepancy changed sign between two audits.
second_audit = Counter(audit, washer=100, nut=20)
changed = {*((expected ^ audit).keys()), *((expected ^ second_audit).keys())}
for name in sorted(changed):
    print(name, (expected ^ audit)[name], (expected ^ second_audit)[name])
