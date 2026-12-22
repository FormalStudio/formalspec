//! What a `cachyos()` host needs from pacman beyond installs: fspec's `/etc/pacman.conf` with
//! CachyOS's repos, and CachyOS's key trusted before the first package from them.

use std::collections::BTreeSet;
use std::fs;

use anyhow::{Context, Result, bail};
use fspec_core::apply::Cx;
use fspec_core::cachyos::{KEY, KEYSERVER, PACMAN_CONF, pacman_conf, repos};
use fspec_core::journal::{Journal, Undo};
use fspec_core::runner::Cmd;

use crate::aurora;
use crate::family::Family;
use crate::pkgs::{install, live_versions, reinstall_cmds, syncs};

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

/// Remove the installed packages of `dropped` and `negated` ahead of `adds`, as zypper does in one
/// transaction. pacman checks what depends on them, and counts what the packages about to be
/// installed provide as there. The undo is journaled first. For a negated package, and for one whose
/// replacement is in `adds`, it holds only until the install is in: a failed apply keeps the distro
/// packages it installed, and the removed ones would conflict with them.
pub(crate) fn replace(
    cx: &Cx,
    journal: &mut Journal,
    dropped: &[String],
    negated: &[String],
    adds: &[String],
) -> Result<()> {
    let gone: Vec<String> = dropped.iter().chain(negated).cloned().collect();
    let live = live_versions(cx, Family::Pacman, &gone)?;
    let installed = aurora::removable(cx, gone.into_iter().filter(|n| live.contains_key(n)).collect())?;
    if !installed.is_empty() {
        let mut incoming = incoming(cx, adds)?;
        // An upgrade of one that goes is in the preview too.
        incoming.retain(|p| !installed.contains(&p.name));
        let going = if incoming.is_empty() { vec![] } else { transaction(cx, &["-Rp", "-dd"], &installed)? };
        let had: BTreeSet<&str> = going.iter().flat_map(Listed::names).collect();
        let supplied: BTreeSet<&str> = incoming.iter().flat_map(Listed::names).collect();
        let replaced = |n: &String| going.iter().any(|p| p.name == *n && p.names().any(|c| supplied.contains(c)));

        // By their own names: `pacman -Q rust` also succeeds for an installed rustup.
        let query = Cmd::new("pacman").arg("-Qq");
        let present = cx.runner.check(&query)?.stdout;
        let new = incoming.iter().map(|p| p.name.clone()).filter(|n| !present.lines().any(|l| l == n)).collect();
        let (alone, replaced): (Vec<String>, Vec<String>) =
            installed.iter().cloned().partition(|n| dropped.contains(n) && !replaced(n));
        for (names, unless) in [(alone, vec![]), (replaced, new)] {
            if names.is_empty() {
                continue;
            }
            for cmd in reinstall_cmds(cx, Family::Pacman, &[]) {
                let (names, unless) = (names.clone(), unless.clone());
                journal.record(Undo::RunMissing { cmd, names, present: query.clone(), unless })?;
            }
        }
        let mut remove = Cmd::new("pacman").args(["-R", "--noconfirm"]);
        for capability in incoming.iter().flat_map(|p| &p.capabilities).filter(|c| had.contains(bare(c))) {
            remove = remove.args(["--assume-installed", capability]);
        }
        cx.runner.check(&remove.args(installed))?;
    }
    if adds.is_empty() { Ok(()) } else { install(cx, Family::Pacman, adds, None) }
}

/// The packages installing `adds` would put in, dependencies and upgrades included, from the
/// databases the install then uses.
fn incoming(cx: &Cx, adds: &[String]) -> Result<Vec<Listed>> {
    let targets = if aurora::here(cx) { aurora::targets(cx, adds)? } else { adds.to_vec() };
    if targets.is_empty() {
        return Ok(vec![]);
    }
    if !syncs(cx, Family::Pacman) {
        return transaction(cx, &["-Sp", "--noconfirm", "--needed"], &targets);
    }
    cx.runner.check(&Cmd::new("pacman").arg("-Sy"))?;
    // `-d` leaves versions out of the check: a package that is about to go is still there, and may
    // hold the upgrade back with the version it needs.
    transaction(cx, &["-Sp", "-u", "-d", "--noconfirm", "--needed"], &targets)
}

struct Listed {
    name: String,
    /// `name=version` of its own and what it provides.
    capabilities: Vec<String>,
}

impl Listed {
    fn names(&self) -> impl Iterator<Item = &str> {
        self.capabilities.iter().map(|c| bare(c))
    }
}

/// A capability without its version.
fn bare(capability: &str) -> &str {
    capability.split(['=', '<', '>']).next().unwrap_or(capability)
}

/// The packages in the transaction `op` on `names`, which pacman only prints.
fn transaction(cx: &Cx, op: &[&str], names: &[String]) -> Result<Vec<Listed>> {
    let print = Cmd::new("pacman").args(op.iter().copied()).args(["--print-format", "%n|%v|%P"]).args(names);
    let listed = |line: &str| {
        let mut fields = line.splitn(3, '|');
        let (name, version, provides) = (fields.next()?, fields.next()?, fields.next()?);
        let own = format!("{name}={version}");
        let capabilities = std::iter::once(own).chain(provides.split_whitespace().map(str::to_string)).collect();
        Some(Listed { name: name.to_string(), capabilities })
    };
    Ok(cx.runner.check(&print)?.stdout.lines().filter_map(listed).collect())
}
