//! Turns a package declaration into a [`LockedPkg`]: exact version, URL and hash per platform.
//! Resolvers are the only code that talks to registries; apply installs from the lock alone.

mod age;
pub mod appstream;
mod aqua;
pub mod aur;
pub mod aurora;
mod cargo;
pub mod catalog;
mod distro;
mod fex;
pub use distro::PacmanRepos;
mod git;
mod github;
mod hash;
pub mod mac;
mod npm;
pub mod pacman;
mod python;
mod service;
mod snapshot;
pub mod update;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Result, anyhow};
use fspec_core::facts::Facts;
use fspec_core::fetch::Fetch;
use fspec_core::lock::{Artifact, Lock, LockedPkg};
use fspec_core::resource::{Channel, DistroPkgs, Host, Pkg, Source};
use fspec_core::runner::Runner;

pub use age::parse_age;

/// What resolvers read the world through.
pub struct Cx<'a> {
    pub fetch: &'a dyn Fetch,
    pub runner: &'a dyn Runner,
    /// Platform and distro of the machine running the update; only it can ask a package manager.
    pub local: (String, String),
    /// Unix seconds, the reference point for release-age cutoffs.
    pub now: i64,
    /// The directory holding `spec.star`, where a package's patch files are read for the lock's
    /// `patches` hash.
    pub spec_dir: PathBuf,
    pub(crate) registry: OnceLock<aqua::Registry>,
    /// Every name in an Aurora host's pacman repos, read once per update, or why it could not be.
    pub(crate) aurora: OnceLock<Result<distro::Offers, String>>,
    /// What each artifact an Aurora host may run was built for: read by this update, or recorded in
    /// the lock it started from.
    pub(crate) known: Mutex<BTreeMap<fex::Read, fspec_store::fex::Machine>>,
    /// The GitHub releases this update resolved to.
    pub(crate) releases: Mutex<Vec<github::Release>>,
    pub(crate) repos: Mutex<BTreeMap<String, Arc<distro::Offers>>>,
    /// This machine's pacman repos, once a full upgrade of it is what the update is for.
    pub(crate) staged: OnceLock<pacman::Staged>,
    /// The commit of each AUR package base a review fixed; `None` takes the newest.
    pub aur_pins: Option<BTreeMap<String, String>>,
    /// The newest commit of each AUR package base, asked once: two packages, or two kinds of host,
    /// that need one base build the same files.
    pub(crate) aur_heads: Mutex<BTreeMap<String, String>>,
    /// What this update would build from the AUR, by package name and source.
    pub(crate) aur_builds: Mutex<BTreeMap<(String, String), Vec<aur::Build>>>,
    pub(crate) aur_ask: Option<aur::Ask<'a>>,
    /// The catalogs an unresolved name is searched in for suggestions; `None` suggests nothing.
    pub catalog: Option<catalog::Catalog>,
}

impl<'a> Cx<'a> {
    pub fn new(fetch: &'a dyn Fetch, runner: &'a dyn Runner) -> Cx<'a> {
        Cx {
            fetch,
            runner,
            local: Facts::probe_local(),
            now: age::now(),
            spec_dir: PathBuf::new(),
            registry: OnceLock::new(),
            aurora: OnceLock::new(),
            known: Mutex::default(),
            releases: Mutex::default(),
            repos: Mutex::default(),
            staged: OnceLock::new(),
            aur_heads: Mutex::default(),
            aur_pins: None,
            aur_builds: Mutex::default(),
            aur_ask: None,
            catalog: None,
        }
    }

    pub fn with_spec_dir(mut self, dir: impl Into<PathBuf>) -> Cx<'a> {
        self.spec_dir = dir.into();
        self
    }

    /// Resolve the AUR packages of an approved review, at its commits and no others.
    pub fn with_aur_pins(mut self, pins: Option<BTreeMap<String, String>>) -> Cx<'a> {
        self.aur_pins = pins;
        self
    }

    pub fn with_aur_ask(mut self, ask: aur::Ask<'a>) -> Cx<'a> {
        self.aur_ask = Some(ask);
        self
    }

    /// This machine's pacman repos as they are now. `host` is this machine.
    pub fn stage(&self, host: &Host, lock: &Lock) -> Result<&pacman::Staged> {
        if let Some(staged) = self.staged.get() {
            return Ok(staged);
        }
        let new = pacman::Staged::fetch(host, lock, self)?;
        Ok(self.staged.get_or_init(|| new))
    }

    pub fn with_catalog(mut self, catalog: catalog::Catalog) -> Cx<'a> {
        self.catalog = Some(catalog);
        self
    }
}

/// Resolve `pkg` for every platform in `platforms` (`x86_64-linux`, ...). `min_age` is the
/// longest release-age delay among the hosts declaring the package; a bleeding package ignores it.
pub fn resolve(pkg: &Pkg, platforms: &[String], min_age: Option<i64>, cx: &Cx) -> Result<LockedPkg> {
    resolve_from(pkg, platforms, min_age, &PacmanRepos::Arch, cx)
}

/// [`resolve`] for hosts whose pacman packages come from `repos`. Those of an Aurora host also
/// take a package's x86_64 build where it has no ARM one.
pub fn resolve_from(
    pkg: &Pkg,
    platforms: &[String],
    min_age: Option<i64>,
    repos: &PacmanRepos,
    cx: &Cx,
) -> Result<LockedPkg> {
    let version = pkg.version.as_deref();
    let min_age = if pkg.channel == Channel::Bleeding || version.is_some() { None } else { min_age };
    let cutoff = min_age.map(|a| cx.now - a);
    let mut locked = LockedPkg {
        name: pkg.name.clone(),
        source: pkg.source.to_string(),
        version: None,
        rev: None,
        patches: None,
        parts: Default::default(),
        artifacts: Default::default(),
    };
    let ctx = || format!("resolving {} ({})", pkg.name, pkg.source);
    let pinnable = matches!(
        published(&pkg.source),
        Source::Aqua { .. }
            | Source::Github { .. }
            | Source::Npm { .. }
            | Source::Cargo { .. }
            | Source::Python
            | Source::Pypi { .. }
    );
    if version.is_some() && !pinnable {
        return Err(anyhow!(
            "{}: version = is supported for aqua, github, npm, cargo, python and pypi packages",
            ctx()
        ));
    }
    let result = match (repos, &pkg.source) {
        (PacmanRepos::Aurora { .. }, s) if fex::concerns(s) || pkg.fex => fex::resolve(pkg, cutoff, cx, &mut locked),
        _ => by_source(pkg, platforms, cutoff, repos, cx, &mut locked),
    };
    result.map_err(|e| match e.downcast_ref::<aqua::NotFound>().and_then(|nf| catalog::suggest(&nf.0, cx)) {
        Some(similar) => anyhow!("{}: {e:#}; {similar}", ctx()),
        None => anyhow!("{}: {e:#}", ctx()),
    })?;
    for (dest, part) in &pkg.parts {
        let Source::Url { url } = part else { return Err(anyhow!("{}: parts take url(...) sources", ctx())) };
        let hash = hash::sri(&cx.fetch.get(url).map_err(|e| anyhow!("{}: part {dest}: {e:#}", ctx()))?);
        locked.parts.insert(dest.clone(), Artifact { url: Some(url.clone()), hash: Some(hash), ..Default::default() });
    }
    if !pkg.patches.is_empty() {
        locked.patches =
            Some(fspec_core::patches::hash(&cx.spec_dir, &pkg.patches).map_err(|e| anyhow!("{}: {e:#}", ctx()))?);
    }
    Ok(locked)
}

/// Where a package is looked up: `pacman(file = ...)` installs with pacman what another source
/// publishes.
fn published(source: &Source) -> &Source {
    match source {
        Source::Pacman(DistroPkgs { file: Some(file), .. }) => file,
        other => other,
    }
}

fn by_source(
    pkg: &Pkg,
    platforms: &[String],
    cutoff: Option<i64>,
    repos: &PacmanRepos,
    cx: &Cx,
    out: &mut LockedPkg,
) -> Result<()> {
    let version = pkg.version.as_deref();
    match published(&pkg.source) {
        Source::Aqua { name } => aqua::resolve(name, &pkg.name, version, platforms, cutoff, cx, out),
        Source::Github { repo, asset, prerelease } => {
            github::resolve(repo, asset.as_deref(), *prerelease, version, platforms, cutoff, cx, out)
        }
        Source::Npm { name } => npm::resolve(name, version, cutoff, cx, out),
        Source::Cargo { name } => cargo::resolve(name, version, platforms, cutoff, cx, out),
        Source::Flatpak { id, remote, repo } => {
            service::flatpak(id.as_deref().unwrap_or(&pkg.name), remote, repo.as_deref(), platforms, cx, out)
        }
        // formulae.brew.sh knows only Homebrew's own taps; a third-party one installs what it has.
        Source::Brew { tap: Some(_), .. } => Ok(()),
        Source::Brew { name, cask, .. } => service::brew(name.as_deref().unwrap_or(&pkg.name), *cask, cx, out),
        Source::Git { url, rev, paths, .. } => git::resolve(url, rev, paths, cx, out),
        Source::Dnf(_) | Source::Pacman(_) | Source::Apt(_) | Source::Xbps(_) => {
            distro::resolve(&pkg.source, &pkg.name, platforms, repos, cx, out)
        }
        Source::Aur { name } => aur::resolve(name, platforms, repos, cx, out),
        // moss installs from a repository stream, not from package files, and rolls back through
        // its own states, so its packages lock by name only. zypper packages do too: the
        // host's pinned Tumbleweed snapshot fixes their versions.
        Source::Moss(_) | Source::Zypper(_) => Ok(()),
        Source::Python => python::resolve(version, platforms, cx, out),
        Source::Url { url } => python::url(url, cx, out),
        Source::Pypi { .. } => Err(anyhow!("pypi(...) packages belong in a dev.star, which fspec dev locks")),
        Source::Mac { from, appcast, ed_key } => match (from.as_deref(), appcast) {
            (None, Some(feed)) => mac::appcast(feed, ed_key.as_deref(), cutoff, cx, out),
            (Some(Source::Github { repo, asset, prerelease }), None) => {
                mac::github(repo, asset.as_deref(), *prerelease, platforms, cutoff, cx, out)
            }
            (Some(Source::Url { url }), None) => python::url(url, cx, out),
            _ => Err(anyhow!("mac() takes a github(...) or url(...) source, or an appcast")),
        },
    }
}
