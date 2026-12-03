//! What a `cachyos()` host needs from pacman beyond installs: fspec's `/etc/pacman.conf` with
//! CachyOS's repos, and CachyOS's key trusted before the first package from them.

use std::fs;

use anyhow::{Context, Result, bail};
use fspec_core::apply::Cx;
use fspec_core::cachyos::{KEY, KEYSERVER, PACMAN_CONF, pacman_conf, repos};
use fspec_core::journal::{Journal, Undo};
use fspec_core::runner::Cmd;

use crate::family::Family;
use crate::pkgs::install;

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

/// Which of `names` are installed under that name. `pacman -Q` answers a name with the package
/// that provides it (`tuned-ppd` for `power-profiles-daemon`), so only a line naming the package
/// itself counts.
fn installed(cx: &Cx, names: &[String]) -> Result<Vec<String>> {
    if names.is_empty() {
        return Ok(vec![]);
    }
    let out = cx.runner.run(&Cmd::new("pacman").arg("-Q").args(names))?;
    let live: Vec<&str> = out.stdout.lines().filter_map(|l| l.split_whitespace().next()).collect();
    Ok(names.iter().filter(|n| live.contains(&n.as_str())).cloned().collect())
}

/// Remove the installed `gone` packages ahead of `adds`, the install that replaces them, as
/// zypper does in one transaction. A failed install puts them back before the error goes up; once
/// it succeeds they stay removed even when a later part of the apply fails, since a failed apply
/// keeps the distro packages it installed and the removed ones would conflict with them. A plain
/// removal keeps pacman's dependency check and is undone with the rest of the apply.
pub(crate) fn remove_negated(cx: &Cx, journal: &mut Journal, gone: &[String], adds: &[String]) -> Result<()> {
    let installed = installed(cx, gone)?;
    if adds.is_empty() {
        if installed.is_empty() {
            return Ok(());
        }
        for cmd in Family::Pacman.install_names(&installed) {
            journal.record(Undo::Run { cmd })?;
        }
        cx.runner.check(&Cmd::new("pacman").args(["-R", "--noconfirm"]).args(&installed))?;
        return Ok(());
    }
    if !installed.is_empty() {
        cx.runner.check(&Cmd::new("pacman").args(["-Rdd", "--noconfirm"]).args(&installed))?;
    }
    if let Err(e) = install(cx, Family::Pacman, adds, None) {
        if !installed.is_empty() {
            for cmd in Family::Pacman.install_names(&installed) {
                cx.runner.check(&cmd)?;
            }
        }
        return Err(e);
    }
    Ok(())
}
