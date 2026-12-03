//! On a terminal, interactive mode is the stdlib's `_pyrepl` (ADR 0029): colored prompts,
//! syntax highlighting and auto-indentation, as in CPython's REPL. The session runs on a
//! pseudo-terminal.

mod support;

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{env, process, ptr};

/// How long the debug binary may take to start, import `site` and `_pyrepl`, and finish.
const DEADLINE: Duration = Duration::from_secs(120);

/// A pseudo-terminal: the test reads and types through `master`, the child's standard
/// streams are `slave`. Holding `slave` keeps the child's last output readable after it
/// exits.
struct Pty {
    master: File,
    slave: OwnedFd,
}

impl Pty {
    fn open() -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 24,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `openpty` stores two new descriptors in `master` and `slave`; a null name
        // and terminal state ask for the defaults, `size` outlives the call.
        let status = unsafe {
            libc::openpty(
                &raw mut master,
                &raw mut slave,
                ptr::null_mut(),
                ptr::null_mut::<libc::termios>(),
                &raw mut size,
            )
        };
        assert_eq!(status, 0, "openpty: {}", io::Error::last_os_error());
        // SAFETY: both descriptors were just opened and nothing else owns them.
        unsafe {
            Self {
                master: File::from_raw_fd(master),
                slave: OwnedFd::from_raw_fd(slave),
            }
        }
    }

    fn stream(&self) -> Stdio {
        Stdio::from(self.slave.try_clone().expect("duplicate the terminal"))
    }

    /// Appends what the child wrote within `timeout`; false when it wrote nothing.
    fn read_into(&mut self, output: &mut Vec<u8>, timeout: Duration) -> bool {
        let mut poll = libc::pollfd {
            fd: self.master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll` is one valid `pollfd`.
        let ready = unsafe { libc::poll(&raw mut poll, 1, timeout.as_millis() as libc::c_int) };
        if ready <= 0 {
            return false;
        }
        let mut buffer = [0; 4096];
        let read = self.master.read(&mut buffer).unwrap_or(0);
        output.extend_from_slice(&buffer[..read]);
        read > 0
    }

    /// Reads until `done` holds for the output so far, or the child exits (then drains it).
    fn read_until(
        &mut self,
        child: &mut Child,
        output: &mut Vec<u8>,
        done: impl Fn(&str) -> bool,
    ) -> Option<ExitStatus> {
        let deadline = Instant::now() + DEADLINE;
        while !done(&String::from_utf8_lossy(output)) {
            if let Some(status) = child.try_wait().expect("poll the child") {
                while self.read_into(output, Duration::ZERO) {}
                return Some(status);
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("timed out; output: {:?}", String::from_utf8_lossy(output));
            }
            self.read_into(output, Duration::from_millis(50));
        }
        None
    }
}

#[test]
fn js_raw_input_preserves_output_newlines_and_delivers_shortcuts() {
    let mut pty = Pty::open();
    let mut child = Command::new(support::x2())
        .args(["-e", r#"
const input = process.stdin;
input.setRawMode(true);
input.setEncoding("utf8");
input.once("data", key => {
    process.stdout.write("key " + key.charCodeAt(0) + "\n");
    input.pause();
    input.setRawMode(false);
});
process.stdout.write("ready\n");
"#])
        .stdin(pty.stream())
        .stdout(pty.stream())
        .stderr(pty.stream())
        .spawn()
        .expect("start JS on the terminal");
    let mut output = Vec::new();
    assert!(pty.read_until(&mut child, &mut output, |s| s.contains("ready")).is_none(), "{output:?}");
    pty.master.write_all(b"\x01").expect("type Ctrl+A without Enter");
    let status = pty.read_until(&mut child, &mut output, |_| false).expect("terminal child exited");
    assert!(status.success(), "{status}: {output:?}");
    assert_eq!(output, b"ready\r\nkey 1\r\n");
}

#[test]
fn js_tty_streams_report_the_terminal_resize_and_read_raw_keys() {
    let mut pty = Pty::open();
    let mut child = Command::new(support::x2())
        .args(["-e", r#"
const tty = require("node:tty");
const fs = require("node:fs");
const output = process.stdout;
const input = new tty.ReadStream(0);
const fake = new tty.ReadStream(fs.openSync("/dev/null", "r"));
fake.on("error", error => output.write(`${error.syscall} failed, raw ${fake.isRaw}\n`));
fake.setRawMode(true);
fake.destroy();
console.log(tty.isatty(0), tty.isatty(1), process.stdin instanceof tty.ReadStream, output instanceof tty.WriteStream, process.stderr instanceof tty.WriteStream);
process.stderr.columns = 42;
output.write(`${output.columns}x${output.rows} ${process.stderr.columns}\n`);
output.on("resize", () => output.write(`resize ${output.columns}x${output.rows}\n`));
input.setRawMode(true);
input.setEncoding("utf8");
input.once("data", key => {
    output.write(`key ${key.charCodeAt(0)}\n`);
    input.setRawMode(false);
    input.destroy();
});
output.write("ready\n");
"#])
        .stdin(pty.stream())
        .stdout(pty.stream())
        .stderr(pty.stream())
        .spawn()
        .expect("start JS on the terminal");
    let mut output = Vec::new();
    assert!(pty.read_until(&mut child, &mut output, |s| s.contains("ready")).is_none(), "{output:?}");
    let size = libc::winsize {
        ws_row: 30,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `size` is a valid winsize for the open master. The child has no controlling
    // terminal, so it hears of the change only from the signal sent below.
    assert_eq!(unsafe { libc::ioctl(pty.master.as_raw_fd(), libc::TIOCSWINSZ, &raw const size) }, 0);
    // SAFETY: plain signal to the child this test started.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGWINCH) }, 0);
    assert!(pty.read_until(&mut child, &mut output, |s| s.contains("resize")).is_none(), "{output:?}");
    pty.master.write_all(b"\x01").expect("type Ctrl+A without Enter");
    let status = pty.read_until(&mut child, &mut output, |_| false).expect("terminal child exited");
    assert!(status.success(), "{status}: {output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output),
        "setRawMode failed, raw false\r\ntrue true true true true\r\n100x24 42\r\nready\r\n\
         resize 120x30\r\nkey 1\r\n"
    );
}

#[test]
fn a_terminal_session_runs_the_highlighting_auto_indenting_repl() {
    let mut pty = Pty::open();
    let history = env::temp_dir().join(format!("x2-repl-history-{}", process::id()));
    let mut child = Command::new(support::x2())
        .arg("-q")
        .env("TERM", "xterm-256color")
        .env("PYTHON_COLORS", "1")
        .env("PYTHON_HISTORY", &history)
        .env_remove("PYTHONSTARTUP")
        .env_remove("PYTHON_BASIC_REPL")
        .env_remove("PYTHONINSPECT")
        .stdin(pty.stream())
        .stdout(pty.stream())
        .stderr(pty.stream())
        .spawn()
        .expect("start x2");
    let mut output = Vec::new();
    let exited = pty.read_until(&mut child, &mut output, |text| text.contains(">>> "));
    assert!(exited.is_none(), "{:?}", String::from_utf8_lossy(&output));
    // `_pyrepl` indents the body after `def …:`, the blank line ends the block, Ctrl-D quits.
    pty.master
        .write_all(b"def f(x):\rreturn x + 1\r\rf(41)\r\x04")
        .expect("type into the terminal");
    let status = pty
        .read_until(&mut child, &mut output, |_| false)
        .expect("the session ends");
    let _ = fs::remove_file(&history);
    let text = String::from_utf8_lossy(&output);
    assert!(status.success(), "{status}: {text:?}");
    assert!(!text.contains("can't use pyrepl"), "{text:?}");
    assert!(text.contains("\x1b[1;35m>>> "), "colored ps1: {text:?}");
    assert!(
        text.contains("\x1b[1;34mdef\x1b[0m"),
        "highlighted keyword: {text:?}"
    );
    assert!(
        text.contains("\x1b[1;35m... \x1b[0m    "),
        "indented body: {text:?}"
    );
    assert!(text.contains("42\r\n"), "the call's value: {text:?}");
}
