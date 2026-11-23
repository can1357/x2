//! JIT code listings and profiler hooks (docs/contracts/jit.md §10.5 "Listings" and "Profiler
//! hooks"): `--jit-dump=asm` disassembles every instruction of trace bodies and baseline code
//! (no word of them prints as data), and `--jit-perf` writes a jitdump file whose code loads
//! carry the installed code and whose line tables point into the listing files.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

/// Hot loops over ints, floats, strs, a dict, a call and a list: traces with guards, helper
/// calls, allocations and side exits.
const SOURCE: &str = "\
def scale(x):
    return x * 1.5

def main():
    total = 0
    acc = 0.0
    seen = {}
    words = ['a', 'bb', 'ccc']
    out = []
    for i in range(3000):
        total += i % 7
        acc += scale(i)
        w = words[i % 3]
        seen[w] = seen.get(w, 0) + 1
        if i % 5 == 0:
            out.append(w + str(i))
    print(total, acc, sorted(seen.items()), len(out))
main()
";

/// The program's output.
const OUTPUT: &str = "8994 6747750.0 [('a', 1000), ('bb', 1000), ('ccc', 1000)] 600\n";

/// Writes the program to a fresh file named after `tag`.
fn program(tag: &str) -> PathBuf {
    let path =
        std::env::temp_dir().join(format!("x2_jit_listing_{tag}_{}.py", std::process::id()));
    std::fs::write(&path, SOURCE).expect("write the program");
    path
}

/// Runs x2 with `args` on the program; its stdout, and the child's pid.
fn run(path: &Path, args: &[&str]) -> (String, u32) {
    let child = Command::new(support::x2())
        .args(args)
        .arg(path)
        .env("PYTHONHASHSEED", "0")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run x2");
    let pid = child.id();
    let output = child.wait_with_output().expect("wait for x2");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "x2 failed: {stderr}");
    (String::from_utf8_lossy(&output.stdout).into_owned(), pid)
}

/// Whether a listing line prints data rather than an instruction.
fn is_data(line: &str) -> bool {
    line.contains(".word") || line.contains(".byte")
}

/// The instruction lines of the listing regions `--jit-dump=asm` printed whose title starts
/// with `kind`, from each `-- body` (traces) or `-- prologue` (baseline) to the next region,
/// one list per region.
fn code_regions<'a>(stdout: &'a str, kind: &str) -> Vec<Vec<&'a str>> {
    let mut regions: Vec<Vec<&str>> = Vec::new();
    let (mut listing, mut code) = (false, false);
    for line in stdout.lines() {
        if let Some(title) = line.strip_prefix("=== ") {
            listing = title.starts_with(kind);
            code = false;
        } else if let Some(region) = line.strip_prefix("-- ") {
            code = listing && matches!(region, "body" | "prologue");
            if code {
                regions.push(Vec::new());
            }
        } else if code
            && line.starts_with("  ")
            && let Some(region) = regions.last_mut()
        {
            region.push(line);
        }
    }
    regions
}

#[test]
fn asm_listings_decode_every_instruction() {
    let path = program("asm");
    let (traced, _) = run(
        &path,
        &[
            "--jit=on",
            "--jit-hotloop=50",
            "--baseline=off",
            "--jit-dump=asm",
        ],
    );
    let (baseline, _) = run(&path, &["--jit=off", "--baseline=always", "--jit-dump=asm"]);
    let _ = std::fs::remove_file(&path);
    for (stdout, kind) in [(&traced, "trace "), (&baseline, "baseline ")] {
        assert!(stdout.ends_with(OUTPUT), "program output: {stdout}");
        let regions = code_regions(stdout, kind);
        let lines: usize = regions.iter().map(Vec::len).sum();
        assert!(lines > 50, "{kind}listings with code: {stdout}");
        // A baseline function's constant pool trails its code; nothing before it is data.
        let data: Vec<_> = regions
            .iter()
            .flat_map(|region| {
                let pool = region.iter().rev().take_while(|line| is_data(line)).count();
                &region[..region.len() - pool]
            })
            .filter(|line| is_data(line))
            .collect();
        assert!(data.is_empty(), "undecoded {kind}code: {data:#?}");
    }
    // The A64 trace id and exit count often decode as valid UDF instructions. The
    // listing must use the stub layout, not an invalid-opcode heuristic, to identify data.
    #[cfg(target_arch = "aarch64")]
    for header in traced.match_indices("\n-- exit stubs\n").map(|(i, _)| i) {
        assert!(traced[..header].lines().rev().take(2).all(|line| line.contains("  .word 0x")));
    }
    // Trace code is annotated with its IR, exits and source lines.
    assert!(traced.contains(";; exit 0: pc "), "exit notes: {traced}");
    assert!(traced.contains(" > int SLOAD "), "IR notes: {traced}");
    assert!(traced.contains("acc += scale(i)"), "source notes: {traced}");
    assert!(
        traced.contains("; exit "),
        "branches to exit stubs are named: {traced}"
    );
}

/// The records of a jitdump file: `(id, timestamp, body)`.
/// A code-load record's address, size and symbol name.
type CodeEntry = (u64, u32, String);

fn records(dump: &[u8]) -> Vec<(u32, u64, &[u8])> {
    let word = |at: usize| u32::from_ne_bytes(dump[at..at + 4].try_into().expect("u32"));
    assert_eq!(word(0), 0x4a69_5444, "jitdump magic");
    let mut at = word(8) as usize;
    let mut out = Vec::new();
    while at < dump.len() {
        let (id, size) = (word(at), word(at + 4) as usize);
        let time = u64::from_ne_bytes(dump[at + 8..at + 16].try_into().expect("u64"));
        out.push((id, time, &dump[at + 16..at + size]));
        at += size;
    }
    assert_eq!(at, dump.len(), "records end with the file");
    out
}

#[test]
fn jitdump_describes_trace_code_and_points_into_listings() {
    let path = program("perf");
    let (stdout, pid) = run(
        &path,
        &[
            "--jit=on",
            "--jit-hotloop=50",
            "--baseline=off",
            "--jit-perf",
        ],
    );
    let _ = std::fs::remove_file(&path);
    assert_eq!(stdout, OUTPUT);
    let dump_path = format!("/tmp/jit-{pid}.dump");
    let dump = std::fs::read(&dump_path).expect("the jitdump file");
    let markers = std::fs::read_to_string(format!("/tmp/marker-{pid}.txt")).expect("markers");
    let mut traces = 0;
    let mut table: Option<(u64, Vec<CodeEntry>)> = None;
    for (id, _, body) in records(&dump) {
        let u64_at = |at: usize| u64::from_ne_bytes(body[at..at + 8].try_into().expect("u64"));
        match id {
            2 => {
                let mut entries = Vec::new();
                let mut at = 16;
                for _ in 0..u64_at(8) {
                    let line = u32::from_ne_bytes(body[at + 8..at + 12].try_into().expect("u32"));
                    let end = at + 16 + body[at + 16..].iter().position(|&b| b == 0).expect("nul");
                    let file = String::from_utf8_lossy(&body[at + 16..end]).into_owned();
                    entries.push((u64_at(at), line, file));
                    at = end + 1;
                }
                table = Some((u64_at(0), entries));
            }
            0 => {
                let (addr, size) = (u64_at(16), u64_at(24));
                let end = 40 + body[40..].iter().position(|&b| b == 0).expect("nul");
                let name = String::from_utf8_lossy(&body[40..end]).into_owned();
                assert_eq!(body.len() - end - 1, size as usize, "{name}: code bytes");
                if !name.starts_with("trace ") || name.ends_with("fast exits") {
                    continue;
                }
                traces += 1;
                let (start, entries) = table.take().expect("a line table before each trace");
                assert_eq!(start, addr, "{name}: table address");
                assert_eq!(entries.first().map(|entry| entry.0), Some(addr), "{name}");
                assert!(entries.is_sorted_by_key(|entry| entry.0), "{name}: sorted");
                let listing = std::fs::read_to_string(&entries[0].2).expect("listing file");
                let lines = listing.lines().count() as u32;
                assert!(listing.starts_with(&name), "{name}: listing title");
                for (at, line, _) in &entries {
                    assert!(
                        *at < addr + size && (1..=lines).contains(line),
                        "{name}: {at:#x}"
                    );
                }
            }
            _ => {}
        }
    }
    let _ = std::fs::remove_file(&dump_path);
    let _ = std::fs::remove_file(format!("/tmp/marker-{pid}.txt"));
    let _ = std::fs::remove_dir_all(format!("/tmp/x2-jit-{pid}"));
    assert!(traces > 0, "trace code loads");
    assert!(
        markers.contains(" record trace "),
        "recording spans: {markers}"
    );
}
