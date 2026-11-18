# 0112 — Use num-integer for bigint division

## Decision

`objects` may depend directly on `num-integer`, already required by `num-bigint`. Its `Integer` trait exposes floor division with remainder in one operation. Using the two operator overloads (`/` and `%`) separately repeats a multi-limb division; recovering the remainder with a multiplication also does unnecessary work. This adds no package to the dependency graph and keeps Python's floor quotient and divisor-signed remainder.
