//! Pickling and the GIL-keeping calls of ADR 0211, checked against CPython: the bytes
//! `pickle` writes for the builtin types every pool task carries, the results and errors of
//! socket receives and `sendall` that first try without releasing the GIL, and
//! `waitpid(WNOHANG)`, which never releases it; and `multiprocessing.connection.wait`.
//!
//! Expected values are CPython 3.15.2's for the same scripts (3.13 writes the same pickles).

mod support;

use std::path::PathBuf;
use std::process::Command;

/// Builds the payload every protocol pickles: shared references (memo), every integer opcode
/// boundary, floats, tuples of each length class, dicts, `str` with non-BMP text and `bytes`.
const PAYLOAD: &str = r#"import pickle
u = [1.0, 2.5]
payload = [u, u, 0, 1, -1, 255, 256, 65535, 65536, 2**31 - 1, -2**31, 2**31, 1 << 70, -(1 << 70),
           1.0, -0.0, 1e300, float('inf'), (), (1,), (1, 'a'), ('a', 'b', 'c', 'd'),
           {'k': b'v', 'n': None, 3: [True, False]}, {}, '', 'ascii', 'é€😀', b'', b'\x00\xff' * 3,
           [(i, i) for i in range(3)]]
"#;

/// `pickle.dumps(payload, protocol).hex()` for protocols 0 to 5, as CPython writes them.
const CPYTHON_PICKLES: [&str; 6] = [
    "286c70300a286c70310a46312e300a6146322e350a616167310a6149300a6149310a61492d310a61493235350a61493235360a614936353533350a614936353533360a6149323134373438333634370a61492d323134373438333634380a614c323134373438333634384c0a614c313138303539313632303731373431313330333432344c0a614c2d313138303539313632303731373431313330333432344c0a6146312e300a61462d302e300a614631652b3330300a6146696e660a612874612849310a7470320a612849310a56610a70330a7470340a612867330a56620a70350a56630a70360a56640a70370a7470380a61286470390a566b0a7031300a635f636f646563730a656e636f64650a7031310a2856760a7031320a566c6174696e310a7031330a747031340a527031350a73566e0a7031360a4e7349330a286c7031370a4930310a614930300a61736128647031380a61560a7031390a615661736369690a7032300a6156e95c75323061635c5530303031663630300a7032310a61635f5f6275696c74696e5f5f0a62797465730a7032320a2874527032330a616731310a28565c7530303030ff5c7530303030ff5c7530303030ff0a7032340a6731330a747032350a527032360a61286c7032370a2849300a49300a747032380a612849310a49310a747032390a612849320a49320a747033300a61612e",
    "5d7100285d710128473ff00000000000004740040000000000006568014b004b014affffffff4bff4d00014dffff4a000001004affffff7f4a000000804c323134373438333634384c0a4c313138303539313632303731373431313330333432344c0a4c2d313138303539313632303731373431313330333432344c0a473ff0000000000000478000000000000000477e37e43c8800759c477ff000000000000029284b01747102284b0158010000006171037471042868035801000000627105580100000063710658010000006471077471087d71092858010000006b710a635f636f646563730a656e636f64650a710b28580100000076710c58060000006c6174696e31710d74710e52710f58010000006e71104e4b035d7111284930310a4930300a65757d7112580000000071135805000000617363696971145809000000c3a9e282acf09f98807115635f5f6275696c74696e5f5f0a62797465730a711629527117680b28580900000000c3bf00c3bf00c3bf7118680d74711952711a5d711b28284b004b0074711c284b014b0174711d284b024b0274711e65652e",
    "80025d7100285d710128473ff00000000000004740040000000000006568014b004b014affffffff4bff4d00014dffff4a000001004affffff7f4a000000808a0500000080008a090000000000000000408a090000000000000000c0473ff0000000000000478000000000000000477e37e43c8800759c477ff0000000000000294b018571024b0158010000006171038671042868035801000000627105580100000063710658010000006471077471087d71092858010000006b710a635f636f646563730a656e636f64650a710b580100000076710c58060000006c6174696e31710d86710e52710f58010000006e71104e4b035d711128888965757d7112580000000071135805000000617363696971145809000000c3a9e282acf09f98807115635f5f6275696c74696e5f5f0a62797465730a711629527117680b580900000000c3bf00c3bf00c3bf7118680d86711952711a5d711b284b004b0086711c4b014b0186711d4b024b0286711e65652e",
    "80035d7100285d710128473ff00000000000004740040000000000006568014b004b014affffffff4bff4d00014dffff4a000001004affffff7f4a000000808a0500000080008a090000000000000000408a090000000000000000c0473ff0000000000000478000000000000000477e37e43c8800759c477ff0000000000000294b018571024b0158010000006171038671042868035801000000627105580100000063710658010000006471077471087d71092858010000006b710a430176710b58010000006e710c4e4b035d710d28888965757d710e5800000000710f5805000000617363696971105809000000c3a9e282acf09f9880711143007112430600ff00ff00ff71135d7114284b004b008671154b014b018671164b024b0286711765652e",
    "800495f0000000000000005d94285d9428473ff00000000000004740040000000000006568014b004b014affffffff4bff4d00014dffff4a000001004affffff7f4a000000808a0500000080008a090000000000000000408a090000000000000000c0473ff0000000000000478000000000000000477e37e43c8800759c477ff0000000000000294b0185944b018c01619486942868038c0162948c0163948c01649474947d94288c016b94430176948c016e944e4b035d9428888965757d948c00948c056173636969948c09c3a9e282acf09f988094430094430600ff00ff00ff945d94284b004b0086944b014b0186944b024b02869465652e",
    "800595f0000000000000005d94285d9428473ff00000000000004740040000000000006568014b004b014affffffff4bff4d00014dffff4a000001004affffff7f4a000000808a0500000080008a090000000000000000408a090000000000000000c0473ff0000000000000478000000000000000477e37e43c8800759c477ff0000000000000294b0185944b018c01619486942868038c0162948c0163948c01649474947d94288c016b94430176948c016e944e4b035d9428888965757d948c00948c056173636969948c09c3a9e282acf09f988094430094430600ff00ff00ff945d94284b004b0086944b014b0186944b024b02869465652e",
];

/// Runs `x2` on `script` (written to a scratch file named `name`) with `args`; returns stdout
/// of a successful run.
fn run(name: &str, script: &str, args: &[&str]) -> String {
    let directory = std::env::temp_dir().join(format!("x2-pickle-gil-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("scratch directory");
    let path: PathBuf = directory.join(name);
    std::fs::write(&path, script).expect("write script");
    let output = Command::new(support::x2())
        .arg(&path)
        .args(args)
        .env_remove("X2_MP_START_METHOD")
        .env_remove("X2_OWN_LIB")
        .env_remove("PYTHONPATH")
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{name} {args:?}: {stderr}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn pickles_of_pool_payloads_are_byte_identical_to_cpython() {
    let script = format!(
        "{PAYLOAD}\nfrom multiprocessing.reduction import ForkingPickler\n\
         for proto in range(6):\n    data = pickle.dumps(payload, proto)\n    \
         assert pickle.loads(data) == payload\n    print(data.hex())\n\
         forking = bytes(ForkingPickler.dumps(payload))\n\
         print(forking == pickle.dumps(payload, 5), pickle.loads(forking) == payload)\n\
         again = pickle.loads(pickle.dumps(payload, 5))\n\
         print(again[0] is again[1])\n"
    );
    let stdout = run("pickles.py", &script, &[]);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 8, "{stdout}");
    for (protocol, expected) in CPYTHON_PICKLES.iter().enumerate() {
        assert_eq!(lines[protocol], *expected, "protocol {protocol}");
    }
    assert_eq!(lines[6], "True True");
    assert_eq!(lines[7], "True");
}

/// Receives and sends whose data is there at once, that must wait for another thread, peeks,
/// timeouts, non-blocking sockets, a reset reported once, and datagrams.
const SOCKETS: &str = r#"import socket, struct, threading, time
results = []
def check(name, value): results.append(f'{name}={value!r}')
a, b = socket.socketpair()
b.sendall(b'hello')
check('recv', a.recv(100))
b.sendall(b'peek')
check('peek', a.recv(100, socket.MSG_PEEK))
check('after-peek', a.recv(100))
buf = bytearray(8)
b.sendall(b'abc')
check('recv_into', (a.recv_into(buf), bytes(buf[:3])))
# a receive that has to wait for another thread to send
t = threading.Thread(target=lambda: (time.sleep(0.05), b.sendall(b'late')))
t.start(); check('late', a.recv(10)); t.join()
# sendall larger than the socket buffers while another thread drains
big = bytes(range(256)) * 16384
got = []
def drain():
    n = 0
    while n < len(big):
        chunk = b.recv(65536); got.append(chunk); n += len(chunk)
t = threading.Thread(target=drain); t.start(); a.sendall(big); t.join()
check('sendall', b''.join(got) == big)
a.settimeout(0.05)
try: a.recv(1)
except TimeoutError as e: check('timeout', str(e))
a.setblocking(False)
try: a.recv(1)
except BlockingIOError as e: check('nonblocking', type(e).__name__)
a.close(); b.close()
# a reset is reported once, then the stream ends
srv = socket.socket(); srv.bind(('127.0.0.1', 0)); srv.listen()
cli = socket.create_connection(srv.getsockname())
conn, _ = srv.accept()
cli.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack('ii', 1, 0))
cli.close(); time.sleep(0.05)
try: conn.recv(10); check('reset', 'none')
except ConnectionResetError as e: check('reset', type(e).__name__)
check('after-reset', conn.recv(10))
conn.close(); srv.close()
# udp recvfrom/recvfrom_into
u1 = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); u1.bind(('127.0.0.1', 0))
u2 = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); u2.bind(('127.0.0.1', 0))
u2.sendto(b'dgram', u1.getsockname())
data, addr = u1.recvfrom(100); check('recvfrom', (data, addr == u2.getsockname()))
u2.sendto(b'dg2', u1.getsockname())
n, addr = u1.recvfrom_into(buf); check('recvfrom_into', (n, bytes(buf[:n])))
u1.close(); u2.close()
print('\n'.join(results))
"#;

#[test]
fn socket_calls_that_keep_the_gil_return_what_cpython_returns() {
    let expected = r#"recv=b'hello'
peek=b'peek'
after-peek=b'peek'
recv_into=(3, b'abc')
late=b'late'
sendall=True
timeout='timed out'
nonblocking='BlockingIOError'
reset='ConnectionResetError'
after-reset=b''
recvfrom=(b'dgram', True)
recvfrom_into=(3, b'dg2')
"#;
    assert_eq!(run("sockets.py", SOCKETS, &[]), expected);
}

#[test]
fn waitpid_without_hang_probes_a_running_child_then_reaps_it() {
    let script = "import os, time\n\
                  r, w = os.pipe()\n\
                  pid = os.fork()\n\
                  if pid == 0:\n    os.read(r, 1)\n    os._exit(3)\n\
                  print(os.waitpid(pid, os.WNOHANG))\n\
                  os.write(w, b'x')\n\
                  while (found := os.waitpid(pid, os.WNOHANG)) == (0, 0):\n    time.sleep(0.001)\n\
                  print(found[0] == pid, os.waitstatus_to_exitcode(found[1]))\n\
                  try:\n    os.waitpid(pid, os.WNOHANG)\n\
                  except ChildProcessError as e:\n    print(type(e).__name__)\n";
    assert_eq!(
        run("waitpid.py", script, &[]),
        "(0, 0)\nTrue 3\nChildProcessError\n"
    );
}

/// `multiprocessing.connection.wait` over pipes, sockets and `Connection`s: zero, negative and
/// positive timeouts, result order, hang-up, a duplicate descriptor, a closed one, a bad object, a
/// descriptor past `FD_SETSIZE` and a wake-up from another thread. macOS serves it with
/// `select(2)` where that reports the same objects and falls back to the selector otherwise
/// (ADR 0211).
const WAIT: &str = r#"import os, time, socket, threading
from multiprocessing import Pipe
from multiprocessing.connection import wait
r, w = Pipe(duplex=False)
print('idle', wait([r], 0), wait([r], -1))
t = time.monotonic(); print('timeout', wait([r], 0.05), time.monotonic() - t >= 0.05)
w.send(1)
print('ready', wait([r]) == [r], wait([r, w], 0) == [r])
a, b = socket.socketpair()
fa, fb = os.pipe()
os.write(fb, b'x')
print('order', wait([a, fa, r], 0) == [fa, r])
b.close()
print('hangup', wait([a], 0) == [a])
try:
    wait([r, r.fileno()], 0)
except KeyError:
    print('duplicate KeyError')
x, y = os.pipe(); os.close(x)
print('closed', wait([x, fa], 0) == [x, fa])
try:
    wait([object()], 0)
except ValueError as e:
    print('bad', str(e).startswith('Invalid file object'))
high = os.dup2(fa, 2000)
print('past FD_SETSIZE', wait([high], 0) == [high])
os.read(fa, 1)
threading.Timer(0.05, lambda: os.write(fb, b'y')).start()
t = time.monotonic(); print('woken', wait([fa]) == [fa], time.monotonic() - t > 0.03)
"#;

#[test]
fn connection_wait_reports_what_cpython_reports() {
    let expected = "idle [] []\ntimeout [] True\nready True True\norder True\nhangup True\nduplicate KeyError\nclosed True\nbad True\npast FD_SETSIZE True\nwoken True True\n";
    assert_eq!(run("wait.py", WAIT, &[]), expected);
}
