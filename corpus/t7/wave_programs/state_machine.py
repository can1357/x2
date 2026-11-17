# tier: 7
# features: programs, match, enums, classes
# expect: stdout
"""A vending machine as a state machine driven by structural pattern matching."""
from dataclasses import dataclass, field
from enum import Enum, auto


class State(Enum):
    IDLE = auto()
    COLLECTING = auto()
    DISPENSING = auto()
    BROKEN = auto()


@dataclass(frozen=True)
class Coin:
    cents: int


@dataclass(frozen=True)
class Select:
    item: str


@dataclass(frozen=True)
class Refund:
    pass


@dataclass(frozen=True)
class Kick:
    force: int


@dataclass
class Machine:
    prices: dict
    stock: dict
    state: State = State.IDLE
    credit: int = 0
    log: list = field(default_factory=list)

    def handle(self, event):
        match (self.state, event):
            case (State.BROKEN, _):
                self.log.append("ignored: machine broken")
            case (_, Kick(force=f)) if f > 8:
                self.state = State.BROKEN
                self.log.append(f"kicked with force {f}: broken")
            case (_, Kick()):
                self.log.append("kick had no effect")
            case (State.IDLE | State.COLLECTING, Coin(cents=c)) if c in (5, 10, 25, 100):
                self.credit += c
                self.state = State.COLLECTING
                self.log.append(f"credit {self.credit}")
            case (_, Coin(cents=c)):
                self.log.append(f"rejected coin {c}")
            case (State.COLLECTING, Select(item=name)) if name not in self.prices:
                self.log.append(f"unknown item {name!r}")
            case (State.COLLECTING, Select(item=name)) if self.stock.get(name, 0) == 0:
                self.log.append(f"{name} sold out")
            case (State.COLLECTING, Select(item=name)) if self.credit < self.prices[name]:
                self.log.append(f"need {self.prices[name] - self.credit} more for {name}")
            case (State.COLLECTING, Select(item=name)):
                self.state = State.DISPENSING
                self.stock[name] -= 1
                change = self.credit - self.prices[name]
                self.credit = 0
                self.log.append(f"dispense {name}, change {change}")
                self.state = State.IDLE
            case (State.IDLE, Select()):
                self.log.append("insert coins first")
            case (State.COLLECTING, Refund()):
                self.log.append(f"refund {self.credit}")
                self.credit = 0
                self.state = State.IDLE
            case (state, other):
                self.log.append(f"no transition from {state.name} on {type(other).__name__}")


machine = Machine(prices={"cola": 125, "chips": 50}, stock={"cola": 1, "chips": 0})
events = [Select("cola"), Coin(25), Coin(3), Coin(100), Select("water"), Select("chips"),
          Select("cola"), Coin(100), Coin(25), Select("cola"), Coin(10), Refund(), Refund(),
          Kick(3), Coin(25), Kick(9), Coin(25), Select("cola")]
for event in events:
    machine.handle(event)
for line in machine.log:
    print(line)
print(machine.state, machine.credit, machine.stock)
print(Coin(5) == Coin(5), repr(Select("x")), State.COLLECTING.value)
try:
    Coin(5).cents = 10
except Exception as error:
    print(type(error).__name__ + ":", error)


def replay(events, **overrides):
    m = Machine(prices={"gum": 30}, stock={"gum": 2}, **overrides)
    for e in events:
        m.handle(e)
    return m


second = replay([Coin(25), Coin(5), Select("gum"), Coin(100), Select("gum"), Coin(5), Select("gum")])
print(second.log[-3:], second.stock, second.state.name, second.credit)
third = replay([Refund(), Select("gum")], state=State.COLLECTING, credit=10)
print(third.log, third.state)
print(sorted(s.name for s in State), [s.value for s in State])
