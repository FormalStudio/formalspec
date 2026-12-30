//! What stands between a package built from the AUR and `pacman -U`. A build is code that anybody can write, and what it
//! leaves is only installed as an archive that was written here, once somebody was shown all in it that can act before
//! anybody starts it. `docs/aur-gate.md` says who may call this and what it writes where.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};

mod places;
mod repack;
#[cfg(test)]
mod tests;
mod unseen;

pub use unseen::{Item, Unseen};

/// The files someone was shown, by their names. One that is not text counts as not shown.
pub type Shown = BTreeMap<String, Vec<u8>>;

/// What packages were built from.
#[derive(Clone, Copy, Debug)]
pub struct Build<'a> {
    /// The `pkgbase`.
    pub base: &'a str,
    /// The `pkgname` of every package it makes.
    pub names: &'a [String],
}

/// A package file as makepkg left it.
#[derive(Clone, Copy, Debug)]
pub struct Built<'a> {
    /// `<name>-<version>-<rel>-<arch>.pkg.tar`, which is a tar without compression.
    pub file: &'a Path,
    /// The account it has to be of, for a caller that reads it with more rights than who asks.
    pub owner: Option<u32>,
    pub build: Build<'a>,
}

/// What a command said.
#[derive(Debug, Default)]
pub struct Said {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// The machine that the package is for.
#[derive(Clone, Copy)]
pub struct Machine<'a> {
    pub root: &'a Path,
    /// Runs `pacman` or `pacman-conf` with these arguments. They only read.
    pub run: &'a dyn Fn(&str, &[&str]) -> Result<Said>,
}

impl Machine<'static> {
    /// This one.
    pub fn live() -> Machine<'static> {
        Machine { root: Path::new("/"), run: &live }
    }
}

fn live(program: &str, args: &[&str]) -> Result<Said> {
    let mut command = Command::new(Path::new("/usr/bin").join(program));
    command.args(args).env_clear().env("LC_ALL", "C").current_dir("/").stdin(Stdio::null());
    let out = command.output().with_context(|| format!("running {program}"))?;
    let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
    Ok(Said { status: out.status.code().unwrap_or(-1), stdout: text(out.stdout), stderr: text(out.stderr) })
}

/// What [`check`] says of a package.
#[derive(Debug)]
pub enum Answer {
    /// The one file to give to pacman.
    Install(PathBuf),
    /// Somebody has to say yes to all of this first.
    Ask(Unseen),
}

/// What the name of an archive in the directory of [`check`] starts with.
const PACKED: &str = "packed-";

/// Writes `built` anew in `dir` and says whether pacman may have it. `yes` is the [`Unseen::id`] that somebody agreed to:
/// it holds for the archive that is in `dir` still when that is the one they were asked about, or for one that turns out the
/// same, and any other is asked about again. `dir` has to be of the account that calls this, and nobody else may write there.
pub fn check(built: &Built, shown: &Shown, dir: &Path, machine: &Machine, yes: Option<&str>) -> Result<Answer> {
    let about = fs::symlink_metadata(dir).with_context(|| format!("reading {}", dir.display()))?;
    if !about.is_dir() || !closed(&about) {
        bail!("{} is no directory that only this account can write to", dir.display());
    }
    let file = built.file.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    let plain = !file.starts_with(['.', '-']) && file.bytes().all(|b| b.is_ascii_graphic());
    let stem = file.strip_suffix(".pkg.tar").filter(|_| plain);
    let Some((stem, (name, version))) = stem.and_then(|stem| Some((stem, name_version(stem)?))) else {
        bail!("{} is not named as makepkg names a package without compression", file.escape_debug());
    };
    if !built.build.names.iter().any(|n| n == name) {
        bail!("{} is no package that {} makes", name.escape_debug(), built.build.base.escape_debug());
    }
    let package = (name, version.as_str());
    let to = dir.join(format!("{PACKED}{stem}.pkg.tar.zst"));
    let judge = || unseen(&to, package, built.build, shown, machine);
    let agreed = |unseen: &Unseen| -> Result<bool> { Ok(yes == Some(unseen.id()?.as_str())) };
    // Built again it can be another file, and the yes was to this one. Only the id says so: an archive of another build has
    // the same name, and one that asks nothing or can not be judged was never agreed to.
    if yes.is_some()
        && fs::symlink_metadata(&to).is_ok_and(|about| about.is_file() && closed(&about))
        && let Ok(Some(unseen)) = judge()
        && agreed(&unseen)?
    {
        return Ok(Answer::Install(to));
    }
    pack(built.file, built.owner, package, &to)?;
    match judge()? {
        Some(unseen) if !agreed(&unseen)? => Ok(Answer::Ask(unseen)),
        _ => Ok(Answer::Install(to)),
    }
}

/// Whether only the account of this process can write to what `about` is of.
fn closed(about: &fs::Metadata) -> bool {
    // SAFETY: geteuid only returns a number.
    about.uid() == unsafe { libc::geteuid() } && about.mode() & 0o022 == 0
}

/// Writes the package file `built`, of the package `name` at `version`, anew as `to`.
pub fn pack(built: &Path, owner: Option<u32>, (name, version): (&str, &str), to: &Path) -> Result<()> {
    // The account of the build may have put a link in its place, which root would follow, or something that never ends.
    let open = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(built);
    let from = open.with_context(|| format!("reading {}", built.display()))?;
    let about = from.metadata()?;
    if !about.is_file() {
        bail!("{} is not a file", built.display());
    }
    if owner.is_some_and(|owner| owner != about.uid()) {
        bail!("{} is of somebody else", built.display());
    }
    repack::write(BufReader::new(from), about.len(), (name, version), to)
}

/// What somebody has to say yes to before pacman gets `file`, which [`pack`] made: all in it that can act before anybody
/// starts it.
pub fn unseen(
    file: &Path,
    (name, version): (&str, &str),
    build: Build,
    shown: &Shown,
    machine: &Machine,
) -> Result<Option<Unseen>> {
    let items = unseen::items(machine, file, shown, build)?;
    if items.is_empty() {
        return Ok(None);
    }
    Ok(Some(Unseen {
        package: name.into(),
        version: version.into(),
        file: file.file_name().context("a package file has a name")?.to_string_lossy().into_owned(),
        hash: hash(file)?,
        items,
    }))
}

/// The tar in `file`, which [`pack`] made.
pub fn contents(file: &Path) -> Result<impl Read> {
    repack::read(file)
}

/// `sha256-` and the hash of `file` in base64.
pub fn hash(file: &Path) -> Result<String> {
    let reading = || format!("reading {}", file.display());
    let mut from = File::open(file).with_context(reading)?;
    let (mut hash, mut bytes) = (Sha256::new(), vec![0; 1 << 16]);
    loop {
        match from.read(&mut bytes).with_context(reading)? {
            0 => return Ok(format!("sha256-{}", STANDARD.encode(hash.finalize()))),
            n => hash.update(&bytes[..n]),
        }
    }
}

/// `name`, `version-rel` of `name-version-rel-arch`. A name may hold dashes itself.
pub fn name_version(stem: &str) -> Option<(&str, String)> {
    let mut parts = stem.rsplitn(4, '-');
    let (_arch, rel, ver) = (parts.next()?, parts.next()?, parts.next()?);
    Some((parts.next()?, format!("{ver}-{rel}")))
}
