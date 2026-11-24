//! Exit-time profile files for the `x2` command. CPU formats share one sampling session;
//! the heap is captured only after sampling stops, so profiling itself is not a hotspot.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::mem::MaybeUninit;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{process, ptr};

use vm::program::ProfileOptions;
use vm::{VmThread, cpu_profile, heap_profile::HeapProfile};

/// Starts the requested capture and registers its writer before the target runs.
pub(super) fn start(vm: &mut VmThread, options: ProfileOptions) {
    if options == ProfileOptions::default() {
        return;
    }
    if options.heap && options.heap_md {
        eprintln!("x2: both heap formats requested; using --heap-prof-md");
    }
    if (options.cpu || options.cpu_md)
        && let Err(error) = cpu_profile::start(vm)
    {
        eprintln!("x2: cannot start CPU profiler: {error}");
    }
    vm.set_exit_profiles(options, write_profiles);
}

fn write_profiles(vm: &mut VmThread, options: ProfileOptions) {
    let cpu = cpu_profile::finish(vm);
    let stamp = match timestamp() {
        Ok(stamp) => stamp,
        Err(error) => {
            eprintln!("x2: cannot name profile files: {error}");
            return;
        }
    };
    let mut files = ProfileFiles { stamp, sequence: 0 };
    if let Some(cpu) = cpu {
        if options.cpu {
            files.write("CPU", "cpuprofile", |out| cpu.write_json(out));
        }
        if options.cpu_md {
            files.write("CPU", "md", |out| cpu.write_markdown(out));
        }
    }
    if options.heap_md {
        files.write("Heap", "md", |out| {
            HeapProfile::capture(vm).write_markdown(out)
        });
    } else if options.heap {
        files.write("Heap", "heapprofile", |out| {
            HeapProfile::capture(vm).write_json(out)
        });
    }
}

/// The local date and time in Bun/Node diagnostic filenames.
fn timestamp() -> io::Result<String> {
    let mut tm = MaybeUninit::<libc::tm>::uninit();
    // SAFETY: a null pointer requests only the return value; the reentrant localtime writes
    // to our tm and does not retain either pointer.
    let ok = unsafe {
        let now = libc::time(ptr::null_mut());
        #[cfg(unix)]
        {
            !libc::localtime_r(&raw const now, tm.as_mut_ptr()).is_null()
        }
        #[cfg(windows)]
        {
            libc::localtime_s(tm.as_mut_ptr(), &raw const now) == 0
        }
    };
    if !ok {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: localtime succeeded and initialized tm.
    let tm = unsafe { tm.assume_init() };
    Ok(format!(
        "{:04}{:02}{:02}.{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    ))
}

struct ProfileFiles {
    stamp: String,
    sequence: u32,
}

impl ProfileFiles {
    fn write(
        &mut self,
        kind: &str,
        extension: &str,
        emit: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
    ) {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let (name, file) = loop {
            self.sequence += 1;
            let name = format!(
                "{kind}.{}.{}.0.{:03}.{extension}",
                self.stamp,
                process::id(),
                self.sequence
            );
            match options.open(&name) {
                Ok(file) => break (name, file),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    eprintln!("x2: cannot create {name}: {error}");
                    return;
                }
            }
        };
        let mut out = BufWriter::new(file);
        match emit(&mut out).and_then(|()| out.flush()) {
            Ok(()) => eprintln!("x2: wrote {name}"),
            Err(error) => {
                drop(out);
                let _ = fs::remove_file(&name);
                eprintln!("x2: cannot write {name}: {error}");
            }
        }
    }
}
