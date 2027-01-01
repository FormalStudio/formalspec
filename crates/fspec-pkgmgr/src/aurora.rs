//! pacman on Aurora Silicon. Aurora replaces stock packages under another name (`mesa-aurora`
//! provides and conflicts with `mesa`), and `pacman -S mesa` still picks the stock one, which then
//! conflicts with what the Mac runs on. A declared stock name is Aurora's package here.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fmt, fs};

use anyhow::{Context, Result, anyhow, bail};
use fspec_core::apply::Cx;
use fspec_core::aurora::{self, REPO, SUFFIX, WATCHED};
use fspec_core::flock::write_synced;
use fspec_core::journal::Journal;
use fspec_core::resource::{Distro, Scope};
use fspec_core::runner::{Cmd, Output};

use crate::family::Family;
use crate::pkgs::live_versions;
use crate::previous::{self, Boot};
use crate::publication::{Publication, at_pin, conf, pin};

pub(crate) fn here(cx: &Cx) -> bool {
    cx.facts.is_aurora()
}

/// Present from the first thing that can change what the Mac boots until it passed its check, so that
/// an apply after one that failed or was cut off does not call it done.
const UNCONFIRMED: &str = "boot-unconfirmed";

/// Whether `cmd` can change packages: everything pacman does but a query and a dry run.
pub(crate) fn mutates(cmd: &Cmd) -> bool {
    let query = |op: &str| op.starts_with("-Q") || op.starts_with("-T") || ["-Sp", "-Sup", "-Rp", "-Up"].contains(&op);
    cmd.program.rsplit('/').next() == Some("pacman") && !cmd.args.first().is_some_and(|op| query(op))
}

/// The one way pacman changes packages on an Aurora host: installs, removals, and the undo of
/// either, in a rollback or after a crash. The runner of an apply comes here with each command, so
/// no caller gets around it.
pub(crate) fn run(cx: &Cx, cmd: &Cmd, undoing: bool) -> Option<Result<Output>> {
    if !mutates(cmd) {
        return None;
    }
    let watch = !undoing && cx.undo_installs;
    let run = || if watch { crate::progress::pacman(cx, cmd) } else { cx.runner.run(cmd) };
    if here(cx) {
        return Some(mutate(cx, cmd, undoing, run));
    }
    if let Some(undeclared) = aurora::probe(&cx.paths.root) {
        return Some(Err(anyhow!("`{cmd}` did not run: declare arch(hardware = \"{undeclared}\") for this Mac")));
    }
    watch.then(run)
}

fn mutate(cx: &Cx, cmd: &Cmd, undoing: bool, run: impl FnOnce() -> Result<Output>) -> Result<Output> {
    ready(cx, undoing).with_context(|| format!("`{cmd}` did not run"))?;
    touch(cx)?;
    let ran = run();
    let Err(boot) = check_boot(cx) else { return ran };
    Err(match ran {
        Ok(out) if out.status == 0 => boot,
        Ok(out) => boot.context(format!("`{cmd}` exited {}: {}", out.status, out.stderr.trim())),
        Err(e) => boot.context(format!("{e:#}")),
    })
}

/// What has to hold before a package changes: pacman runs on the pinned publication, whose
/// signature this process has checked, and there is a system to go back to. An undo first puts back
/// what a crash or the failed apply took of that.
fn ready(cx: &Cx, undoing: bool) -> Result<()> {
    aurora::refuse_previous(&cx.paths.root)?;
    aurora::check_conf(&conf(cx)?)?;
    check_database_dir(cx)?;
    let publication = Publication::load(cx)?;
    if undoing {
        previous::ensure(cx, false)?;
        if !publication.in_place(cx)? {
            publication.place(cx, None)?;
        }
    }
    if !publication.in_place(cx)? {
        bail!("pacman is not on {}, which fspec.lock pins", publication.tag);
    }
    previous::verify(cx)
}

/// Refuses a pacman that reads its databases from somewhere else than fspec puts the pinned one.
/// `pacman-conf` answers with `DBPath`, `RootDir` and every `Include` worked in.
fn check_database_dir(cx: &Cx) -> Result<()> {
    let out = cx.runner.check(&Cmd::new("pacman-conf").arg("DBPath"))?.stdout;
    let dir = out.trim();
    if !dir.is_empty() && dir.trim_end_matches('/') != "/var/lib/pacman" {
        bail!(
            "pacman reads its databases from {dir}, and fspec.lock pins the one in /var/lib/pacman; remove DBPath and \
             RootDir from {}",
            aurora::PACMAN_CONF
        );
    }
    Ok(())
}

fn touch(cx: &Cx) -> Result<()> {
    write_synced(&cx.state_dir().join(UNCONFIRMED), b"")
}

/// The last word on an apply. What it wrote may have been `pacman.conf`, under any name, so the pin is
/// read back whatever changed. When it, or one before it that did not finish, moved the pin or ran
/// pacman, the Mac has to start what is installed now.
pub(crate) fn confirm(cx: &Cx, committing: bool) -> Result<()> {
    let unconfirmed = cx.state_dir().join(UNCONFIRMED);
    if !here(cx) || cx.scope != Scope::System {
        return Ok(());
    }
    if committing && !Publication::load(cx)?.in_place(cx)? {
        bail!("something in this apply took pacman off {}, which fspec.lock pins", pin(cx)?);
    }
    if !unconfirmed.exists() {
        return Ok(());
    }
    if !committing {
        // A stop between Aurora's menu and fspec's hook leaves the previous entry out of it.
        previous::ensure(cx, false)?;
    }
    check_boot(cx)?;
    fs::remove_file(&unconfirmed).with_context(|| format!("removing {}", unconfirmed.display()))
}

/// The files pacman takes Aurora's repo from, which `fspec.lock` pins.
pub(crate) fn guards(cx: &Cx) -> Vec<PathBuf> {
    if !here(cx) {
        return vec![];
    }
    let included = aurora::includes(&conf(cx).unwrap_or_default());
    std::iter::once(aurora::PACMAN_CONF.to_string()).chain(included).map(|p| cx.paths.system(p)).collect()
}

/// Puts the pinned publication in place, before any package changes, and tries `adds` and the
/// package `files` on it. The previous entry has to be there first: from here on a hand-run pacman
/// takes the new kernel too.
pub(crate) fn open(cx: &Cx, journal: &mut Journal, adds: &[String], files: &[PathBuf]) -> Result<()> {
    previous::verify(cx)?;
    let publication = Publication::load(cx)?;
    if !publication.in_place(cx)? {
        touch(cx)?;
        publication.place(cx, Some(journal))?;
    }
    check_adds(cx, &["-Sp", "--needed"], &targets(cx, adds)?)?;
    check_files(cx, files)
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

fn moves(cx: &Cx, publication: &Publication) -> Result<Moves> {
    let installed = cx.runner.check(&Cmd::new("pacman").args(["-Q", "--color", "never"]))?.stdout;
    let mut moves = Moves { up: vec![], newer: vec![] };
    for (name, live) in installed.lines().filter_map(|l| l.split_once(' ')) {
        let Some(want) = publication.version(name).filter(|v| *v != live) else { continue };
        let m = Move { name: name.into(), live: live.into(), pinned: want.into() };
        match cx.runner.check(&Cmd::new("vercmp").args([want, live]))?.stdout.trim() {
            "1" => moves.up.push(m),
            "-1" => moves.newer.push(m),
            other => bail!("vercmp {want} {live} answered `{other}`"),
        }
    }
    Ok(moves)
}

/// Whether an upgrade has something to do that no declared package shows.
pub(crate) fn behind(cx: &Cx) -> Result<bool> {
    Ok(!moves(cx, &*Publication::load(cx)?)?.up.is_empty())
}

pub(crate) fn drift(cx: &Cx) -> Result<Vec<String>> {
    let mut notes = previous::drift(cx).unwrap_or_else(|e| vec![format!("the previous boot entry: {e:#}")]);
    if !at_pin(cx)? {
        notes.push(format!("[{REPO}] is not at {}, which the lock pins", pin(cx)?));
        return Ok(notes);
    }
    let publication = Publication::load(cx)?;
    if !publication.in_place(cx)? {
        notes.push(format!("pacman's list of Aurora's packages is not the one of {}", publication.tag));
    }
    match moves(cx, &publication)?.up.len() {
        0 => {}
        n => notes.push(format!("{n} package(s) of Aurora's repo are older than in {}", publication.tag)),
    }
    Ok(notes)
}

/// Keeps the running system bootable, ahead of everything that lets the kernel move. Once per
/// apply: a second time would replace the entry the first one made.
pub(crate) fn prepare(cx: &Cx, staging: &Path) -> Result<()> {
    let done = staging.join("aurora-previous");
    if done.exists() {
        return Ok(());
    }
    let kernel = moves(cx, &*Publication::load(cx)?)?.up.iter().any(|m| m.name == KERNEL);
    previous::ensure(cx, kernel)?;
    fs::write(&done, "").with_context(|| format!("writing {}", done.display()))
}

/// What the pin changes about the kernel, the boot chain and Mesa, for the plan. Never an error: a
/// plan without network is still a plan.
pub fn lines(cx: &Cx) -> Vec<String> {
    let (true, Ok(pin)) = (here(cx), pin(cx)) else { return vec![] };
    if aurora::on_previous(&cx.paths.root) {
        return vec!["this is the previous system; apply is refused here".into()];
    }
    let moves = match Publication::load(cx).and_then(|p| moves(cx, &p)) {
        Ok(m) => m,
        Err(e) => return vec![format!("cannot compare the installed packages with {pin}: {e:#}")],
    };
    let watched = |m: &&Move| WATCHED.contains(&m.name.as_str());
    let mut out: Vec<String> =
        moves.up.iter().filter(watched).map(|m| format!("{} {} -> {}", m.name, m.live, m.pinned)).collect();
    if moves.up.iter().any(|m| m.name == KERNEL)
        && let Ok(Boot::Limine(why) | Boot::Other(why)) = previous::boot(cx)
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

const KERNEL: &str = "linux-aurora";
const LIMINE_CHECK: &str = "/usr/bin/aurora-limine-check";

/// This Mac may not start. No retry of the packages makes that go away, so it is its own type.
#[derive(Debug)]
pub(crate) struct BootFailure(String);

impl fmt::Display for BootFailure {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "do not reboot: the packages changed, and {}", self.0)
    }
}

impl std::error::Error for BootFailure {}

/// Checks what the Mac boots next, and that the previous entry still starts, after every
/// transaction: Aurora's hooks write both and can fail without failing pacman.
fn check_boot(cx: &Cx) -> Result<()> {
    let checked = previous::boot(cx).and_then(|boot| match boot {
        Boot::Other(_) => Ok(()),
        Boot::Kept | Boot::Limine(_) => limine_check(cx).and_then(|()| previous::verify(cx)),
    });
    checked.map_err(|e| BootFailure(format!("{e:#}")).into())
}

/// Aurora's own check. `--require` fails an install it would otherwise skip as not Limine's.
pub(crate) fn limine_check(cx: &Cx) -> Result<()> {
    let out = cx.runner.run(&Cmd::new(LIMINE_CHECK).arg("--require"))?;
    if out.status == 0 {
        return Ok(());
    }
    let mut failed: Vec<&str> = out.stdout.lines().filter(|l| l.starts_with("FAIL")).collect();
    if failed.is_empty() {
        failed = out.stderr.lines().collect();
    }
    bail!("{LIMINE_CHECK} says this Mac would not boot what is installed:\n  {}", failed.join("\n  "))
}

pub(crate) fn check(cx: &Cx, d: &Distro) -> Result<()> {
    aurora::pinned_conf(&conf(cx)?, pin(cx)?)?;
    check_database_dir(cx)?;
    if !aurora::on_previous(&cx.paths.root) {
        previous::boot(cx)?;
    }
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
    let ours = Publication::load(cx)?;
    match installed.keys().find(|n| ours.has(n)) {
        Some(name) => bail!("`!{name}` would remove a package of Aurora's repo, which fspec never does; leave it out"),
        None => Ok(()),
    }
}

/// `installed` as what fspec can remove and what it never does here: a name that left the spec is only no
/// longer declared when Aurora ships it, since the desktop and the drivers this Mac runs on come from there.
pub(crate) fn sorted_out(cx: &Cx, installed: Vec<String>) -> Result<(Vec<String>, Vec<String>)> {
    if !here(cx) || installed.is_empty() {
        return Ok((installed, vec![]));
    }
    let ours = Publication::load(cx)?;
    Ok(installed.into_iter().partition(|n| !aurora::protected(n) && !ours.has(n)))
}

/// What of `installed` fspec can remove, by [`sorted_out`], which it says of the rest.
pub(crate) fn removable(cx: &Cx, installed: Vec<String>) -> Result<Vec<String>> {
    let (gone, kept) = sorted_out(cx, installed)?;
    for name in kept {
        match aurora::protected(&name) {
            true => eprintln!("fspec: keeping {name}: this Mac boots, updates or protects its speakers with it"),
            false => eprintln!("fspec: keeping {name}: it is from Aurora's repo; `pacman -Rs {name}` removes it"),
        }
    }
    Ok(gone)
}

/// The names of `missing` that one of Aurora's installed packages provides, each with that
/// package's version. Another package providing a name (`tuned-ppd`) does not count.
pub(crate) fn stand_ins(cx: &Cx, missing: &[String]) -> Result<BTreeMap<String, String>> {
    let mut found = BTreeMap::new();
    let mut ours: Option<Arc<Publication>> = None;
    for name in missing {
        let out = cx.runner.run(&Cmd::new("pacman").arg("-Q").arg(name))?;
        let mut words = out.stdout.split_whitespace();
        let (0, Some(by), Some(version)) = (out.status, words.next(), words.next()) else { continue };
        if by == name {
            continue;
        }
        let ours: &Publication = match &ours {
            Some(publication) => publication,
            None => ours.insert(Publication::load(cx)?),
        };
        if ours.has(by) {
            found.insert(name.clone(), version.to_string());
        }
    }
    Ok(found)
}

/// `names` as pacman should install them: Aurora's build of a name that has one, without those
/// Aurora's packages already provide, and without the ones installed newer than the pin. pacman
/// downgrades a package it is told to install, though an upgrade leaves it alone.
pub(crate) fn targets(cx: &Cx, names: &[String]) -> Result<Vec<String>> {
    let provided = stand_ins(cx, names)?;
    let names: Vec<&String> = names.iter().filter(|n| !provided.contains_key(*n)).collect();
    if names.is_empty() {
        return Ok(vec![]);
    }
    let ours = Publication::load(cx)?;
    let newer: Vec<String> = moves(cx, &ours)?.newer.into_iter().map(|m| m.name).collect();
    let newer = |n: &str| newer.iter().any(|m| m == n);
    let mut targets = Vec::new();
    for name in names {
        // pacman also takes `aurora/mesa-aurora` and `mesa-aurora=1:27.0-1`.
        let bare = name.rsplit('/').next().unwrap_or(name).split(['=', '<', '>']).next().unwrap_or(name);
        let build = format!("{bare}{SUFFIX}");
        let group = if ours.has(bare) { vec![] } else { ours.group(bare) };
        if group.iter().any(|n| newer(n)) {
            targets.extend(group.into_iter().filter(|n| !newer(n)).map(str::to_string));
        } else if !ours.has(bare) && ours.has(&build) {
            targets.extend((!newer(&build)).then_some(build));
        } else if !newer(bare) {
            targets.push(name.clone());
        }
    }
    Ok(targets)
}

/// [`open`]'s check for package files that were built after it ran.
pub(crate) fn check_files(cx: &Cx, files: &[PathBuf]) -> Result<()> {
    let files: Vec<String> = files.iter().map(|f| f.display().to_string()).collect();
    check_adds(cx, &["-Up"], &files)
}

/// Fails before any package changes when installing `what`, names or files, would pull in another platform's kernel
/// or boot chain as a dependency. A dry run pacman itself cannot finish says nothing here: the
/// install reports that.
fn check_adds(cx: &Cx, op: &[&str], what: &[String]) -> Result<()> {
    if what.is_empty() {
        return Ok(());
    }
    let out = cx.runner.run(&Cmd::new("pacman").args(op.iter().copied()).args(["--print-format", "%n"]).args(what))?;
    if out.status != 0 {
        return Ok(());
    }
    if let Some(name) = out.stdout.split_whitespace().find(|n| aurora::foreign(n)) {
        bail!("installing {} would pull in {name}, another platform's kernel or boot chain", what.join(" "));
    }
    Ok(())
}
