# tier: 6
# features: int_float_methods, complex
# expect: stdout
for s in [" (1+2j) ", "j", "-j", "1_0+2_0j", "1 + 2j", "inf+nanj"]:
    try:
        print(complex(s))
    except ValueError as e:
        print(type(e).__name__)
print(complex(1+2j, 3+4j))
