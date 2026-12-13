//! Heap image files (ADR 0213): when a start-up may use an image ([`Plan`]), its validity
//! key, where images live, reading and writing them, and the detached writer process.
//!
//! Images live in `<user cache>/x2/heap/<build id>/<profile>-<key digest>.img`, owned by the
//! user and not writable by others, written to a temporary file and renamed into place. A
//! start-up that finds none runs cold and starts a writer: the same command line with
//! `X2_HEAP_IMAGE=write`, detached, which builds the start-up for a capture, writes the
//! image and exits without running the program. A writer that cannot capture leaves a
//! `.no` file with the reason, so later start-ups do not start it again.

use core::fmt::Write as _;
use std::borrow::Cow;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
#[cfg(not(all(unix, not(target_os = "emscripten"))))]
use std::io::Read;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use super::Profile;
use crate::program::{Invocation, Target};
use crate::state::{VmConfig, VmThread};

/// What `X2_HEAP_IMAGE` asks of this process.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// `0` or `off`: never read or write images.
    Off,
    /// Unset, `1` or `on`: restore from an image when one is valid, else run cold and start a
    /// writer.
    On,
    /// `info`: as `On`, and say on standard error what happened.
    Info,
    /// `verify`: run cold as for a capture, restore the image (if any) into a second
    /// interpreter and compare the two object by object; a difference exits with status 70.
    Verify,
    /// `roundtrip`: capture this process's start-up, restore it into a second interpreter in
    /// this process and compare the two (no file).
    Roundtrip,
    /// `write`: the writer process: build the start-up for a capture, write the image, exit.
    Write,
}

impl Mode {
    /// The mode `X2_HEAP_IMAGE` names; an unknown value is `On`.
    pub fn from_env() -> Self {
        match std::env::var_os("X2_HEAP_IMAGE")
            .as_deref()
            .and_then(|value| value.to_str())
        {
            Some("0" | "off") => Self::Off,
            Some("info") => Self::Info,
            Some("verify") => Self::Verify,
            Some("roundtrip") => Self::Roundtrip,
            Some("write") => Self::Write,
            _ => Self::On,
        }
    }

    /// Whether the start-up tries to restore from an image file.
    pub const fn restores(self) -> bool {
        matches!(self, Self::On | Self::Info)
    }

    /// Whether the start-up is built as for a capture.
    pub const fn captures(self) -> bool {
        matches!(self, Self::Verify | Self::Roundtrip | Self::Write)
    }
}

/// The bytes of an image file: a private read-only mapping of it, whose pages the restore
/// reads once (no copy through a buffer), unmapped on drop.
pub struct ImageBytes {
    #[cfg(all(unix, not(target_os = "emscripten")))]
    base: core::ptr::NonNull<u8>,
    #[cfg(not(all(unix, not(target_os = "emscripten"))))]
    bytes: Vec<u8>,
    len: usize,
}

impl ImageBytes {
    /// Maps the `len` bytes of `file`.
    #[cfg(all(unix, not(target_os = "emscripten")))]
    fn of(file: File, len: usize) -> Option<Self> {
        use std::os::fd::AsRawFd;
        if len == 0 {
            return None;
        }
        // SAFETY: maps a fresh read-only private view of the open file; nothing else refers
        // to the address range the kernel picks.
        let base = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return None;
        }
        Some(Self {
            base: core::ptr::NonNull::new(base.cast())?,
            len,
        })
    }

    /// Reads the `len` bytes of `file`.
    #[cfg(not(all(unix, not(target_os = "emscripten"))))]
    fn of(mut file: File, len: usize) -> Option<Self> {
        let mut bytes = Vec::with_capacity(len);
        file.read_to_end(&mut bytes).ok()?;
        let len = bytes.len();
        Some(Self { bytes, len })
    }
}

impl core::ops::Deref for ImageBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        #[cfg(all(unix, not(target_os = "emscripten")))]
        // SAFETY: the mapping holds `len` readable bytes until `drop`; the file is private to
        // its owner (`owned_privately`) and replaced by rename, never written in place.
        return unsafe { core::slice::from_raw_parts(self.base.as_ptr(), self.len) };
        #[cfg(not(all(unix, not(target_os = "emscripten"))))]
        return &self.bytes[..self.len];
    }
}

impl Drop for ImageBytes {
    fn drop(&mut self) {
        #[cfg(all(unix, not(target_os = "emscripten")))]
        // SAFETY: the mapping `of` made, unmapped once; no slice of it outlives `self`.
        unsafe {
            libc::munmap(self.base.as_ptr().cast(), self.len);
        }
    }
}

/// The environment variable holding the writer's canary: text no image may contain.
const CANARY: &str = "X2_HEAP_IMAGE_CANARY";

/// Variables that are not part of the key: they choose the image mode, or only the
/// process-bound part of the start-up reads them (the standard streams, the hash key).
const UNKEYED: [&str; 5] = [
    "X2_HEAP_IMAGE",
    CANARY,
    "PYTHONHASHSEED",
    "PYTHONIOENCODING",
    "PYTHONUNBUFFERED",
];

/// Probes whose change within this many seconds of a capture would be invisible to the
/// stamps (a file system's timestamp tick): the writer refuses.
const TICK: Duration = Duration::from_secs(2);

/// An image a start-up may use: its profile, key and file.
#[derive(Clone, Debug)]
pub struct Plan {
    /// The profile: `Base` under `-S`, `Site` otherwise.
    pub profile: Profile,
    /// The validity key, stored in the image and compared on restore.
    pub key: String,
    /// The image file.
    pub path: PathBuf,
    /// The paths whose stamps the key holds, and those the capture recorded
    /// ([`Self::add_probes`]).
    probes: Vec<PathBuf>,
}

impl Plan {
    /// The image `invocation` would use, or `None` when it uses none: a diagnostic or
    /// recording option, a JS start-up (a later profile), no readable executable or user
    /// cache directory.
    ///
    /// The key names everything the start-up up to the capture point reads besides the
    /// files the capture records ([`site_probes`]): the flags, options and configuration
    /// (but the hash seed: only whether it is 0), the `PYTHON*` and `X2_*` variables (but those
    /// only the process-bound part reads), `HOME`, the user and the user-site condition, the
    /// stamps of the executable and the standard library's directory; for the `Site` profile
    /// also the installation `program::locate` finds (from `argv[0]`, the working directory
    /// and `PATH`), macOS's `__PYVENV_LAUNCHER__`, and the working directory when `sys.path`
    /// holds a relative entry (`site` makes the entries absolute).
    pub fn of(invocation: &Invocation) -> Option<Self> {
        let flags = &invocation.flags;
        let config = &invocation.config;
        let python = match &invocation.target {
            Target::Script(script) => !crate::program::is_ts_or_js_file(Path::new(script)),
            Target::Module(_) | Target::Command(_) | Target::Stdin => true,
            Target::JsSource { .. } => false,
        };
        if !python
            || flags.verbose != 0
            || flags.import_time != 0
            || flags.fault_handler
            || invocation.tracemalloc != 0
            || invocation.record_file.is_some()
            || invocation.profiles != crate::program::ProfileOptions::default()
            || config.gc_stress
            || config.gc_at.is_some()
            || config.record != crate::state::Record::Off
        {
            return None;
        }
        let executable = pal::executable::current()?;
        let exe = std::env::current_exe().ok()?;
        let stdlib = crate::import::default_stdlib_path().to_path_buf();
        let profile = if flags.no_site {
            Profile::Base
        } else {
            Profile::Site
        };
        let mut key = String::with_capacity(1024);
        let _ = writeln!(key, "x2 heap image key {}", super::FILE_FORMAT);
        let _ = writeln!(key, "profile {}", profile.name());
        if profile == Profile::Site {
            let program = std::env::args_os()
                .next()
                .map_or_default(|program| program.to_string_lossy().into_owned());
            let cwd: Cow<'_, Path> = match &invocation.cwd {
                Some(cwd) => Cow::Borrowed(cwd.as_path()),
                None => Cow::Owned(std::env::current_dir().ok()?),
            };
            let installation = crate::program::locate(
                &program,
                &cwd,
                std::env::var("PATH").ok().as_deref(),
                Some(&exe),
            );
            let _ = writeln!(
                key,
                "installation {:?} {:?} {:?}",
                installation.executable, installation.base_executable, installation.venv_prefix
            );
            let _ = writeln!(key, "launcher {:?}", std::env::var_os("__PYVENV_LAUNCHER__"));
            if invocation.path.iter().any(|entry| Path::new(entry).is_relative()) {
                let _ = writeln!(key, "cwd {:?}", cwd.as_ref());
            }
            let _ = writeln!(key, "path {:?}", invocation.path);
        }
        let probes = vec![exe, stdlib];
        let _ = writeln!(key, "flags {:?}", invocation.flags);
        let _ = writeln!(
            key,
            "options {:?} {} {:?} {:?} {} {} {} {}",
            invocation.xoptions,
            invocation.bytes_warning,
            invocation.warnoptions,
            invocation.int_max_str_digits,
            invocation.cpu_count,
            invocation.no_addons,
            invocation.experimental_stream_iter,
            invocation.leaves_off,
        );
        // The seed itself is drawn per process; whether hashes are randomized at all
        // (`PYTHONHASHSEED=0`) is `sys.flags.hash_randomization`.
        let _ = writeln!(
            key,
            "config {:?} randomized {}",
            VmConfig {
                hash_seed: None,
                ..*config
            },
            config.hash_seed != Some(0)
        );
        let mut variables: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(name, _)| {
                name.to_str().is_some_and(|name| {
                    (name.starts_with("PYTHON") || name.starts_with("X2_"))
                        && !UNKEYED.contains(&name)
                        && (profile == Profile::Site || name != "PYTHONPATH")
                })
            })
            .collect();
        variables.sort();
        for (name, value) in variables {
            let _ = writeln!(key, "env {name:?}={value:?}");
        }
        let _ = writeln!(key, "home {:?}", std::env::var_os("HOME"));
        let _ = writeln!(key, "user {} site {}", user_id(), user_site_allowed());
        for probe in &probes {
            let _ = writeln!(key, "probe {probe:?} {:?}", super::stamp(probe));
        }
        let mut digest = [0_u8; 32];
        let mut sha = crate::sha2::Sha2::new(256);
        sha.update(key.as_bytes());
        sha.finish(&mut digest);
        let mut name = format!("{}-", profile.name());
        for byte in &digest[..12] {
            let _ = write!(name, "{byte:02x}");
        }
        name.push_str(".img");
        let mut build = String::new();
        for byte in &executable.build_id {
            let _ = write!(build, "{byte:02x}");
        }
        if build.is_empty() {
            build.push_str("unidentified");
        }
        let path = root()?.join(build).join(name);
        Some(Self {
            profile,
            key,
            path,
            probes,
        })
    }

    /// Adds the files a capture recorded ([`site_probes`]) to those the writer checks for a
    /// change within a timestamp tick.
    pub fn add_probes(&mut self, probes: &[PathBuf]) {
        self.probes.extend_from_slice(probes);
    }

    /// The image file's bytes when it is there and trustworthy: a regular file owned by this
    /// user and writable by no one else, mapped read-only.
    pub fn read(&self) -> Option<ImageBytes> {
        let file = File::open(&self.path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || !owned_privately(&metadata) {
            return None;
        }
        ImageBytes::of(file, usize::try_from(metadata.len()).ok()?)
    }

    /// Why the writer could not capture this image, when it left a `.no` file.
    pub fn refusal(&self) -> Option<String> {
        fs::read_to_string(self.path.with_extension("no")).ok()
    }

    /// Removes an image found stale or corrupt.
    pub fn discard(&self) {
        let _ = fs::remove_file(&self.path);
    }

    /// Starts the writer for this image, detached, unless one is at work or the writer
    /// refused before. Never waits for it: a thread reaps it.
    pub fn spawn_writer(&self) {
        if self.refusal().is_some() || !make_directory(self.path.parent()) {
            return;
        }
        let lock = self.path.with_extension("lock");
        if let Ok(metadata) = fs::metadata(&lock) {
            let fresh = metadata
                .modified()
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age < Duration::from_secs(60));
            if fresh {
                return;
            }
            let _ = fs::remove_file(&lock);
        }
        if OpenOptions::new().write(true).create_new(true).open(&lock).is_err() {
            return;
        }
        let Ok(executable) = std::env::current_exe() else {
            let _ = fs::remove_file(&lock);
            return;
        };
        let canary = format!("x2canary{:016x}", canary_bits());
        let mut command = Command::new(executable);
        command
            .args(std::env::args_os().skip(1))
            .env("X2_HEAP_IMAGE", "write")
            .env(CANARY, canary)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(all(unix, not(target_os = "emscripten")))]
        {
            use std::os::unix::process::CommandExt;
            // The same `argv[0]`: `sys.orig_argv` and the installation's location read it.
            if let Some(program) = std::env::args_os().next() {
                command.arg0(program);
            }
            command.process_group(0);
        }
        match command.spawn() {
            Ok(mut child) => {
                let _ = std::thread::Builder::new()
                    .name("x2-heap-image-writer".to_owned())
                    .spawn(move || child.wait());
            }
            Err(_) => {
                let _ = fs::remove_file(&lock);
            }
        }
    }

    /// The writer's last step, with the capture's bytes or refusal: refuses an image holding
    /// the canary or captured while a probe was within a timestamp tick of a change, else
    /// writes the bytes to a temporary file and renames it into place. A refusal of the
    /// capture or a canary found is recorded in the `.no` file (a probe within its tick or a
    /// failed write is not: the next start-up tries again). Removes the writer's lock, and the
    /// directories of builds untouched for a week.
    ///
    /// # Errors
    /// Why nothing was written.
    pub fn store(&self, captured: Result<Vec<u8>, String>) -> Result<(), String> {
        let canary = std::env::var_os(CANARY)
            .and_then(|canary| canary.into_string().ok())
            .filter(|canary| !canary.is_empty());
        let checked = captured.and_then(|bytes| match canary {
            Some(canary)
                if bytes
                    .windows(canary.len())
                    .any(|window| window == canary.as_bytes()) =>
            {
                Err("the image holds a value of the environment".to_owned())
            }
            _ => Ok(bytes),
        });
        let stored = match checked {
            Ok(bytes) => self.write(&bytes),
            Err(reason) => {
                self.refuse(&reason);
                Err(reason)
            }
        };
        let _ = fs::remove_file(self.path.with_extension("lock"));
        prune(self.path.parent());
        stored
    }

    fn write(&self, bytes: &[u8]) -> Result<(), String> {
        let now = SystemTime::now();
        for probe in &self.probes {
            let changed = fs::metadata(probe).ok().and_then(|metadata| changed_at(&metadata));
            if changed.is_some_and(|changed| now.duration_since(changed).unwrap_or_default() < TICK)
            {
                return Err(format!("{} changed within a timestamp tick", probe.display()));
            }
        }
        if !make_directory(self.path.parent()) {
            return Err("the image directory cannot be made".to_owned());
        }
        let temporary = self
            .path
            .with_extension(format!("tmp.{}", std::process::id()));
        let written = (|| {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(&temporary)?;
            file.write_all(bytes)?;
            file.sync_data()?;
            fs::rename(&temporary, &self.path)
        })();
        written.map_err(|error| {
            let _ = fs::remove_file(&temporary);
            error.to_string()
        })
    }

    /// Records why the image cannot be made or used, so start-ups stop starting the writer
    /// until the key changes.
    pub fn refuse(&self, reason: &str) {
        if make_directory(self.path.parent()) {
            let _ = fs::write(self.path.with_extension("no"), reason);
        }
    }
}

/// `<user cache>/x2/heap`.
fn root() -> Option<PathBuf> {
    Some(crate::source::user_cache_root()?.parent()?.join("heap"))
}

/// Makes `directory` (owner-only) if needed; whether it exists now.
fn make_directory(directory: Option<&Path>) -> bool {
    let Some(directory) = directory else {
        return false;
    };
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(directory).is_ok()
}

/// Removes the directories of other builds untouched for a week.
fn prune(current: Option<&Path>) {
    let Some(current) = current else { return };
    let Some(root) = current.parent() else { return };
    let Ok(entries) = fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let old = entry
            .metadata()
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(7 * 24 * 3600));
        if path != current && old {
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// When a file's metadata last changed.
#[cfg(unix)]
fn changed_at(metadata: &fs::Metadata) -> Option<SystemTime> {
    use std::os::unix::fs::MetadataExt;
    let seconds = u64::try_from(metadata.ctime()).ok()?;
    let nanos = u32::try_from(metadata.ctime_nsec()).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::new(seconds, nanos))
}

/// When a file was last modified (no change time here).
#[cfg(not(unix))]
fn changed_at(metadata: &fs::Metadata) -> Option<SystemTime> {
    metadata.modified().ok()
}

/// Whether a file belongs to this user and no one else can write it.
#[cfg(all(unix, not(target_os = "emscripten")))]
fn owned_privately(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: `geteuid` has no preconditions.
    metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o022 == 0
}

/// No ownership to check here: images are not trusted.
#[cfg(not(all(unix, not(target_os = "emscripten"))))]
const fn owned_privately(_metadata: &fs::Metadata) -> bool {
    false
}

/// The real user: `os.path.expanduser` looks its home up when `HOME` is unset.
#[cfg(all(unix, not(target_os = "emscripten")))]
fn user_id() -> u32 {
    // SAFETY: `getuid` has no preconditions.
    unsafe { libc::getuid() }
}

/// No user ids here.
#[cfg(not(all(unix, not(target_os = "emscripten"))))]
const fn user_id() -> u32 {
    0
}

/// `site.ENABLE_USER_SITE`'s user-and-group condition.
#[cfg(all(unix, not(target_os = "emscripten")))]
fn user_site_allowed() -> bool {
    // SAFETY: the id getters have no preconditions.
    unsafe { libc::getuid() == libc::geteuid() && libc::getgid() == libc::getegid() }
}

/// No user and group ids here.
#[cfg(not(all(unix, not(target_os = "emscripten"))))]
const fn user_site_allowed() -> bool {
    true
}

/// Bits for a canary no environment holds by chance.
fn canary_bits() -> u64 {
    use std::hash::{BuildHasher, RandomState};
    RandomState::new().hash_one(std::process::id())
}

/// The files a `Site` start-up read beyond those its key names (ADR 0213), for the image to
/// record their stamps: every `sys.path` entry, the site-packages directories `site`
/// considered (`site.getsitepackages()` and `site.USER_SITE`), the `pyvenv.cfg` files it
/// looked for next to `sys.executable`, and every `.pth` file in those directories. A
/// directory's stamp changes when an entry is added or removed, so a new module, package or
/// `.pth` file there makes the image stale.
///
/// # Errors
/// Why the start-up cannot be imaged: user code ran in it (`sitecustomize`,
/// `usercustomize`, or a `.pth` line that imports), or `site` cannot be read.
pub fn site_probes(vm: &mut VmThread) -> Result<Vec<PathBuf>, String> {
    let probes = gather_site_probes(vm);
    vm.rt.clear_exception();
    probes
}

fn gather_site_probes(vm: &mut VmThread) -> Result<Vec<PathBuf>, String> {
    use objects::{Gc, Raised, attribute, dict, intern, list, string::Str};
    let failed = |_: Raised| "the site module cannot be read".to_owned();
    let modules = Gc::<dict::Dict>::downcast(vm.modules()).ok_or("sys.modules is not a dict")?;
    for name in ["sitecustomize", "usercustomize"] {
        let key = intern::intern_static(&mut vm.rt, name).map_err(failed)?;
        if dict::lookup(&mut vm.rt, modules, key)
            .map_err(failed)?
            .is_some_and(|module| !module.is_none())
        {
            return Err(format!("{name} ran"));
        }
    }
    let text =
        |value: abi::Value| Gc::<Str>::downcast(value).map(|text| PathBuf::from(text.to_string()));
    let strings = |value: abi::Value| -> Vec<PathBuf> {
        Gc::<list::List>::downcast(value)
            .map(|items| {
                (0..list::len(items))
                    .filter_map(|index| list::item_at(items, index).and_then(text))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut probes = Vec::new();
    let sys = vm.sys_module();
    let key = intern::intern_static(&mut vm.rt, "path").map_err(failed)?;
    probes.extend(strings(attribute::getattr(&mut vm.rt, sys, key).map_err(failed)?));
    let key = intern::intern_static(&mut vm.rt, "executable").map_err(failed)?;
    if let Some(executable) = text(attribute::getattr(&mut vm.rt, sys, key).map_err(failed)?)
        && let Some(directory) = executable.parent()
    {
        probes.push(directory.join("pyvenv.cfg"));
        if let Some(parent) = directory.parent() {
            probes.push(parent.join("pyvenv.cfg"));
        }
    }
    let key = intern::intern_static(&mut vm.rt, "site").map_err(failed)?;
    let site = dict::lookup(&mut vm.rt, modules, key)
        .map_err(failed)?
        .ok_or("site is not imported")?;
    let key = intern::intern_static(&mut vm.rt, "getsitepackages").map_err(failed)?;
    let getsitepackages = attribute::getattr(&mut vm.rt, site, key).map_err(failed)?;
    let mut directories = strings(
        crate::call::call_value(vm, getsitepackages, &[], abi::Value::NONE).map_err(failed)?,
    );
    let key = intern::intern_static(&mut vm.rt, "USER_SITE").map_err(failed)?;
    directories.extend(text(
        attribute::getattr(&mut vm.rt, site, key).map_err(failed)?,
    ));
    for directory in &directories {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        let mut pth: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "pth"))
            .collect();
        pth.sort();
        for file in &pth {
            let content = fs::read(file).unwrap_or_default();
            let imports = content
                .split(|&byte| byte == b'\n')
                .any(|line| line.starts_with(b"import ") || line.starts_with(b"import\t"));
            if imports {
                return Err(format!("{} runs code", file.display()));
            }
        }
        probes.extend(pth);
    }
    probes.extend(directories);
    probes.sort();
    probes.dedup();
    Ok(probes)
}
