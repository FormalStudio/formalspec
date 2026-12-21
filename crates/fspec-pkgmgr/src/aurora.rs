//! pacman on Aurora Silicon. Aurora replaces stock packages under another name (`mesa-aurora`
//! provides and conflicts with `mesa`), and `pacman -S mesa` still picks the stock one, which then
//! conflicts with what the Mac runs on. A declared stock name is Aurora's package here.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use anyhow::{Context, Result, bail};
use fspec_core::apply::Cx;
use fspec_core::aurora::{self, PACMAN_CONF, REPO, SUFFIX, WATCHED};
use fspec_core::journal::Journal;
use fspec_core::resource::Distro;
use fspec_core::runner::Cmd;
use fspec_store::aurora::versions;

use crate::family::Family;
use crate::pkgs::live_versions;
use crate::previous;

pub(crate) fn here(cx: &Cx) -> bool {
    cx.facts.is_aurora()
}

fn conf(cx: &Cx) -> Result<String> {
    let path = cx.paths.system(PACMAN_CONF);
    fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
}

/// The publication `fspec.lock` pins this host to. pacman upgrades the whole system with every
/// install, so without a pin any apply could change the kernel.
fn pin<'a>(cx: &'a Cx) -> Result<&'a str> {
    match cx.lock.aurora.get(&cx.facts.name) {
        Some(p) => Ok(&p.snapshot),
        None => bail!("fspec.lock pins no Aurora publication for host {}; run `fspec update`", cx.facts.name),
    }
}

/// Whether pacman reads Aurora's packages from the pin.
fn at_pin(cx: &Cx) -> Result<bool> {
    Ok(aurora::server(&conf(cx)?) == Some(aurora::snapshot_url(pin(cx)?)))
}

/// Refuses a `pacman.conf` an upgrade could swap Aurora's packages under. Read again right before
/// an install, since the files phase runs first and a `file` can have written it.
pub(crate) fn check_conf(cx: &Cx) -> Result<()> {
    aurora::check_conf(&conf(cx)?)?;
    if !at_pin(cx)? {
        bail!("[{REPO}] in {PACMAN_CONF} is not at {}, which fspec.lock pins; apply the system scope", pin(cx)?);
    }
    Ok(())
}

/// Points `[aurora]` at the pin, for a hand-run pacman too. Returns whether it moved.
pub(crate) fn point(cx: &Cx, journal: &mut Journal) -> Result<bool> {
    if at_pin(cx)? {
        return Ok(false);
    }
    let path = cx.paths.system(PACMAN_CONF);
    let text = aurora::pinned_conf(&conf(cx)?, pin(cx)?)?;
    journal.backup(&path)?;
    fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    // `pacman -Sy` skips a database that is not newer than its own copy, so the copy of a newer
    // publication would stay. Journaled with pacman.conf, so the two always match.
    for file in [format!("{REPO}.db"), format!("{REPO}.db.sig")] {
        let path = cx.paths.system("/var/lib/pacman/sync").join(file);
        if path.exists() {
            journal.backup(&path)?;
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        }
    }
    Ok(true)
}

/// An installed package the pinned publication has at another version.
struct Move {
    name: String,
    live: String,
    pinned: String,
}

/// The installed packages of Aurora's repo older than the pin, and the newer ones, which stay:
/// `pacman -Syu` never downgrades.
struct Moves {
    up: Vec<Move>,
    newer: Vec<Move>,
}

/// Compares what is installed with the pin. The database pacman last synced answers for a pin it
/// already reads, unless `fresh`: a `pacman.conf` edited by hand has not been synced yet.
fn moves(cx: &Cx, fresh: bool) -> Result<Moves> {
    let pinned = if !fresh && at_pin(cx)? {
        let out = cx.runner.check(&Cmd::new("pacman").args(["-Sl", REPO]))?;
        let row = |l: &str| {
            let mut words = l.split_whitespace().skip(1).map(str::to_string);
            Some((words.next()?, words.next()?))
        };
        out.stdout.lines().filter_map(row).collect()
    } else {
        versions(cx.fetch, pin(cx)?)?
    };
    let installed = cx.runner.check(&Cmd::new("pacman").args(["-Q", "--color", "never"]))?.stdout;
    let mut moves = Moves { up: vec![], newer: vec![] };
    for (name, live) in installed.lines().filter_map(|l| l.split_once(' ')) {
        let Some(want) = pinned.get(name).filter(|v| *v != live) else { continue };
        let m = Move { name: name.into(), live: live.into(), pinned: want.clone() };
        match cx.runner.check(&Cmd::new("vercmp").args([want.as_str(), live]))?.stdout.trim() {
            "1" => moves.up.push(m),
            "-1" => moves.newer.push(m),
            other => bail!("vercmp {want} {live} answered `{other}`"),
        }
    }
    Ok(moves)
}

/// Whether an upgrade has something to do that no declared package shows.
pub(crate) fn behind(cx: &Cx) -> Result<bool> {
    Ok(!moves(cx, false)?.up.is_empty())
}

pub(crate) fn drift(cx: &Cx) -> Result<Vec<String>> {
    let mut notes = previous::drift(cx)?;
    if !at_pin(cx)? {
        notes.push(format!("[{REPO}] is not at {}, which the lock pins", pin(cx)?));
        return Ok(notes);
    }
    match moves(cx, false)?.up.len() {
        0 => {}
        n => notes.push(format!("{n} package(s) of Aurora's repo are older than in {}", pin(cx)?)),
    }
    Ok(notes)
}

/// Keeps the running system bootable, ahead of everything that lets the kernel move.
pub(crate) fn keep_previous(cx: &Cx) -> Result<()> {
    let kernel = moves(cx, true)?.up.iter().any(|m| m.name == KERNEL);
    previous::ensure(cx, kernel)
}

/// What the pin changes about the kernel, the boot chain and Mesa, for the plan. Never an error: a
/// plan without network is still a plan.
pub fn lines(cx: &Cx) -> Vec<String> {
    let (true, Ok(pin)) = (here(cx), pin(cx)) else { return vec![] };
    if aurora::on_previous(&cx.paths.root) {
        return vec!["this is the previous system; apply is refused here".into()];
    }
    let moves = match moves(cx, false) {
        Ok(m) => m,
        Err(e) => return vec![format!("cannot compare the installed packages with {pin}: {e:#}")],
    };
    let watched = |m: &&Move| WATCHED.contains(&m.name.as_str());
    let mut out: Vec<String> =
        moves.up.iter().filter(watched).map(|m| format!("{} {} -> {}", m.name, m.live, m.pinned)).collect();
    if moves.up.iter().any(|m| m.name == KERNEL)
        && let Ok(Some(why)) = previous::unsupported(cx)
    {
        out.push(format!("this kernel is not kept as a previous boot entry: {why}"));
    }
    match moves.up.iter().filter(|m| !watched(m)).count() {
        0 => {}
        n => out.push(format!("{n} other package(s) move to {pin}")),
    }
    let newer =
        moves.newer.iter().map(|m| format!("{} {} is newer than {} in {pin} and stays", m.name, m.live, m.pinned));
    out.extend(newer);
    out
}

/// Fails when the kernel would move with a package install that no drift announced, which is so
/// after a `pacman.conf` edited by hand: pacman's database is then another publication's, and no
/// previous entry was made.
pub(crate) fn check_synced(cx: &Cx) -> Result<()> {
    let moved = |fresh| -> Result<bool> { Ok(moves(cx, fresh)?.up.iter().any(|m| m.name == KERNEL)) };
    if at_pin(cx)? && moved(true)? && !moved(false)? {
        bail!("pacman's database is not the one of {}; run `sudo pacman -Syy` and apply again", pin(cx)?);
    }
    Ok(())
}

/// Upgrades to the pin without installing anything new.
pub(crate) fn upgrade(cx: &Cx) -> Result<()> {
    check_conf(cx)?;
    cx.runner.check(&Family::sync_install(&[]))?;
    check_boot(cx)
}

const KERNEL: &str = "linux-aurora";
const LIMINE_CHECK: &str = "/usr/bin/aurora-limine-check";

/// Runs Aurora's own check of what the Mac boots next, after a transaction. Its hooks can fail
/// without failing pacman.
pub(crate) fn check_boot(cx: &Cx) -> Result<()> {
    if !here(cx) || !cx.paths.system(LIMINE_CHECK).exists() {
        return Ok(());
    }
    let out = cx.runner.run(&Cmd::new(LIMINE_CHECK))?;
    if out.status == 0 {
        return Ok(());
    }
    let mut failed: Vec<&str> = out.stdout.lines().filter(|l| l.starts_with("FAIL")).collect();
    if failed.is_empty() {
        failed = out.stderr.lines().collect();
    }
    bail!(
        "do not reboot: the packages changed, and {LIMINE_CHECK} says this Mac would not boot them:\n  {}",
        failed.join("\n  ")
    )
}

pub(crate) fn check(cx: &Cx, d: &Distro) -> Result<()> {
    aurora::pinned_conf(&conf(cx)?, pin(cx)?)?;
    if !d.kernel_args.is_empty() {
        bail!(
            "distro: kernel_args are not for Aurora Silicon, whose kernel command line is built into the image its \
             boot tools write to the ESP. Add the option to GRUB_CMDLINE_LINUX_DEFAULT in a file under \
             /etc/default/grub.d and run `/usr/lib/aurora/aurora-limine-update` (Limine), or `grub-mkconfig -o /boot/grub/grub.cfg` \
             (GRUB)"
        );
    }
    d.packages.iter().try_for_each(|n| aurora::check_name(n))?;
    let negated: Vec<String> = d.packages.iter().filter_map(|n| n.strip_prefix('!')).map(str::to_string).collect();
    let installed = live_versions(cx, Family::Pacman, &negated)?;
    if installed.is_empty() {
        return Ok(());
    }
    let ours = repo_names(cx)?;
    match installed.keys().find(|n| ours.contains(*n)) {
        Some(name) => bail!("`!{name}` would remove a package of Aurora's repo, which fspec never does; leave it out"),
        None => Ok(()),
    }
}

/// `installed` without what fspec never removes here: a name that left the spec is only no longer
/// declared when Aurora ships it, since the desktop and the drivers this Mac runs on come from there.
pub(crate) fn removable(cx: &Cx, installed: Vec<String>) -> Result<Vec<String>> {
    if !here(cx) || installed.is_empty() {
        return Ok(installed);
    }
    let ours = repo_names(cx)?;
    let (kept, gone): (Vec<_>, Vec<_>) = installed.into_iter().partition(|n| aurora::protected(n) || ours.contains(n));
    for name in kept {
        match aurora::protected(&name) {
            true => eprintln!("fspec: keeping {name}: this Mac boots, updates or protects its speakers with it"),
            false => eprintln!("fspec: keeping {name}: it is from Aurora's repo; `pacman -Rs {name}` removes it"),
        }
    }
    Ok(gone)
}

/// Every package name in Aurora's repo. Without that list a stock name would replace Aurora's
/// build, so a query that fails is an error.
fn repo_names(cx: &Cx) -> Result<BTreeSet<String>> {
    let out = cx.runner.check(&Cmd::new("pacman").arg("-Slq").arg(REPO))?;
    Ok(out.stdout.split_whitespace().map(str::to_string).collect())
}

/// The names of `missing` that one of Aurora's installed packages provides, each with that
/// package's version. Another package providing a name (`tuned-ppd`) does not count.
pub(crate) fn stand_ins(cx: &Cx, missing: &[String]) -> Result<BTreeMap<String, String>> {
    let mut found = BTreeMap::new();
    let mut ours = None;
    for name in missing {
        let out = cx.runner.run(&Cmd::new("pacman").arg("-Q").arg(name))?;
        let mut words = out.stdout.split_whitespace();
        let (0, Some(by), Some(version)) = (out.status, words.next(), words.next()) else { continue };
        if by == name {
            continue;
        }
        let ours: &BTreeSet<String> = match &ours {
            Some(names) => names,
            None => ours.insert(repo_names(cx)?),
        };
        if ours.contains(by) {
            found.insert(name.clone(), version.to_string());
        }
    }
    Ok(found)
}

/// `names` as pacman should install them: without those Aurora's packages already provide, and
/// Aurora's build of a name that has one.
pub(crate) fn targets(cx: &Cx, names: &[String]) -> Result<Vec<String>> {
    let provided = stand_ins(cx, names)?;
    let names: Vec<&String> = names.iter().filter(|n| !provided.contains_key(*n)).collect();
    if names.is_empty() {
        return Ok(vec![]);
    }
    let ours = repo_names(cx)?;
    Ok(names
        .into_iter()
        .map(|n| match format!("{n}{SUFFIX}") {
            build if !ours.contains(n) && ours.contains(&build) => build,
            _ => n.clone(),
        })
        .collect())
}

/// Fails before anything changes when installing `names` would pull in another platform's kernel
/// or boot chain as a dependency. A dry run pacman itself cannot finish says nothing here: the
/// install reports that.
pub(crate) fn check_adds(cx: &Cx, names: &[String]) -> Result<()> {
    let names = targets(cx, names)?;
    if names.is_empty() {
        return Ok(());
    }
    let out = cx.runner.run(&Cmd::new("pacman").args(["-Sp", "--needed", "--print-format", "%n"]).args(&names))?;
    if out.status != 0 {
        return Ok(());
    }
    if let Some(name) = out.stdout.split_whitespace().find(|n| aurora::foreign(n)) {
        bail!("installing {} would pull in {name}, another platform's kernel or boot chain", names.join(" "));
    }
    Ok(())
}
