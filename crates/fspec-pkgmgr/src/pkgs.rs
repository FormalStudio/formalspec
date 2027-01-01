//! Install, cache, journal and drift logic shared by the four distro package backends and
//! the base packages of a classic distro.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use fspec_core::apply::{Cx, Op, Records};
use fspec_core::facts::Os;
use fspec_core::journal::{Journal, Undo, remove_any};
use fspec_core::par;
use fspec_core::resource::{DistroPkgs, Pkg, PkgMode, Resource, Source};
use fspec_core::runner::Cmd;
use fspec_core::state::Entry;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::family::{Family, RestorePoint};
use crate::publication::Publication;
use crate::removal::{self, Stays};
use crate::{aurora, locked, pkg, text};

/// A locked package file: where it comes from and the file name it is cached under.
pub(crate) struct Cached {
    pub url: String,
    pub hash: String,
    pub file: String,
    /// It comes from `pacman(file = ...)`, not from a repo of the distro.
    pub published: bool,
}

struct Want {
    names: Vec<String>,
    /// The cached file to install instead of the names. Only for a single-name package, since
    /// the lock holds one artifact per package.
    cached: Option<Cached>,
    /// The `repo(...)` alias the names install from.
    repo: Option<String>,
    /// Those of the names that are to come from [`Want::repo`] whatever build is installed.
    moves: Vec<String>,
}

/// In the record of a package that is installed from a published file.
pub(crate) const PUBLISHED: &str = "published";

/// Whether the package file comes from `pacman(file = ...)`, not from a repo of the distro.
pub(crate) fn is_published(p: &Pkg) -> bool {
    matches!(&p.source, Source::Pacman(DistroPkgs { file: Some(_), .. }))
}

pub(crate) fn names(fam: Family, p: &Pkg) -> Result<Vec<String>> {
    let (Source::Dnf(d) | Source::Pacman(d) | Source::Apt(d) | Source::Xbps(d) | Source::Moss(d) | Source::Zypper(d)) =
        &p.source
    else {
        bail!("pkg:{} is not a {} package", p.name, fam.label())
    };
    Ok(if d.names.is_empty() { vec![p.name.clone()] } else { d.names.clone() })
}

fn want(fam: Family, cx: &Cx, p: &Pkg) -> Result<Want> {
    let names = names(fam, p)?;
    let artifact = locked(cx, p)?.and_then(|l| {
        l.artifacts.get(&cx.facts.platform()).or_else(|| l.artifacts.get("any").filter(|_| is_published(p)))
    });
    if is_published(p) && p.mode != PkgMode::Pinned {
        bail!("pkg:{}: pacman(file = ...) is always pinned; leave out mode", p.name);
    }
    let cached = match (p.mode, artifact, names.len()) {
        // One file at its locked version beside a newer system is a partial upgrade.
        _ if aurora::here(cx) && !is_published(p) => None,
        (PkgMode::Pinned, Some(a), 1) => match (&a.url, &a.hash) {
            (Some(url), Some(hash)) => {
                let file = url.split(['?', '#']).next().and_then(|u| u.rsplit('/').next()).unwrap_or_default();
                if file.is_empty() || file.starts_with('.') {
                    bail!("pkg:{}: cannot derive a package file name from {url}", p.name);
                }
                let published = is_published(p);
                let file = match published {
                    // A project can publish every version under one name.
                    true => format!("{}-{file}", hash_id(hash)),
                    false => file.to_string(),
                };
                Some(Cached { url: url.clone(), hash: hash.clone(), file, published })
            }
            _ => None,
        },
        _ => None,
    };
    if is_published(p) && cached.is_none() {
        bail!(
            "pkg:{}: fspec.lock has no file of `{}` for {}; run `fspec update`",
            p.name,
            p.source,
            cx.facts.platform()
        );
    }
    let repo = from_repo(p).map(str::to_string);
    Ok(Want { moves: vec![], names, cached, repo })
}

/// The start of a hash, as part of a file name.
pub(crate) fn hash_id(hash: &str) -> String {
    hash.trim_start_matches("sha256-").chars().filter(char::is_ascii_alphanumeric).take(16).collect()
}

pub(crate) fn cache_dir(cx: &Cx) -> PathBuf {
    cx.paths.system("/var/cache/fspec/pkgs")
}

pub(crate) fn sri(bytes: &[u8]) -> String {
    format!("sha256-{}", STANDARD.encode(Sha256::digest(bytes)))
}

/// Names per batched version query, well under the kernel's argument limit.
const QUERY_CHUNK: usize = 1000;

/// The installed version of each of `names` that is installed. Batched queries run first, a few
/// thousand names in a handful of processes, and only the names they miss are queried one by
/// one. Several installed versions of one name (kernels) are joined with a space. A query that
/// succeeds without printing a version, as a rooted apply's runner does, maps the name to "".
pub(crate) fn live_versions(cx: &Cx, fam: Family, names: &[String]) -> Result<BTreeMap<String, String>> {
    let mut names: Vec<String> = names.iter().filter(|n| !n.starts_with('!')).cloned().collect();
    names.sort();
    names.dedup();
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    let chunks: Vec<&[String]> = names.chunks(QUERY_CHUNK).collect();
    let batches = par::try_map(&chunks, |chunk| match fam.versions(chunk) {
        Some(cmd) => cx.runner.run(&cmd).map(|o| fam.parse_versions(&o.stdout)),
        None => Ok(vec![]),
    })?;
    for (n, v) in batches.into_iter().flatten().filter(|(n, _)| names.binary_search(n).is_ok()) {
        // pacman prints a package again for each name it provides, at the same version.
        found
            .entry(n)
            .and_modify(|have| {
                if !have.split(' ').any(|h| h == v) {
                    *have = format!("{have} {v}");
                }
            })
            .or_insert(v);
    }
    let missed: Vec<&String> = names.iter().filter(|n| !found.contains_key(*n)).collect();
    let one_by_one = par::try_map(&missed, |n| -> Result<Option<String>> {
        let out = cx.runner.run(&fam.version(n))?;
        let v = fam.parse_version(n, &out.stdout);
        // `pacman -Q` answers a name with the package that provides it (`tuned-ppd` for
        // `power-profiles-daemon`), which is not that package installed.
        let other = fam == Family::Pacman && out.stdout.split_whitespace().next().is_some_and(|p| p != n.as_str());
        Ok((out.status == 0 && !other).then_some(v))
    })?;
    found.extend(missed.into_iter().zip(one_by_one).filter_map(|(n, v)| Some((n.clone(), v?))));
    Ok(found)
}

/// [`live_versions`] for a declaration's names, `!name` ones included. On Aurora a stock name one
/// of Aurora's packages provides is installed, at that package's version.
pub(crate) fn live_wanted(cx: &Cx, fam: Family, names: &[String]) -> Result<BTreeMap<String, String>> {
    let mut live = live_versions(cx, fam, &queried(names))?;
    if aurora::here(cx) && fam == Family::Pacman {
        let mut missing: Vec<String> =
            names.iter().filter(|n| !n.starts_with('!') && !live.contains_key(*n)).cloned().collect();
        missing.sort();
        missing.dedup();
        live.extend(aurora::stand_ins(cx, &missing)?);
    }
    Ok(live)
}

/// `{"names": [...], "versions": {name: version}}` from the live system.
pub(crate) fn record_names(cx: &Cx, fam: Family, names: &[String]) -> Result<Map<String, Value>> {
    Ok(names_record(names, &live_wanted(cx, fam, names)?))
}

pub(crate) fn names_record(names: &[String], live: &BTreeMap<String, String>) -> Map<String, Value> {
    let versions: Map<String, Value> = names
        .iter()
        .filter_map(|n| live.get(n).filter(|v| !v.is_empty()).map(|v| (n.clone(), v.clone().into())))
        .collect();
    let mut rec = Map::new();
    rec.insert("names".into(), names.to_vec().into());
    if !versions.is_empty() {
        rec.insert("versions".into(), versions.into());
    }
    rec
}

/// Notes for names that are gone or at another version than the record says, and for `!name`
/// packages that are installed.
pub(crate) fn drift_names(cx: &Cx, fam: Family, names: &[String], rec: &Map<String, Value>) -> Result<Vec<String>> {
    Ok(names_drift(names, rec, &live_wanted(cx, fam, names)?))
}

/// What [`drift_names`] asks about: the wanted names and the `!name` ones.
fn queried(names: &[String]) -> Vec<String> {
    names.iter().map(|n| n.strip_prefix('!').unwrap_or(n).to_string()).collect()
}

pub(crate) fn names_drift(names: &[String], rec: &Map<String, Value>, live: &BTreeMap<String, String>) -> Vec<String> {
    let mut notes = Vec::new();
    let versions = rec.get("versions").and_then(Value::as_object);
    for n in names {
        if let Some(gone) = n.strip_prefix('!') {
            if live.get(gone).is_some_and(|v| !v.is_empty()) {
                notes.push(format!("{gone} is installed"));
            }
            continue;
        }
        let Some(live) = live.get(n) else {
            notes.push(format!("{n} is not installed"));
            continue;
        };
        match versions.and_then(|v| v.get(n)).and_then(Value::as_str) {
            Some(r) if !live.is_empty() && live != r => notes.push(format!("{n} is {live}, applied {r}")),
            _ => {}
        }
    }
    notes
}

pub(crate) fn recorded_names(rec: &Map<String, Value>) -> Option<Vec<String>> {
    let list = rec.get("names")?.as_array()?;
    Some(list.iter().filter_map(Value::as_str).map(str::to_string).collect())
}

/// The package file the last apply installed, while it is still in the cache.
fn cached_file(cx: &Cx, rec: &Map<String, Value>) -> Option<PathBuf> {
    text(rec, "file").map(|f| cache_dir(cx).join(f)).filter(|p| p.exists())
}

/// zypper exits 107 when the packages installed but one of their rpm scriptlets failed. The
/// transaction is in, so the packages count as installed. A scriptlet usually fails because it
/// ran before a package from the same transaction it needs but does not require (1password-cli's
/// %post runs `groupadd` from shadow), so each such package is reinstalled once, with the whole
/// transaction in place.
const ZYPPER_SCRIPT_FAILED: i32 = fspec_core::zypp::SCRIPT_FAILED;

pub(crate) fn run_all(cx: &Cx, cmds: &[Cmd]) -> Result<()> {
    for c in cmds {
        let ok: &[i32] = if c.program == "zypper" { &[0, ZYPPER_SCRIPT_FAILED] } else { &[0] };
        let out = cx.runner.check_ok(c, ok)?;
        if out.status != ZYPPER_SCRIPT_FAILED {
            continue;
        }
        let failed = failed_scriptlets(&format!("{}\n{}", out.stdout, out.stderr));
        if failed.is_empty() {
            eprintln!("fspec: `{c}` installed, but an rpm scriptlet failed; see /var/log/zypp/history");
            continue;
        }
        let mut retry = crate::family::zypper(["install", "--force", "--auto-agree-with-licenses"]);
        if let Some(repo) = c.args.iter().skip_while(|a| *a != "--from").nth(1) {
            retry = retry.args(["--from", repo]);
        }
        let retry = retry.args(&failed);
        if cx.runner.check_ok(&retry, ok)?.status == ZYPPER_SCRIPT_FAILED {
            bail!("the scriptlets of {} failed again; see /var/log/zypp/history", failed.join(" "))
        }
    }
    Ok(())
}

/// The packages rpm names in `warning: %post(1password-cli-2.41.1-1.x86_64) scriptlet failed`.
fn failed_scriptlets(output: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in output.lines().filter(|l| l.contains("scriptlet failed")) {
        let Some(nevra) = line.split_once('(').and_then(|(_, rest)| rest.split_once(')')).map(|(n, _)| n) else {
            continue;
        };
        if !nevra.is_empty() && !out.iter().any(|n| n == nevra) {
            out.push(nevra.to_string());
        }
    }
    out
}

/// Records `cmds` so a rollback, which replays in reverse, runs them in the given order.
fn journal_all(journal: &mut Journal, cmds: Vec<Cmd>) -> Result<()> {
    cmds.into_iter().rev().try_for_each(|cmd| journal.record(Undo::Run { cmd }))
}

/// Runs `cmds` on a manager that keeps whole-system states, with the present one journaled as the way
/// back. `None` on every other manager.
fn on_state(cx: &Cx, journal: &mut Journal, fam: Family, cmds: &[Cmd]) -> Option<Result<()>> {
    let RestorePoint { cmd, current, id } = fam.restore_point(&cx.paths.system("/"))?;
    Some(journal.activating(cmd, &current, id, || run_all(cx, cmds)))
}

/// Whether installs by name refresh the package databases first: on CachyOS, whose repos move
/// daily and whose `pacman.conf` fspec writes, and on Aurora, whose kernel, boot chain and Mesa
/// only work at the versions its repo ships together. That upgrades the whole system, which nothing
/// takes back, so a change that has to be undone when it fails installs from the databases as they are.
pub(crate) fn syncs(cx: &Cx, fam: Family) -> bool {
    fam == Family::Pacman && !cx.undo_installs && (cx.facts.distro == "cachyos" || aurora::here(cx))
}

pub(crate) fn install_cmds(cx: &Cx, fam: Family, names: &[String], cached: Option<&Cached>) -> Result<Vec<Cmd>> {
    Ok(match cached {
        Some(c) if c.published => {
            // What the file depends on comes from the repos, by databases that have to be fresh.
            let sync = syncs(cx, fam).then(|| Family::sync_install(&[]));
            sync.into_iter().chain([Family::replace_file(&cache_dir(cx).join(&c.file))]).collect()
        }
        Some(c) => fam.install_file(&cache_dir(cx).join(&c.file), names),
        None if aurora::here(cx) && fam == Family::Pacman => match aurora::targets(cx, names)? {
            none if none.is_empty() => vec![],
            names if syncs(cx, fam) => vec![Family::sync_install(&names)],
            names => fam.install_names(&names),
        },
        None if syncs(cx, fam) => vec![Family::sync_install(names)],
        None => fam.install_names(names),
    })
}

/// What puts removed packages back by name.
pub(crate) fn reinstall_cmds(cx: &Cx, fam: Family, names: &[String]) -> Vec<Cmd> {
    match aurora::here(cx) && syncs(cx, fam) {
        true => vec![Family::sync_install(names)],
        false => fam.install_names(names),
    }
}

/// Runs the installs `cmds`. When a failed apply has to take away again what they add
/// ([`Cx::undo_installs`]), the manager is asked for that first, and the answer journaled.
///
/// Any other failed apply keeps what it installed, writes no state, and the next one finds those
/// packages already there: taking them away would mean every new package, thousands for a first apply.
pub(crate) fn run_new(cx: &Cx, journal: &mut Journal, fam: Family, cmds: &[Cmd]) -> Result<()> {
    if !cx.undo_installs {
        return run_all(cx, cmds);
    }
    if let Some(done) = on_state(cx, journal, fam, cmds) {
        return done;
    }
    run_announced(cx, journal, fam, cmds, &mut BTreeSet::new())
}

/// [`run_new`] that asks in either case, and puts the names that were not there before in
/// `announced` ahead of the install they come with.
pub(crate) fn run_announced(
    cx: &Cx,
    journal: &mut Journal,
    fam: Family,
    cmds: &[Cmd],
    announced: &mut BTreeSet<String>,
) -> Result<()> {
    for cmd in cmds {
        let run = || run_all(cx, std::slice::from_ref(cmd));
        let Some(preview) = fam.preview(cmd) else {
            if fam == Family::Moss {
                bail!("moss names no state of the system to go back to, so nothing was installed");
            }
            run()?;
            continue;
        };
        // dnf exits 1 for having been told no.
        let ok: &[i32] = if fam == Family::Dnf { &[0, 1] } else { &[0] };
        let mut planned = fam.previewed(&cx.runner.check_ok(&preview, ok)?.stdout);
        let present = cx.runner.check(&fam.adds().present)?.stdout;
        planned.retain(|n| !present.lines().any(|l| l == n));
        announced.extend(planned.iter().cloned());
        if !cx.undo_installs {
            run()?;
            continue;
        }
        if aurora::here(cx) {
            // See `aurora::removable`.
            let ours = Publication::load(cx)?;
            planned.retain(|n| !ours.has(n));
        }
        journal.adding(cx.runner, fam.adds(), planned, run)?;
    }
    Ok(())
}

/// Installs `names`. A `!name`, zypper's syntax, removes that package in the same transaction, for one
/// that conflicts with a wanted one.
pub(crate) fn install_new(cx: &Cx, journal: &mut Journal, fam: Family, names: &[String]) -> Result<()> {
    if cx.undo_installs && fam == Family::Zypper {
        let mut gone: Vec<String> = Vec::new();
        for name in names.iter().filter_map(|n| n.strip_prefix('!')) {
            let ask = Cmd::new("rpm").args(["-q", "--whatprovides", "--qf", r"%{NAME}\n", name]);
            let out = cx.runner.run(&ask)?;
            gone.extend(out.stdout.lines().filter(|_| out.status == 0).map(str::to_string));
        }
        if !gone.is_empty() {
            let present = Cmd::new("rpm").args(["-qa", "--qf", r"%{NAME}\n"]);
            for cmd in fam.install_names(&[]) {
                journal.record(Undo::RunMissing {
                    cmd,
                    names: gone.clone(),
                    present: present.clone(),
                    unless: vec![],
                })?;
            }
        }
    }
    run_new(cx, journal, fam, &install_cmds(cx, fam, names, None)?)
}

fn want_cmds(cx: &Cx, fam: Family, w: &Want) -> Result<Vec<Cmd>> {
    let Some(repo) = w.repo.as_deref().filter(|_| w.cached.is_none()) else {
        return install_cmds(cx, fam, &w.names, w.cached.as_ref());
    };
    let (moves, rest): (Vec<String>, Vec<String>) = w.names.iter().cloned().partition(|n| w.moves.contains(n));
    let moves = (!moves.is_empty()).then(|| Family::move_to(repo, &moves));
    Ok(moves.into_iter().chain((!rest.is_empty()).then(|| Family::install_from(repo, &rest))).collect())
}

/// Those of `names` that `repo` has not installed for `entry` before, or that another repo's build
/// replaced since. The others stay at the build they have when the repo went back to an older one.
fn moves(cx: &Cx, repo: &str, names: &[String], entry: Option<&Entry>) -> Result<Vec<String>> {
    let had = match entry {
        Some(e) if from_repo(pkg(&e.resource)?) == Some(repo) => entry_names(Family::Zypper, e)?,
        _ => vec![],
    };
    let (mut had, mut moves): (Vec<String>, Vec<String>) = names.iter().cloned().partition(|n| had.contains(n));
    had.retain(|n| !n.starts_with('!'));
    if !had.is_empty() {
        moves.extend(crate::zypper::from_another_repo(cx, repo, &had)?);
    }
    Ok(moves)
}

fn install_want(cx: &Cx, journal: &mut Journal, fam: Family, w: &Want) -> Result<()> {
    run_new(cx, journal, fam, &want_cmds(cx, fam, w)?)
}

/// Whether the system moved ahead of the packages, all of it, and stays there when the apply fails:
/// an old package file put back would then be the one part that is behind.
pub(crate) fn moved_on(cx: &Cx, fam: Family) -> bool {
    cx.upgrade && fam == Family::Pacman
}

/// Installing over the packages `had` can only be reversed when the previous file is cached.
fn upgrade(
    cx: &Cx,
    journal: &mut Journal,
    fam: Family,
    w: &Want,
    had: &[String],
    rec: &Map<String, Value>,
) -> Result<()> {
    let cmds = want_cmds(cx, fam, w)?;
    if let Some(done) = on_state(cx, journal, fam, &cmds) {
        return done;
    }
    if !moved_on(cx, fam) && rec.contains_key(PUBLISHED) {
        let cmd = cached_file(cx, rec).map(|prev| Family::replace_file(&prev));
        journal.record(Undo::Remake { cmd, names: had.to_vec(), stale: stale(cx) })?;
    } else if !moved_on(cx, fam) {
        let undo = match cached_file(cx, rec) {
            Some(prev) if w.cached.as_ref().is_some_and(|c| c.published) => vec![Family::replace_file(&prev)],
            Some(prev) => fam.install_file(&prev, had),
            None => vec![],
        };
        journal_all(journal, undo)?;
    }
    run_new(cx, journal, fam, &cmds)
}

/// The packages a rollback could not put back as they were, by name.
pub(crate) fn stale(cx: &Cx) -> PathBuf {
    cx.state_dir().join("stale-packages")
}

/// Those of `names` that are installed. One that is not (uninstalled by hand, or taken as a dependency
/// by an earlier removal in this apply) is not to be removed: the package manager would fail the apply
/// on it, and the journaled install would bring it back on rollback. An answer that says neither is an
/// error: what cannot be looked up is not removed, nor taken for gone.
pub(crate) fn present(cx: &Cx, fam: Family, names: &[String]) -> Result<Vec<String>> {
    let mut installed = Vec::new();
    for name in names {
        let out = cx.runner.run(&fam.lookup(name))?;
        let there = match fam.looked_up(name, &out) {
            None if cx.runner.only_logs() => out.status == 0,
            None => {
                let said = [out.stderr.trim(), out.stdout.trim()].into_iter().find(|s| !s.is_empty());
                let said = said.unwrap_or("it says nothing");
                bail!("{} does not say whether {name} is installed, so nothing was removed: {said}", fam.label())
            }
            Some(there) => there,
        };
        if there {
            installed.push(name.clone());
        }
    }
    Ok(installed)
}

/// Remove the [`present`] ones of `names`, journaling the install that puts them back: the cached file
/// when the record names one that is still around, the names otherwise. A published file that left the
/// cache has a name no repo knows, so that package waits for the next apply.
pub(crate) fn remove(
    cx: &Cx,
    journal: &mut Journal,
    fam: Family,
    names: &[String],
    rec: &Map<String, Value>,
    stays: &Stays,
) -> Result<()> {
    let installed = aurora::removable(cx, present(cx, fam, names)?)?;
    if installed.is_empty() {
        return Ok(());
    }
    // What was settled ahead of the apply can have changed with it, by a configuration file of the
    // package manager for one.
    let gone = removal::confirmed(cx, fam, &installed, fam.remove(&installed), stays)?.0;
    if let Some(done) = on_state(cx, journal, fam, std::slice::from_ref(&gone)) {
        return done;
    }
    let cached = cached_file(cx, rec);
    if rec.contains_key(PUBLISHED) {
        let cmd = cached.map(|file| Family::replace_file(&file));
        journal.record(Undo::Remake { cmd, names: installed, stale: stale(cx) })?;
    } else {
        let undo = match cached.filter(|_| !moved_on(cx, fam)) {
            Some(path) => fam.install_file(&path, &installed),
            None => reinstall_cmds(cx, fam, &installed),
        };
        journal_all(journal, undo)?;
    }
    run_all(cx, &[gone])
}

/// The names `op` takes out: all of them, or the ones a change of the package leaves out.
pub(crate) fn leaving(fam: Family, op: &Op, stays: &Stays) -> Result<Vec<String>> {
    let Some(e) = &op.current else { return Ok(vec![]) };
    let had = entry_names(fam, e)?;
    match &op.desired {
        Some(d) if names(fam, pkg(&d.resource)?)? == had => Ok(vec![]),
        _ => Ok(stays.leaving(e, had)),
    }
}

fn entry_names(fam: Family, e: &Entry) -> Result<Vec<String>> {
    match recorded_names(&e.record) {
        Some(n) => Ok(n),
        None => names(fam, pkg(&e.resource)?),
    }
}

/// A `pkg` backend for one distro family.
pub(crate) struct PkgEngine(pub Family);

impl PkgEngine {
    pub fn handles(&self, cx: &Cx, r: &Resource) -> bool {
        cx.facts.os == Os::Linux
            && !cx.facts.image
            && Family::of_distro(&cx.facts.distro) == Some(self.0)
            && matches!(r, Resource::Pkg(p) if Family::of_source(&p.source) == Some(self.0))
    }

    pub fn check(&self, cx: &Cx, r: &Resource) -> Result<()> {
        let p = pkg(r)?;
        if from_repo(p).is_some() && self.0 != Family::Zypper {
            bail!("pkg:{}: repo = ... names a zypper repo(...), and this is not a zypper distro", p.name);
        }
        if let Source::Dnf(d) | Source::Apt(d) | Source::Xbps(d) | Source::Moss(d) | Source::Zypper(d) = &p.source
            && d.file.is_some()
        {
            bail!("pkg:{}: file = ... is for pacman(...)", p.name);
        }
        let w = want(self.0, cx, p)?;
        if aurora::here(cx) {
            w.names.iter().try_for_each(|n| fspec_core::aurora::check_name(n))?;
        }
        Ok(())
    }

    /// Every entry's names go through one batched version query.
    pub fn drift_all(&self, cx: &Cx, entries: &[Entry]) -> Result<Vec<Vec<String>>> {
        let fam = self.0;
        let names: Vec<Vec<String>> = entries.iter().map(|e| entry_names(fam, e)).collect::<Result<_>>()?;
        let live = live_wanted(cx, fam, &names.concat())?;
        entries
            .iter()
            .zip(&names)
            .map(|(entry, names)| {
                let mut notes = names_drift(names, &entry.record, &live);
                let p = pkg(&entry.resource)?;
                if let Some(alias) = from_repo(p)
                    && fam == Family::Zypper
                    && crate::zypper::repo_enabled(cx, alias)
                {
                    let wanted: Vec<String> =
                        names.iter().filter(|n| !n.starts_with('!') && live.contains_key(*n)).cloned().collect();
                    if !wanted.is_empty() {
                        for n in crate::zypper::from_another_repo(cx, alias, &wanted)? {
                            notes.push(format!("{n} is another repo's build, not repo:{alias}'s"));
                        }
                    }
                }
                if let Some(c) = want(fam, cx, p)?.cached
                    && text(&entry.record, "file").as_deref() != Some(&c.file)
                {
                    notes.push(format!("lock moved to {}", c.file));
                }
                Ok(notes)
            })
            .collect()
    }

    /// On zypper, when the distro phase also changes the system, the new names go through one
    /// dry run together with the distro's, so a conflict between the two lists fails before the
    /// distro phase commits. Without a distro change nothing costly commits first, and the
    /// install reports the conflict itself.
    pub fn prepare(&self, cx: &Cx, ops: &[Op], staging: &Path) -> Result<()> {
        let mut fresh = Vec::new();
        for op in ops {
            let Some(d) = &op.desired else { continue };
            let p = pkg(&d.resource)?;
            let w = want(self.0, cx, p)?;
            if op.current.is_none() && from_repo(p).is_none() {
                fresh.extend(w.names.iter().cloned());
            }
            let Some(c) = w.cached else { continue };
            cache(cx, &d.resource.key().to_string(), &c)?;
        }
        if aurora::here(cx) {
            aurora::prepare(cx, staging)?;
        }
        self.check_pins(cx, ops.iter().filter_map(|op| op.desired.as_ref()).map(|d| &d.resource))?;
        if self.0 == Family::Zypper
            && !fresh.is_empty()
            && let Ok(distro) = fs::read_to_string(crate::zypper::staged_adds(staging))
        {
            let mut names: Vec<String> = distro.lines().filter(|l| !l.is_empty()).map(str::to_string).collect();
            names.extend(fresh);
            crate::zypper::check_solvable(cx, &names)?;
        }
        Ok(())
    }

    pub fn prepare_untouched(&self, cx: &Cx, entries: &[Entry]) -> Result<()> {
        self.check_pins(cx, entries.iter().map(|e| &e.resource))
    }

    fn check_pins<'r>(&self, cx: &Cx, packages: impl Iterator<Item = &'r Resource>) -> Result<()> {
        if !cx.upgrade || self.0 != Family::Pacman || aurora::here(cx) {
            return Ok(());
        }
        let pins = packages.map(|r| pin(cx, pkg(r)?)).filter_map(Result::transpose).collect::<Result<_>>()?;
        crate::pacman::check_pins(cx, &pins)
    }

    /// What an upgrade moved is at its new version from here on: without that in the record, the
    /// next apply would take it for drift.
    pub fn refresh(&self, cx: &Cx, entries: &[Entry]) -> Result<Records> {
        let mut records = Records::new();
        if !cx.upgrade {
            return Ok(records);
        }
        let names = entries.iter().map(|e| entry_names(self.0, e)).collect::<Result<Vec<_>>>()?;
        let live = live_wanted(cx, self.0, &names.concat())?;
        for (e, names) in entries.iter().zip(&names) {
            let p = pkg(&e.resource)?;
            check_landed(cx, self.0, p, &live)?;
            let now = names_record(names, &live).remove("versions");
            if now.is_none() || now.as_ref() == e.record.get("versions") || is_published(p) {
                continue;
            }
            let mut record = e.record.clone();
            record.extend(now.map(|v| ("versions".to_string(), v)));
            records.insert(e.resource.key(), record);
        }
        Ok(records)
    }

    /// A removal opens too: what undoes it is an install.
    pub fn open(&self, cx: &Cx, ops: &[Op], journal: &mut Journal) -> Result<()> {
        if !aurora::here(cx) {
            return Ok(());
        }
        let (mut fresh, mut files) = (Vec::new(), Vec::new());
        for op in ops {
            let Some(d) = &op.desired else { continue };
            let w = want(self.0, cx, pkg(&d.resource)?)?;
            match w.cached {
                Some(c) => files.push(cache_dir(cx).join(c.file)),
                None if op.current.is_none() => fresh.extend(w.names),
                None => {}
            }
        }
        aurora::open(cx, journal, &fresh, &files)
    }

    /// New packages installed by name go in one transaction, which on zypper or dnf saves a
    /// solver run and a repo load per package. When that transaction fails they are installed
    /// one at a time, so the ones that can land do and the error names the one that cannot.
    pub fn commit(&self, cx: &Cx, ops: &[Op], staging: &Path, journal: &mut Journal) -> Result<Records> {
        let fam = self.0;
        let stays = Stays::load(staging)?;
        if fam == Family::Zypper && ops.iter().any(|o| o.desired.is_some()) {
            crate::zypper::refresh(cx)?;
        }
        let mut records = Records::new();
        let mut done: Vec<(&Op, Want)> = Vec::new();
        let mut fresh: Vec<(&Op, Want)> = Vec::new();
        for op in ops {
            let had = match &op.current {
                Some(e) => Some((entry_names(fam, e)?, e.record.clone())),
                None => None,
            };
            let Some(d) = &op.desired else {
                if let Some((_, rec)) = had {
                    remove(cx, journal, fam, &leaving(fam, op, &stays)?, &rec, &stays)?;
                }
                continue;
            };
            let p = pkg(&d.resource)?;
            if let Some(alias) = from_repo(p)
                && !crate::zypper::repo_enabled(cx, alias)
            {
                records.insert(op.key.clone(), fspec_core::apply::deferred(format!("repo:{alias} is deferred")));
                continue;
            }
            let mut w = want(fam, cx, p)?;
            if let Some(repo) = &w.repo {
                w.moves = moves(cx, repo, &w.names, op.current.as_ref())?;
            }
            match had {
                None if w.cached.is_none() && w.repo.is_none() => {
                    fresh.push((op, w));
                    continue;
                }
                None => install_want(cx, journal, fam, &w)?,
                Some((n, rec)) => {
                    let gone = leaving(fam, op, &stays)?;
                    remove(cx, journal, fam, &gone, &rec, &stays)?;
                    let rest: Vec<String> = n.into_iter().filter(|n| !gone.contains(n)).collect();
                    match rest.is_empty() {
                        true => install_want(cx, journal, fam, &w)?,
                        false => upgrade(cx, journal, fam, &w, &rest, &rec)?,
                    }
                }
            }
            done.push((op, w));
        }
        if !fresh.is_empty() {
            let all: Vec<String> = fresh.iter().flat_map(|(_, w)| w.names.clone()).collect();
            let batch = match fresh.len() {
                1 => false,
                _ => match install_new(cx, journal, fam, &all) {
                    Err(e) if e.is::<aurora::BootFailure>() => return Err(e),
                    done => done.is_ok(),
                },
            };
            if !batch {
                for (_, w) in &fresh {
                    install_new(cx, journal, fam, &w.names)?;
                }
            }
            done.extend(fresh);
        }
        let all: Vec<String> = done.iter().flat_map(|(_, w)| w.names.clone()).collect();
        let live = live_wanted(cx, fam, &all)?;
        for (op, w) in done {
            if let Some(d) = op.desired.as_ref().filter(|_| cx.upgrade) {
                check_landed(cx, fam, pkg(&d.resource)?, &live)?;
            }
            let mut rec = names_record(&w.names, &live);
            if let Some(c) = &w.cached {
                rec.insert("file".into(), c.file.clone().into());
                if c.published {
                    rec.insert(PUBLISHED.into(), true.into());
                }
            }
            records.insert(op.key.clone(), rec);
        }
        Ok(records)
    }
}

/// The repo package `p` locks by its file, and the version of that.
fn pin(cx: &Cx, p: &Pkg) -> Result<Option<(String, String)>> {
    let w = want(Family::Pacman, cx, p)?;
    if w.cached.is_none_or(|c| c.published) {
        return Ok(None);
    }
    let version = locked(cx, p)?.and_then(|l| l.version.clone());
    Ok(version.and_then(|version| Some((w.names.first()?.clone(), version))))
}

/// Fails when an upgrade left `p` at another version than the lock has, which is then not to be
/// taken for what the machine runs.
fn check_landed(cx: &Cx, fam: Family, p: &Pkg, live: &BTreeMap<String, String>) -> Result<()> {
    if fam != Family::Pacman {
        return Ok(());
    }
    let Some((name, version)) = pin(cx, p)? else { return Ok(()) };
    match live.get(&name) {
        Some(now) if now.is_empty() || *now == version => Ok(()),
        Some(now) => bail!("the upgrade left {name} at {now}, and fspec.lock pins {version}"),
        None => bail!("the upgrade took {name} away, and fspec.lock pins {version}"),
    }
}

/// The `repo(...)` a distro package says it comes from.
pub(crate) fn from_repo(p: &Pkg) -> Option<&str> {
    match &p.source {
        Source::Zypper(d) | Source::Dnf(d) | Source::Pacman(d) | Source::Apt(d) | Source::Xbps(d) | Source::Moss(d) => {
            d.repo.as_deref()
        }
        _ => None,
    }
}

/// Download `c` into the cache unless a file with the locked hash is already there.
fn cache(cx: &Cx, what: &str, c: &Cached) -> Result<()> {
    let dir = cache_dir(cx);
    let dest = dir.join(&c.file);
    if fs::read(&dest).is_ok_and(|b| sri(&b) == c.hash) {
        return Ok(());
    }
    let bytes = if cx.undo_installs { crate::progress::package(cx, &c.url)? } else { cx.fetch.get(&c.url)? };
    let got = sri(&bytes);
    if got != c.hash {
        bail!("{what}: downloaded {} hashes to {got}, the lock says {}", c.url, c.hash);
    }
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = dest.with_extension("tmp");
    fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, &dest) {
        remove_any(&tmp)?;
        return Err(e).with_context(|| format!("caching {}", dest.display()));
    }
    Ok(())
}

/// Declares a unit-struct backend that forwards to [`PkgEngine`].
macro_rules! family_backend {
    ($(#[$doc:meta])* $ty:ident, $name:literal, $fam:expr) => {
        $(#[$doc])*
        pub struct $ty;

        impl Backend for $ty {
            fn name(&self) -> &'static str {
                $name
            }

            /// On an image host these packages belong to `image(packages = ...)`.
            fn handles(&self, cx: &Cx, r: &Resource) -> bool {
                PkgEngine($fam).handles(cx, r)
            }

            fn phase(&self) -> Phase {
                Phase::Packages
            }

            fn check(&self, cx: &Cx, r: &Resource) -> Result<()> {
                PkgEngine($fam).check(cx, r)
            }

            fn drift(&self, cx: &Cx, entry: &Entry) -> Result<Vec<String>> {
                Ok(PkgEngine($fam).drift_all(cx, std::slice::from_ref(entry))?.remove(0))
            }

            fn drift_all(&self, cx: &Cx, entries: &[Entry]) -> Result<Vec<Vec<String>>> {
                PkgEngine($fam).drift_all(cx, entries)
            }

            fn prepare(&self, cx: &Cx, ops: &[Op], staging: &Path) -> Result<()> {
                PkgEngine($fam).prepare(cx, ops, staging)
            }

            fn open(&self, cx: &Cx, ops: &[Op], journal: &mut Journal) -> Result<()> {
                PkgEngine($fam).open(cx, ops, journal)
            }

            fn commit(&self, cx: &Cx, ops: &[Op], staging: &Path, journal: &mut Journal) -> Result<Records> {
                PkgEngine($fam).commit(cx, ops, staging, journal)
            }

            fn prepare_untouched(&self, cx: &Cx, entries: &[Entry]) -> Result<()> {
                PkgEngine($fam).prepare_untouched(cx, entries)
            }

            fn refresh(&self, cx: &Cx, entries: &[Entry], _journal: &mut Journal) -> Result<Records> {
                PkgEngine($fam).refresh(cx, entries)
            }
        }
    };
}
pub(crate) use family_backend;
