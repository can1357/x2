# tier: 6
# features: binascii, quopri, uu
# expect: stdout
import binascii
print(binascii.b2a_qp(b"caf\xe9 =\tend \nnext"), binascii.b2a_qp(b"a b_c", header=True))
print(binascii.b2a_qp(b"x" * 80), binascii.b2a_qp(b"\r\n.\r\n", istext=False))
print(binascii.a2b_qp(b"caf=E9=20=\nnext=3d=zz"), binascii.a2b_qp(b"a_b", header=True))
line = binascii.b2a_uu(b"Cat", backtick=True)
print(line, binascii.a2b_uu(line), binascii.b2a_uu(b""), binascii.b2a_uu(b"", backtick=True))
for bad in [b"", b"!!!", b"#86)Cxx", b"~~"]:
    try:
        print(binascii.a2b_uu(bad))
    except binascii.Error as error:
        print(bad, "Error:", error)
try:
    binascii.b2a_uu(b"x" * 46)
except binascii.Error as error:
    print("Error:", error)
