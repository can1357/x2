use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::Command;

use super::invalid;

pub(super) struct Layout {
    segment: u64,
    fileoff: u64,
    filesize: u64,
    symtab: u64,
    stroff: u32,
    strsize: u32,
    portable: bool,
    signed: bool,
}

fn word(bytes: &[u8], at: usize) -> u32 { u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) }
fn wide(bytes: &[u8], at: usize) -> u64 { u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) }

pub(super) fn layout(file: &mut File) -> io::Result<Option<Layout>> {
    file.rewind()?;
    let mut header = [0; 32];
    file.read_exact(&mut header)?;
    if word(&header, 0) != 0xfeed_facf { return Ok(None); }
    let mut commands = vec![0; word(&header, 20) as usize];
    file.read_exact(&mut commands)?;
    let mut segment = None;
    let mut symtab = None;
    let mut portable = true;
    let mut signed = false;
    let mut at = 0;
    for _ in 0..word(&header, 16) {
        let tail = &commands[at..];
        if tail.len() < 8 { return Err(invalid("invalid Mach-O load command")); }
        let size = word(tail, 4) as usize;
        if size < 8 || size > tail.len() { return Err(invalid("invalid Mach-O load command size")); }
        let cmd = &tail[..size];
        match word(cmd, 0) & 0x7fff_ffff {
            0x19 if size >= 72 && cmd[8..24] == *b"__LINKEDIT\0\0\0\0\0\0" => {
                segment = Some((at as u64 + 32, wide(cmd, 40), wide(cmd, 48)));
            }
            2 if size == 24 => symtab = Some((at as u64 + 32, word(cmd, 16), word(cmd, 20))),
            0x1d => signed = true,
            // LC_LOAD_DYLIB, LC_LOAD_WEAK_DYLIB, LC_REEXPORT_DYLIB, LC_LOAD_UPWARD_DYLIB.
            0x0c | 0x18 | 0x1f | 0x23 if size >= 24 => {
                let path = cmd.get(word(cmd, 8) as usize..).unwrap_or_default();
                portable &= path.starts_with(b"/usr/lib/") || path.starts_with(b"/System/Library/");
            }
            _ => (),
        }
        at += size;
    }
    let Some(((segment, fileoff, filesize), (symtab, stroff, strsize))) = segment.zip(symtab) else { return Ok(None); };
    Ok(Some(Layout { segment, fileoff, filesize, symtab, stroff, strsize, portable, signed }))
}

impl Layout {
    pub(super) fn str_end(&self) -> u64 { u64::from(self.stroff) + u64::from(self.strsize) }
    pub(super) fn extend(&self, file: &mut File, end: u64) -> io::Result<()> {
        if !self.portable { return Err(invalid("standalone runtime has a non-system dynamic library dependency")); }
        // The removed signature may leave alignment padding, but never overwrite other link data.
        if !(self.str_end()..=self.str_end() + 15).contains(&(self.fileoff + self.filesize)) {
            return Err(invalid("unsupported Mach-O layout: string table is not the final link-edit data"));
        }
        let strsize = u32::try_from(end - u64::from(self.stroff)).map_err(|_| invalid("standalone exceeds Mach-O string table limit"))?;
        let size = end - self.fileoff;
        let page = if cfg!(target_arch = "aarch64") { 16384 } else { 4096 };
        for (offset, value) in [(self.segment + 32, size.next_multiple_of(page)), (self.segment + 48, size)] {
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(&value.to_le_bytes())?;
        }
        file.seek(SeekFrom::Start(self.symtab + 20))?;
        file.write_all(&strsize.to_le_bytes())
    }
}

fn codesign(path: &Path, args: &[&str]) -> io::Result<()> {
    let result = Command::new("/usr/bin/codesign").args(args).arg(path).output()?;
    if result.status.success() { return Ok(()); }
    Err(io::Error::other(format!("cannot sign standalone: {}", String::from_utf8_lossy(&result.stderr).trim())))
}
pub(super) fn remove_signature(path: &Path) -> io::Result<()> {
    if layout(&mut File::open(path)?)?.is_some_and(|image| image.signed) { codesign(path, &["--remove-signature"])?; }
    Ok(())
}
pub(super) fn sign(path: &Path) -> io::Result<()> { codesign(path, &["--force", "--sign", "-", "--timestamp=none"]) }
