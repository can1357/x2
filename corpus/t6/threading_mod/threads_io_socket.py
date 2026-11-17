# tier: 6
# features: threading, socket, select
# expect: stdout
# An echo server thread blocked in accept/recv while clients run on the main thread; a 2 MiB
# sendall that completes only while a thread drains the peer; select and a timeout in threads.
import select
import socket
import threading

server = socket.create_server(("127.0.0.1", 0))
port = server.getsockname()[1]


def serve():
    for _ in range(3):
        conn, _ = server.accept()
        with conn:
            while data := conn.recv(1024):
                conn.sendall(data.upper())


threading.Thread(target=serve).start()
replies = []
for i in range(3):
    with socket.create_connection(("127.0.0.1", port)) as c:
        c.sendall(b"hello %d" % i)
        c.shutdown(socket.SHUT_WR)
        replies.append(b"".join(iter(lambda: c.recv(1024), b"")))
server.close()
print(replies)

a, b = socket.socketpair()
payload = bytes(range(256)) * 8192
received = bytearray()
sink = threading.Thread(target=lambda: [received.extend(c) for c in iter(lambda: b.recv(65536), b"")])
sink.start()
a.sendall(payload)
a.shutdown(socket.SHUT_WR)
sink.join()
print(len(received), received == payload)

c, d = socket.socketpair()
ready = []
waiter = threading.Thread(target=lambda: ready.append(select.select([d], [], [], 30)[0] == [d]))
waiter.start()
threading.Event().wait(0.05)
c.send(b"x")
waiter.join()
print(ready, d.recv(1))

d.settimeout(0.05)
timeouts = []
t = threading.Thread(target=lambda: timeouts.append(select.select([d], [], [], 0.05)))
t.start(), t.join()
try:
    d.recv(1)
except TimeoutError as error:
    print("timeout", error, d.gettimeout(), timeouts)
for s in (a, b, c, d):
    s.close()
