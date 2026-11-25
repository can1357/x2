//! Discovery of a dynamically loaded extension image's writable static data, executable code
//! ranges and import slots.
//!
//! Both run right after `dlopen` and before `PyInit_*` / `PyModExport_*`, so dynamic
//! relocations and static constructors are already applied and `RTLD_NOW` bound every import.
//! - Snapshots (ADR 0205) of the writable static data:
//!   - macOS (Mach-O 64-bit): reads the in-memory `mach_header_64` from `dladdr` for
//!     `__DATA,__data`, `__DATA,__bss` and `__DATA,__common`, plus executable segments.
//!   - Linux (ELF 64-bit): locates the image via `dladdr` and `dl_iterate_phdr`, then reads the
//!     ELF64 section headers from the shared object file on disk for `.data` and `.bss`,
//!     excluding `PT_GNU_RELRO`, GOT/PLT, init/fini arrays and TLS templates (`SHF_TLS`).
//! - Rebinding (ADR 0208) of the import slots that hold the C library's environment functions
//!   to x2's replacements (`vm::os_state::c_functions`), found by value: the non-lazy and
//!   lazy symbol pointer sections on macOS, `.got` and `.got.plt` on Linux. Read-only slots
//!   (`__DATA_CONST`, `PT_GNU_RELRO`) are made writable for the write.

use core::ffi::c_void;
use std::sync::OnceLock;

/// One writable static data section of a loaded extension image, with its pristine bytes.
pub struct ImageSection {
    /// Runtime start address of the section.
    pub addr: usize,
    /// Contents captured right after `dlopen`, before `PyInit_*` / `PyModExport_*` ran.
    pub pristine: Box<[u8]>,
}

/// Snapshot of a loaded extension image's writable static data and executable code ranges.
pub struct ImageSnapshot {
    /// Image identity key (`dli_fbase` from `dladdr`).
    pub base: usize,
    /// Writable static data sections (disjoint, non-empty, sorted by address).
    pub sections: Vec<ImageSection>,
    /// Executable code ranges `(start, end)` (disjoint, non-empty, sorted by start).
    pub code_ranges: Vec<(usize, usize)>,
}

/// Returns the image base address (`dli_fbase`) of the image defining `symbol`, if known.
pub fn base_of(symbol: *const c_void) -> Option<usize> {
    os::base_of(symbol)
}

/// Captures the writable static data sections and executable code ranges of the image
/// defining `symbol`.
///
/// # Safety
/// `symbol` is a valid code address inside a loaded shared library whose sections stay mapped
/// for the lifetime of the process (extension handles are never closed, as in CPython).
pub unsafe fn snapshot(symbol: *const c_void) -> Option<ImageSnapshot> {
    // SAFETY: forwarded caller contract.
    unsafe { os::snapshot(symbol) }
}

/// Points the import slots of the image defining `symbol` that hold one of the C library's
/// environment functions to x2's replacement, so C code of a subinterpreter with a private
/// environment reads and writes that environment (ADR 0208). Slots already rebound by an
/// earlier load of the image hold no C library address and are left alone.
///
/// # Safety
/// `symbol` is a valid code address inside a loaded shared library, as for [`snapshot`].
pub unsafe fn rebind_environment(symbol: *const c_void) {
    let replacements = environment_replacements();
    if !replacements.is_empty() {
        // SAFETY: forwarded caller contract.
        unsafe { os::rebind(symbol, replacements) };
    }
}

/// `(C library function address, x2 replacement)` for each environment function the C
/// library defines.
fn environment_replacements() -> &'static [(usize, usize)] {
    static REPLACEMENTS: OnceLock<Vec<(usize, usize)>> = OnceLock::new();
    REPLACEMENTS.get_or_init(|| {
        vm::os_state::c_functions()
            .into_iter()
            .filter_map(|(name, replacement)| {
                // SAFETY: `name` is NUL-terminated; `RTLD_DEFAULT` searches the global scope,
                // where an extension's imports of these functions resolve.
                let address = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
                (!address.is_null()).then(|| (address.addr(), replacement))
            })
            .collect()
    })
}

/// Rewrites each pointer slot in `start..start + len` that holds a C library address of
/// `replacements` to its replacement. `read_only(page)` tells whether the page at `page` is
/// mapped read-only now; such a page is made writable for the write and read-only again.
///
/// # Safety
/// `start..start + len` is mapped, readable and holds pointer-sized import slots.
#[cfg(any(target_os = "macos", target_os = "linux"))]
unsafe fn rebind_slots(
    start: usize,
    len: usize,
    replacements: &[(usize, usize)],
    read_only: impl Fn(usize) -> bool,
) {
    const SLOT: usize = size_of::<usize>();
    if !start.is_multiple_of(SLOT) {
        return;
    }
    // SAFETY: `sysconf` has no preconditions.
    let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
    for index in 0..len / SLOT {
        let address = start + index * SLOT;
        let slot = core::ptr::with_exposed_provenance_mut::<usize>(address);
        // SAFETY: inside the mapped, readable slot section (caller contract).
        let value = unsafe { slot.read() };
        let Some(&(_, replacement)) = replacements.iter().find(|&&(from, _)| from == value)
        else {
            continue;
        };
        let page_start = address & !(page - 1);
        let protected = read_only(page_start);
        let page_ptr = core::ptr::with_exposed_provenance_mut::<c_void>(page_start);
        if protected {
            // SAFETY: the page belongs to this image's mapped slot section; only its
            // protection changes.
            let writable =
                unsafe { libc::mprotect(page_ptr, page, libc::PROT_READ | libc::PROT_WRITE) };
            if writable != 0 {
                continue;
            }
        }
        // SAFETY: a writable, aligned slot: a thread calling through it meanwhile sees the
        // C library's function or its replacement, both valid.
        unsafe { slot.write(replacement) };
        if protected {
            // SAFETY: as above; restores the loader's protection.
            unsafe { libc::mprotect(page_ptr, page, libc::PROT_READ) };
        }
    }
}

#[cfg(target_os = "macos")]
mod os {
    use core::ffi::c_void;
    use core::ptr;

    use super::{ImageSection, ImageSnapshot};

    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const LC_SEGMENT_64: u32 = 0x19;
    const VM_PROT_WRITE: i32 = 2;
    const VM_PROT_EXECUTE: i32 = 4;
    const SG_READ_ONLY: u32 = 0x10;
    const SECTION_TYPE: u32 = 0xff;
    const S_NON_LAZY_SYMBOL_POINTERS: u32 = 0x6;
    const S_LAZY_SYMBOL_POINTERS: u32 = 0x7;

    #[repr(C)]
    struct MachHeader64 {
        magic: u32,
        cputype: i32,
        cpusubtype: i32,
        filetype: u32,
        ncmds: u32,
        sizeofcmds: u32,
        flags: u32,
        reserved: u32,
    }

    #[repr(C)]
    struct LoadCommand {
        cmd: u32,
        cmdsize: u32,
    }

    #[repr(C)]
    struct SegmentCommand64 {
        cmd: u32,
        cmdsize: u32,
        segname: [u8; 16],
        vmaddr: u64,
        vmsize: u64,
        fileoff: u64,
        filesize: u64,
        maxprot: i32,
        initprot: i32,
        nsects: u32,
        flags: u32,
    }

    #[repr(C)]
    struct Section64 {
        sectname: [u8; 16],
        segname: [u8; 16],
        addr: u64,
        size: u64,
        offset: u32,
        align: u32,
        reloff: u32,
        nreloc: u32,
        flags: u32,
        reserved1: u32,
        reserved2: u32,
        reserved3: u32,
    }

    fn name16(raw: &[u8; 16]) -> &[u8] {
        let len = raw.iter().position(|&byte| byte == 0).unwrap_or(16);
        &raw[..len]
    }

    pub(super) fn base_of(symbol: *const c_void) -> Option<usize> {
        // SAFETY: `Dl_info` is plain C storage filled by `dladdr`.
        let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
        // SAFETY: `dladdr` only inspects the loader's image table.
        if unsafe { libc::dladdr(symbol, &raw mut info) } == 0 || info.dli_fbase.is_null() {
            return None;
        }
        Some(info.dli_fbase.addr())
    }

    /// The ASLR slide of the Mach-O image at `base` and the addresses of its `LC_SEGMENT_64`
    /// commands.
    ///
    /// # Safety
    /// `base` is the `dli_fbase` of a loaded image.
    unsafe fn segments(base: usize) -> Option<(u64, Vec<usize>)> {
        let header_ptr = ptr::with_exposed_provenance::<MachHeader64>(base);
        // SAFETY: `dli_fbase` points to the loaded image's mapped `mach_header_64`.
        let header = unsafe { &*header_ptr };
        if header.magic != MH_MAGIC_64 {
            return None;
        }
        let cmds_start = base.checked_add(size_of::<MachHeader64>())?;
        let cmds_end = cmds_start.checked_add(usize::try_from(header.sizeofcmds).ok()?)?;
        let mut text_vmaddr = None;
        let mut segments = Vec::new();
        let mut cursor = cmds_start;
        for _ in 0..header.ncmds {
            if cursor.checked_add(size_of::<LoadCommand>())? > cmds_end {
                break;
            }
            // SAFETY: within the mapped load-command table.
            let lc = unsafe { &*ptr::with_exposed_provenance::<LoadCommand>(cursor) };
            let cmdsize = usize::try_from(lc.cmdsize).ok()?;
            if cmdsize < size_of::<LoadCommand>() || cursor.checked_add(cmdsize)? > cmds_end {
                break;
            }
            if lc.cmd == LC_SEGMENT_64 && cmdsize >= size_of::<SegmentCommand64>() {
                // SAFETY: verified `cmd == LC_SEGMENT_64` and `cmdsize` fits `SegmentCommand64`.
                let seg = unsafe { &*ptr::with_exposed_provenance::<SegmentCommand64>(cursor) };
                if name16(&seg.segname) == b"__TEXT" {
                    text_vmaddr = Some(seg.vmaddr);
                }
                segments.push(cursor);
            }
            cursor += cmdsize;
        }
        Some(((base as u64).wrapping_sub(text_vmaddr?), segments))
    }

    /// The segment command at `address` (from [`segments`]) and its sections; none when the
    /// section array does not fit the command.
    ///
    /// # Safety
    /// `address` came from [`segments`] for a loaded image.
    unsafe fn segment<'a>(address: usize) -> (&'a SegmentCommand64, &'a [Section64]) {
        // SAFETY: [`segments`] checked the command kind and that it fits `SegmentCommand64`.
        let seg = unsafe { &*ptr::with_exposed_provenance::<SegmentCommand64>(address) };
        let count = seg.nsects as usize;
        let fits = count
            .checked_mul(size_of::<Section64>())
            .and_then(|bytes| bytes.checked_add(size_of::<SegmentCommand64>()))
            .is_some_and(|needed| needed <= seg.cmdsize as usize);
        if !fits {
            return (seg, &[]);
        }
        let first =
            ptr::with_exposed_provenance::<Section64>(address + size_of::<SegmentCommand64>());
        // SAFETY: the section array lies inside the mapped load command.
        (seg, unsafe { core::slice::from_raw_parts(first, count) })
    }

    pub(super) unsafe fn snapshot(symbol: *const c_void) -> Option<ImageSnapshot> {
        let base = base_of(symbol)?;
        // SAFETY: `base` is a loaded image's `dli_fbase`.
        let (slide, segments) = unsafe { segments(base) }?;
        // Collect executable segments and `__DATA`'s `__data`, `__bss`, `__common`.
        let mut sections = Vec::new();
        let mut code_ranges = Vec::new();
        for address in segments {
            // SAFETY: from `segments` for this loaded image.
            let (seg, sects) = unsafe { segment(address) };
            if seg.initprot & VM_PROT_EXECUTE != 0 && seg.vmsize > 0 {
                let start = usize::try_from(seg.vmaddr.wrapping_add(slide)).ok()?;
                let len = usize::try_from(seg.vmsize).ok()?;
                code_ranges.push((start, start.saturating_add(len)));
            }
            if name16(&seg.segname) != b"__DATA" {
                continue;
            }
            for sect in sects {
                if sect.size == 0 || !matches!(name16(&sect.sectname), b"__data" | b"__bss" | b"__common")
                {
                    continue;
                }
                let addr = usize::try_from(sect.addr.wrapping_add(slide)).ok()?;
                let len = usize::try_from(sect.size).ok()?;
                // SAFETY: live readable writable-data section of this mapped image.
                let pristine = unsafe {
                    core::slice::from_raw_parts(ptr::with_exposed_provenance::<u8>(addr), len)
                }
                .into();
                sections.push(ImageSection { addr, pristine });
            }
        }
        sections.sort_by_key(|section| section.addr);
        code_ranges.sort_by_key(|&(start, _)| start);
        Some(ImageSnapshot {
            base,
            sections,
            code_ranges,
        })
    }

    /// Rebinds the symbol pointer sections (`__got`, `__la_symbol_ptr`, `__nl_symbol_ptr`,
    /// by section type) of the image defining `symbol`. A segment dyld made read-only after
    /// its fixups (`SG_READ_ONLY`, `__DATA_CONST`) is written through a temporary `mprotect`.
    pub(super) unsafe fn rebind(symbol: *const c_void, replacements: &[(usize, usize)]) {
        let Some(base) = base_of(symbol) else {
            return;
        };
        // SAFETY: `base` is a loaded image's `dli_fbase`.
        let Some((slide, segments)) = (unsafe { segments(base) }) else {
            return;
        };
        for address in segments {
            // SAFETY: from `segments` for this loaded image.
            let (seg, sects) = unsafe { segment(address) };
            if seg.initprot & VM_PROT_WRITE == 0 {
                continue;
            }
            let read_only =
                seg.flags & SG_READ_ONLY != 0 || name16(&seg.segname) == b"__DATA_CONST";
            for sect in sects {
                let kind = sect.flags & SECTION_TYPE;
                if kind != S_NON_LAZY_SYMBOL_POINTERS && kind != S_LAZY_SYMBOL_POINTERS {
                    continue;
                }
                let (Ok(start), Ok(len)) = (
                    usize::try_from(sect.addr.wrapping_add(slide)),
                    usize::try_from(sect.size),
                ) else {
                    continue;
                };
                // SAFETY: a mapped symbol pointer section of this image.
                unsafe { super::rebind_slots(start, len, replacements, |_| read_only) };
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod os {
    use core::ffi::{CStr, c_int, c_void};
    use core::ptr;
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::ffi::OsStrExt;

    use super::{ImageSection, ImageSnapshot};

    const ELFMAG: [u8; 4] = *b"\x7fELF";
    const ELFCLASS64: u8 = 2;
    const SHN_XINDEX: u16 = 0xffff;
    const SHT_PROGBITS: u32 = 1;
    const SHT_NOBITS: u32 = 8;
    const SHF_WRITE: u64 = 0x1;
    const SHF_ALLOC: u64 = 0x2;
    const SHF_EXECINSTR: u64 = 0x4;
    const SHF_TLS: u64 = 0x400;
    const PT_GNU_RELRO: u32 = 0x6474_e552;
    const PF_X: u32 = 1;
    const EHDR_SIZE: usize = 64;
    const SHDR_SIZE: usize = 64;

    struct PhdrLookup {
        target: u64,
        found: bool,
        bias: u64,
        relro: Option<(u64, u64)>,
        code_ranges: Vec<(usize, usize)>,
    }

    unsafe extern "C" fn find_phdr(
        info: *mut libc::dl_phdr_info,
        _size: usize,
        data: *mut c_void,
    ) -> c_int {
        // SAFETY: `info` and `data` come from `dl_iterate_phdr` for the duration of this call.
        let (info, lookup) = unsafe { (&*info, &mut *data.cast::<PhdrLookup>()) };
        if info.dlpi_phdr.is_null() {
            return 0;
        }
        // SAFETY: `dlpi_phnum` program headers are live for this object.
        let phdrs = unsafe {
            core::slice::from_raw_parts(info.dlpi_phdr, usize::from(info.dlpi_phnum))
        };
        let bias = info.dlpi_addr;
        let contains = phdrs.iter().any(|ph| {
            ph.p_type == libc::PT_LOAD
                && lookup
                    .target
                    .wrapping_sub(bias.wrapping_add(ph.p_vaddr))
                    < ph.p_memsz
        });
        if !contains {
            return 0;
        }
        lookup.found = true;
        lookup.bias = bias;
        for ph in phdrs {
            if ph.p_type == libc::PT_LOAD && ph.p_flags & PF_X != 0 && ph.p_memsz > 0 {
                let start = bias.wrapping_add(ph.p_vaddr) as usize;
                let len = ph.p_memsz as usize;
                lookup.code_ranges.push((start, start.saturating_add(len)));
            } else if ph.p_type == PT_GNU_RELRO && ph.p_memsz > 0 {
                lookup.relro = Some((ph.p_vaddr, ph.p_vaddr.saturating_add(ph.p_memsz)));
            }
        }
        1
    }

    fn u16_ne(bytes: &[u8], off: usize) -> Option<u16> {
        Some(u16::from_ne_bytes(bytes.get(off..off + 2)?.try_into().ok()?))
    }

    fn u32_ne(bytes: &[u8], off: usize) -> Option<u32> {
        Some(u32::from_ne_bytes(bytes.get(off..off + 4)?.try_into().ok()?))
    }

    fn u64_ne(bytes: &[u8], off: usize) -> Option<u64> {
        Some(u64::from_ne_bytes(bytes.get(off..off + 8)?.try_into().ok()?))
    }

    pub(super) fn base_of(symbol: *const c_void) -> Option<usize> {
        // SAFETY: `Dl_info` is plain C storage filled by `dladdr`.
        let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
        // SAFETY: `dladdr` only inspects the loader's image table.
        if unsafe { libc::dladdr(symbol, &raw mut info) } == 0 || info.dli_fbase.is_null() {
            return None;
        }
        Some(info.dli_fbase.addr())
    }

    /// One section header of an ELF image.
    struct Section {
        name: Vec<u8>,
        kind: u32,
        flags: u64,
        /// Link-time address (add the load bias).
        addr: u64,
        size: u64,
    }

    /// A loaded ELF image: its `dli_fbase`, program-header facts and section headers.
    struct Image {
        base: usize,
        lookup: PhdrLookup,
        sections: Vec<Section>,
    }

    /// Finds the image defining `symbol` and reads its section headers from its file.
    ///
    /// # Safety
    /// `symbol` is a code address inside a loaded shared library.
    unsafe fn image(symbol: *const c_void) -> Option<Image> {
        // SAFETY: `Dl_info` is plain C storage filled by `dladdr`.
        let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
        // SAFETY: `dladdr` only inspects the loader's image table.
        if unsafe { libc::dladdr(symbol, &raw mut info) } == 0
            || info.dli_fbase.is_null()
            || info.dli_fname.is_null()
        {
            return None;
        }
        let base = info.dli_fbase.addr();
        // SAFETY: `dli_fname` is a NUL-terminated path string owned by the loader.
        let path_bytes = unsafe { CStr::from_ptr(info.dli_fname) }.to_bytes();
        if path_bytes.is_empty() {
            return None;
        }

        let mut lookup = PhdrLookup {
            target: symbol.addr() as u64,
            found: false,
            bias: 0,
            relro: None,
            code_ranges: Vec::new(),
        };
        // SAFETY: `find_phdr` matches the callback signature and `lookup` outlives the call.
        unsafe { libc::dl_iterate_phdr(Some(find_phdr), (&raw mut lookup).cast()) };
        if !lookup.found {
            return None;
        }

        let mut file = File::open(OsStr::from_bytes(path_bytes)).ok()?;
        let mut ehdr = [0u8; EHDR_SIZE];
        file.read_exact(&mut ehdr).ok()?;
        if ehdr[0..4] != ELFMAG || ehdr[4] != ELFCLASS64 {
            return None;
        }
        let expected_data = if cfg!(target_endian = "little") { 1 } else { 2 };
        if ehdr[5] != expected_data {
            return None;
        }

        let e_shoff = u64_ne(&ehdr, 40)?;
        let e_shentsize = usize::from(u16_ne(&ehdr, 58)?);
        let e_shnum = u16_ne(&ehdr, 60)?;
        let e_shstrndx = u16_ne(&ehdr, 62)?;
        if e_shoff == 0 || e_shentsize < SHDR_SIZE {
            return None;
        }

        let (shnum, shstrndx) = if e_shnum == 0 || e_shstrndx == SHN_XINDEX {
            file.seek(SeekFrom::Start(e_shoff)).ok()?;
            let mut sh0 = vec![0u8; e_shentsize];
            file.read_exact(&mut sh0).ok()?;
            let count = if e_shnum == 0 {
                usize::try_from(u64_ne(&sh0, 32)?).ok()?
            } else {
                usize::from(e_shnum)
            };
            let strndx = if e_shstrndx == SHN_XINDEX {
                usize::try_from(u32_ne(&sh0, 40)?).ok()?
            } else {
                usize::from(e_shstrndx)
            };
            (count, strndx)
        } else {
            (usize::from(e_shnum), usize::from(e_shstrndx))
        };
        if shnum == 0 || shstrndx >= shnum {
            return None;
        }

        let table_len = shnum.checked_mul(e_shentsize)?;
        let mut shdrs = vec![0u8; table_len];
        file.seek(SeekFrom::Start(e_shoff)).ok()?;
        file.read_exact(&mut shdrs).ok()?;

        let strtab_hdr = shdrs.get(shstrndx * e_shentsize..(shstrndx + 1) * e_shentsize)?;
        let strtab_off = u64_ne(strtab_hdr, 24)?;
        let strtab_size = usize::try_from(u64_ne(strtab_hdr, 32)?).ok()?;
        let mut shstrtab = vec![0u8; strtab_size];
        file.seek(SeekFrom::Start(strtab_off)).ok()?;
        file.read_exact(&mut shstrtab).ok()?;

        let mut sections = Vec::with_capacity(shnum);
        for idx in 0..shnum {
            let sh = &shdrs[idx * e_shentsize..(idx + 1) * e_shentsize];
            let sh_name = usize::try_from(u32_ne(sh, 0)?).ok()?;
            let tail = shstrtab.get(sh_name..)?;
            let name_len = tail.iter().position(|&byte| byte == 0)?;
            sections.push(Section {
                name: tail[..name_len].to_vec(),
                kind: u32_ne(sh, 4)?,
                flags: u64_ne(sh, 8)?,
                addr: u64_ne(sh, 16)?,
                size: u64_ne(sh, 32)?,
            });
        }
        Some(Image {
            base,
            lookup,
            sections,
        })
    }

    pub(super) unsafe fn snapshot(symbol: *const c_void) -> Option<ImageSnapshot> {
        // SAFETY: forwarded caller contract.
        let Image {
            base,
            lookup,
            sections: headers,
        } = unsafe { image(symbol) }?;
        let mut sections = Vec::new();
        for header in &headers {
            if header.size == 0 || header.addr == 0 {
                continue;
            }
            if header.kind != SHT_PROGBITS && header.kind != SHT_NOBITS {
                continue;
            }
            if header.flags & SHF_ALLOC == 0 || header.flags & SHF_WRITE == 0 {
                continue;
            }
            if header.flags & (SHF_EXECINSTR | SHF_TLS) != 0 {
                continue;
            }
            if header.name != b".data" && header.name != b".bss" {
                continue;
            }

            // Clip any overlap with `PT_GNU_RELRO` so read-only pages are never written.
            let mut vstart = header.addr;
            let vend = header.addr.saturating_add(header.size);
            if let Some((r_start, r_end)) = lookup.relro
                && vstart < r_end
                && vend > r_start
            {
                if r_end >= vend {
                    continue;
                }
                vstart = r_end;
            }
            let len = usize::try_from(vend - vstart).ok()?;
            if len == 0 {
                continue;
            }
            let addr = usize::try_from(lookup.bias.wrapping_add(vstart)).ok()?;
            // SAFETY: live writable `.data`/`.bss` section of this mapped shared object.
            let pristine = unsafe {
                core::slice::from_raw_parts(ptr::with_exposed_provenance::<u8>(addr), len)
            }
            .into();
            sections.push(ImageSection { addr, pristine });
        }

        sections.sort_by_key(|section| section.addr);
        let mut code_ranges = lookup.code_ranges;
        code_ranges.sort_by_key(|&(start, _)| start);
        Some(ImageSnapshot {
            base,
            sections,
            code_ranges,
        })
    }

    /// Rebinds the `.got` and `.got.plt` slots of the image defining `symbol`. The loader
    /// made the pages of `PT_GNU_RELRO` it covers whole read-only (`.got`, and `.got.plt`
    /// under `-z now`); those are written through a temporary `mprotect`.
    pub(super) unsafe fn rebind(symbol: *const c_void, replacements: &[(usize, usize)]) {
        // SAFETY: forwarded caller contract.
        let Some(image) = (unsafe { image(symbol) }) else {
            return;
        };
        // SAFETY: `sysconf` has no preconditions.
        let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
        // The loader protects `[start, end)` rounded down to pages at both ends.
        let protected = image.lookup.relro.map(|(start, end)| {
            let bias = image.lookup.bias;
            (
                bias.wrapping_add(start) & !(page - 1),
                bias.wrapping_add(end) & !(page - 1),
            )
        });
        for header in &image.sections {
            if header.name != b".got" && header.name != b".got.plt" || header.size == 0 {
                continue;
            }
            let (Ok(start), Ok(len)) = (
                usize::try_from(image.lookup.bias.wrapping_add(header.addr)),
                usize::try_from(header.size),
            ) else {
                continue;
            };
            let read_only = |page_start: usize| {
                protected.is_some_and(|(low, high)| {
                    (low..high).contains(&(page_start as u64))
                })
            };
            // SAFETY: a mapped GOT section of this image.
            unsafe { super::rebind_slots(start, len, replacements, read_only) };
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod os {
    use core::ffi::c_void;

    use super::ImageSnapshot;

    pub(super) const fn base_of(_symbol: *const c_void) -> Option<usize> {
        None
    }

    pub(super) const unsafe fn snapshot(_symbol: *const c_void) -> Option<ImageSnapshot> {
        None
    }

    pub(super) const unsafe fn rebind(_symbol: *const c_void, _replacements: &[(usize, usize)]) {}
}
