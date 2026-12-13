//! The running executable's identity and mapped address range, for heap images (ADR 0213):
//! the build identity keys an image to the binary that wrote it, and the range tells which
//! words of a heap point into the executable (functions, static tables and text) and so
//! move with its load address.

use core::ops::Range;
use std::sync::LazyLock;

/// The running executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Executable {
    /// The Mach-O `LC_UUID` or the ELF `NT_GNU_BUILD_ID` note; empty when it has none.
    pub build_id: Vec<u8>,
    /// From the lowest mapped segment start to the highest segment end, at their load
    /// addresses (`__PAGEZERO` excluded).
    pub span: Range<usize>,
}

/// The running executable, read once per process; `None` where it cannot be read (an
/// unsupported platform or format).
pub fn current() -> Option<&'static Executable> {
    static CURRENT: LazyLock<Option<Executable>> = LazyLock::new(os::read);
    CURRENT.as_ref()
}

#[cfg(target_vendor = "apple")]
mod os {
    use super::Executable;

    /// `MH_MAGIC_64`.
    const MAGIC_64: u32 = 0xfeed_facf;
    /// `LC_SEGMENT_64`.
    const SEGMENT_64: u32 = 0x19;
    /// `LC_UUID`.
    const UUID: u32 = 0x1b;
    /// `sizeof(struct mach_header_64)`.
    const HEADER_SIZE: usize = 32;

    #[expect(deprecated, reason = "libc's dyld calls; the mach2 crate is not a dependency")]
    pub(super) fn read() -> Option<Executable> {
        // SAFETY: image 0 is the main executable, mapped for the process's lifetime; dyld's
        // calls have no preconditions, and the load commands lie inside its header's
        // `sizeofcmds` bytes after the header.
        unsafe {
            let header = libc::_dyld_get_image_header(0).cast::<u8>();
            if header.is_null() || header.cast::<u32>().read_unaligned() != MAGIC_64 {
                return None;
            }
            let slide = libc::_dyld_get_image_vmaddr_slide(0) as usize;
            let count = header.add(16).cast::<u32>().read_unaligned();
            let commands = header.add(20).cast::<u32>().read_unaligned() as usize;
            let mut command = header.add(HEADER_SIZE);
            let end = header.add(HEADER_SIZE + commands);
            let (mut low, mut high) = (usize::MAX, 0);
            let mut build_id = Vec::new();
            for _ in 0..count {
                if command.add(8) > end {
                    break;
                }
                let kind = command.cast::<u32>().read_unaligned();
                let size = command.add(4).cast::<u32>().read_unaligned() as usize;
                if size < 8 || command.add(size) > end {
                    break;
                }
                if kind == SEGMENT_64 && size >= 40 {
                    let name = core::slice::from_raw_parts(command.add(8), 16);
                    let address = command.add(24).cast::<u64>().read_unaligned() as usize;
                    let length = command.add(32).cast::<u64>().read_unaligned() as usize;
                    if !name.starts_with(b"__PAGEZERO") && length != 0 {
                        low = low.min(address.wrapping_add(slide));
                        high = high.max(address.wrapping_add(slide).wrapping_add(length));
                    }
                } else if kind == UUID && size >= 24 {
                    build_id = core::slice::from_raw_parts(command.add(8), 16).to_vec();
                }
                command = command.add(size);
            }
            (low < high).then_some(Executable {
                build_id,
                span: low..high,
            })
        }
    }
}

#[cfg(all(target_os = "linux", not(target_os = "emscripten")))]
mod os {
    use core::ffi::{c_int, c_void};

    use super::Executable;

    /// `NT_GNU_BUILD_ID`.
    const GNU_BUILD_ID: u32 = 3;

    pub(super) fn read() -> Option<Executable> {
        let mut found: Option<Executable> = None;
        // SAFETY: the callback receives `found` as its data and only reads the program
        // headers the loader passes for the duration of the call.
        unsafe { libc::dl_iterate_phdr(Some(visit), (&raw mut found).cast()) };
        found
    }

    /// Reads the first object `dl_iterate_phdr` reports, the main program, and stops.
    unsafe extern "C" fn visit(info: *mut libc::dl_phdr_info, _size: usize, data: *mut c_void) -> c_int {
        // SAFETY: the loader passes a valid `info` for this call and `data` is `read`'s
        // `found`; the program headers and loaded note segments are mapped.
        unsafe {
            let info = &*info;
            let found = &mut *data.cast::<Option<Executable>>();
            let base = info.dlpi_addr as usize;
            let headers = core::slice::from_raw_parts(info.dlpi_phdr, usize::from(info.dlpi_phnum));
            let (mut low, mut high) = (usize::MAX, 0);
            let mut build_id = Vec::new();
            for header in headers {
                let start = base.wrapping_add(header.p_vaddr as usize);
                let length = header.p_memsz as usize;
                if header.p_type == libc::PT_LOAD && length != 0 {
                    low = low.min(start);
                    high = high.max(start + length);
                } else if header.p_type == libc::PT_NOTE && build_id.is_empty() {
                    build_id = note(core::slice::from_raw_parts(start as *const u8, length));
                }
            }
            if low < high {
                *found = Some(Executable {
                    build_id,
                    span: low..high,
                });
            }
        }
        1
    }

    /// The GNU build-id note's descriptor among `notes`, or empty.
    fn note(notes: &[u8]) -> Vec<u8> {
        let word = |at: usize| -> Option<u32> {
            Some(u32::from_ne_bytes(notes.get(at..at + 4)?.try_into().ok()?))
        };
        let mut at = 0;
        while let (Some(name), Some(size), Some(kind)) = (word(at), word(at + 4), word(at + 8)) {
            let name_start = at + 12;
            let desc_start = name_start + (name as usize).next_multiple_of(4);
            let next = desc_start + (size as usize).next_multiple_of(4);
            if kind == GNU_BUILD_ID && notes.get(name_start..name_start + name as usize) == Some(b"GNU\0") {
                return notes
                    .get(desc_start..desc_start + size as usize)
                    .map_or_else(Vec::new, <[u8]>::to_vec);
            }
            if next <= at || next > notes.len() {
                break;
            }
            at = next;
        }
        Vec::new()
    }
}

#[cfg(not(any(target_vendor = "apple", all(target_os = "linux", not(target_os = "emscripten")))))]
mod os {
    use super::Executable;

    pub(super) const fn read() -> Option<Executable> {
        None
    }
}

#[cfg(test)]
mod tests {
    /// A static whose address must lie inside the executable's span.
    static PROBE: u8 = 1;

    #[test]
    fn the_executable_span_holds_its_code_and_statics() {
        if let Some(executable) = super::current() {
            let function = the_executable_span_holds_its_code_and_statics as fn() as usize;
            assert!(executable.span.contains(&function));
            assert!(executable.span.contains(&(&raw const PROBE).addr()));
        }
    }
}
