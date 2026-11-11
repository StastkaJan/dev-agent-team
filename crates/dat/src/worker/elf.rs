//! The newest glibc an ELF binary needs, read from its `.gnu.version_r` (the Verneed/Vernaux
//! chains the dynamic linker checks). `dat worker setup` ships this laptop's dat-mcp and
//! dat-proxy into images with an older glibc, where a binary that needs a newer one won't start.
//! Only 64-bit little-endian ELF (x86_64, aarch64); no dependencies.

use anyhow::{bail, ensure, Context as _, Result};
use std::fmt;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// SHT_GNU_verneed: the section of version needs.
const SHT_GNU_VERNEED: u32 = 0x6fff_fffe;
/// Bounds on what is read: a section header table, a verneed section, a string table.
const MAX_SECTIONS: usize = 4096;
const MAX_VERNEED: u64 = 1 << 20;
const MAX_STRTAB: u64 = 16 << 20;

/// A glibc symbol version, `GLIBC_2.38` → 2.38.0 (`GLIBC_2.2.5` → 2.2.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Glibc {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Glibc {
    pub const fn new(major: u32, minor: u32) -> Glibc {
        Glibc { major, minor, patch: 0 }
    }

    /// `GLIBC_2.38` and the like; not `GLIBC_PRIVATE` or other libraries' versions.
    fn parse(name: &str) -> Option<Glibc> {
        let mut n = name.strip_prefix("GLIBC_")?.split('.').map(|p| p.parse::<u32>().ok());
        let (major, minor) = (n.next()??, n.next()??);
        let patch = match n.next() {
            Some(p) => p?,
            None => 0,
        };
        n.next().is_none().then_some(Glibc { major, minor, patch })
    }
}

impl fmt::Display for Glibc {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)?;
        if self.patch > 0 {
            write!(f, ".{}", self.patch)?;
        }
        Ok(())
    }
}

struct Section {
    kind: u32,
    offset: u64,
    size: u64,
    link: u32,
    info: u32,
}

fn u16_at(b: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(b.get(at..at + 2).context("truncated ELF")?.try_into()?))
}

fn u32_at(b: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(b.get(at..at + 4).context("truncated ELF")?.try_into()?))
}

fn u64_at(b: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(b.get(at..at + 8).context("truncated ELF")?.try_into()?))
}

fn read_at(f: &File, offset: u64, len: u64) -> Result<Vec<u8>> {
    let mut buf = vec![0; usize::try_from(len)?];
    f.read_exact_at(&mut buf, offset).context("truncated ELF")?;
    Ok(buf)
}

/// The newest `GLIBC_x.y` the binary at `path` needs; None when it needs none (a static
/// binary, or one without section headers). An error when it isn't a 64-bit little-endian ELF.
pub fn glibc_needed(path: &Path) -> Result<Option<Glibc>> {
    let f = File::open(path).with_context(|| path.display().to_string())?;
    needed(&f).with_context(|| path.display().to_string())
}

fn needed(f: &File) -> Result<Option<Glibc>> {
    let mut ehdr = [0u8; 64];
    f.read_exact_at(&mut ehdr, 0).context("not an ELF file")?;
    ensure!(ehdr[..4] == *b"\x7fELF", "not an ELF file");
    ensure!(ehdr[4] == 2, "not a 64-bit ELF (class {})", ehdr[4]);
    ensure!(ehdr[5] == 1, "not a little-endian ELF");
    let shoff = u64_at(&ehdr, 0x28)?;
    let (shentsize, shnum) = (usize::from(u16_at(&ehdr, 0x3a)?), usize::from(u16_at(&ehdr, 0x3c)?));
    if shoff == 0 || shnum == 0 {
        return Ok(None);
    }
    ensure!(shentsize >= 64, "section headers of {shentsize} bytes");
    ensure!(shnum <= MAX_SECTIONS, "{shnum} sections");
    let table = read_at(f, shoff, (shentsize * shnum) as u64)?;
    let sections = (0..shnum).map(|i| {
        let h = &table[i * shentsize..];
        Ok(Section { kind: u32_at(h, 4)?, offset: u64_at(h, 24)?, size: u64_at(h, 32)?, link: u32_at(h, 40)?, info: u32_at(h, 44)? })
    }).collect::<Result<Vec<_>>>()?;
    let mut newest = None;
    for vn in sections.iter().filter(|s| s.kind == SHT_GNU_VERNEED) {
        ensure!(vn.size <= MAX_VERNEED, ".gnu.version_r of {} bytes", vn.size);
        let strtab = sections.get(vn.link as usize).context(".gnu.version_r links no string table")?;
        ensure!(strtab.size <= MAX_STRTAB, "a string table of {} bytes", strtab.size);
        let data = read_at(f, vn.offset, vn.size)?;
        let strs = read_at(f, strtab.offset, strtab.size)?;
        let name = |at: u32| -> Result<&str> {
            let s = strs.get(at as usize..).context("a version name past its string table")?;
            let end = s.iter().position(|b| *b == 0).context("an unterminated version name")?;
            Ok(std::str::from_utf8(&s[..end]).unwrap_or(""))
        };
        // sh_info Verneed entries, each with vn_cnt Vernaux entries; offsets are relative.
        let mut at = 0usize;
        for i in 0..vn.info {
            let (cnt, aux, next) = (u16_at(&data, at + 2)?, u32_at(&data, at + 8)?, u32_at(&data, at + 12)?);
            let mut a = at.checked_add(aux as usize).context("a Vernaux offset overflows")?;
            for j in 0..cnt {
                let (vna_name, vna_next) = (u32_at(&data, a + 8)?, u32_at(&data, a + 12)?);
                if let Some(v) = Glibc::parse(name(vna_name)?) {
                    newest = newest.max(Some(v));
                }
                if vna_next == 0 {
                    ensure!(j + 1 == cnt, "a Vernaux chain shorter than its vn_cnt");
                    break;
                }
                a = a.checked_add(vna_next as usize).context("a Vernaux offset overflows")?;
            }
            if next == 0 {
                if i + 1 != vn.info {
                    bail!("a Verneed chain shorter than sh_info");
                }
                break;
            }
            at = at.checked_add(next as usize).context("a Verneed offset overflows")?;
        }
    }
    Ok(newest)
}

/// Tests: a minimal ELF64 LE file whose `.gnu.version_r` needs, per library, those versions
/// (no section at all when `needs` is empty, like a static binary).
#[cfg(test)]
pub(crate) fn fixture(needs: &[(&str, &[&str])]) -> Vec<u8> {
    let mut dynstr = vec![0u8];
    let mut add = |s: &str| {
        let at = dynstr.len() as u32;
        dynstr.extend_from_slice(s.as_bytes());
        dynstr.push(0);
        at
    };
    let mut verneed = Vec::new();
    for (i, (lib, versions)) in needs.iter().enumerate() {
        let last = i + 1 == needs.len();
        let next = if last { 0 } else { 16 + 16 * versions.len() as u32 };
        verneed.extend_from_slice(&1u16.to_le_bytes());
        verneed.extend_from_slice(&(versions.len() as u16).to_le_bytes());
        verneed.extend_from_slice(&add(lib).to_le_bytes());
        verneed.extend_from_slice(&16u32.to_le_bytes());
        verneed.extend_from_slice(&next.to_le_bytes());
        for (j, v) in versions.iter().enumerate() {
            let next = if j + 1 == versions.len() { 0u32 } else { 16 };
            verneed.extend_from_slice(&0u32.to_le_bytes()); // vna_hash
            verneed.extend_from_slice(&0u16.to_le_bytes()); // vna_flags
            verneed.extend_from_slice(&((j + 2) as u16).to_le_bytes()); // vna_other
            verneed.extend_from_slice(&add(v).to_le_bytes());
            verneed.extend_from_slice(&next.to_le_bytes());
        }
    }
    let shstr = b"\0.dynstr\0.gnu.version_r\0.shstrtab\0";
    let mut out = vec![0u8; 64];
    let dynstr_at = out.len() as u64;
    out.extend_from_slice(&dynstr);
    let verneed_at = out.len() as u64;
    out.extend_from_slice(&verneed);
    let shstr_at = out.len() as u64;
    out.extend_from_slice(shstr);
    out.resize(out.len().div_ceil(8) * 8, 0);
    let shoff = out.len() as u64;
    let mut sh = |name: u32, kind: u32, offset: u64, size: u64, link: u32, info: u32| {
        let mut h = [0u8; 64];
        h[0..4].copy_from_slice(&name.to_le_bytes());
        h[4..8].copy_from_slice(&kind.to_le_bytes());
        h[24..32].copy_from_slice(&offset.to_le_bytes());
        h[32..40].copy_from_slice(&size.to_le_bytes());
        h[40..44].copy_from_slice(&link.to_le_bytes());
        h[44..48].copy_from_slice(&info.to_le_bytes());
        out.extend_from_slice(&h);
    };
    sh(0, 0, 0, 0, 0, 0);
    sh(1, 3, dynstr_at, dynstr.len() as u64, 0, 0);
    sh(24, 3, shstr_at, shstr.len() as u64, 0, 0);
    let shnum: u16 = if needs.is_empty() { 3 } else {
        sh(9, SHT_GNU_VERNEED, verneed_at, verneed.len() as u64, 1, needs.len() as u32);
        4
    };
    out[..4].copy_from_slice(b"\x7fELF");
    out[4] = 2; // ELFCLASS64
    out[5] = 1; // ELFDATA2LSB
    out[6] = 1; // EV_CURRENT
    out[0x10..0x12].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
    out[0x12..0x14].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    out[0x28..0x30].copy_from_slice(&shoff.to_le_bytes());
    out[0x34..0x36].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    out[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
    out[0x3c..0x3e].copy_from_slice(&shnum.to_le_bytes());
    out[0x3e..0x40].copy_from_slice(&2u16.to_le_bytes()); // e_shstrndx
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn needed_of(bytes: &[u8]) -> Result<Option<Glibc>> {
        let f = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(f.path(), bytes).unwrap();
        glibc_needed(f.path())
    }

    #[test]
    fn versions_parse_and_order() {
        assert_eq!(Glibc::parse("GLIBC_2.38"), Some(Glibc::new(2, 38)));
        assert_eq!(Glibc::parse("GLIBC_2.2.5"), Some(Glibc { major: 2, minor: 2, patch: 5 }));
        assert_eq!(Glibc::parse("GLIBC_PRIVATE"), None);
        assert_eq!(Glibc::parse("GCC_3.0"), None);
        assert_eq!(Glibc::parse("GLIBC_2"), None);
        assert!(Glibc::new(2, 38) > Glibc::new(2, 36) && Glibc::new(2, 36) > Glibc::parse("GLIBC_2.2.5").unwrap());
        assert_eq!(Glibc::new(2, 38).to_string(), "2.38");
        assert_eq!(Glibc::parse("GLIBC_2.2.5").unwrap().to_string(), "2.2.5");
    }

    #[test]
    fn the_newest_glibc_across_every_verneed_entry() {
        let elf = fixture(&[
            ("libgcc_s.so.1", &["GCC_3.0", "GCC_4.2.0"]),
            ("libc.so.6", &["GLIBC_2.2.5", "GLIBC_2.38", "GLIBC_PRIVATE", "GLIBC_2.34"]),
            ("libm.so.6", &["GLIBC_2.29"]),
        ]);
        assert_eq!(needed_of(&elf).unwrap(), Some(Glibc::new(2, 38)));
        assert_eq!(needed_of(&fixture(&[("libgcc_s.so.1", &["GCC_3.0"])])).unwrap(), None, "no glibc version");
        assert_eq!(needed_of(&fixture(&[])).unwrap(), None, "no .gnu.version_r: static");
    }

    #[test]
    fn this_test_binary_needs_glibc_2() {
        let exe = std::env::current_exe().unwrap();
        let v = glibc_needed(&exe).unwrap().expect("a glibc-linked test binary");
        assert_eq!(v.major, 2, "{v}");
        // binutils, where there is one, reads the same version needs.
        let Ok(out) = std::process::Command::new("objdump").arg("-p").arg(&exe).output() else { return };
        let text = String::from_utf8_lossy(&out.stdout);
        let theirs = text.split_whitespace().filter_map(Glibc::parse).max();
        assert_eq!(theirs, Some(v), "objdump -p says {theirs:?}");
    }

    #[test]
    fn a_static_build_needs_none() {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/static/dat-proxy");
        if !p.is_file() {
            eprintln!("skipped: no {} (scripts/build-static.sh)", p.display());
            return;
        }
        assert_eq!(glibc_needed(&p).unwrap(), None);
    }

    #[test]
    fn what_isnt_a_64_bit_little_endian_elf_is_an_error() {
        let e = needed_of(b"#!/bin/sh\necho hi\n").unwrap_err();
        assert!(format!("{e:#}").contains("not an ELF file"), "{e:#}");
        assert!(needed_of(b"\x7fELF").is_err(), "truncated");
        let mut elf32 = fixture(&[]);
        elf32[4] = 1;
        assert!(format!("{:#}", needed_of(&elf32).unwrap_err()).contains("not a 64-bit ELF"));
        let mut be = fixture(&[]);
        be[5] = 2;
        assert!(format!("{:#}", needed_of(&be).unwrap_err()).contains("not a little-endian ELF"));
        let mut cut = fixture(&[("libc.so.6", &["GLIBC_2.38"])]);
        let shoff = u64::from_le_bytes(cut[0x28..0x30].try_into().unwrap()) as usize;
        cut.truncate(shoff + 100);
        assert!(needed_of(&cut).is_err(), "a cut section header table");
    }
}
