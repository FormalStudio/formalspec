//! What a `cachyos()` host needs from pacman beyond installs: fspec's `/etc/pacman.conf` with
//! CachyOS's repos, and CachyOS's key trusted before the first package from them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use anyhow::{Context, Result, bail};
use fspec_core::apply::Cx;
use fspec_core::cachyos::{KEY, KEYSERVER, PACMAN_CONF, pacman_conf, repos};
use fspec_core::journal::{Journal, Moves, Undo, remove_any};
use fspec_core::runner::Cmd;

use crate::aurora;
use crate::family::Family;
use crate::pkgs::{install_new, present, reinstall_cmds, run_all, syncs};
use crate::removal::{self, Stays};

/// The package lists an upgrade is checked against, and then made from. pacman downloads as a user of
/// its own, so everyone has to be able to read the path.
const STAGED: &str = "/var/cache/fspec/pacman";

/// Fetches the package lists as they are now, beside the ones pacman works from.
pub(crate) fn stage(cx: &Cx) -> Result<()> {
    let dir = cx.paths.system(STAGED);
    remove_any(&dir)?;
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    cx.runner.check(&staged(cx).args(["-Sy", "--noconfirm"])).map(drop)
}

fn staged(cx: &Cx) -> Cmd {
    Cmd::new("pacman").arg("--dbpath").arg(cx.paths.system(STAGED).display().to_string())
}

/// Fails unless the staged lists have each of `pins` at the version fspec.lock has. An upgrade to
/// other ones would leave the lock behind, and the next apply would put an old file back.
pub(crate) fn check_pins(cx: &Cx, pins: &BTreeMap<String, String>) -> Result<()> {
    if pins.is_empty() {
        return Ok(());
    }
    let ask = staged(cx).args(["-Sddp", "--print-format", "%n %v"]).args(pins.keys());
    let out = cx.runner.run(&ask)?;
    if out.status != 0 {
        let why = out.stderr.trim();
        bail!("pacman does not find every package that fspec.lock pins ({why}); nothing was upgraded");
    }
    // pacman answers a name no repo has any more with a package that provides it.
    let found: BTreeMap<&str, &str> = out.stdout.lines().filter_map(|l| l.trim().split_once(' ')).collect();
    let moved = |(name, pin): (&String, &String)| match found.get(name.as_str()) {
        Some(version) if version == pin => None,
        Some(version) => Some(format!("{name} is at {version} in the repos, fspec.lock pins {pin}")),
        None => Some(format!("{name} is not in the repos any more, fspec.lock pins {pin}")),
    };
    let moved: Vec<String> = pins.iter().filter_map(moved).collect();
    if !moved.is_empty() {
        bail!("{}; nothing was upgraded", moved.join(", "));
    }
    Ok(())
}

/// Upgrades the whole system from the staged lists, or from new ones when there are none for the
/// repos `pacman.conf` has by now.
pub(crate) fn upgrade(cx: &Cx, journal: &mut Journal, reconfigured: bool) -> Result<()> {
    let from = cx.paths.system(STAGED).join("sync");
    if reconfigured || !from.is_dir() {
        announce(cx, journal)?;
    } else {
        let conf = cx.runner.run(&Cmd::new("pacman-conf").arg("DBPath"))?.stdout;
        let db = Some(conf.trim()).filter(|p| !p.is_empty()).unwrap_or("/var/lib/pacman/");
        let to = cx.paths.system(db).join("sync");
        fs::create_dir_all(&to).with_context(|| format!("creating {}", to.display()))?;
        for entry in fs::read_dir(&from).with_context(|| format!("reading {}", from.display()))? {
            let entry = entry?;
            let dest = to.join(entry.file_name());
            fs::copy(entry.path(), &dest).with_context(|| format!("writing {}", dest.display()))?;
            // pacman asks a mirror for a list newer than this.
            fs::File::options().write(true).open(&dest)?.set_modified(entry.metadata()?.modified()?)?;
        }
        plan(cx, journal)?;
    }
    cx.runner.check(&Family::upgrade())?;
    journal.moved()?;
    remove_any(&cx.paths.system(STAGED))
}

/// Refreshes the package lists and journals what an upgrade from them moves.
pub(crate) fn announce(cx: &Cx, journal: &mut Journal) -> Result<()> {
    cx.runner.check(&Cmd::new("pacman").arg("-Sy"))?;
    plan(cx, journal)
}

fn plan(cx: &Cx, journal: &mut Journal) -> Result<()> {
    let present = Cmd::new("pacman").arg("-Q");
    let lines = |cmd: &Cmd| -> Result<BTreeSet<String>> {
        Ok(cx.runner.check(cmd)?.stdout.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
    };
    let had = lines(&present)?;
    let ask = Cmd::new("pacman").args(["-Sup", "--noconfirm", "--print-format", "%n %v"]);
    let to: Vec<String> = lines(&ask)?.into_iter().filter(|l| !had.contains(l)).collect();
    let name = |line: &str| line.split(' ').next().unwrap_or_default().to_string();
    let names: BTreeSet<String> = to.iter().map(|l| name(l)).collect();
    let from = had.into_iter().filter(|l| names.contains(&name(l))).collect();
    let finish = Cmd::new("pacman").arg("-Su");
    journal.upgrading(Moves { present, finish, from, to, pending: Some(ask), done: false })
}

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

/// Whether [`configure`] has nothing to do.
pub(crate) fn configured(cx: &Cx, march: Option<&str>) -> Result<bool> {
    Ok(conf_current(cx, march) && trusted(cx)?)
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
    stays: &Stays,
) -> Result<()> {
    let gone: Vec<String> = dropped.iter().chain(negated).cloned().collect();
    let installed = aurora::removable(cx, present(cx, Family::Pacman, &gone)?)?;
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
        let remove = remove.args(installed.iter().cloned());
        let remove = removal::confirmed(cx, Family::Pacman, &installed, remove, stays)?.0;
        run_all(cx, &[remove])?;
    }
    if adds.is_empty() { Ok(()) } else { install_new(cx, journal, Family::Pacman, adds) }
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
