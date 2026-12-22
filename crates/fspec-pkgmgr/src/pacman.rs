//! What a `cachyos()` host needs from pacman beyond installs: fspec's `/etc/pacman.conf` with
//! CachyOS's repos, and CachyOS's key trusted before the first package from them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use anyhow::{Context, Result, bail};
use fspec_core::apply::Cx;
use fspec_core::cachyos::{KEY, KEYSERVER, PACMAN_CONF, pacman_conf, repos};
use fspec_core::journal::{Journal, Undo};
use fspec_core::runner::Cmd;

use crate::aurora;
use crate::family::Family;
use crate::pkgs::{install, live_versions, reinstall_cmds};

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

/// Remove the installed `gone` packages ahead of `adds`, as zypper does in one transaction. pacman
/// checks what depends on each, except on one that a package about to be installed stands in for.
/// The undo is journaled first, and holds only until the install is in: from then on they stay
/// removed even when a later part of the apply fails, since a failed apply keeps the distro packages
/// it installed and the removed ones would conflict with them.
pub(crate) fn remove_negated(cx: &Cx, journal: &mut Journal, gone: &[String], adds: &[String]) -> Result<()> {
    let live = live_versions(cx, Family::Pacman, gone)?;
    let installed = aurora::removable(cx, gone.iter().filter(|n| live.contains_key(*n)).cloned().collect())?;
    if !installed.is_empty() {
        let new = arriving(cx, adds)?;
        let provided: BTreeSet<&String> = new.values().flatten().collect();
        let had = described(cx, "-Qi", &installed)?;
        let replaced =
            |n: &String| provided.contains(n) || had.get(n).is_some_and(|p| p.iter().any(|p| provided.contains(p)));
        let (replaced, plain): (Vec<String>, Vec<String>) = installed.into_iter().partition(replaced);
        for (names, op) in [(plain, "-R"), (replaced, "-Rdd")] {
            if names.is_empty() {
                continue;
            }
            for cmd in reinstall_cmds(cx, Family::Pacman, &names) {
                journal.record(match new.is_empty() {
                    true => Undo::Run { cmd },
                    false => Undo::RunUnless { cmd, unless: Cmd::new("pacman").arg("-Q").args(new.keys().cloned()) },
                })?;
            }
            cx.runner.check(&Cmd::new("pacman").args([op, "--noconfirm"]).args(names))?;
        }
    }
    if adds.is_empty() { Ok(()) } else { install(cx, Family::Pacman, adds, None) }
}

/// The packages installing `adds` puts in that are not there yet, each with the names it provides.
fn arriving(cx: &Cx, adds: &[String]) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let targets = if aurora::here(cx) { aurora::targets(cx, adds)? } else { adds.to_vec() };
    let mut found = described(cx, "-Si", &targets)?;
    let live = live_versions(cx, Family::Pacman, &found.keys().cloned().collect::<Vec<_>>())?;
    found.retain(|n, _| !live.contains_key(n));
    Ok(found)
}

/// What pacman's `op` (`-Si`, `-Qi`) says of `names`: each package with the names it provides, its own
/// among them. One it does not know, such as a group, is left out.
fn described(cx: &Cx, op: &str, names: &[String]) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if names.is_empty() {
        return Ok(found);
    }
    let out = cx.runner.run(&Cmd::new("pacman").arg(op).args(names).env("LC_ALL", "C"))?.stdout;
    let (mut name, mut field) = (String::new(), "");
    for line in out.lines() {
        // A long list goes on in the next line, indented.
        let value = match line.split_once(" : ").filter(|_| !line.starts_with(' ')) {
            Some((key, value)) => {
                field = key.trim();
                value
            }
            None => line,
        };
        match field {
            "Name" if !value.trim().is_empty() => {
                name = value.trim().to_string();
                found.entry(name.clone()).or_default().insert(name.clone());
            }
            "Provides" if value.trim() != "None" => {
                let bare = |w: &str| w.split(['=', '<', '>']).next().unwrap_or(w).to_string();
                found.entry(name.clone()).or_default().extend(value.split_whitespace().map(bare));
            }
            _ => {}
        }
    }
    Ok(found)
}
