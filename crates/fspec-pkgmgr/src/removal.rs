//! What a removal takes along. Most package managers remove everything that needs the package they are
//! told to remove, declared or not, so each is asked first.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fspec_core::Desired;
use fspec_core::apply::{Cx, Op};
use fspec_core::resource::{Resource, Source};
use fspec_core::runner::Cmd;
use fspec_core::state::Entry;
use serde::{Deserialize, Serialize};

use crate::aurora;
use crate::family::Family;
use crate::pkgs::{self, PUBLISHED, from_repo, recorded_names};
use crate::{aur, distro, zypper};

/// What a package manager says a removal would do.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Taken {
    pub gone: Vec<String>,
    /// It refuses, since the first of each pair needs the second.
    pub needed: Vec<(String, String)>,
}

/// What the removals of an apply leave installed. Settled before anything changes, and read by each
/// backend from the staging directory.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Stays {
    /// What a resource had before this apply and still has after it, and what one takes from a
    /// `repo(...)`: that install moves the package over where it is, once the repo is there.
    kept: BTreeSet<String>,
    /// What a resource installs that takes any build of it.
    any_build: BTreeSet<String>,
    /// What no removal may take along, by the package manager's names, and how a refusal says so.
    declared: Vec<(String, String)>,
}

impl Stays {
    fn path(staging: &Path) -> PathBuf {
        staging.join("stays.json")
    }

    pub fn load(staging: &Path) -> Result<Stays> {
        let path = Stays::path(staging);
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Stays::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn of(fam: Family, ops: &[Op], declared: &[Declared]) -> Result<Stays> {
        let mut stays = Stays::default();
        for d in declared {
            if matches!(&d.desired.resource, Resource::Pkg(p) if from_repo(p).is_some()) {
                stays.kept.extend(d.names.iter().cloned());
            }
            let op = ops.iter().find(|op| op.key == d.desired.resource.key());
            let had = op.map(|op| op.current.as_ref().map(|e| recorded(fam, e)).transpose()).transpose()?;
            let kept =
                d.names.iter().filter(|n| had.as_ref().is_none_or(|h| h.as_ref().is_some_and(|h| h.contains(n))));
            stays.kept.extend(kept.cloned());
            if any_build(&d.desired.resource) {
                stays.any_build.extend(d.names.iter().cloned());
            }
        }
        Ok(stays)
    }

    /// Those of `names`, which `entry` had, that its removal takes out. One that moves to another
    /// resource stays where any build will do, and otherwise goes for that one to install its own.
    pub fn leaving(&self, entry: &Entry, names: Vec<String>) -> Vec<String> {
        let any = any_build(&entry.resource) && !entry.record.contains_key(PUBLISHED);
        names.into_iter().filter(|n| !self.kept.contains(n) && !(any && self.any_build.contains(n))).collect()
    }
}

fn any_build(r: &Resource) -> bool {
    match r {
        Resource::Pkg(p) => !matches!(p.source, Source::Aur { .. }) && from_repo(p).is_none() && !pkgs::is_published(p),
        _ => true,
    }
}

/// A resource that has native packages, and their names.
struct Declared<'a> {
    desired: &'a Desired,
    names: Vec<String>,
}

/// The native packages `r` declares, none when it has another package manager.
fn native(fam: Family, r: &Resource) -> Result<Vec<String>> {
    Ok(match r {
        Resource::Distro(d) => distro::wanted(d).into_iter().filter(|n| !n.starts_with('!')).collect(),
        Resource::Pkg(p) if Family::of_source(&p.source) == Some(fam) => pkgs::names(fam, p)?,
        Resource::Pkg(p) if fam == Family::Pacman && matches!(p.source, Source::Aur { .. }) => {
            vec![aur::name(p)?.to_string()]
        }
        _ => vec![],
    })
}

fn recorded(fam: Family, e: &Entry) -> Result<Vec<String>> {
    recorded_names(&e.record).map_or_else(|| native(fam, &e.resource), Ok)
}

/// Settles what stays of the packages `ops` takes out, and refuses to take out one that something in
/// `desired` needs. Returns what goes along without being declared.
pub(crate) fn check(cx: &Cx, fam: Family, ops: &[Op], desired: &[Desired], staging: &Path) -> Result<Option<String>> {
    let declared: Vec<Declared> = desired
        .iter()
        .map(|desired| Ok(Declared { desired, names: native(fam, &desired.resource)? }))
        .collect::<Result<_>>()?;
    let mut stays = Stays::of(fam, ops, &declared)?;
    let asked = leaving(cx, fam, ops, &stays)?;
    if fam == Family::Pacman || ops.iter().any(|op| op.current.is_some()) {
        stays.declared = protected(cx, fam, &asked, &declared)?;
    }
    let names = aurora::sorted_out(cx, pkgs::present(cx, fam, &asked)?)?.0;
    let note = match names.is_empty() {
        true => None,
        false => along(cx, fam, &names, &confirmed(cx, fam, &names, fam.remove(&names), &stays)?.1)?,
    };
    let path = Stays::path(staging);
    fs::write(&path, serde_json::to_vec(&stays)?).with_context(|| format!("writing {}", path.display()))?;
    Ok(note)
}

/// The packages the removals of `ops` ask for.
fn leaving(cx: &Cx, fam: Family, ops: &[Op], stays: &Stays) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for op in ops {
        let Some(e) = &op.current else { continue };
        match &e.resource {
            Resource::Distro(_) => names.extend(distro::leaving(cx, fam, op, stays)?),
            Resource::Pkg(p) if Family::of_source(&p.source) == Some(fam) => {
                names.extend(pkgs::leaving(fam, op, stays)?);
            }
            Resource::Pkg(p) if matches!(p.source, Source::Aur { .. }) && op.is_removal() => {
                names.extend(stays.leaving(e, recorded(fam, e)?));
            }
            _ => {}
        }
    }
    names.sort();
    names.dedup();
    Ok(names)
}

/// What `declared` has besides `asked`, which goes for its resource to install another build of it.
fn protected(cx: &Cx, fam: Family, asked: &[String], declared: &[Declared]) -> Result<Vec<(String, String)>> {
    let mut stay = Vec::new();
    for d in declared {
        for name in d.names.iter().filter(|n| !asked.contains(n)) {
            let said = match &d.desired.resource {
                Resource::Pkg(p) if p.name != *name => format!("{name} stays declared (pkg:{})", p.name),
                _ => format!("{name} stays declared"),
            };
            stay.extend(called(cx, fam, name)?.into_iter().map(|called| (called, said.clone())));
        }
    }
    Ok(stay)
}

/// `remove`, which takes out `names`, and what goes with it, once the package manager has said that
/// nothing declared does. When only what nothing needs any more would, it is the removal without that.
pub(crate) fn confirmed(
    cx: &Cx,
    fam: Family,
    names: &[String],
    mut remove: Cmd,
    stays: &Stays,
) -> Result<(Cmd, Taken)> {
    let stay = &stays.declared;
    let hit = |taken: &Taken| stay.iter().find(|(n, _)| taken.gone.contains(n) && !names.contains(n)).cloned();
    let mut taken = ask(cx, fam, &remove)?;
    if hit(&taken).is_some()
        && let Some(only) = fam.remove_only(names)
    {
        taken = ask(cx, fam, &only)?;
        remove = only;
    }
    if !taken.needed.is_empty() {
        let said = |by: &str| stay.iter().find(|(n, _)| n == by).map(|(_, said)| said.as_str());
        // The ones that are declared first.
        let (kept, others): (Vec<_>, Vec<_>) = taken.needed.iter().partition(|(by, _)| said(by).is_some());
        let why = match kept.iter().find_map(|(by, _)| said(by)) {
            Some(said) => said.to_string(),
            None => format!("{} removes nothing that another package needs", fam.label()),
        };
        bail!("{}; {why}, so nothing was removed", needs(kept.into_iter().chain(others)));
    }
    if let Some((by, said)) = hit(&taken) {
        let mut what = names.join(", ");
        for name in names.iter().filter(|_| names.len() > 1) {
            let one = std::slice::from_ref(name);
            let cmd = fam.remove_only(one).unwrap_or_else(|| fam.remove(one));
            if ask(cx, fam, &cmd)?.gone.contains(&by) {
                what = name.clone();
                break;
            }
        }
        bail!("{by} needs {what}; {said}, so nothing was removed");
    }
    Ok((remove, taken))
}

/// The note on what goes along with `names`.
fn along(cx: &Cx, fam: Family, names: &[String], taken: &Taken) -> Result<Option<String>> {
    let asked: Vec<String> = names.iter().map(|n| called(cx, fam, n)).collect::<Result<Vec<_>>>()?.concat();
    let along: Vec<&str> = taken.gone.iter().map(String::as_str).filter(|n| !asked.iter().any(|a| a == n)).collect();
    Ok((!along.is_empty())
        .then(|| format!("{} takes {} along with {}", fam.label(), along.join(", "), names.join(", "))))
}

fn needs<'a>(pairs: impl Iterator<Item = &'a (String, String)>) -> String {
    pairs.map(|(by, what)| format!("{by} needs {what}")).collect::<Vec<_>>().join(", ")
}

/// The names the package manager has for what the spec calls `name`.
fn called(cx: &Cx, fam: Family, name: &str) -> Result<Vec<String>> {
    Ok(match fam {
        Family::Dnf | Family::Zypper if zypper::is_capability(name) => {
            let there = pkgs::present(cx, fam, &[name.to_string()])?;
            let by = if there.is_empty() { vec![] } else { zypper::providers(cx, there.clone())? };
            if by.is_empty() && !there.is_empty() && !cx.runner.only_logs() {
                bail!("{} does not say which package {name} is from, so nothing was removed", fam.label());
            }
            by
        }
        // apt leaves this machine's own architecture out.
        Family::Apt => {
            let own = if cx.facts.arch == "aarch64" { ":arm64" } else { ":amd64" };
            vec![name.strip_suffix(own).unwrap_or(name).to_string()]
        }
        _ => vec![name.to_string()],
    })
}

/// What the package manager says about `remove`, one of its removals. No answer is an error, except
/// from a runner that runs nothing.
fn ask(cx: &Cx, fam: Family, remove: &Cmd) -> Result<Taken> {
    if cx.runner.only_logs() {
        return Ok(Taken::default());
    }
    let preview = fam.preview_removal(remove);
    let out = cx.runner.run(&preview)?;
    let taken = fam.previewed_removal(&out);
    // dnf exits 1 for having been told no.
    let answered = out.status == 0 || (fam == Family::Dnf && out.status == 1);
    if (answered && !taken.gone.is_empty()) || !taken.needed.is_empty() {
        return Ok(taken);
    }
    let said = [out.stderr.trim(), out.stdout.trim()].into_iter().find(|s| !s.is_empty()).unwrap_or("it says nothing");
    bail!("`{preview}` does not say what would go along, so nothing was removed: {said}")
}
