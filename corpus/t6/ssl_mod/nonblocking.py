# tier: 6
# features: ssl, socket, select
# expect: stdout
# TLS over a socketpair with non-blocking and timeout sockets: SSLWantReadError during the
# handshake and reads, sendall/recv, pending, unwrap to the plain socket, closed-socket errors.
import os, select, socket, ssl, tempfile
from _certs import CA, SERVER

with tempfile.TemporaryDirectory() as tmp:
    ca, key = os.path.join(tmp, "ca.pem"), os.path.join(tmp, "server.pem")
    with open(ca, "w") as f: f.write(CA)
    with open(key, "w") as f: f.write(SERVER)
    sctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); sctx.load_cert_chain(key)
    cctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT); cctx.load_verify_locations(ca)

a, b = socket.socketpair()
a.setblocking(False); b.settimeout(0.0)
client = cctx.wrap_socket(a, server_hostname="localhost-ecc", do_handshake_on_connect=False)
server = sctx.wrap_socket(b, server_side=True, do_handshake_on_connect=False)
print(client.gettimeout(), server.gettimeout(), client.fileno() >= 0, a.fileno())
seen, done = set(), [False, False]
while not all(done):
    for index, sock in enumerate((client, server)):
        if not done[index]:
            try:
                sock.do_handshake()
                done[index] = True
            except (ssl.SSLWantReadError, ssl.SSLWantWriteError) as error:
                seen.add(type(error).__name__)
    select.select([client, server], [], [], 5)
print(sorted(seen), client.version(), server.version(), client.cipher()[1])
try:
    server.recv(10)
except ssl.SSLWantReadError as error:
    print(type(error).__name__, error.errno, error.reason)
client.sendall(b"hello " * 1000)
data = b""
while len(data) < 6000:
    select.select([server], [], [], 5)
    try:
        data += server.recv(4096)
    except ssl.SSLWantReadError:
        pass
print(len(data), data[:12], server.pending())
server.settimeout(5.0); client.settimeout(5.0)
server.send(b"reply")
print(client.recv(100), client.gettimeout())
client.settimeout(None)
print(client.gettimeout(), client.getblocking())
server.close()
try:
    print(client.recv(10))
except OSError as error:
    print(type(error).__name__)
client.close()
for call in (lambda: client.recv(1), lambda: client.do_handshake(), lambda: client.send(b"x")):
    try:
        call()
    except (OSError, ValueError) as error:
        print(type(error).__name__, error)
