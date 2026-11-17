# tier: 6
# features: ssl, tls
# expect: stdout
# A TLS handshake between two in-process SSLObjects over MemoryBIOs, data both ways, ALPN,
# peer certificates, verification failure and unwrap.
import os, ssl, tempfile
from _certs import CA, SERVER

def pump(pairs):
    for out, inc in pairs:
        inc.write(out.read())

def handshake(client, server, pairs):
    done = [False, False]
    for _ in range(8):
        for index, obj in enumerate((client, server)):
            try:
                done[index] = done[index] or obj.do_handshake() or True
            except ssl.SSLWantReadError:
                pass
        pump(pairs)
        if all(done):
            return "done"

with tempfile.TemporaryDirectory() as tmp:
    ca, key = os.path.join(tmp, "ca.pem"), os.path.join(tmp, "server.pem")
    with open(ca, "w") as f: f.write(CA)
    with open(key, "w") as f: f.write(SERVER)
    sctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); sctx.load_cert_chain(key)
    cctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT); cctx.load_verify_locations(ca)
    sctx.set_alpn_protocols(["h2", "http/1.1"]); cctx.set_alpn_protocols(["http/1.1"])
    print(cctx.cert_store_stats(), [c["subject"][-1] for c in cctx.get_ca_certs()])

for host in ("localhost-ecc", "example.org"):
    ci, co, si, so = (ssl.MemoryBIO() for _ in range(4))
    client = cctx.wrap_bio(ci, co, server_hostname=host)
    server = sctx.wrap_bio(si, so, server_side=True)
    try:
        print(host, handshake(client, server, [(co, si), (so, ci)]))
    except ssl.SSLCertVerificationError as error:
        print(host, error.reason, error.verify_code, error.verify_message)
        continue
    print(client.version(), server.version(), client.selected_alpn_protocol())
    print(client.getpeercert()["subject"], client.getpeercert()["notAfter"])
    print(server.getpeercert(), client.server_side, server.server_side, client.server_hostname)
    chain = client.get_verified_chain()
    print(len(chain), [ssl.DER_cert_to_PEM_cert(der)[:27] for der in chain])
    print(client.write(b"ping"), server.pending())
    pump([(co, si)])
    print(server.read(), server.write(b"pong" * 3))
    pump([(so, ci)])
    print(client.read(5), client.pending(), client.read())
    try:
        client.read()
    except ssl.SSLWantReadError as error:
        print(type(error).__name__, error.errno)
    try:
        client.unwrap()
    except ssl.SSLWantReadError:
        print("unwrap wants read", co.pending > 0)
