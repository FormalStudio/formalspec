//! What a package's programs were built for, and the launchers that start x86_64 ones under
//! Aurora's FEX.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fspec_core::Cx;
use fspec_core::fex::{BINFMT, USERPAGES};
use fspec_core::lock::Artifact;
use fspec_core::resource::{Pkg, Source};

use crate::{archive, bins_of, live_path};

/// Holds one launcher per command, inside the package's tree.
pub(crate) const DIR: &str = ".fspec-fex";
/// Part of the store path of a tree with launchers; changes when what they hold does.
pub(crate) const LAUNCHERS: &str = "fex1";
const EXTRACT: &str = "APPIMAGE_EXTRACT_AND_RUN";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Machine {
    Arm,
    X86,
    /// Scripts, fonts, data: runs anywhere, or is not run at all.
    None,
}

impl Machine {
    /// The lock's `elf`.
    pub fn name(self) -> &'static str {
        match self {
            Machine::Arm => "aarch64",
            Machine::X86 => "x86_64",
            Machine::None => "none",
        }
    }

    pub fn parse(name: &str) -> Option<Machine> {
        [Machine::Arm, Machine::X86, Machine::None].into_iter().find(|m| m.name() == name)
    }
}

/// `e_machine` of an ELF file: 62 is x86_64 and 3 the i386 FEX also runs.
fn of_elf(head: &[u8]) -> Option<Machine> {
    let machine = archive::is_elf(head).then(|| head.get(18..20)).flatten()?;
    match u16::from_le_bytes([machine[0], machine[1]]) {
        183 => Some(Machine::Arm),
        62 | 3 => Some(Machine::X86),
        _ => None,
    }
}

fn of_file(path: &Path) -> Option<Machine> {
    let mut head = Vec::with_capacity(20);
    fs::File::open(path).ok()?.take(20).read_to_end(&mut head).ok()?;
    of_elf(&head)
}

/// ARM when any of them is: a tree with both picks its own at run time.
fn of_files(files: impl Iterator<Item = PathBuf>) -> Machine {
    files.filter_map(|f| of_file(&f)).fold(Machine::None, |all, m| if all == Machine::Arm { all } else { m })
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => dirs.push(e.path()),
                Ok(t) if t.is_file() => files.push(e.path()),
                _ => {}
            }
        }
    }
    files
}

/// What the download `body` of `p` was built for, by the ELF headers of the programs it links.
/// Names say nothing sure: `nixfmt` is an x86_64 file. An archive is unpacked under `scratch`.
/// `None` for a format fspec does not open.
pub fn classify(body: &[u8], p: &Pkg, artifact: &Artifact, scratch: &Path) -> Result<Option<Machine>> {
    if archive::is_elf(body) {
        return Ok(Some(of_elf(body).unwrap_or(Machine::None)));
    }
    if body.starts_with(&[0xed, 0xab, 0xee, 0xdb]) {
        return Ok(None);
    }
    let deb = deb_data(body);
    let body = deb.unwrap_or(body);
    if deb.is_none() && !archive::is_archive(body) {
        return Ok(Some(Machine::None));
    }
    let tree = tempdir(scratch)?;
    archive::unpack(body, &tree.0, &p.name)?;
    // A `build` moves things around, so what it links is not known yet.
    if deb.is_none()
        && p.build.is_empty()
        && let Ok(bins) = bins_of(p, artifact, &tree.0)
    {
        let linked = of_files(bins.values().map(|rel| tree.0.join(rel)));
        if linked != Machine::None {
            return Ok(Some(linked));
        }
    }
    Ok(Some(of_files(walk(&tree.0).into_iter())))
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tempdir(under: &Path) -> Result<Scratch> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = under.join(format!("{}-{n}", std::process::id()));
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(Scratch(dir))
}

/// The `data.tar.*` member of a `.deb`, which is an `ar` archive.
fn deb_data(body: &[u8]) -> Option<&[u8]> {
    let mut rest = body.strip_prefix(b"!<arch>\n")?;
    loop {
        let header = rest.get(..60)?;
        let size: usize = std::str::from_utf8(&header[48..58]).ok()?.trim().parse().ok()?;
        let data = rest.get(60..60 + size)?;
        if header.starts_with(b"data.tar") {
            return Some(data);
        }
        rest = rest.get(60 + size + size % 2..)?;
    }
}

/// Whether an x86_64 program can run here yet. On a first apply the packages phase installs FEX,
/// after prepare and before the store's commit.
pub(crate) fn ready(cx: &Cx) -> bool {
    [USERPAGES, BINFMT].iter().all(|p| cx.paths.system(p).exists())
}

/// On Aurora, checks what a freshly unpacked tree links against the lock's choice, and gives an
/// x86_64 package its launchers.
pub(crate) fn finish(cx: &Cx, p: &Pkg, artifact: &Artifact, dirname: &str, tree: &Path) -> Result<()> {
    if !cx.facts.is_aurora() || matches!(p.source, Source::Git { .. }) {
        return Ok(());
    }
    let bins = bins_of(p, artifact, tree)?;
    if artifact.fex.is_none() {
        let machine = of_files(bins.values().map(|rel| tree.join(rel)));
        let x86 = bins.iter().find(|(_, rel)| of_file(&tree.join(rel)) == Some(Machine::X86));
        if let (Machine::X86, Some((name, _))) = (machine, x86) {
            bail!(
                "pkg {}: `{name}` is an x86_64 program, and fspec.lock does not run it under FEX, run fspec update",
                p.name
            );
        }
        return Ok(());
    }
    if let Some(module) = walk(tree).iter().find(|f| is_module(f)) {
        bail!(
            "pkg {} has only an x86_64 build and holds the kernel module {}, which this kernel cannot load",
            p.name,
            module.strip_prefix(tree).unwrap_or(module).display()
        );
    }
    for (name, rel) in &bins {
        let at = tree.join(rel);
        let mode = fs::metadata(&at).with_context(|| format!("reading {}", at.display()))?.permissions().mode();
        if mode & 0o6000 != 0 {
            bail!("pkg {}: `{name}` is a setuid x86_64 program, which FEX does not run with its privileges", p.name);
        }
    }
    let dir = tree.join(DIR);
    fs::create_dir_all(dir.join(".exec"))?;
    let live = format!("store/{dirname}");
    for (name, rel) in bins.iter().filter(|(_, rel)| of_file(&tree.join(rel)) != Some(Machine::Arm)) {
        // A program that acts on the name it runs as gets that name.
        let start = if rel.rsplit('/').next() == Some(name) {
            live_path(&live, rel)
        } else {
            symlink(Path::new("../..").join(rel), dir.join(".exec").join(name))?;
            live_path(&live, &format!("{DIR}/.exec/{name}"))
        };
        let start = start.display().to_string().replace('\'', r"'\''");
        let launcher = dir.join(name);
        // An AppImage mounts itself over FUSE, which a process with 4 KiB pages cannot serve on
        // Aurora's kernels, so it unpacks itself instead. Not every AppImage has the magic bytes.
        let script = format!("#!/bin/sh\nexport {EXTRACT}=1\nexec {USERPAGES} 4k '{start}' \"$@\"\n");
        fs::write(&launcher, script)?;
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn is_module(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    [".ko", ".ko.zst", ".ko.xz", ".ko.gz"].iter().any(|e| name.ends_with(e))
}

/// `bins` with each command that has a launcher in `tree` pointing at it.
pub(crate) fn through_launchers(bins: BTreeMap<String, String>, tree: &Path) -> BTreeMap<String, String> {
    bins.into_iter()
        .map(|(name, rel)| {
            let launcher = format!("{DIR}/{name}");
            let rel = if tree.join(&launcher).is_file() { launcher } else { rel };
            (name, rel)
        })
        .collect()
}
