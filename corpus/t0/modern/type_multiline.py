type Record[
    T: (int, str) = int, # default
    *Ts = *tuple[bytes],
] = tuple[T, *Ts]
result = Record
