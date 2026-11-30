//! Loaded images and the symbols in them: which executable, shared library or C extension a code
//! address belongs to, its build identity, and the function around it. The crash report names
//! native frames with [`symbolize`]; the minidump lists every [`Image`] so `minidump-stackwalk`
//! and lldb find the matching binaries and debug info.
//!
//! Both run inside the fatal-signal handler: nothing allocates, and image headers are read through
//! [`memory::read`], so an image unloaded concurrently ends a lookup instead of faulting. The image
//! list comes from dyld's `dyld_all_image_infos` on macOS and `dl_iterate_phdr` on Linux. Symbols
//! come from `dladdr` on macOS (which also resolves non-exported functions there); on Linux
//! `dladdr` sees only `.dynsym`, so they come from the file's `.symtab`, mapped read-only on first
//! use and kept mapped in a fixed table.

use core::ffi::CStr;
use core::fmt;

use super::memory;

/// The longest build identity kept: ELF build ids are 20 bytes (SHA-1), at most 32 in practice.
const ID_MAX: usize = 32;

/// An image's build identity: its Mach-O `LC_UUID` or ELF `NT_GNU_BUILD_ID`; empty without one.
/// Symbol servers and debuggers match binaries and debug info by it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ImageId {
    len: u8,
    bytes: [u8; ID_MAX],
}

impl ImageId {
    const EMPTY: Self = Self {
        len: 0,
        bytes: [0; ID_MAX],
    };

    /// The identity `bytes` (truncated to 32 bytes).
    fn new(bytes: &[u8]) -> Self {
        let len = bytes.len().min(ID_MAX);
        let mut id = Self::EMPTY;
        id.bytes[..len].copy_from_slice(&bytes[..len]);
        id.len = len as u8;
        id
    }

    /// The identity: 16 UUID bytes on macOS, the build id note's bytes on Linux.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }
}

impl fmt::Debug for ImageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_bytes()
            .iter()
            .try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// A loaded image: the executable, a shared library, a C extension.
#[derive(Clone, Copy, Debug)]
pub struct Image {
    /// Its file (the main executable's resolved path on Linux). The string belongs to the dynamic
    /// loader and stays valid while the image is loaded.
    pub path: &'static CStr,
    /// Its lowest mapped address: the Mach-O header, or the ELF load bias plus the lowest
    /// `PT_LOAD` address.
    pub base: u64,
    /// The bytes it spans from `base`: the contiguous segments starting at `__TEXT` on macOS
    /// (only `__TEXT` for dyld shared cache libraries, whose other segments lie elsewhere), up to
    /// the end of the last `PT_LOAD` page on Linux.
    pub size: u64,
    /// Its build identity.
    pub id: ImageId,
}

/// The function a code address lies in.
#[derive(Clone, Copy, Debug)]
pub struct Symbol {
    /// The file of the image holding the address (see [`Image::path`]).
    pub image: &'static CStr,
    /// The address at link time, as `nm`, `atos -l 0` and `addr2line` take it.
    pub address: u64,
    /// The symbol's name, mangled as in the symbol table; `None` when no symbol covers it.
    pub name: Option<&'static [u8]>,
    /// The distance of the address from the symbol's start, or from the image's base without
    /// a symbol.
    pub offset: u64,
}

/// `N` bytes at `address`, if all of them can be read.
fn bytes<const N: usize>(address: u64) -> Option<[u8; N]> {
    let mut out = [0; N];
    (memory::read(address, &mut out) == N).then_some(out)
}

/// The little-endian `u32` at `at` in `bytes`.
fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// The little-endian `u64` at `at` in `bytes`.
fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// Calls `f` with every loaded image, the main executable first.
pub fn for_each(f: impl FnMut(&Image)) {
    os::for_each(f);
}

/// The main executable's absolute path, fixed by [`prepare`]: dyld names it as it was run
/// (`target/release/x2`), which tools reading the minidump elsewhere cannot open.
#[cfg(target_os = "macos")]
static EXECUTABLE: std::sync::OnceLock<std::ffi::CString> = std::sync::OnceLock::new();

/// Resolves what naming images needs before a crash (the crash handler's install calls it).
#[cfg(target_os = "macos")]
pub fn prepare() {
    // The start-up's own lookups reuse this `realpath` (`vm::program::real_executable`).
    if let Some(path) = vm::program::real_executable()
        && let Ok(path) =
            std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))
    {
        let _ = EXECUTABLE.set(path);
    }
}

/// The image and symbol `pc` lies in; `None` for addresses outside every image (JIT code, data).
pub fn symbolize(pc: u64) -> Option<Symbol> {
    os::symbolize(pc)
}

#[cfg(target_os = "macos")]
mod os {
    use core::ffi::{CStr, c_char};

    use super::{Image, ImageId, Symbol, bytes, u32_at, u64_at};

    /// `task_info` flavor for `task_dyld_info`, whose first field locates `dyld_all_image_infos`.
    const TASK_DYLD_INFO: u32 = 17;
    /// `TASK_DYLD_INFO_COUNT`: `task_dyld_info` is 20 bytes (4-byte packed).
    const TASK_DYLD_INFO_COUNT: u32 = 5;
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const MH_EXECUTE: u32 = 2;
    const LC_SEGMENT_64: u32 = 0x19;
    const LC_UUID: u32 = 0x1b;
    /// The largest page size: segments that start within one page of the previous end are
    /// contiguous with it.
    const PAGE: u64 = 0x4000;
    /// `dyld_all_image_infos` offsets: `dyldImageLoadAddress` and (version 15 on) `dyldPath`.
    const DYLD_HEADER: u64 = 32;
    const DYLD_PATH: u64 = 192;

    unsafe extern "C" {
        /// This task's port (what `mach_task_self()` returns).
        static mach_task_self_: u32;
    }

    /// What an image's load commands say about it.
    struct Layout {
        /// `__TEXT`'s link-time address: the header's address minus the slide.
        text: u64,
        size: u64,
        id: ImageId,
        executable: bool,
    }

    /// Reads the load commands of the Mach-O image whose header is at `header`.
    fn layout(header: u64) -> Option<Layout> {
        let head = bytes::<32>(header)?;
        if u32_at(&head, 0)? != MH_MAGIC_64 {
            return None;
        }
        let executable = u32_at(&head, 12)? == MH_EXECUTE;
        let commands = u32_at(&head, 16)?;
        let end = header + 32 + u64::from(u32_at(&head, 20)?);
        let (mut text, mut span_end, mut id) = (None, 0, ImageId::EMPTY);
        let mut at = header + 32;
        for _ in 0..commands {
            let command = bytes::<8>(at)?;
            let size = u64::from(u32_at(&command, 4)?);
            if size < 8 || at + size > end {
                break;
            }
            match u32_at(&command, 0)? {
                LC_SEGMENT_64 => {
                    let segment = bytes::<48>(at)?;
                    let vmaddr = u64_at(&segment, 24)?;
                    let vmsize = u64_at(&segment, 32)?;
                    if segment[8..24].starts_with(b"__TEXT\0") {
                        text = Some(vmaddr);
                        span_end = vmaddr + vmsize;
                    } else if text.is_some() && vmaddr >= span_end && vmaddr - span_end < PAGE {
                        span_end = vmaddr + vmsize;
                    }
                }
                LC_UUID => id = ImageId::new(&bytes::<24>(at)?[8..]),
                _ => {}
            }
            at += size;
        }
        let text = text?;
        Some(Layout {
            text,
            size: span_end - text,
            id,
            executable,
        })
    }

    /// The image whose Mach-O header is at `header`, named by the C string at `path`.
    fn image(header: u64, path: u64) -> Option<(Image, bool)> {
        if path == 0 {
            return None;
        }
        let layout = layout(header)?;
        // SAFETY: dyld's path strings live as long as their images; the first byte is readable.
        let path =
            unsafe { CStr::from_ptr(core::ptr::with_exposed_provenance::<c_char>(path as usize)) };
        let path = executable_path(layout.executable).unwrap_or(path);
        let image = Image {
            path,
            base: header,
            size: layout.size,
            id: layout.id,
        };
        Some((image, layout.executable))
    }

    /// The absolute path [`super::prepare`] found, for the main executable's image.
    fn executable_path(executable: bool) -> Option<&'static CStr> {
        executable
            .then(|| super::EXECUTABLE.get().map(std::ffi::CString::as_c_str))
            .flatten()
    }

    /// The address of `dyld_all_image_infos`, the image list dyld keeps for debuggers.
    fn all_image_infos() -> Option<u64> {
        let mut info = [0u32; TASK_DYLD_INFO_COUNT as usize];
        let mut count = TASK_DYLD_INFO_COUNT;
        // SAFETY: `info` has room for `count` words.
        let result = unsafe {
            libc::task_info(
                mach_task_self_,
                TASK_DYLD_INFO,
                info.as_mut_ptr().cast(),
                &raw mut count,
            )
        };
        let address = u64::from(info[0]) | u64::from(info[1]) << 32;
        (result == 0 && address != 0).then_some(address)
    }

    pub fn for_each(mut f: impl FnMut(&Image)) {
        let Some(infos) = all_image_infos() else {
            return;
        };
        // dyld clears `infoArray` while it edits the list; wait briefly for it to come back.
        let mut list = None;
        for _ in 0..1000 {
            let Some(head) = bytes::<16>(infos) else {
                return;
            };
            let (version, count, array) = (u32_at(&head, 0), u32_at(&head, 4), u64_at(&head, 8));
            if let (Some(version), Some(count), Some(array)) = (version, count, array)
                && array != 0
            {
                list = Some((version, count, array));
                break;
            }
            core::hint::spin_loop();
        }
        let Some((version, count, array)) = list else {
            return;
        };
        // `dyld_image_info`: load address, path, modification date.
        let entry = |index: u32| {
            let entry = bytes::<16>(array + u64::from(index) * 24)?;
            image(u64_at(&entry, 0)?, u64_at(&entry, 8)?)
        };
        let main = (0..count).find(|&index| {
            entry(index).is_some_and(|(image, executable)| {
                if executable {
                    f(&image);
                }
                executable
            })
        });
        for index in (0..count).filter(|&index| Some(index) != main) {
            if let Some((image, _)) = entry(index) {
                f(&image);
            }
        }
        if version >= 15
            && let (Some(header), Some(path)) = (
                bytes::<8>(infos + DYLD_HEADER),
                bytes::<8>(infos + DYLD_PATH),
            )
            && let Some((dyld, _)) = image(u64::from_le_bytes(header), u64::from_le_bytes(path))
        {
            f(&dyld);
        }
    }

    pub fn symbolize(pc: u64) -> Option<Symbol> {
        // SAFETY: `Dl_info` is plain C storage `dladdr` fills.
        let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
        // SAFETY: `dladdr` only compares the address against loaded images.
        let found = unsafe {
            libc::dladdr(
                core::ptr::with_exposed_provenance(pc as usize),
                &raw mut info,
            )
        };
        if found == 0 || info.dli_fbase.is_null() || info.dli_fname.is_null() {
            return None;
        }
        let base = info.dli_fbase.addr() as u64;
        let layout = layout(base)?;
        // SAFETY: dyld's path strings live as long as their images.
        let image = unsafe { CStr::from_ptr(info.dli_fname) };
        let image = executable_path(layout.executable).unwrap_or(image);
        let (name, offset) = if info.dli_sname.is_null() || info.dli_saddr.is_null() {
            (None, pc - base)
        } else {
            // SAFETY: symbol names point into the image's mapped string table.
            let name = unsafe { CStr::from_ptr(info.dli_sname) }.to_bytes();
            (Some(name), pc.wrapping_sub(info.dli_saddr.addr() as u64))
        };
        Some(Symbol {
            image,
            address: pc - base + layout.text,
            name,
            offset,
        })
    }
}

#[cfg(target_os = "linux")]
mod os {
    use core::cell::UnsafeCell;
    use core::ffi::{CStr, c_char, c_int, c_void};
    use core::sync::atomic::{AtomicU8, Ordering};

    use super::{Image, ImageId, Symbol, bytes, memory, u32_at, u64_at};

    const PAGE: u64 = 4096;
    const NT_GNU_BUILD_ID: u32 = 3;
    const SHT_SYMTAB: u32 = 2;
    const SHT_DYNSYM: u32 = 11;
    const STT_FUNC: u8 = 2;
    /// `Elf64_Sym` and `Elf64_Shdr` sizes.
    const SYM: usize = 24;
    const SHDR: usize = 64;

    /// One object `dl_iterate_phdr` reports.
    struct Object<'a> {
        /// `dlpi_name`: empty for the main executable.
        name: *const c_char,
        /// `dlpi_addr`: run-time address minus link-time address.
        bias: u64,
        phdrs: &'a [libc::Elf64_Phdr],
        main: bool,
    }

    impl Object<'_> {
        fn loads(&self) -> impl Iterator<Item = &libc::Elf64_Phdr> {
            self.phdrs
                .iter()
                .filter(|phdr| phdr.p_type == libc::PT_LOAD)
        }

        fn contains(&self, pc: u64) -> bool {
            let address = pc.wrapping_sub(self.bias);
            self.loads()
                .any(|phdr| address.wrapping_sub(phdr.p_vaddr) < phdr.p_memsz)
        }

        /// The path to report: the resolved executable for the main program.
        fn path(&self) -> &'static CStr {
            if self.main || self.name.is_null() {
                return exe::path();
            }
            // SAFETY: `dlpi_name` is the loader's NUL-terminated name, live while it stays loaded.
            unsafe { CStr::from_ptr(self.name) }
        }

        /// The path to open the file by: `/proc/self/exe` for the main program, which also
        /// reaches an executable replaced or deleted since it started.
        fn file(&self) -> &'static CStr {
            if self.main {
                c"/proc/self/exe"
            } else {
                self.path()
            }
        }

        fn image(&self) -> Option<Image> {
            let low = self.loads().map(|phdr| phdr.p_vaddr).min()?;
            let high = self.loads().map(|phdr| phdr.p_vaddr + phdr.p_memsz).max()?;
            Some(Image {
                path: self.path(),
                base: self.bias + low,
                size: high.next_multiple_of(PAGE) - low,
                id: self.build_id(),
            })
        }

        /// The `NT_GNU_BUILD_ID` note from the object's `PT_NOTE` segments.
        fn build_id(&self) -> ImageId {
            let notes = self
                .phdrs
                .iter()
                .filter(|phdr| phdr.p_type == libc::PT_NOTE);
            for phdr in notes {
                let mut at = self.bias + phdr.p_vaddr;
                let end = at + phdr.p_memsz;
                while at + 12 <= end {
                    let Some(head) = bytes::<16>(at) else { break };
                    let (Some(name), Some(desc), Some(kind)) =
                        (u32_at(&head, 0), u32_at(&head, 4), u32_at(&head, 8))
                    else {
                        break;
                    };
                    let desc_at = at + 12 + u64::from(name).next_multiple_of(4);
                    if kind == NT_GNU_BUILD_ID && name == 4 && head[12..16] == *b"GNU\0" {
                        let mut id = [0; super::ID_MAX];
                        let len = (desc as usize).min(id.len());
                        if memory::read(desc_at, &mut id[..len]) == len {
                            return ImageId::new(&id[..len]);
                        }
                    }
                    at = desc_at + u64::from(desc).next_multiple_of(4);
                }
            }
            ImageId::EMPTY
        }
    }

    /// Calls `visit` with each loaded object until it returns `true`.
    fn objects(mut visit: impl FnMut(&Object<'_>) -> bool) {
        struct State<'f> {
            visit: &'f mut dyn FnMut(&Object<'_>) -> bool,
            index: usize,
        }
        unsafe extern "C" fn callback(
            info: *mut libc::dl_phdr_info,
            _size: usize,
            data: *mut c_void,
        ) -> c_int {
            // SAFETY: `data` is the `State` `objects` passed; `info` is valid for this call.
            let (state, info) = unsafe { (&mut *data.cast::<State<'_>>(), &*info) };
            let phdrs = if info.dlpi_phdr.is_null() {
                &[][..]
            } else {
                // SAFETY: the loader's program headers for this object, `dlpi_phnum` of them.
                unsafe { core::slice::from_raw_parts(info.dlpi_phdr, usize::from(info.dlpi_phnum)) }
            };
            let object = Object {
                name: info.dlpi_name,
                bias: info.dlpi_addr,
                phdrs,
                main: state.index == 0,
            };
            state.index += 1;
            c_int::from((state.visit)(&object))
        }
        let mut state = State {
            visit: &mut visit,
            index: 0,
        };
        // SAFETY: `callback` matches the expected signature and `state` outlives the call.
        unsafe { libc::dl_iterate_phdr(Some(callback), (&raw mut state).cast()) };
    }

    pub fn for_each(mut f: impl FnMut(&Image)) {
        objects(|object| {
            if let Some(image) = object.image() {
                f(&image);
            }
            false
        });
    }

    pub fn symbolize(pc: u64) -> Option<Symbol> {
        let mut found = None;
        objects(|object| {
            let contains = object.contains(pc);
            if contains {
                found = Some((object.path(), object.file(), object.bias, object.image()));
            }
            contains
        });
        let (image, file, bias, loaded) = found?;
        let address = pc - bias;
        if let Some((name, start)) =
            symbols::table(file, bias).and_then(|table| table.lookup(address))
        {
            return Some(Symbol {
                image,
                address,
                name: Some(name),
                offset: address - start,
            });
        }
        // SAFETY: `Dl_info` is plain C storage `dladdr` fills.
        let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
        // SAFETY: `dladdr` only compares the address against loaded objects.
        let found = unsafe {
            libc::dladdr(
                core::ptr::with_exposed_provenance(pc as usize),
                &raw mut info,
            )
        };
        let (name, offset) = if found != 0 && !info.dli_sname.is_null() && !info.dli_saddr.is_null()
        {
            // SAFETY: symbol names point into the object's mapped `.dynstr`.
            let name = unsafe { CStr::from_ptr(info.dli_sname) }.to_bytes();
            (Some(name), pc.wrapping_sub(info.dli_saddr.addr() as u64))
        } else {
            (None, loaded.map_or(0, |loaded| pc - loaded.base))
        };
        Some(Symbol {
            image,
            address,
            name,
            offset,
        })
    }

    /// The main executable's path, resolved once from `/proc/self/exe` into a static buffer.
    mod exe {
        use core::cell::UnsafeCell;
        use core::ffi::CStr;
        use core::sync::atomic::{AtomicU8, Ordering};

        const EMPTY: u8 = 0;
        const FILLING: u8 = 1;
        const READY: u8 = 2;
        const FAILED: u8 = 3;

        struct Path {
            state: AtomicU8,
            bytes: UnsafeCell<[u8; libc::PATH_MAX as usize + 1]>,
        }

        // SAFETY: `bytes` is written once, by the thread that moved `state` to FILLING, and read
        // only after `state` is READY.
        unsafe impl Sync for Path {}

        static PATH: Path = Path {
            state: AtomicU8::new(EMPTY),
            bytes: UnsafeCell::new([0; libc::PATH_MAX as usize + 1]),
        };

        pub fn path() -> &'static CStr {
            if PATH
                .state
                .compare_exchange(EMPTY, FILLING, Ordering::Acquire, Ordering::Acquire)
                .is_ok()
            {
                // SAFETY: this thread owns `bytes` until it publishes READY.
                let bytes = unsafe { &mut *PATH.bytes.get() };
                // SAFETY: `bytes` has room for `len - 1` bytes plus the terminator.
                let len = unsafe {
                    libc::readlink(
                        c"/proc/self/exe".as_ptr(),
                        bytes.as_mut_ptr().cast(),
                        bytes.len() - 1,
                    )
                };
                let state = usize::try_from(len).map_or(FAILED, |len| {
                    bytes[len] = 0;
                    READY
                });
                PATH.state.store(state, Ordering::Release);
            }
            if PATH.state.load(Ordering::Acquire) == READY {
                // SAFETY: READY: `bytes` is filled, NUL-terminated and never written again.
                let bytes = unsafe { &*PATH.bytes.get() };
                if let Ok(path) = CStr::from_bytes_until_nul(bytes) {
                    return path;
                }
            }
            c"/proc/self/exe"
        }
    }

    /// ELF symbol tables, mapped from the files on first use and kept mapped, so names can be
    /// handed out as `'static`.
    mod symbols {
        use super::{
            AtomicU8, CStr, Ordering, SHDR, SHT_DYNSYM, SHT_SYMTAB, STT_FUNC, SYM, UnsafeCell,
            u32_at, u64_at,
        };

        /// One object's `.symtab` (or `.dynsym` without one) and its string table.
        #[derive(Clone, Copy)]
        pub struct Table {
            symbols: &'static [u8],
            strings: &'static [u8],
        }

        impl Table {
            /// The name and start of the function at link-time `address`: the `STT_FUNC` symbol
            /// whose size covers it, else the greatest one without a size (an assembly label) at
            /// or below it. A sized symbol that ends before the address names another function:
            /// in a stripped library the code there belongs to a static function it does not list.
            pub fn lookup(&self, address: u64) -> Option<(&'static [u8], u64)> {
                let (mut covering, mut below) = (None::<(u64, u32)>, None::<(u64, u32)>);
                for symbol in self.symbols.as_chunks::<SYM>().0 {
                    let value = u64::from_le_bytes(*symbol[8..].first_chunk()?);
                    let shndx = u16::from_le_bytes([symbol[6], symbol[7]]);
                    if symbol[4] & 0xf != STT_FUNC || shndx == 0 || value > address {
                        continue;
                    }
                    let name = u32::from_le_bytes(*symbol.first_chunk()?);
                    let size = u64::from_le_bytes(*symbol[16..].first_chunk()?);
                    let best = if address - value < size {
                        &mut covering
                    } else if size == 0 {
                        &mut below
                    } else {
                        continue;
                    };
                    if name != 0 && best.is_none_or(|(start, _)| value > start) {
                        *best = Some((value, name));
                    }
                }
                let (start, name) = covering.or(below)?;
                let name = CStr::from_bytes_until_nul(self.strings.get(name as usize..)?).ok()?;
                Some((name.to_bytes(), start))
            }
        }

        const EMPTY: u8 = 0;
        const FILLING: u8 = 1;
        const READY: u8 = 2;
        const SLOTS: usize = 64;

        /// A cached table, keyed by the object's load bias and file name.
        struct Slot {
            state: AtomicU8,
            key: UnsafeCell<(u64, usize)>,
            table: UnsafeCell<Option<Table>>,
        }

        // SAFETY: `key` and `table` are written once, by the thread that moved `state` from
        // EMPTY to FILLING, and read only after `state` is READY.
        unsafe impl Sync for Slot {}

        static CACHE: [Slot; SLOTS] = [const {
            Slot {
                state: AtomicU8::new(EMPTY),
                key: UnsafeCell::new((0, 0)),
                table: UnsafeCell::new(None),
            }
        }; SLOTS];

        /// The symbol table of the object loaded at `bias` from `file`; `None` when the file
        /// cannot be mapped or has none (remembered, so it is not retried).
        pub fn table(file: &CStr, bias: u64) -> Option<Table> {
            let key = (bias, file.as_ptr().addr());
            for slot in &CACHE {
                // SAFETY: READY slots are immutable.
                if slot.state.load(Ordering::Acquire) == READY && unsafe { *slot.key.get() } == key
                {
                    // SAFETY: as above.
                    return unsafe { *slot.table.get() };
                }
            }
            let table = load(file);
            for slot in &CACHE {
                if slot
                    .state
                    .compare_exchange(EMPTY, FILLING, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    // SAFETY: FILLING gives this thread the slot until it publishes READY.
                    unsafe {
                        *slot.key.get() = key;
                        *slot.table.get() = table;
                    }
                    slot.state.store(READY, Ordering::Release);
                    break;
                }
            }
            table
        }

        /// Maps `file` read-only and finds its symbol table. The mapping stays (also when the
        /// cache is full), since the names it hands out are `'static`.
        fn load(file: &CStr) -> Option<Table> {
            // SAFETY: `file` is NUL-terminated.
            let fd = unsafe { libc::open(file.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
            if fd < 0 {
                return None;
            }
            // SAFETY: plain C storage `fstat` fills.
            let mut stat: libc::stat = unsafe { core::mem::zeroed() };
            // SAFETY: `fd` is open; `stat` is writable.
            let size = (unsafe { libc::fstat(fd, &raw mut stat) } == 0)
                .then(|| usize::try_from(stat.st_size).ok())
                .flatten()
                .filter(|&size| size > 0);
            let map = size.map(|size| {
                // SAFETY: a fresh private read-only mapping of the whole file.
                unsafe {
                    libc::mmap(
                        core::ptr::null_mut(),
                        size,
                        libc::PROT_READ,
                        libc::MAP_PRIVATE,
                        fd,
                        0,
                    )
                }
            });
            // SAFETY: `fd` is ours; the mapping keeps the file.
            unsafe { libc::close(fd) };
            let (map, size) = (map.filter(|&map| map != libc::MAP_FAILED)?, size?);
            // SAFETY: the mapping is `size` readable bytes and is never unmapped once it holds
            // a table.
            let elf = unsafe { core::slice::from_raw_parts(map.cast::<u8>(), size) };
            let table = parse(elf);
            if table.is_none() {
                // SAFETY: nothing refers to the mapping.
                unsafe { libc::munmap(map, size) };
            }
            table
        }

        /// The `.symtab` (else `.dynsym`) of a 64-bit little-endian ELF file and its string table.
        fn parse(elf: &'static [u8]) -> Option<Table> {
            if elf.get(..6)? != b"\x7fELF\x02\x01" {
                return None;
            }
            let sections = u64_at(elf, 0x28)? as usize;
            let entry = usize::from(u16::from_le_bytes([*elf.get(0x3a)?, *elf.get(0x3b)?]));
            let count = usize::from(u16::from_le_bytes([*elf.get(0x3c)?, *elf.get(0x3d)?]));
            if entry < SHDR {
                return None;
            }
            // (type, file range, linked section)
            let section = |index: usize| {
                let header = elf.get(sections.checked_add(index.checked_mul(entry)?)?..)?;
                let offset = u64_at(header, 0x18)? as usize;
                let size = u64_at(header, 0x20)? as usize;
                let data = elf.get(offset..offset.checked_add(size)?)?;
                Some((u32_at(header, 4)?, data, u32_at(header, 0x28)? as usize))
            };
            let table = |(_, symbols, link): (u32, &'static [u8], usize)| {
                let (_, strings, _) = section(link)?;
                Some(Table { symbols, strings })
            };
            let mut dynamic = None;
            for index in 0..count {
                match section(index) {
                    Some(found @ (SHT_SYMTAB, ..)) => return table(found),
                    Some(found @ (SHT_DYNSYM, ..)) => dynamic = Some(found),
                    _ => {}
                }
            }
            dynamic.and_then(table)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[inline(never)]
    fn symbolize_marker() -> u64 {
        core::hint::black_box(7)
    }

    fn marker_address() -> u64 {
        (symbolize_marker as fn() -> u64 as *const ()).addr() as u64
    }

    #[test]
    fn symbolize_names_a_rust_function() {
        let pc = marker_address() + 4;
        let symbol = symbolize(pc).expect("the marker lies in the test executable");
        let name = core::str::from_utf8(symbol.name.expect("named")).unwrap();
        let demangled = rustc_demangle::demangle(name).to_string();
        assert!(
            demangled.ends_with("images::tests::symbolize_marker"),
            "{demangled}"
        );
        assert_eq!(symbol.offset, 4);
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        let image = std::path::Path::new(symbol.image.to_str().unwrap())
            .canonicalize()
            .unwrap();
        assert_eq!(image, exe);
        assert!(symbolize(8).is_none());
    }

    #[test]
    fn main_executable_comes_first() {
        let mut images = 0;
        let mut first = None;
        for_each(|image| {
            images += 1;
            first.get_or_insert(*image);
        });
        let first = first.unwrap();
        assert!(images > 1);
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        let path = std::path::Path::new(first.path.to_str().unwrap())
            .canonicalize()
            .unwrap();
        assert_eq!(path, exe);
        assert!((first.base..first.base + first.size).contains(&marker_address()));
        assert!(
            first.id.as_bytes().iter().any(|&byte| byte != 0),
            "{:?}",
            first.id
        );
    }
}
