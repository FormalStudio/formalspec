//! Reading a unified kernel image, and giving a copy of one another command line.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;

use anyhow::{Context, Result, bail};

/// Covers the headers of every UKI; the section table ends within the first kilobyte.
const HEADERS: usize = 4096;
/// `VirtualSize` in a section header.
const VIRTUAL_SIZE: usize = 8;

struct Section {
    name: String,
    /// Where its header starts.
    header: usize,
    size: usize,
    raw_size: usize,
    raw: usize,
}

impl Section {
    /// Its contents in the file, without the padding up to the next section.
    fn data(&self) -> Range<usize> {
        self.raw..self.raw + self.size.min(self.raw_size)
    }
}

fn number<const N: usize>(pe: &[u8], at: usize) -> Result<usize> {
    let bytes = pe.get(at..at + N).context("the PE header is cut short")?;
    Ok(bytes.iter().rev().fold(0, |n, b| n << 8 | usize::from(*b)))
}

fn sections(pe: &[u8]) -> Result<Vec<Section>> {
    if !pe.starts_with(b"MZ") {
        bail!("not a PE file");
    }
    let at = number::<4>(pe, 0x3c)?;
    if pe.get(at..at + 4) != Some(b"PE\0\0") {
        bail!("not a PE file");
    }
    let table = at + 24 + number::<2>(pe, at + 20)?;
    (0..number::<2>(pe, at + 6)?)
        .map(|i| {
            let header = table + 40 * i;
            let name = pe.get(header..header + 8).context("the section table is cut short")?;
            Ok(Section {
                name: String::from_utf8_lossy(name).trim_end_matches('\0').to_string(),
                header,
                size: number::<4>(pe, header + VIRTUAL_SIZE)?,
                raw_size: number::<4>(pe, header + 16)?,
                raw: number::<4>(pe, header + 20)?,
            })
        })
        .collect()
}

fn find<'s>(all: &'s [Section], name: &str) -> Result<&'s Section> {
    let mut named = all.iter().filter(|s| s.name == name);
    match (named.next(), named.next()) {
        (Some(s), None) => Ok(s),
        (None, _) => bail!("it has no {name} section"),
        _ => bail!("it has more than one {name} section"),
    }
}

/// The contents of the section `name`.
pub(crate) fn section<'p>(pe: &'p [u8], name: &str) -> Result<&'p [u8]> {
    let all = sections(pe)?;
    pe.get(find(&all, name)?.data()).with_context(|| format!("its {name} section is cut short"))
}

/// The section `name` of the UKI at `path` as text, without reading the kernel in it.
pub(crate) fn read_text(path: &Path, name: &str) -> Result<String> {
    let mut file = File::open(path)?;
    let mut head = Vec::new();
    file.by_ref().take(HEADERS as u64).read_to_end(&mut head)?;
    let all = sections(&head)?;
    let data = find(&all, name)?.data();
    let mut text = vec![0; data.len()];
    file.seek(SeekFrom::Start(data.start as u64))?;
    file.read_exact(&mut text)?;
    Ok(text_of(&text))
}

/// A text section without the newline and NUL its builder ends it with.
pub(crate) fn text_of(data: &[u8]) -> String {
    String::from_utf8_lossy(data).trim_end_matches(['\0', '\n']).to_string()
}

/// `pe` with `line` as its command line, ended the way the old one is. systemd's stub reads as many
/// bytes as the section header says, so that size follows the text; the room is what the file
/// already pads the section to.
pub(crate) fn with_cmdline(pe: &[u8], line: &str) -> Result<Vec<u8>> {
    let optional = number::<4>(pe, 0x3c)? + 24;
    // The size of the attribute certificate table, in the PE32+ data directories.
    if number::<4>(pe, optional + 112 + 4 * 8 + 4)? != 0 {
        bail!("it is signed, and another command line would break its signature");
    }
    let all = sections(pe)?;
    let s = find(&all, ".cmdline")?;
    let old = pe.get(s.data()).context("its .cmdline section is cut short")?;
    let text = old.len() - old.iter().rev().take_while(|b| matches!(b, 0 | b'\n')).count();
    let new = [line.as_bytes(), &old[text..]].concat();
    if new.len() > s.raw_size {
        bail!("its .cmdline section holds {} bytes, and the new command line needs {}", s.raw_size, new.len());
    }
    let mut out = pe.to_vec();
    let room = out.get_mut(s.raw..s.raw + s.raw_size).context("its .cmdline section is cut short")?;
    room.fill(0);
    room[..new.len()].copy_from_slice(&new);
    out[s.header + VIRTUAL_SIZE..s.header + VIRTUAL_SIZE + 4].copy_from_slice(&(new.len() as u32).to_le_bytes());
    Ok(out)
}

/// Fails unless `copy` is `original` with exactly `line` as its command line.
pub(crate) fn verify(original: &[u8], copy: &[u8], line: &str) -> Result<()> {
    let was = section(original, ".cmdline")?;
    let end = &was[text_of(was).len()..];
    if section(copy, ".cmdline")? != [line.as_bytes(), end].concat() {
        bail!("its .cmdline did not read back as written");
    }
    for name in [".linux", ".initrd", ".uname", ".osrel"] {
        if section(original, name)? != section(copy, name)? {
            bail!("its {name} did not read back as written");
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A PE32+ file with `sections`, each padded to 512 bytes as objcopy does.
    pub(crate) fn pe(sections: &[(&str, &[u8])]) -> Vec<u8> {
        let (at, optional) = (0x80, 240);
        let mut out = vec![0; 1024];
        out[..2].copy_from_slice(b"MZ");
        out[0x3c] = at as u8;
        out[at..at + 4].copy_from_slice(b"PE\0\0");
        out[at + 6] = sections.len() as u8;
        out[at + 20] = optional as u8;
        for (i, (name, data)) in sections.iter().enumerate() {
            let header = at + 24 + optional + 40 * i;
            let (raw, padded) = (out.len(), data.len().next_multiple_of(512));
            out[header..header + name.len()].copy_from_slice(name.as_bytes());
            for (field, value) in [(8, data.len()), (12, 0x1000 * (i + 1)), (16, padded), (20, raw)] {
                out[header + field..header + field + 4].copy_from_slice(&(value as u32).to_le_bytes());
            }
            out.extend_from_slice(data);
            out.resize(raw + padded, 0);
        }
        out
    }

    fn image() -> Vec<u8> {
        pe(&[
            (".osrel", b"ID=archarm"),
            (".uname", b"7.3"),
            (".cmdline", b"root=x\n\0"),
            (".linux", b"MZkernel"),
            (".initrd", b"cpio"),
        ])
    }

    #[test]
    fn a_longer_command_line_grows_the_section_and_nothing_else_moves() {
        let long = format!("root=x rootflags=subvol=root/.snapshots/aurora-previous-1 {}", "quiet ".repeat(40));
        let (old, line) = (image(), long.trim());
        let new = with_cmdline(&old, line).unwrap();
        assert_eq!(section(&new, ".cmdline").unwrap(), format!("{line}\n\0").as_bytes());
        assert_eq!(new.len(), old.len());
        verify(&old, &new, line).unwrap();

        let shorter = with_cmdline(&new, "ro").unwrap();
        assert_eq!(section(&shorter, ".cmdline").unwrap(), b"ro\n\0");
        verify(&old, &shorter, "ro").unwrap();
        assert!(with_cmdline(&old, &"x".repeat(511)).unwrap_err().to_string().contains("holds 512 bytes"));
    }

    #[test]
    fn a_copy_that_differs_anywhere_else_is_refused() {
        let old = image();
        let new = with_cmdline(&old, "root=y").unwrap();
        assert!(verify(&old, &new, "root=z").unwrap_err().to_string().contains(".cmdline"));
        for name in [".linux", ".initrd", ".uname"] {
            let mut bad = new.clone();
            let at = find(&sections(&new).unwrap(), name).unwrap().raw;
            bad[at] ^= 1;
            assert!(verify(&old, &bad, "root=y").unwrap_err().to_string().contains(name), "{name}");
        }
        let mut signed = old.clone();
        signed[0x80 + 24 + 112 + 36] = 8;
        assert!(with_cmdline(&signed, "x").unwrap_err().to_string().contains("signed"));
        assert!(section(b"MZ", ".linux").is_err() && section(b"#!/bin/sh", ".linux").is_err());
    }
}
