import http.client
import socket
from http.server import BaseHTTPRequestHandler

N = 1500

class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        value = int(self.rfile.read1(-1))
        self.send_response(200)
        self.end_headers()
        self.wfile.write(str(value).encode('utf-8'))

    def log_message(self, format, *args):
        pass

class Loopback(http.client.HTTPConnection):
    def connect(self):
        self.sock, self.peer = socket.socketpair()

    def getresponse(self):
        Handler(self.peer, ('127.0.0.1', 0), None)
        self.peer.close()
        return super().getresponse()

def main():
    total = 0
    for i in range(1, N + 1):
        conn = Loopback('localhost', 8000)
        conn.request('POST', '/', str(i).encode('utf-8'),
                     {'Content-Type': 'application/x-www-form-urlencoded', 'Connection': 'close'})
        with conn.getresponse() as resp:
            total += int(resp.read().decode('utf-8'))
        conn.close()
    print(total)

main()
