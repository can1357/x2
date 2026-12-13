# port: token
# line 137
def ISTERMINAL(x: int) -> bool:
    return x < NT_OFFSET
# line 140
def ISNONTERMINAL(x: int) -> bool:
    return x >= NT_OFFSET
# line 143
def ISEOF(x: int) -> bool:
    return x == ENDMARKER
