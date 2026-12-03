//! What a `cachyos()` host needs from pacman beyond installs: fspec's `/etc/pacman.conf` with
//! CachyOS's repos, and CachyOS's key trusted before the first package from them.

use std::fs;

use anyhow::{Context, Result, bail};
use fspec_core::apply::Cx;
use fspec_core::cachyos::{KEY, KEYSERVER, PACMAN_CONF, pacman_conf, repos};
use fspec_core::journal::{Journal, Undo};
use fspec_core::runner::Cmd;

use crate::family::Family;
use crate::pkgs::live_versions;

/// Whether `/etc/pacman.conf` is the one `cachyos(march = ...)` writes.
pub(crate) fn conf_current(cx: &Cx, march: Option<&str>) -> bool {
    fs::read_to_string(cx.paths.system(PACMAN_CONF)).ok().as_deref() == Some(pacman_conf(march).as_str())
}

/// A key is trusted once it is locally signed, which gpg shows as full (`f`) or ultimate (`u`)
/// validity. A query that succeeds without printing anything, as a rooted apply's runner does,
/// counts as trusted.
fn trusted(cx: &Cx) -> Result<bool> {
    let home = cx.paths.system("/etc/pacman.d/gnupg").display().to_string();
    let out =
        cx.runner.run(&Cmd::new("gpg").args(["--homedir", &home, "--batch", "--with-colons", "--list-keys", KEY]))?;
    if out.status != 0 {
        return Ok(false);
    }
    Ok(out.stdout.lines().filter(|l| l.starts_with("pub:")).all(|l| matches!(l.split(':').nth(1), Some("f" | "u"))))
}

/// Writes fspec's `/etc/pacman.conf` and trusts CachyOS's key. Returns whether the package
/// databases have to be refreshed before the system matches it.
pub(crate) fn configure(cx: &Cx, journal: &mut Journal, march: Option<&str>) -> Result<bool> {
    let mut changed = false;
    if !conf_current(cx, march) {
        for r in repos(march) {
            if !cx.paths.system(r.mirrorlist).exists() {
                let file = r.mirrorlist.rsplit('/').next().unwrap_or(r.mirrorlist);
                let pkg = if file == "mirrorlist" { "pacman-mirrorlist" } else { file };
                bail!(
                    "[{}] reads its servers from {}, which is missing; `pacman -S {pkg}` installs it",
                    r.name,
                    r.mirrorlist
                );
            }
        }
        let path = cx.paths.system(PACMAN_CONF);
        journal.backup(&path)?;
        fs::write(&path, pacman_conf(march)).with_context(|| format!("writing {}", path.display()))?;
        changed = true;
    }
    if !trusted(cx)? {
        journal.record(Undo::Run { cmd: Cmd::new("pacman-key").args(["--delete", KEY]) })?;
        cx.runner.check(&Cmd::new("pacman-key").args(["--recv-keys", KEY, "--keyserver", KEYSERVER]))?;
        cx.runner.check(&Cmd::new("pacman-key").args(["--lsign-key", KEY]))?;
        changed = true;
    }
    Ok(changed)
}

/// Removes the installed ones of `gone`, a distro's `!name` packages. pacman has no removal
/// inside an install, so while `adds` still go in, the removal skips the dependency check: what
/// replaces the package (rustup for rust, dracut for mkinitcpio) is in the install that follows.
/// The journal puts them back if that install fails.
pub(crate) fn remove_negated(cx: &Cx, journal: &mut Journal, gone: &[String], adds: bool) -> Result<()> {
    let live = live_versions(cx, Family::Pacman, gone)?;
    let installed: Vec<String> = gone.iter().filter(|n| live.contains_key(*n)).cloned().collect();
    if installed.is_empty() {
        return Ok(());
    }
    for cmd in Family::Pacman.install_names(&installed) {
        journal.record(Undo::Run { cmd })?;
    }
    let flags = if adds { ["-Rdd", "--noconfirm"] } else { ["-R", "--noconfirm"] };
    cx.runner.check(&Cmd::new("pacman").args(flags).args(&installed))?;
    Ok(())
}
