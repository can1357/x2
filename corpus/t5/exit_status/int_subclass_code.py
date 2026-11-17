# tier: 5
# features: exit-status, enum
# expect: stdout
# An int-subclass exit code (pytest's `ExitCode.OK` is an IntEnum) is the process status.
import enum


class Code(enum.IntEnum):
    OK = 0


print("before")
raise SystemExit(Code.OK)
