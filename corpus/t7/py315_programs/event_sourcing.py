# tier: 7
# features: py315, frozendict, sentinel, generators, match
# expect: stdout
# An event-sourced bank ledger: every state is an immutable frozendict and
# events are replayed through a generator.
NOOP = sentinel("NOOP")
CLOSED = sentinel("CLOSED")

events = [
    ("open", "alice", 100),
    ("open", "bob", 20),
    ("deposit", "bob", 30),
    ("transfer", "alice", "bob", 70),
    ("withdraw", "alice", 50),
    ("close", "bob"),
    ("deposit", "bob", 5),
    ("open", "carol", 0),
    ("transfer", "carol", "alice", 1),
    ("audit",),
]


class Rejected(Exception):
    pass


def apply(state, event):
    accounts = state["accounts"]
    match event:
        case ("open", name, int(amount)) if name not in accounts:
            accounts = accounts | {name: amount}
        case ("deposit", name, int(amount)) if accounts.get(name, CLOSED) is not CLOSED:
            accounts = accounts | {name: accounts[name] + amount}
        case ("withdraw", name, int(amount)):
            balance = accounts.get(name, CLOSED)
            if balance is CLOSED or balance < amount:
                raise Rejected(f"cannot withdraw {amount} from {name}")
            accounts = accounts | {name: balance - amount}
        case ("transfer", src, dst, int(amount)):
            if accounts.get(src, CLOSED) is CLOSED or accounts.get(dst, CLOSED) is CLOSED:
                raise Rejected(f"closed account in transfer {src}->{dst}")
            if accounts[src] < amount:
                raise Rejected(f"insufficient funds in {src}")
            accounts = accounts | {src: accounts[src] - amount, dst: accounts[dst] + amount}
        case ("close", name):
            accounts = accounts | {name: CLOSED}
        case ("audit",):
            return NOOP
        case _:
            raise Rejected(f"invalid event {event!r}")
    return frozendict(accounts=accounts, version=state["version"] + 1)


def replay(initial, stream):
    state = initial
    for event in stream:
        try:
            result = apply(state, event)
        except Rejected as exc:
            yield "rejected", event, str(exc), state
            continue
        if result is NOOP:
            yield "noop", event, None, state
            continue
        state = result
        yield "applied", event, None, state


initial = frozendict(accounts=frozendict(), version=0)
history = [initial]
for status, event, reason, state in replay(initial, events):
    if status == "applied":
        history.append(state)
    shown = {k: ("closed" if v is CLOSED else v) for k, v in state["accounts"].items()}
    print(f"{status:8} {event!r:40} v{state['version']} {shown} {reason or ''}".rstrip())

print("versions:", [s["version"] for s in history])
print("distinct states:", len(set(history)))
print("initial untouched:", initial)
final = history[-1]
open_accounts = frozendict({k: v for k, v in final["accounts"].items() if v is not CLOSED})
print("open:", open_accounts, "total:", sum(open_accounts.values()))
print("closed:", sorted(k for k, v in final["accounts"].items() if v is CLOSED))

# Time travel: find the first version where bob had at least 100.
first_rich = next((s["version"] for s in history if isinstance(s["accounts"].get("bob"), int)
                   and s["accounts"]["bob"] >= 100), NOOP)
print("bob >= 100 at version:", first_rich)
print("never reached:", next((s for s in history if s["accounts"].get("alice") == 1000), NOOP))

# Index states by content: equal snapshots collapse.
index = {}
for state in history:
    index.setdefault(state["accounts"], []).append(state["version"])
for accounts, versions in index.items():
    print(versions, {k: ("closed" if v is CLOSED else v) for k, v in accounts.items()})
print(repr(NOOP), repr(CLOSED), NOOP is not CLOSED)
