//! `fspec update`: resolve every declared package and Tumbleweed snapshot, and rewrite the lock.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use fspec_core::activity::{self, Unit};
use fspec_core::lock::{Lock, LockedPkg};
use fspec_core::resource::{Channel, Host, Pkg, Resource, Source};

use crate::distro::PacmanRepos;
use crate::{Cx, parse_age, resolve_from};

pub struct Update {
    pub lock: Lock,
    /// One line per change, e.g. `ripgrep 14.1.0 -> 15.1.0`.
    pub changes: Vec<String>,
    /// Packages that failed to resolve; their old entries stay in `lock`.
    pub errors: Vec<String>,
}

/// One lock entry. Hosts may declare it differently (a github `asset` glob per OS), take a pacman
/// package from other repos (CachyOS's) or run x86_64 builds under FEX (Aurora's), so each
/// distinct declaration resolves for its own platforms and the results merge.
struct Decl {
    variants: Vec<(Pkg, PacmanRepos, BTreeSet<String>)>,
    age: Option<i64>,
}

/// Re-pin every Tumbleweed and Aurora host's snapshot and keep the rest of the lock as it is.
pub fn snapshots(hosts: &[Host], old: &Lock, cx: &Cx) -> Update {
    let (mut changes, mut errors) = (Vec::new(), Vec::new());
    let zypper = crate::snapshot::update(hosts, &old.zypper, cx, &mut changes, &mut errors);
    let aurora = crate::aurora::update(hosts, &old.aurora, true, cx, &mut changes, &mut errors);
    Update { lock: Lock { zypper, aurora, ..old.clone() }, changes, errors }
}

/// Re-resolve `only` (every package and Tumbleweed snapshot when empty), keep the other entries,
/// and drop entries no host declares any more. An Aurora host's pin moves with [`snapshots`] alone.
pub fn update(hosts: &[Host], old: &Lock, only: &[String], cx: &Cx) -> Result<Update> {
    // Keyed by name and source: hosts may take one name from different sources.
    let mut decls: BTreeMap<(String, String), Decl> = BTreeMap::new();
    let mut errors = Vec::new();
    for host in hosts {
        let age = host
            .release_age
            .as_deref()
            .map(parse_age)
            .transpose()
            .map_err(|e| anyhow::anyhow!("host {}: {e}", host.name))?;
        for r in host.declared() {
            let Resource::Pkg(p) = r else { continue };
            let repos = match p.source {
                Source::Pacman(_) => PacmanRepos::of(host),
                _ if host.is_aurora() && (crate::fex::concerns(&p.source) || p.fex) => PacmanRepos::Aurora,
                _ => PacmanRepos::Arch,
            };
            let d = decls
                .entry((p.name.clone(), p.source.to_string()))
                .or_insert_with(|| Decl { variants: vec![], age: None });
            let i =
                match d.variants.iter().position(|(v, r, _)| {
                    v.source == p.source && v.version == p.version && v.fex == p.fex && *r == repos
                }) {
                    Some(i) => i,
                    None => {
                        d.variants.push((p.clone(), repos, BTreeSet::new()));
                        d.variants.len() - 1
                    }
                };
            if p.channel == Channel::Bleeding {
                d.variants[i].0.channel = Channel::Bleeding;
            }
            d.variants[i].2.insert(host.platform.clone());
            d.age = d.age.max(age);
        }
    }
    for name in only {
        if !decls.keys().any(|(n, _)| n == name) {
            bail!("no host declares a package named `{name}`");
        }
    }

    cx.known.lock().unwrap().extend(crate::fex::known(old));
    let mut lock = Lock { pkg: vec![], ..old.clone() };
    let mut changes = Vec::new();
    let wanted = decls.keys().filter(|(n, _)| only.is_empty() || only.contains(n)).count() as u64;
    activity::phase(activity::Phase::Resolving, None);
    if only.is_empty() {
        activity::progress(0, wanted, Unit::Packages, Some("snapshots".into()), vec![]);
        lock.zypper = crate::snapshot::update(hosts, &old.zypper, cx, &mut changes, &mut errors);
        lock.aurora = crate::aurora::update(hosts, &old.aurora, false, cx, &mut changes, &mut errors);
    }
    let mut resolved = 0;
    for gone in old.pkg.iter().filter(|p| !decls.contains_key(&(p.name.clone(), p.source.clone()))) {
        changes.push(format!("- {} {}", gone.name, label(gone)));
    }
    for ((name, source), d) in &decls {
        let before = old.pkg(name, source);
        if !only.is_empty() && !only.contains(name) {
            if let Some(b) = before {
                lock.upsert(b.clone());
            }
            continue;
        }
        activity::progress(resolved, wanted, Unit::Packages, Some(name.clone()), vec![format!("pkg:{name}")]);
        resolved += 1;
        match resolve_decl(d, cx) {
            Ok(mut new) => {
                keep_cache(before, &mut new);
                if let Some(line) = describe(before, &new) {
                    changes.push(line + &fex_move(before, &new));
                }
                lock.upsert(new);
            }
            Err(e) => {
                errors.push(format!("{e:#}"));
                if let Some(b) = before {
                    lock.upsert(b.clone());
                }
            }
        }
    }
    activity::progress(resolved, wanted, Unit::Packages, None, vec![]);
    Ok(Update { lock, changes, errors })
}

fn resolve_decl(d: &Decl, cx: &Cx) -> Result<LockedPkg> {
    let bleeding = d.variants.iter().any(|(p, _, _)| p.channel == Channel::Bleeding);
    let mut merged: Option<LockedPkg> = None;
    for (pkg, repos, platforms) in &d.variants {
        let mut pkg = pkg.clone();
        if bleeding {
            pkg.channel = Channel::Bleeding;
        }
        let platforms: Vec<String> = platforms.iter().cloned().collect();
        let new = resolve_from(&pkg, &platforms, d.age, repos, cx)?;
        match &mut merged {
            None => merged = Some(new),
            // An Aurora host's pacman packages lock by name, beside another host's locked version.
            Some(m) if new.version.is_none() && new.artifacts.is_empty() && m.rev == new.rev => {}
            Some(m) if m.version.is_none() && m.artifacts.is_empty() && m.rev == new.rev => *m = new,
            Some(m) if m.version != new.version || m.rev != new.rev => bail!(
                "{} ({}): hosts lock it at {} and {}; declare one version",
                new.name,
                new.source,
                label(m),
                label(&new)
            ),
            Some(m) => m.artifacts.extend(new.artifacts),
        }
    }
    Ok(merged.expect("a declaration has at least one variant"))
}

/// CI-built artifacts stay valid while the commit and the patches are the same, so a plain
/// `fspec update` does not throw away what `fspec update --cache` recorded.
fn keep_cache(before: Option<&LockedPkg>, new: &mut LockedPkg) {
    let Some(old) = before else { return };
    if old.rev.is_some() && old.rev == new.rev && old.patches == new.patches && old.source == new.source {
        for (platform, artifact) in &old.artifacts {
            if artifact.oci.is_some() {
                new.artifacts.entry(platform.clone()).or_insert_with(|| artifact.clone());
            }
        }
    }
}

fn label(p: &LockedPkg) -> String {
    let short = |s: &str| s.chars().take(12).collect::<String>();
    p.version
        .clone()
        .or_else(|| p.rev.as_deref().map(short))
        .or_else(|| p.artifacts.values().find_map(|a| a.commit.as_deref().map(short)))
        .unwrap_or_else(|| "(unpinned)".into())
}

/// Why a package starts to run its x86_64 build on Aurora, or that it stopped.
fn fex_move(before: Option<&LockedPkg>, new: &LockedPkg) -> String {
    let fex = |p: &LockedPkg| p.artifacts.get(fspec_core::fex::KEY).map(|a| a.fex.clone().unwrap_or_default());
    match (before.and_then(fex), fex(new)) {
        (None, Some(why)) => format!(", x86_64 under FEX: {why}"),
        (Some(_), None) => ", now its ARM build instead of x86_64 under FEX".into(),
        _ => String::new(),
    }
}

fn describe(before: Option<&LockedPkg>, new: &LockedPkg) -> Option<String> {
    let Some(b) = before else { return Some(format!("+ {} {}", new.name, label(new))) };
    if b == new {
        return None;
    }
    if b.source != new.source {
        return Some(format!("{} {} -> {}", new.name, b.source, new.source));
    }
    if label(b) != label(new) {
        return Some(format!("{} {} -> {}", new.name, label(b), label(new)));
    }
    Some(format!("{} {} (artifacts changed)", new.name, label(new)))
}
