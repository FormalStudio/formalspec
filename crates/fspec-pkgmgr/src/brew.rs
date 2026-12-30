use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use fspec_core::apply::{Backend, Cx, Op, Phase, Records};
use fspec_core::facts::Os;
use fspec_core::journal::{Adds, Journal, Undo};
use fspec_core::par;
use fspec_core::resource::{Pkg, PkgMode, Resource, Source};
use fspec_core::runner::Cmd;
use fspec_core::state::Entry;
use serde_json::{Map, Value};

use crate::{locked, pkg, query};

/// Homebrew formulae and casks. Homebrew refuses to run as root, so they are in the user scope,
/// or with the host's `brew_user` in the system scope, run as that account through sudo.
pub struct BrewBackend;

#[derive(PartialEq)]
struct Formula {
    name: String,
    cask: bool,
    tap: Option<String>,
}

/// Which Homebrew runs a package: the account, and the installation when it is not the one on
/// PATH. Both come from the host (`brew_user`, `brew_prefix`).
#[derive(Clone, Default)]
struct By {
    user: Option<String>,
    prefix: Option<String>,
}

/// `brew`, as `by.user` when one is set, from `by.prefix` when one is set.
fn brew(by: &By) -> Cmd {
    let bin =
        by.prefix.as_ref().map_or_else(|| "brew".to_string(), |p| format!("{}/bin/brew", p.trim_end_matches('/')));
    match &by.user {
        Some(u) => Cmd::new("sudo").args(["-u", u, "-H", &bin]),
        None => Cmd::new(bin),
    }
}

fn by(p: &Pkg) -> By {
    match &p.source {
        Source::Brew { user, prefix, .. } => By { user: user.clone(), prefix: prefix.clone() },
        _ => By::default(),
    }
}

struct Want {
    formula: Formula,
    by: By,
    pinned: bool,
    /// Version from the lock; Homebrew installs the current one, so this only drives drift.
    locked: Option<String>,
}

fn formula(p: &Pkg) -> Result<Formula> {
    let Source::Brew { name, cask, tap, .. } = &p.source else { bail!("pkg:{} is not a brew package", p.name) };
    if let Some(t) = tap
        && (t.split('/').count() != 2 || t.split('/').any(str::is_empty))
    {
        bail!("pkg:{}: tap `{t}` must be `owner/repo`", p.name);
    }
    Ok(Formula { name: name.clone().unwrap_or_else(|| p.name.clone()), cask: *cask, tap: tap.clone() })
}

fn want(cx: &Cx, p: &Pkg) -> Result<Want> {
    let locked = locked(cx, p)?.and_then(|l| l.version.clone());
    Ok(Want { formula: formula(p)?, by: by(p), pinned: p.mode == PkgMode::Pinned, locked })
}

fn cmd(by: &By, verb: &str, f: &Formula) -> Cmd {
    let c = brew(by).arg(verb);
    if f.cask { c.arg("--cask") } else { c }.arg(&f.name)
}

fn list_cmd(by: &By, f: &Formula) -> Cmd {
    let c = brew(by).arg("list");
    if f.cask { c.arg("--cask") } else { c }.args(["--versions", &f.name])
}

/// `brew list --versions` prints `name 1.2.3` and several versions space separated; the newest is last.
fn version(cx: &Cx, by: &By, f: &Formula) -> Result<Option<String>> {
    Ok(query(cx, &list_cmd(by, f))?.and_then(|l| l.split_whitespace().last().map(str::to_string)))
}

/// Homebrew appends `_N` to the version when a formula is rebuilt; the lock holds the upstream version.
fn same_version(installed: &str, locked: &str) -> bool {
    let base = match installed.rsplit_once('_') {
        Some((base, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => installed,
    };
    installed == locked || base == locked
}

/// The formulae and the casks installing `f` puts in, itself included. A formula and a cask can have
/// the same name.
fn brings(cx: &Cx, by: &By, f: &Formula) -> Result<(Vec<String>, Vec<String>)> {
    let (mut formulae, mut casks) = (vec![], vec![]);
    if !f.cask {
        formulae.push(f.name.clone());
    } else {
        casks.push(f.name.clone());
        let mut at = 0;
        while let Some(cask) = casks.get(at) {
            let info = cx.runner.check(&brew(by).args(["info", "--json=v2", "--cask", cask]))?.stdout;
            let info: Value = serde_json::from_str(&info).with_context(|| format!("reading what cask {cask} needs"))?;
            let needs = |kind: &str| -> Vec<String> {
                let list = info["casks"][0]["depends_on"][kind].as_array();
                list.into_iter().flatten().filter_map(|n| n.as_str().map(str::to_string)).collect()
            };
            formulae.extend(needs("formula"));
            for cask in needs("cask") {
                if !casks.contains(&cask) {
                    casks.push(cask);
                }
            }
            at += 1;
        }
    }
    if !formulae.is_empty() {
        let deps = cx.runner.check(&brew(by).args(["deps", "--formula", "--union"]).args(&formulae))?.stdout;
        formulae.extend(deps.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()));
    }
    let bare = |names: Vec<String>| names.iter().map(|n| n.rsplit('/').next().unwrap_or(n).to_string()).collect();
    Ok((bare(formulae), bare(casks)))
}

/// A failed apply keeps what it installed (see `pkgs::run_new`), unless [`Cx::undo_installs`].
fn install(cx: &Cx, journal: &mut Journal, w: &Want) -> Result<Option<String>> {
    let (f, by) = (&w.formula, &w.by);
    // `brew install` upgrades an installed formula that is behind. One that is already there
    // (installed by hand, or by another scope before `brew_user`) is taken as it is.
    if let Some(v) = version(cx, by, f)? {
        return Ok(Some(v));
    }
    // The tap stays when the package goes: other packages may come from it.
    let full = match &f.tap {
        Some(tap) => {
            cx.runner.check(&brew(by).args(["tap", tap]))?;
            Formula { name: format!("{tap}/{}", f.name), cask: f.cask, tap: None }
        }
        None => Formula { name: f.name.clone(), cask: f.cask, tap: None },
    };
    let mut adding = vec![];
    if cx.undo_installs {
        let (formulae, casks) = brings(cx, by, &full)?;
        // A cask has to be gone before the formulae it needs go.
        for (kind, planned) in [("--formula", formulae), ("--cask", casks)] {
            if planned.is_empty() {
                continue;
            }
            let present = brew(by).args(["list", kind, "-1"]);
            let adds = Adds { cmd: brew(by).args(["uninstall", kind]), present, users: None };
            adding.push(journal.adds(cx.runner, adds, planned)?);
        }
    }
    let install = cmd(by, "install", &full);
    let out = cx.runner.run(&install)?;
    adding.into_iter().for_each(|a| a.unannounced(cx.runner));
    if out.status != 0 {
        match by.user.as_deref() {
            // A `pkg` installer cask runs `sudo installer`; brew_user has no password to give.
            Some(u) if f.cask && out.stderr.contains("sudo") => bail!(
                "cask {} runs an installer that needs sudo, which {u} (brew_user) cannot use; install it by hand as \
                 an admin or leave it out of the spec: {}",
                f.name,
                out.stderr.trim()
            ),
            // Homebrew belongs to one account; anyone else's install stops at its lock files.
            None if out.stderr.contains("Permission denied") => bail!(
                "{install} failed: Homebrew here belongs to another account. Set `brew_user` on the host so one \
                 account installs for everyone (guide: Several people on one Mac): {}",
                out.stderr.trim()
            ),
            _ => bail!("{install} failed (exit {}): {}", out.status, out.stderr.trim()),
        }
    }
    version(cx, by, f)
}

/// A formula already gone by hand is left alone: `brew uninstall` would fail the apply, and the
/// journaled reinstall would bring it back on rollback.
fn uninstall(cx: &Cx, journal: &mut Journal, by: &By, f: &Formula) -> Result<()> {
    if cx.runner.run(&list_cmd(by, f))?.status != 0 {
        return Ok(());
    }
    journal.record(Undo::Run { cmd: cmd(by, "install", f) })?;
    cx.runner.check(&cmd(by, "uninstall", f))?;
    Ok(())
}

/// No undo is journaled for an upgrade: Homebrew cannot reinstall the previous version.
fn adjust(cx: &Cx, w: &Want) -> Result<Option<String>> {
    let by = &w.by;
    let live = version(cx, by, &w.formula)?;
    let behind = match (&live, &w.locked) {
        (Some(l), Some(want)) => !same_version(l, want),
        _ => false,
    };
    if w.pinned && behind {
        cx.runner.check(&cmd(by, "upgrade", &w.formula))?;
        return version(cx, by, &w.formula);
    }
    Ok(live)
}

impl Backend for BrewBackend {
    fn name(&self) -> &'static str {
        "brew"
    }

    fn handles(&self, cx: &Cx, r: &Resource) -> bool {
        cx.facts.os == Os::Darwin && matches!(r, Resource::Pkg(Pkg { source: Source::Brew { .. }, .. }))
    }

    fn phase(&self) -> Phase {
        Phase::Packages
    }

    fn check(&self, cx: &Cx, r: &Resource) -> Result<()> {
        locked(cx, pkg(r)?).map(drop)
    }

    fn drift(&self, cx: &Cx, entry: &Entry) -> Result<Vec<String>> {
        Ok(self.drift_all(cx, std::slice::from_ref(entry))?.remove(0))
    }

    /// brew takes about a second to start, so one `brew list --versions` answers every formula
    /// and one more every cask.
    fn drift_all(&self, cx: &Cx, entries: &[Entry]) -> Result<Vec<Vec<String>>> {
        let wants: Vec<Want> = entries.iter().map(|e| want(cx, pkg(&e.resource)?)).collect::<Result<_>>()?;
        let mut live = [BTreeMap::new(), BTreeMap::new()];
        // Every brew package of one scope runs as the same account: the host's `brew_user` in the
        // system scope, the applying user in the user scope.
        let by = wants.first().map(|w| w.by.clone()).unwrap_or_default();
        for cask in [false, true] {
            if !wants.iter().any(|w| w.formula.cask == cask) {
                continue;
            }
            let c = brew(&by).arg("list");
            let out = cx.runner.run(&if cask { c.arg("--cask") } else { c }.arg("--versions"))?;
            for line in out.stdout.lines() {
                let mut words = line.split_whitespace();
                if let (Some(name), Some(newest)) = (words.next(), words.last()) {
                    live[usize::from(cask)].insert(name.to_string(), newest.to_string());
                }
            }
        }
        // A name the full list misses is asked about on its own, as it always was: a rooted
        // apply's runner answers every query with nothing, which is not "not installed".
        par::try_map(&wants, |w| -> Result<Vec<String>> {
            let l = match live[usize::from(w.formula.cask)].get(&w.formula.name) {
                Some(l) => Some(l.clone()),
                None => {
                    let output = cx.runner.run(&list_cmd(&w.by, &w.formula))?;
                    if output.status != 0 {
                        return Ok(vec![format!("{} is not installed", w.formula.name)]);
                    }
                    output.stdout.split_whitespace().last().map(str::to_string)
                }
            };
            Ok(match (w.pinned, l, &w.locked) {
                (true, Some(l), Some(want)) if !same_version(&l, want) => {
                    vec![format!("version {l} is installed, {want} is locked")]
                }
                _ => vec![],
            })
        })
    }

    fn commit(&self, cx: &Cx, ops: &[Op], _staging: &Path, journal: &mut Journal) -> Result<Records> {
        let mut records = Records::new();
        for op in ops {
            let had = match &op.current {
                Some(e) => Some((formula(pkg(&e.resource)?)?, by(pkg(&e.resource)?))),
                None => None,
            };
            let Some(d) = &op.desired else {
                if let Some((f, by)) = had {
                    uninstall(cx, journal, &by, &f)?;
                }
                continue;
            };
            let w = want(cx, pkg(&d.resource)?)?;
            let installed = match had {
                None => install(cx, journal, &w)?,
                Some((f, _)) if f == w.formula => adjust(cx, &w)?,
                Some((f, by)) => {
                    uninstall(cx, journal, &by, &f)?;
                    install(cx, journal, &w)?
                }
            };
            let mut rec = Map::new();
            rec.insert("name".into(), w.formula.name.into());
            if let Some(v) = installed {
                rec.insert("version".into(), v.into());
            }
            records.insert(op.key.clone(), rec);
        }
        Ok(records)
    }
}
