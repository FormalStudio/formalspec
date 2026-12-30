//! The store backend: aqua, github, npm, cargo and nix packages unpack into
//! `<fspec root>/store/<hash8>-<name>-<version>/`, and each apply builds a generation of
//! symlinks into the store and switches `current` to it.

pub mod archive;
pub mod aur;
pub mod aurora;
mod dev;
pub mod fex;
pub mod gc;
mod generation;
mod npm;
mod oci;
mod patch;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use fspec_core::apply::Records;
use fspec_core::facts::{Init, Os};
use fspec_core::fetch::Fetch;
use fspec_core::icons::outdate_cache;
use fspec_core::journal::{Journal, copy_any, remove_any};
use fspec_core::lock::{Artifact, LockedPkg};
use fspec_core::par;
use fspec_core::resource::{Pkg, PkgMode, Scope, Source};
use fspec_core::runner::{Cmd, Runner};
use fspec_core::state::Entry;
use fspec_core::{Backend, Cx, Facts, Lock, Op, Phase, Resource, State};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use generation::{Generation, link_target, undo_create};

pub use archive::sri_sha256;
pub use dev::{Unpacked, unpack_for_project};

pub struct StoreBackend;

/// Pull a CI-built package by its locked OCI reference into `scratch` and unpack it into `dest`,
/// outside any apply: how a remote apply hands an older host the locked engine. A machine without
/// `oras`, such as one before its first apply, pulls with the one `lock` has for it.
pub fn pull_built(
    runner: &dyn Runner,
    fetch: &dyn Fetch,
    lock: &Lock,
    reference: &str,
    scratch: &Path,
    dest: &Path,
    name: &str,
) -> Result<()> {
    let oras = match oci::find(&search_path(), Path::new("/opt/fspec/current/bin")) {
        Some(oras) => Some(oras),
        // An artifact with a name like this one's is refused, so the pull leaves it alone.
        None => locked_oras(fetch, lock, &Facts::probe_local().0, &scratch.join(".oras"))?,
    };
    let body = oci::pull(runner, oras.as_deref().unwrap_or(oci::ORAS), reference, scratch)?;
    archive::unpack(&body, dest, name)
}

/// The `oras` that `lock` has a download of for `platform`, unpacked into `dest`.
fn locked_oras(fetch: &dyn Fetch, lock: &Lock, platform: &str, dest: &Path) -> Result<Option<String>> {
    let download = |l: &LockedPkg| {
        let artifact = l.artifacts.get(platform).or_else(|| l.artifacts.get("any"))?;
        Some((artifact.url.clone()?, artifact.hash.clone()?))
    };
    let Some((url, hash)) = lock.named(oci::ORAS).find_map(download) else { return Ok(None) };
    let body = fetch.get(&url)?;
    archive::verify(&body, &hash).with_context(|| format!("verifying {url}"))?;
    archive::unpack(&body, dest, oci::ORAS).with_context(|| format!("unpacking {url}"))?;
    Ok(discover(dest).get(oci::ORAS).map(|rel| dest.join(rel).display().to_string()))
}

/// Unpack a package archive `fspec build` wrote into `dest`.
pub fn unpack_built(archive: &Path, dest: &Path, name: &str) -> Result<()> {
    let body = std::fs::read(archive).with_context(|| format!("reading {}", archive.display()))?;
    archive::unpack(&body, dest, name)
}

/// What the state file keeps per package. `locked` is the lock entry as applied, which lets a
/// rollback rebuild the lock of an old generation.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Installed {
    /// Relative to the fspec root.
    store: String,
    version: String,
    /// What changed when the lock moved, such as the artifact hash.
    id: String,
    /// Executable name to path inside `store`.
    bins: BTreeMap<String, String>,
    /// Path under `/usr/local/share` to the path inside `store` it links to.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    share: BTreeMap<String, String>,
    /// Path under `/etc` to the path inside `store` it links to.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    etc: BTreeMap<String, String>,
    /// App bundles inside `store`, each cloned to /Applications/<its file name>.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    apps: Vec<String>,
    locked: LockedPkg,
}

impl Installed {
    fn from_record(record: &Map<String, Value>) -> Option<Installed> {
        serde_json::from_value(Value::Object(record.clone())).ok()
    }

    fn to_record(&self) -> Map<String, Value> {
        match serde_json::to_value(self) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        }
    }

    fn exists(&self, root: &Path) -> bool {
        root.join(&self.store).exists()
    }
}

/// The lock of the generation whose state is `state`, rebuilt from what each apply recorded.
pub fn lock_from_state(state: &State) -> Lock {
    let mut lock = Lock::default();
    for entry in state.entries.values() {
        if let Some(inst) = Installed::from_record(&entry.record) {
            lock.upsert(inst.locked);
        }
    }
    lock
}

/// What the lock says to install for a package on this host.
struct Target<'a> {
    locked: &'a LockedPkg,
    version: String,
    id: String,
    origin: Origin<'a>,
    dirname: String,
    artifact: &'a Artifact,
}

/// Where an archive comes from. A CI build and a build here are already patched; a download is
/// patched here.
enum Origin<'a> {
    Url {
        url: &'a str,
        hash: &'a str,
    },
    Oci {
        reference: &'a str,
    },
    /// A `git(...)` package CI has no artifact for: built on the host's builders, else here.
    Build {
        url: &'a str,
        rev: &'a str,
    },
}

/// The artifact of a package built on a builder or here, which the lock has no entry for.
static BUILT: std::sync::LazyLock<Artifact> = std::sync::LazyLock::new(Artifact::default);

fn target<'a>(cx: &'a Cx, p: &'a Pkg) -> Result<Target<'a>> {
    let missing = || format!("pkg {} is not in fspec.lock, run fspec update", p.name);
    let locked = cx.lock.pkg(&p.name, &p.source.to_string()).with_context(missing)?;
    let version = locked.version.clone().or_else(|| locked.rev.clone()).unwrap_or_else(|| "unversioned".into());
    fspec_core::patches::check(cx.spec_dir, &p.patches, locked.patches.as_deref())
        .with_context(|| format!("pkg {}", p.name))?;
    let platform = cx.facts.platform();
    let found = locked.artifact(cx.facts);
    if let Source::Git { url, .. } = &p.source {
        let rev = locked.rev.as_deref().with_context(|| format!("pkg {} has no rev in fspec.lock", p.name))?;
        // The recipe is part of what was built: a changed `build` or image builds anew. The cache
        // holds the same build, so a host that compiled it before CI pushed keeps its copy.
        let id = fspec_build::identity(p, url, rev, locked.patches.as_deref())?;
        let key = fspec_build::key(&id);
        let version = rev.chars().take(12).collect::<String>();
        let dirname = format!("{key}-{}-{version}", p.name);
        // A CI artifact recorded for another recipe is not this build.
        let cached = found.filter(|a| a.build.as_deref() == Some(key.as_str()));
        let (origin, artifact) = match cached.and_then(|a| a.oci.as_deref().map(|r| (r, a))) {
            Some((reference, a)) => (Origin::Oci { reference }, a),
            None => (Origin::Build { url, rev }, found.unwrap_or(&BUILT)),
        };
        return Ok(Target { locked, version, id, origin, dirname, artifact });
    }
    let artifact = found
        .with_context(|| format!("pkg {} has no artifact for {platform} in fspec.lock, run fspec update", p.name))?;
    if let Some(reference) = artifact.oci.as_deref() {
        let version = version.chars().take(12).collect::<String>();
        let dirname = format!("{}-{}-{version}", archive::hash8(reference), p.name);
        return Ok(Target {
            locked,
            version,
            id: reference.into(),
            origin: Origin::Oci { reference },
            dirname,
            artifact,
        });
    }
    let (Some(url), Some(hash)) = (artifact.url.as_deref(), artifact.hash.as_deref()) else {
        bail!(
            "pkg {} needs a url and a hash, or an oci reference, for {platform} in fspec.lock, run fspec update",
            p.name
        );
    };
    let mut identity = match &locked.patches {
        Some(patches) => format!("{hash}+{patches}"),
        None => hash.to_string(),
    };
    for (dest, part) in &p.parts {
        identity = format!("{identity}+{dest}={}", locked_part(p, locked, artifact, dest, part)?.1);
    }
    if !p.build.is_empty() {
        identity = format!("{identity}+{}", archive::hash8(&serde_json::to_string(&p.build)?));
    }
    // The launchers are part of the tree, so its x86_64 build under FEX is another tree.
    if artifact.fex.is_some() {
        identity = format!("{identity}+{}", fex::launchers(p, artifact));
    }
    let dirname = format!("{}-{}-{version}", archive::hash8(&identity), p.name);
    Ok(Target { locked, version, id: identity, origin: Origin::Url { url, hash }, dirname, artifact })
}

/// A self_managed package keeps whatever it has once installed.
fn keeps_installed(cx: &Cx, current: Option<&Entry>, p: &Pkg) -> Option<Installed> {
    if p.mode != PkgMode::SelfManaged {
        return None;
    }
    let Entry { resource: Resource::Pkg(old), record, .. } = current? else { return None };
    let inst = Installed::from_record(record)?;
    (old.source == p.source && inst.exists(&cx.paths.fspec_root())).then_some(inst)
}

fn is_oras(p: &Pkg) -> bool {
    p.name == oci::ORAS || p.bins.iter().any(|b| b == oci::ORAS)
}

/// The `oras` to pull with: the one this apply installs, in the store or still in `staging`, else
/// the one the host has.
fn oras(cx: &Cx, ops: &[Op], staging: &Path) -> Result<Option<String>> {
    for op in ops.iter().filter(|o| !o.is_removal()) {
        let p = pkg_of(op)?;
        if !is_oras(p) || keeps_installed(cx, op.current.as_ref(), p).is_some() {
            continue;
        }
        let Target { dirname, artifact, .. } = target(cx, p)?;
        let trees = [cx.paths.fspec_root(), staging.to_path_buf()].map(|d| d.join("store").join(&dirname));
        let Some(tree) = trees.into_iter().find(|t| t.is_dir()) else { continue };
        if let Some(rel) = bins_of(p, artifact, &tree)?.get(oci::ORAS) {
            return Ok(Some(tree.join(rel).display().to_string()));
        }
    }
    Ok(oci::find(&search_path(), &cx.paths.fspec_root().join("current/bin")))
}

fn pkg_of(op: &Op) -> Result<&Pkg> {
    match op.resource() {
        Resource::Pkg(p) => Ok(p),
        other => bail!("the store backend got {}", other.key()),
    }
}

impl Backend for StoreBackend {
    fn name(&self) -> &'static str {
        "store"
    }

    fn handles(&self, _cx: &Cx, r: &Resource) -> bool {
        let Resource::Pkg(p) = r else { return false };
        matches!(
            p.source,
            Source::Aqua { .. }
                | Source::Github { .. }
                | Source::Npm { .. }
                | Source::Cargo { .. }
                | Source::Git { .. }
                | Source::Url { .. }
                | Source::Python
        )
    }

    fn phase(&self) -> Phase {
        Phase::Store
    }

    fn check(&self, cx: &Cx, r: &Resource) -> Result<()> {
        let Resource::Pkg(p) = r else { return Ok(()) };
        if let Source::Git { deps, image, .. } = &p.source {
            match (image, cx.facts.os) {
                (Some(_), Os::Darwin) => {
                    bail!("git(image = ...) builds in a Linux container; on macOS deps install with brew")
                }
                (None, Os::Linux) if !deps.is_empty() => {
                    bail!("git(deps = ...) needs image = ... to install them into")
                }
                _ => {}
            }
        }
        if !p.build.is_empty() && !matches!(p.source, Source::Git { .. } | Source::Url { .. } | Source::Github { .. }) {
            bail!("build runs for git(...), url(...) and github(...) packages only");
        }
        if !p.share.is_empty() && cx.facts.os != Os::Linux {
            bail!("share links into /usr/local/share, which only Linux searches");
        }
        if !p.apps.is_empty() && cx.facts.os != Os::Darwin {
            bail!("apps go in /Applications, which only macOS has");
        }
        let normal = |s: &str| Path::new(s).components().all(|c| matches!(c, Component::Normal(_)));
        for app in &p.apps {
            if !normal(app) || !app.ends_with(".app") {
                bail!("apps: `{app}` must be the path of a .app bundle inside the package");
            }
        }
        for (dest, rel) in &p.share {
            if !normal(dest) || Path::new(dest).components().count() < 2 {
                bail!("share: `{dest}` must name an entry inside a directory of /usr/local/share, like icons/<theme>");
            }
            if rel != "." && !normal(rel) {
                bail!("share: `{rel}` must be a path inside the package, or `.`");
            }
        }
        if !p.etc.is_empty() && cx.facts.os != Os::Linux {
            bail!("etc links into /etc for Linux services; on macOS use file(..., target = ...)");
        }
        for (dest, rel) in &p.etc {
            if !normal(dest) || !normal(rel) {
                bail!("etc: `{dest}` and `{rel}` must be paths under /etc and inside the package");
            }
        }
        if !p.parts.is_empty() && matches!(p.source, Source::Git { .. }) {
            bail!("parts unpack beside a downloaded archive; a {} package has none", p.source.kind());
        }
        for (dest, part) in &p.parts {
            if !normal(dest) || !matches!(part, Source::Url { .. }) {
                bail!("parts: `{dest}` must be a path inside the package and take a url(...) source");
            }
        }
        let Err(e) = target(cx, p) else { return Ok(()) };
        // What is installed and stays as it is needs nothing from the lock.
        let state = State::load(&cx.state_dir().join("state.json"))?;
        let entry = state.entries.get(&r.key());
        let stays = match entry {
            Some(entry) => entry.resource == *r && self.drift(cx, entry)?.is_empty(),
            None => false,
        };
        if stays || keeps_installed(cx, entry, p).is_some() { Ok(()) } else { Err(e) }
    }

    /// The lock moved past the installed version (pinned only), or a link went missing.
    fn drift(&self, cx: &Cx, entry: &Entry) -> Result<Vec<String>> {
        let Resource::Pkg(p) = &entry.resource else { return Ok(vec![]) };
        let root = cx.paths.fspec_root();
        let Some(inst) = Installed::from_record(&entry.record) else { return Ok(vec!["no install recorded".into()]) };
        let mut notes = Vec::new();
        if p.mode == PkgMode::Pinned {
            let locked = cx.lock.pkg(&p.name, &p.source.to_string()).and_then(|l| l.patches.as_deref());
            if let Err(e) = fspec_core::patches::check(cx.spec_dir, &p.patches, locked) {
                notes.push(e.to_string());
            } else if let Ok(t) = target(cx, p)
                && t.id != inst.id
            {
                notes.push(format!("locked {} (installed {})", t.version, inst.version));
            }
        }
        if !inst.exists(&root) {
            notes.push(format!("{} is missing from the store", inst.store));
        }
        let broken: Vec<_> =
            inst.bins.keys().filter(|b| fs::metadata(root.join("current/bin").join(b)).is_err()).cloned().collect();
        if !broken.is_empty() {
            notes.push(format!("not linked in current: {}", broken.join(", ")));
        }
        for (base, links) in [(SHARE, &inst.share), (ETC, &inst.etc)] {
            let missing: Vec<_> = links.keys().filter(|d| !is_link(&under(cx, base, d))).cloned().collect();
            if !missing.is_empty() {
                notes.push(format!("not linked in {base}: {}", missing.join(", ")));
            }
        }
        let missing: Vec<_> = inst.apps.iter().map(|a| app_name(a)).filter(|n| !app_path(cx, n).is_dir()).collect();
        if !missing.is_empty() {
            notes.push(format!("not in /Applications: {}", missing.join(", ")));
        }
        Ok(notes)
    }

    /// Downloads and registry pulls wait on the network, so they run at once, each into its own
    /// staging directory. Builds run after them, one at a time: each takes the whole machine
    /// and shares the build cache. An `oras` comes before all of them, for the pulls.
    fn prepare(&self, cx: &Cx, ops: &[Op], staging: &Path) -> Result<()> {
        let root = cx.paths.fspec_root();
        let mut archives = Vec::new();
        for op in ops.iter().filter(|o| !o.is_removal()) {
            let p = pkg_of(op)?;
            if keeps_installed(cx, op.current.as_ref(), p).is_some() {
                continue;
            }
            let Target { origin, dirname, artifact, .. } = target(cx, p)?;
            if root.join("store").join(&dirname).exists()
                || !p.build.is_empty() && artifact.fex.is_some() && !fex::ready(cx)
            {
                continue;
            }
            archives.push((p, origin, dirname, artifact));
        }
        let stage = |(p, origin, dirname, artifact): &(&Pkg, Origin, String, &Artifact)| -> Result<()> {
            let tool = oras(cx, ops, staging)?;
            let waits = match origin {
                Origin::Oci { .. } => tool.is_none(),
                _ => missing_tool(p, origin, &search_path(), npm::NODE_HOMES).is_some(),
            };
            if waits {
                return Ok(());
            }
            let staged = staging.join("store").join(dirname);
            unpack_into(cx, p, origin, tool.as_deref(), dirname, &staged, staging)?;
            fex::finish(cx, p, artifact, dirname, &staged)?;
            // A wrong `bins`, `links` or `share` fails here, before an earlier phase has
            // installed the distro's packages that a rollback would then remove again.
            bins_of(p, artifact, &staged)
                .and_then(|bins| check_tree(p, &bins, &staged))
                .with_context(|| format!("checking {}", p.name))
        };
        let (first, rest): (Vec<_>, Vec<_>) = archives.into_iter().partition(|(p, ..)| is_oras(p));
        first.iter().try_for_each(stage)?;
        let (builds, fetches): (Vec<_>, Vec<_>) =
            rest.into_iter().partition(|(_, origin, _, _)| matches!(origin, Origin::Build { .. }));
        par::try_map(&fetches, stage)?;
        builds.iter().try_for_each(stage)
    }

    fn commit(&self, cx: &Cx, ops: &[Op], staging: &Path, journal: &mut Journal) -> Result<Records> {
        let root = cx.paths.fspec_root();
        fs::create_dir_all(root.join("store")).with_context(|| format!("creating {}", root.display()))?;
        let generation = Generation::open(&root, cx.generation, journal)?;
        let mut records = Records::new();
        let mut reload_units = false;
        let mut reload_bus = false;
        let mut reload_session_buses = false;
        for op in ops {
            let p = pkg_of(op)?;
            let before = op.current.as_ref().and_then(|e| Installed::from_record(&e.record));
            if let Some(before) = &before {
                for name in before.bins.keys() {
                    generation.unlink(name)?;
                }
                for dest in before.share.keys() {
                    unshare(cx, SHARE, dest, journal)?;
                    reload_session_buses |= dest.starts_with(SESSION_SERVICES);
                }
                for dest in before.etc.keys() {
                    unshare(cx, ETC, dest, journal)?;
                    reload_units |= dest.starts_with("systemd/");
                    reload_bus |= dest.starts_with("dbus-1/");
                }
                for app in &before.apps {
                    let at = app_path(cx, app_name(app));
                    journal.backup(&at)?;
                    remove_any(&at)?;
                }
                generation.unlink_pkg(&p.name)?;
            }
            if op.is_removal() {
                continue;
            }
            let inst = match keeps_installed(cx, op.current.as_ref(), p) {
                // A self-managed package keeps its tree, not the apps an older spec listed.
                Some(kept) => Installed { apps: p.apps.clone(), ..kept },
                None => match install(cx, p, ops, staging, journal) {
                    Ok(inst) => inst,
                    Err(e) => match awaited_tool(cx, op, p).filter(|t| fspec_core::runner::not_found(&e, t)) {
                        Some(tool) => {
                            let why = format!("{tool} is not installed yet, the next apply installs {}", p.name);
                            records.insert(op.key.clone(), fspec_core::apply::deferred(why));
                            continue;
                        }
                        None => return Err(e.context(format!("installing {}", p.name))),
                    },
                },
            };
            for (name, rel) in &inst.bins {
                generation.link(name, &link_target(&inst.store, rel))?;
            }
            generation.link_pkg(&p.name, &link_target(&inst.store, ""))?;
            for (dest, rel) in &inst.share {
                share(cx, SHARE, dest, &live_path(&inst.store, rel), journal)?;
            }
            for (dest, rel) in &inst.etc {
                share(cx, ETC, dest, &live_path(&inst.store, rel), journal)?;
            }
            reload_units |= inst.etc.keys().any(|d| d.starts_with("systemd/"));
            reload_bus |= inst.etc.keys().any(|d| d.starts_with("dbus-1/"));
            reload_session_buses |= inst.share.keys().any(|d| d.starts_with(SESSION_SERVICES));
            for app in &inst.apps {
                place_app(cx, &root, &inst.store, app, journal)?;
            }
            records.insert(op.key.clone(), inst.to_record());
        }
        generation.switch(journal)?;
        // A unit linked under /etc/systemd is enabled by the services phase, after this one.
        if reload_units && cx.facts.init == Init::Systemd {
            let reload = Cmd::new("systemctl").arg("daemon-reload");
            journal.record(fspec_core::journal::Undo::Run { cmd: reload.clone() })?;
            cx.runner.check(&reload)?;
        }
        // dbus-broker does not watch its policy directories, so a service the services phase starts
        // would be refused the bus name its new policy grants.
        if reload_bus && cx.facts.init == Init::Systemd {
            let reload = Cmd::new("systemctl").args(["reload", "dbus.service"]);
            journal.record(fspec_core::journal::Undo::Run { cmd: reload.clone() })?;
            cx.runner.check(&reload)?;
        }
        if reload_session_buses && cx.facts.init == Init::Systemd {
            reload_session_buses_of_users(cx, journal)?;
        }
        Ok(records)
    }
}

const SESSION_SERVICES: &str = "dbus-1/services/";

/// A user's session bus reads its service directories only when it starts, and a lingering user
/// manager keeps it running across logins, so a service shared into them stays unactivatable (a
/// portal backend its frontend then never reaches) until each bus is told to reload.
fn reload_session_buses_of_users(cx: &Cx, journal: &mut Journal) -> Result<()> {
    #[derive(Deserialize)]
    struct User {
        user: String,
    }
    let out = cx.runner.check(&Cmd::new("loginctl").args(["list-users", "--json=short"]))?;
    let users: Vec<User> = serde_json::from_str(&out.stdout).context("parsing `loginctl list-users`")?;
    for u in users {
        let machine = format!("{}@", u.user);
        let reload = Cmd::new("busctl").args(["--user", "-M", &machine, "call"]).args([
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "ReloadConfig",
        ]);
        journal.record(fspec_core::journal::Undo::Run { cmd: reload.clone() })?;
        // A user whose manager runs no session bus has nothing to reload.
        cx.runner.run(&reload)?;
    }
    Ok(())
}

/// Download (or pull) a package's locked artifact, verify it and unpack it into `dest`, patched
/// and, for npm, installed. `scratch` holds downloads on the way.
/// The tool `unpack_into` runs for `p`, when `path` (and, for npm, a Homebrew keg) has none. The
/// build then waits for commit, which runs after the Packages phase that may install it.
fn missing_tool(p: &Pkg, origin: &Origin, path: &str, kegs: &[&str]) -> Option<&'static str> {
    let tool = match (origin, &p.source) {
        (Origin::Oci { .. }, _) => "oras",
        (_, Source::Npm { .. }) => return npm::find(path, kegs).is_none().then_some("npm"),
        _ => return None,
    };
    (!std::env::split_paths(path).any(|d| d.join(tool).is_file())).then_some(tool)
}

fn search_path() -> String {
    std::env::var("PATH").unwrap_or_default()
}

/// The tool a package new to a Mac is still waiting for. Homebrew installs in the user scope,
/// which runs after this one, so the first apply of a new Mac reaches the store with no npm or
/// oras yet. Only an install that failed to start that tool waits; any other failure stands.
fn awaited_tool(cx: &Cx, op: &Op, p: &Pkg) -> Option<&'static str> {
    if cx.facts.os != Os::Darwin || cx.scope != Scope::System || op.current.is_some() {
        return None;
    }
    let origin = target(cx, p).ok()?.origin;
    missing_tool(p, &origin, &search_path(), npm::NODE_HOMES)
}

/// A disk image mounts through hdiutil; everything else unpacks in process.
fn unpack(cx: &Cx, body: &[u8], dest: &Path, name: &str) -> Result<()> {
    if archive::is_dmg(body) {
        return archive::undmg(cx.runner, body, dest);
    }
    archive::unpack(body, dest, name)
}

fn unpack_into(
    cx: &Cx,
    p: &Pkg,
    origin: &Origin,
    oras: Option<&str>,
    dirname: &str,
    dest: &Path,
    scratch: &Path,
) -> Result<()> {
    match origin {
        Origin::Build { url, rev } => {
            let (platform, out) = (cx.facts.platform(), scratch.join("build").join(dirname));
            let cache = match cx.build_cache {
                Some(c) => c.to_path_buf(),
                None => fspec_build::cache_root()?,
            };
            let job = fspec_build::Job {
                pkg: p,
                url,
                rev,
                platform: &platform,
                spec_dir: cx.spec_dir,
                out: &out,
                cache: &cache,
            };
            let built = fspec_build::builders::build_anywhere(cx.runner, cx.builders, &job)
                .with_context(|| format!("building {}", p.name))?;
            let body = fs::read(&built)?;
            unpack(cx, &body, dest, &p.name).with_context(|| format!("unpacking {}", built.display()))?;
        }
        Origin::Oci { reference } => {
            let scratch = scratch.join("oci").join(dirname);
            let body = oci::pull(cx.runner, oras.unwrap_or(oci::ORAS), reference, &scratch)
                .with_context(|| format!("pulling {reference}"))?;
            unpack(cx, &body, dest, &p.name).with_context(|| format!("unpacking {reference}"))?;
        }
        Origin::Url { url, hash } => {
            let body = cx.fetch.get(url)?;
            archive::verify(&body, hash).with_context(|| format!("verifying {url}"))?;
            match &p.source {
                // A file that is neither an archive nor an ELF executable (an AppImage is one)
                // keeps its own name and is data, not a command.
                Source::Url { .. } if !archive::is_archive(&body) && !archive::is_elf(&body) => {
                    let name = url.rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or(&p.name);
                    fs::create_dir_all(dest)?;
                    fs::write(dest.join(name), &body)?;
                }
                _ => unpack(cx, &body, dest, &p.name).with_context(|| format!("unpacking {url}"))?,
            }
            unpack_parts(cx, p, dest)?;
            if let Source::Npm { name } = &p.source {
                let tarball = scratch.join("dl").join(format!("{dirname}.tgz"));
                fs::create_dir_all(tarball.parent().context("tarball has a parent")?)?;
                fs::write(&tarball, &body)?;
                npm::finish(cx.runner, dest, &tarball, name)?;
            }
            if !p.patches.is_empty() {
                let tree = patch_root(dest, &p.source);
                patch::apply_all(&tree, cx.spec_dir, &p.patches).with_context(|| format!("patching {}", p.name))?;
            }
            if !p.build.is_empty() {
                build_download(cx, p, dest, &scratch.join("src").join(dirname))?;
            }
        }
    }
    Ok(())
}

/// A url(...) or github(...) package's `build`: the command reads the unpacked download from `FSPEC_SRC` and
/// installs the package into `FSPEC_OUT`. It runs on the host, at each install.
fn build_download(cx: &Cx, p: &Pkg, dest: &Path, src: &Path) -> Result<()> {
    if src.exists() {
        fs::remove_dir_all(src)?;
    }
    fs::create_dir_all(src.parent().context("the source dir has a parent")?)?;
    fs::rename(dest, src)?;
    fs::create_dir_all(dest)?;
    let (program, args) = p.build.split_first().context("build has a command")?;
    let fex = cx.facts.is_aurora()
        && cx.lock.pkg(&p.name, &p.source.to_string()).is_some_and(|l| l.artifacts.contains_key(fspec_core::fex::KEY));
    let cmd = match fex {
        // The build may run what it was given: `./app.AppImage --appimage-extract`.
        true => Cmd::new(fspec_core::fex::USERPAGES).args(["4k", program]),
        false => Cmd::new(program),
    };
    let cmd = cmd.args(args).env("FSPEC_SRC", src.display().to_string()).env("FSPEC_OUT", dest.display().to_string());
    let built = cx.runner.check(&cmd).with_context(|| format!("building {}", p.name));
    fs::remove_dir_all(src)?;
    built.map(drop)
}

/// Each of `p.parts` at its locked url and hash, unpacked into its path under the package root.
fn unpack_parts(cx: &Cx, p: &Pkg, dest: &Path) -> Result<()> {
    if p.parts.is_empty() {
        return Ok(());
    }
    let root = patch_root(dest, &p.source);
    let locked = cx.lock.pkg(&p.name, &p.source.to_string()).context("the package is not in fspec.lock")?;
    let artifact = locked.artifact(cx.facts).context("fspec.lock has no artifact for this platform")?;
    for (rel, part) in &p.parts {
        let (url, hash) = locked_part(p, locked, artifact, rel, part)?;
        let body = cx.fetch.get(url)?;
        archive::verify(&body, hash).with_context(|| format!("verifying {url}"))?;
        unpack(cx, &body, &root.join(rel), &p.name).with_context(|| format!("unpacking {url} into {rel}"))?;
    }
    Ok(())
}

/// The url and hash of the part at `dest`, when the lock has it for the url the spec names:
/// `artifact`'s own build of it, else the declared one.
fn locked_part<'l>(
    p: &Pkg,
    locked: &'l LockedPkg,
    artifact: &'l Artifact,
    dest: &str,
    part: &Source,
) -> Result<(&'l str, &'l str)> {
    let Source::Url { url } = part else { bail!("pkg {}: parts take url(...) sources", p.name) };
    locked
        .parts
        .get(dest)
        .filter(|a| a.url.as_deref() == Some(url.as_str()))
        .map(|a| artifact.parts.get(dest).unwrap_or(a))
        .and_then(|a| Some((a.url.as_deref()?, a.hash.as_deref()?)))
        .with_context(|| format!("pkg {} has no hash for {url} in fspec.lock, run fspec update", p.name))
}

/// Where patch paths are relative to: the package directory inside an npm install or the single
/// top-level directory of an archive, else the unpacked root.
fn patch_root(dest: &Path, source: &Source) -> PathBuf {
    if let Source::Npm { name } = source {
        let installed = dest.join("node_modules").join(name);
        return if installed.is_dir() { installed } else { dest.join("package") };
    }
    let mut entries = fs::read_dir(dest).into_iter().flatten().flatten();
    match (entries.next(), entries.next()) {
        (Some(only), None) if only.path().is_dir() => only.path(),
        _ => dest.to_path_buf(),
    }
}

#[derive(Serialize, Deserialize)]
struct Sidecar {
    name: String,
    version: String,
    bins: BTreeMap<String, String>,
}

/// Put the package's tree in the store (unless it is already there) and work out its executables.
fn install(cx: &Cx, p: &Pkg, ops: &[Op], staging: &Path, journal: &mut Journal) -> Result<Installed> {
    let root = cx.paths.fspec_root();
    let t = target(cx, p)?;
    let Target { dirname, artifact, .. } = &t;
    let live = root.join("store").join(dirname);
    if !live.exists() {
        let sidecar = root.join("store").join(format!("{dirname}.json"));
        undo_create(journal, &live)?;
        undo_create(journal, &sidecar)?;
        let from = staging.join("store").join(dirname);
        if !from.exists() {
            // Prepare skipped it: its build tool was not installed yet.
            let oras = oras(cx, ops, staging)?;
            unpack_into(cx, p, &t.origin, oras.as_deref(), dirname, &from, staging)?;
            fex::finish(cx, p, artifact, dirname, &from)?;
        }
        fs::rename(&from, &live).or_else(|_| copy_any(&from, &live).and_then(|()| remove_any(&from)))?;
        if let Some(relabel) = relabel(&cx.paths.system("/sys/fs/selinux/enforce"), &live) {
            cx.runner.check(&relabel)?;
        }
        let meta = Sidecar { name: p.name.clone(), version: t.version.clone(), bins: bins_of(p, artifact, &live)? };
        fs::write(&sidecar, serde_json::to_vec_pretty(&meta)?)?;
    }
    let bins = bins_of(p, artifact, &live)?;
    let store = format!("store/{dirname}");
    check_tree(p, &bins, &root.join(&store))?;
    Ok(Installed {
        store,
        version: t.version,
        id: t.id,
        bins,
        share: p.share.clone(),
        etc: p.etc.clone(),
        apps: p.apps.clone(),
        locked: t.locked.clone(),
    })
}

/// On an SELinux host, the command that gives a package moved into the store the policy's labels
/// for its path. The move keeps the staging directory's label, under which init may not execute a
/// store binary as a unit's `ExecStart`.
fn relabel(enforce: &Path, live: &Path) -> Option<Cmd> {
    enforce.exists().then(|| Cmd::new("restorecon").arg("-R").arg(live.display().to_string()))
}

/// What the spec names in the package's tree is there.
fn check_tree(p: &Pkg, bins: &BTreeMap<String, String>, tree: &Path) -> Result<()> {
    // A source build may install only a library or data (a PAM module), which current/pkgs/<name>
    // reaches; a download with nothing to link is a wrong artifact.
    if bins.is_empty() && p.share.is_empty() && p.apps.is_empty() && !matches!(p.source, Source::Git { .. }) {
        bail!("it has no executables to link, no share and no apps");
    }
    for (field, links) in [("share", &p.share), ("etc", &p.etc)] {
        for (dest, rel) in links {
            if fs::symlink_metadata(tree.join(rel)).is_err() {
                bail!("{field}: `{rel}` (for {dest}) is not in the package");
            }
        }
    }
    for app in &p.apps {
        if !tree.join(app).is_dir() {
            bail!("apps: `{app}` is not in the package");
        }
    }
    Ok(())
}

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

const SHARE: &str = "/usr/local/share";
const ETC: &str = "/etc";

fn under(cx: &Cx, base: &str, dest: &str) -> PathBuf {
    cx.paths.system(base).join(dest)
}

/// What a share link points at on the live system: our store is always `/opt/fspec/store`,
/// whatever root this apply writes under.
fn live_path(store: &str, rel: &str) -> PathBuf {
    let base = Path::new("/opt/fspec").join(store);
    if rel == "." { base } else { base.join(rel) }
}

/// Link `<base>/<dest>` to `target`, refusing to replace anything but a link.
fn share(cx: &Cx, base: &str, dest: &str, target: &Path, journal: &mut Journal) -> Result<()> {
    let at = under(cx, base, dest);
    if fs::symlink_metadata(&at).is_ok_and(|m| !m.file_type().is_symlink()) {
        bail!("{} exists and is not a link fspec made", at.display());
    }
    journal.backup(&at)?;
    remove_any(&at)?;
    fs::create_dir_all(at.parent().context("a share path has a parent")?)?;
    std::os::unix::fs::symlink(target, &at).with_context(|| format!("linking {}", at.display()))?;
    outdate_cache(&at);
    Ok(())
}

fn app_name(app: &str) -> &str {
    app.rsplit('/').next().unwrap_or(app)
}

fn app_path(cx: &Cx, name: &str) -> PathBuf {
    cx.paths.system("/Applications").join(name)
}

/// Clone the bundle into /Applications. Spotlight, Launchpad and the Dock skip a symlink into
/// the store, so the bundle is a copy; on APFS a clone shares the store's blocks. The commit has
/// already removed the copy the previous install placed, so anything still there is not ours.
fn place_app(cx: &Cx, root: &Path, store: &str, app: &str, journal: &mut Journal) -> Result<()> {
    let at = app_path(cx, app_name(app));
    if fs::symlink_metadata(&at).is_ok() {
        bail!("{} exists and fspec did not put it there", at.display());
    }
    let from = root.join(store).join(app);
    journal.backup(&at)?;
    fs::create_dir_all(at.parent().context("an app path has a parent")?)?;
    clone_tree(&from, &at).with_context(|| format!("copying {} to {}", from.display(), at.display()))
}

#[cfg(target_os = "macos")]
fn clone_tree(from: &Path, to: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let (src, dst) = (CString::new(from.as_os_str().as_bytes())?, CString::new(to.as_os_str().as_bytes())?);
    // SAFETY: both are valid NUL-terminated paths for the duration of the call.
    if unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), 0) } == 0 {
        return Ok(());
    }
    // Another volume, or a filesystem without clones.
    copy_any(from, to)
}

#[cfg(not(target_os = "macos"))]
fn clone_tree(from: &Path, to: &Path) -> Result<()> {
    copy_any(from, to)
}

fn unshare(cx: &Cx, base: &str, dest: &str, journal: &mut Journal) -> Result<()> {
    let at = under(cx, base, dest);
    if is_link(&at) {
        journal.backup(&at)?;
        remove_any(&at)?;
        outdate_cache(&at);
    }
    Ok(())
}

fn bins_of(p: &Pkg, artifact: &Artifact, dir: &Path) -> Result<BTreeMap<String, String>> {
    let mut bins = if let Source::Npm { name } = &p.source {
        npm::bins(dir, name)?
    } else if artifact.bins.is_empty() {
        discover(dir)
    } else {
        let mut bins = BTreeMap::new();
        for entry in &artifact.bins {
            let (name, rel) = match entry.split_once('=') {
                Some((name, rel)) => (name, rel),
                None => (entry.rsplit('/').next().unwrap_or(entry), entry.as_str()),
            };
            if !dir.join(rel).is_file() {
                bail!("bin `{rel}` from fspec.lock is not in the artifact");
            }
            bins.insert(name.to_string(), rel.to_string());
        }
        bins
    };
    if !p.bins.is_empty() {
        let missing: Vec<&String> = p.bins.iter().filter(|b| !bins.contains_key(*b)).collect();
        if !missing.is_empty() {
            bail!(
                "bins: {} not among its executables ({})",
                missing.iter().map(|b| format!("`{b}`")).collect::<Vec<_>>().join(", "),
                bins.keys().cloned().collect::<Vec<_>>().join(", ")
            );
        }
        bins.retain(|name, _| p.bins.contains(name));
    }
    for (name, target) in &p.links {
        let rel = bins.get(target).cloned().with_context(|| {
            format!(
                "links: `{target}` is not one of its executables ({})",
                bins.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        })?;
        bins.insert(name.clone(), rel);
    }
    Ok(fex::through_launchers(bins, dir))
}

/// The executables of a tree the lock names none for. A tree laid out as an install prefix, with
/// `bin/` at its root, in its single top-level directory or under `usr/` (a distro package such as
/// an Arch `.pkg.tar.zst`, whose root also holds `etc/` and metadata), links what that `bin/` holds, so
/// helpers under `lib/` or `libexec/` stay private. Any other tree links every executable regular
/// file in its top two levels, shallower ones winning name clashes.
fn discover(dir: &Path) -> BTreeMap<String, String> {
    if let Some((bin, prefix)) = prefix_bin(dir) {
        let mut bins = BTreeMap::new();
        for entry in fs::read_dir(&bin).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            if fs::metadata(entry.path()).is_ok_and(|m| m.is_file() && is_executable(&m)) {
                bins.insert(name.clone(), format!("{prefix}bin/{name}"));
            }
        }
        return bins;
    }
    let mut bins = BTreeMap::new();
    let mut level = vec![(dir.to_path_buf(), String::new())];
    for depth in 0..2 {
        let mut subdirs = Vec::new();
        for (path, prefix) in &level {
            let mut entries: Vec<_> = fs::read_dir(path).into_iter().flatten().flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Ok(meta) = fs::symlink_metadata(entry.path()) else { continue };
                if meta.is_dir() && depth == 0 && name != fex::DIR {
                    subdirs.push((entry.path(), format!("{prefix}{name}/")));
                } else if meta.is_file() && is_executable(&meta) && !name.starts_with('.') {
                    bins.entry(name.clone()).or_insert(format!("{prefix}{name}"));
                }
            }
        }
        level = subdirs;
    }
    bins
}

/// `bin/` at the root of the tree or inside its only entry, with the path prefix that leads to it.
fn prefix_bin(dir: &Path) -> Option<(PathBuf, String)> {
    let is_dir = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    if is_dir(&dir.join("bin")) {
        return Some((dir.join("bin"), String::new()));
    }
    if is_dir(&dir.join("usr/bin")) {
        return Some((dir.join("usr/bin"), "usr/".into()));
    }
    let mut entries = fs::read_dir(dir).ok()?.flatten().filter(|e| e.file_name() != fex::DIR);
    let (Some(only), None) = (entries.next(), entries.next()) else { return None };
    let bin = only.path().join("bin");
    is_dir(&bin).then(|| (bin, format!("{}/", only.file_name().to_string_lossy())))
}

fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_is_missing_until_the_path_or_a_node_keg_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let (bin, opt) = (dir.path().join("bin"), dir.path().join("opt"));
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(opt.join("node@24/bin")).unwrap();
        let (path, kegs) = (bin.to_str().unwrap(), [opt.to_str().unwrap()]);
        let pkg = |source: Value| -> Pkg {
            serde_json::from_value(serde_json::json!({"name": "tool", "source": source})).unwrap()
        };
        let npm = pkg(serde_json::json!({"kind": "npm", "name": "tool"}));
        let git = pkg(serde_json::json!({"kind": "git", "url": "https://example/t", "rev": "main"}));
        let (url, oci) =
            (Origin::Url { url: "https://example/t.tgz", hash: "sha256-x" }, Origin::Oci { reference: "r" });

        assert_eq!(missing_tool(&npm, &url, path, &kegs), Some("npm"));
        assert_eq!(missing_tool(&git, &oci, path, &kegs), Some("oras"));
        assert_eq!(missing_tool(&git, &url, path, &kegs), None);

        fs::write(opt.join("node@24/bin/npm"), "").unwrap();
        fs::write(bin.join("oras"), "").unwrap();
        assert_eq!(missing_tool(&npm, &url, path, &kegs), None);
        assert_eq!(missing_tool(&git, &oci, path, &kegs), None);
    }

    #[test]
    fn a_machine_without_oras_gets_the_locked_one() {
        let dir = tempfile::tempdir().unwrap();
        let body = b"\x7fELF oras".to_vec();
        let mut lock = Lock::default();
        let download = serde_json::json!({"url": "https://example/oras", "hash": sri_sha256(&body)});
        for locked in [
            serde_json::json!({"name": "oras", "source": "brew"}),
            serde_json::json!({"name": "oras", "source": "github:oras-project/oras", "aarch64-linux": download}),
        ] {
            lock.upsert(serde_json::from_value(locked).unwrap());
        }
        let fetch = fspec_core::fetch::MapFetch::default().with("https://example/oras", body.clone());
        let at = dir.path().join(".oras");
        assert_eq!(locked_oras(&fetch, &lock, "x86_64-linux", &at).unwrap(), None);
        let found = locked_oras(&fetch, &lock, "aarch64-linux", &at).unwrap().unwrap();
        assert_eq!(fs::read(&found).unwrap(), body);
        // `url(...)` locks one download for every platform.
        let any = serde_json::json!({"name": "oras", "source": "url:https://example/oras", "any": download});
        let mut fixed = Lock::default();
        fixed.upsert(serde_json::from_value(any).unwrap());
        assert_eq!(locked_oras(&fetch, &fixed, "x86_64-linux", &at).unwrap(), Some(found));
        let other = fspec_core::fetch::MapFetch::default().with("https://example/oras", b"other".to_vec());
        assert!(locked_oras(&other, &lock, "aarch64-linux", &at).is_err());
    }

    #[test]
    fn a_stored_package_is_relabelled_only_under_selinux() {
        let dir = tempfile::tempdir().unwrap();
        let enforce = dir.path().join("enforce");
        let live = Path::new("/opt/fspec/store/abc-tool-1");
        assert!(relabel(&enforce, live).is_none());
        fs::write(&enforce, "1").unwrap();
        let runner = fspec_core::runner::RecordingRunner::default();
        runner.check(&relabel(&enforce, live).unwrap()).unwrap();
        assert_eq!(runner.lines(), ["restorecon -R /opt/fspec/store/abc-tool-1"]);
    }
}
