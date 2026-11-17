# tier: 6
# features: socket
# expect: stdout
import socket
print(socket.inet_aton("192.168.1.2"), socket.inet_ntoa(b"\x7f\x00\x00\x01"))
print(socket.inet_pton(socket.AF_INET6, "::1"), socket.inet_ntop(socket.AF_INET6, b"\x20\x01" + bytes(14)))
print(socket.htons(1), socket.ntohs(256), socket.htonl(1), socket.ntohl(16777216))
print(socket.getservbyname("http", "tcp"), socket.getservbyport(443, "tcp"))
for bad in [lambda: socket.inet_aton("300.1.1.1"), lambda: socket.inet_pton(socket.AF_INET6, "zz::"),
            lambda: socket.inet_ntoa(b"\x00"), lambda: socket.htons(-1), lambda: socket.htons(2**16)]:
    try:
        bad()
    except (OSError, ValueError, OverflowError) as error:
        print(type(error).__name__ + ":", error)
print(socket.AF_INET != socket.AF_INET6, socket.SOCK_STREAM.name)
