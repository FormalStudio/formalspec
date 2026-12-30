//! Applying and planning hosts that are not this machine: ship the spec over ssh, check the
//! machine matches its declaration, run `fspec` there.

pub mod cmd;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fspec_core::apps;
use fspec_core::engine;
use fspec_core::fetch::LiveFetch;
use fspec_core::lock::{Lock, SHIPPED_LOADS, loads_cache};
use fspec_core::marker::Marker;
use fspec_core::runner::{Cmd, LiveRunner, Output, Runner};
use fspec_core::{Facts, Host, Paths, Plan, State};
use serde::{Deserialize, Serialize};

pub use cmd::{Target, target};

/// What this fspec can read, compared against the remote's before shipping it a spec. Bump it
/// with every builtin, builtin argument, resource field or lock key a spec can use, since an
/// older fspec fails on them, or worse, ignores an unknown lock key.
pub const ENGINE: u32 = 30;

/// What `fspec app` offers an app store, which has no other way to tell an fspec that is too old for
/// it from one that fails. Bump it with what a store has to rely on. 1 is `--approve-built`. It is
/// not part of [`ENGINE`], which would have every remote upgraded for something no spec uses.
pub const APP: u32 = 1;

/// Shipped beside a spec applied to a host with user passes, or one with a list of `fspec app`: the
/// `fspec app` commits in its history, one per line, which the remote has no git history to find.
/// Its passes for other users check their `apps.json` against it, and refuse without it.
pub const APP_COMMITS: &str = ".fspec-app-commits";

/// What `fspec facts --json` prints: the machine as it is, to compare against its declaration.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Probe {
    pub hostname: String,
    pub platform: String,
    pub distro: String,
    /// `aurora-silicon` on a Mac running Aurora.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware: Option<String>,
    /// The remote fspec's [`ENGINE`]; one from before the field prints none, read as 0.
    #[serde(default)]
    pub engine: u32,
    /// The fspec's [`APP`]; one from before the field prints none, read as 0.
    #[serde(default)]
    pub app: u32,
    /// The spec commit of the last `fspec app` change the machine has
    /// (`~/.local/state/fspec/apps.json`). A spec shipped to it must contain that commit, or the
    /// apply would undo an install made there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apps: Option<String>,
    /// The spec commit each scope's last apply converged it to, where it applied one.
    #[serde(default, skip_serializing_if = "Applied::is_empty")]
    pub applied: Applied,
}

/// `state.json`'s `rev` per scope.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

impl Applied {
    fn is_empty(&self) -> bool {
        self.system.is_none() && self.user.is_none()
    }
}

impl Probe {
    pub fn local(hostname: String, paths: &Paths) -> Result<Probe> {
        let (platform, distro) = Facts::probe_local();
        let apps = Marker::read(paths, &LiveRunner)?;
        let at = |dir: PathBuf| State::commits_at(&dir.join("state.json")).ok().and_then(|c| c.rev);
        let applied = Applied { system: at(paths.system_state_dir()), user: at(paths.user_state_dir()) };
        Ok(Probe {
            hostname,
            platform,
            distro,
            hardware: fspec_core::aurora::probe(Path::new("/")),
            engine: ENGINE,
            app: APP,
            apps,
            applied,
        })
    }
}

/// Whether `commit` has the change of `fspec app` that `applied` is, or the one made in its place on
/// a newer tip.
pub fn has_app(runner: &dyn Runner, repo: &Path, applied: &str, commit: &str) -> Result<bool> {
    if runner.run(&cmd::git_contains(repo, applied, commit))?.status == 0 {
        return Ok(true);
    }
    let out = runner.run(&cmd::git_replaces(repo, applied, commit))?;
    Ok(out.status == 0 && !out.stdout.trim().is_empty())
}

/// Fails when the machine is not what the host declares.
pub fn verify(host: &Host, probe: &Probe) -> Result<()> {
    let facts = Facts::declared(&host.name, &host.platform, host.system.as_ref())?;
    if (facts.platform().as_str(), facts.os_id()) != (probe.platform.as_str(), probe.distro.as_str()) {
        bail!(
            "host {} is declared as {}/{} but the machine is {}/{}",
            host.name,
            facts.platform(),
            facts.os_id(),
            probe.platform,
            probe.distro
        );
    }
    // An older fspec reports no hardware; the locked one installed over it is asked again.
    if probe.engine < ENGINE {
        return Ok(());
    }
    facts.check_machine(&probe.distro, probe.hardware.as_deref())
}

/// Only the platform, for `fspec sync`, which touches only the home: a host declared as the
/// distro it is moving to still syncs from the one it runs.
pub fn verify_platform(host: &Host, probe: &Probe) -> Result<()> {
    let facts = Facts::declared(&host.name, &host.platform, host.system.as_ref())?;
    if facts.platform() != probe.platform {
        bail!("host {} is declared as {} but the machine is {}", host.name, facts.platform(), probe.platform);
    }
    Ok(())
}

/// Fails when the fspec that printed `probe` is older than this one.
pub fn current(alias: &str, probe: &Probe) -> Result<()> {
    if probe.engine < ENGINE {
        bail!(
            "fspec on {alias} is older than this one (engine {} < {ENGINE}) and may not read this spec; install a current fspec there first",
            probe.engine
        );
    }
    Ok(())
}

/// The CI build of the locked engine for `platform`, when its recipe and revision match the
/// lock's `build` key. A lock update drops that key, so an older cached engine is never installed
/// in place of the revision the apply needs.
pub fn locked_engine<'l>(lock: &'l Lock, platform: &str) -> Option<&'l str> {
    let pkg = engine::build_for(platform);
    let source = pkg.source.to_string();
    let locked = lock.named(engine::NAME).find(|p| p.source == source)?;
    let rev = locked.rev.as_deref()?;
    let identity = fspec_build::identity(&pkg, engine::REPO, rev, locked.patches.as_deref()).ok()?;
    let artifact = locked.artifacts.get(platform)?;
    if artifact.build.as_deref() != Some(&*fspec_build::key(&identity)) {
        return None;
    }
    artifact.oci.as_deref()
}

pub enum Reach {
    Reachable(Probe),
    Unreachable(String),
}

pub enum Planned {
    Plan(Plan),
    Unreachable,
}

pub struct Remote<'a> {
    pub runner: &'a dyn Runner,
    pub spec_dir: PathBuf,
    /// The entry point's file name inside `spec_dir`.
    pub spec_file: String,
    /// Ship a tree with uncommitted changes anyway.
    pub dirty: bool,
    /// Where the `gh:` load files are cached, default [`loads_cache`].
    pub loads_cache: Option<PathBuf>,
    /// Set when `spec_dir` is a [`snapshot`] of this commit (`--rev`): shipped whole, without
    /// asking git about it.
    pub commit: Option<String>,
    /// Queue behind an apply already running on the remote rather than fail (`--no-wait`).
    pub wait: bool,
    /// The apply is a change of `fspec app`: when it fails, it takes away again what it had
    /// installed there.
    pub undo_installs: bool,
    /// The git checkout `spec_dir` was snapshotted from, when it is a snapshot.
    pub checkout: Option<PathBuf>,
}

/// One commit of the spec's repo, unpacked on its own (`--rev`).
#[derive(Debug)]
pub struct Snapshot {
    /// The spec dir as that commit has it.
    pub dir: PathBuf,
    pub commit: String,
}

/// Unpack the spec dir as `rev` of its repo has it into `<cache>/<commit>`, so applying it never
/// reads an uncommitted edit. A snapshot is never changed once it is in place, so applies of
/// one commit share it.
pub fn snapshot(runner: &dyn Runner, spec_dir: &Path, rev: &str, cache: &Path) -> Result<Snapshot> {
    let out = runner.run(&cmd::git_rev(spec_dir, rev))?;
    if out.status != 0 {
        bail!("{rev} is not a commit of the repo holding {}: {}", spec_dir.display(), out.stderr.trim());
    }
    let commit = out.stdout.trim().to_string();
    let dir = cache.join(&commit);
    if dir.is_dir() {
        return Ok(Snapshot { dir, commit });
    }
    std::fs::create_dir_all(cache).with_context(|| format!("creating {}", cache.display()))?;
    let tmp = tempfile::tempdir_in(cache)?;
    let archive = tmp.path().join("spec.tar");
    let tree = tmp.path().join("tree");
    std::fs::create_dir(&tree)?;
    runner.check(&cmd::git_archive(spec_dir, &commit, &archive))?;
    runner.check(&cmd::tar_extract(&archive, &tree))?;
    // Another apply of the same commit may have put its copy in place first; either will do.
    if std::fs::rename(&tree, &dir).is_err() && !dir.is_dir() {
        bail!("could not move the snapshot of {commit} into {}", dir.display());
    }
    Ok(Snapshot { dir, commit })
}

/// How many commits of `rev` the spec checkout's upstream lacks, going by the last fetch (no
/// network). 0 when there is nothing to compare against: no upstream, a detached HEAD, or a spec
/// outside git, which is how a test VM's spec and a `--rev` snapshot look.
pub fn unpushed(runner: &dyn Runner, spec_dir: &Path, rev: &str) -> Result<usize> {
    let out = runner.run(&cmd::git_unpushed(spec_dir, rev))?;
    if out.status != 0 {
        return Ok(0);
    }
    Ok(out.stdout.trim().parse().unwrap_or(0))
}

fn unpushed_text(rev: &str, n: usize) -> String {
    let s = if n == 1 { "" } else { "s" };
    format!("{rev} has {n} commit{s} its upstream does not have (as last fetched)")
}

/// The stderr line for a plan or apply of `rev` (HEAD by default) that holds unpushed commits:
/// a host that applies a commit no other machine can fetch drifts from the rest, and their next
/// plan reads what it added as removals. Never an error.
pub fn unpushed_warning(runner: &dyn Runner, spec_dir: &Path, rev: Option<&str>) -> Option<String> {
    let rev = rev.unwrap_or("HEAD");
    let n = unpushed(runner, spec_dir, rev).ok().filter(|n| *n > 0)?;
    Some(format!(
        "fspec: warning: {}; push them so other hosts do not plan those changes as removals",
        unpushed_text(rev, n)
    ))
}

/// `<cache>/rev`, where [`snapshot`]s go.
pub fn snapshots() -> Option<PathBuf> {
    Some(fspec_core::lock::cache_dir()?.join("rev"))
}

/// Runs `fspec facts --json` on `alias`.
pub fn probe(runner: &dyn Runner, alias: &str) -> Result<Reach> {
    found(runner, alias)?.with_context(|| {
        format!(
            "fspec is not installed on {alias} (not on PATH for a non-interactive ssh shell); install it there first, e.g. `cargo install --git https://github.com/FormalStudio/formalspec fspec`"
        )
    })
}

/// [`probe`], with `None` for a remote that has no fspec it can run.
fn found(runner: &dyn Runner, alias: &str) -> Result<Option<Reach>> {
    let out = runner.run(&cmd::probe(alias))?;
    match out.status {
        0 => Ok(Some(Reach::Reachable(
            serde_json::from_str(&out.stdout)
                .with_context(|| format!("`fspec facts --json` on {alias} printed: {}", out.stdout.trim()))?,
        ))),
        255 => Ok(Some(Reach::Unreachable(out.stderr.trim().to_string()))),
        // Not found, not executable, or killed by SIGILL, SIGABRT, SIGBUS or SIGSEGV: a damaged
        // binary is replaced like a missing one, since nothing on the remote can repair it.
        127 | 126 | 132 | 134 | 135 | 139 => Ok(None),
        _ => bail!("`fspec facts --json` on {alias} failed: {}", failure(&out)),
    }
}

/// How a remote's fspec is described in the messages of an engine install.
fn runs(engine: Option<u32>) -> String {
    match engine {
        Some(n) => format!("runs engine {n}"),
        None => "has no fspec".into(),
    }
}

impl Remote<'_> {
    /// Probes `alias` and checks it is the machine `host` declares, running an fspec that reads
    /// what this one does. A remote with no fspec at all gets the locked one first, for the
    /// platform the host declares, and is checked once it can answer.
    fn reach(&self, host: &Host, alias: &str) -> Result<Reach> {
        let lock = Lock::load(&self.spec_dir.join("fspec.lock"))?;
        let wanted = lock.named(engine::NAME).find_map(|p| p.rev.as_deref());
        let (platform, engine) = match found(self.runner, alias)? {
            Some(Reach::Reachable(found)) => {
                verify(host, &found)?;
                if found.engine >= ENGINE && wanted.is_none() {
                    return Ok(Reach::Reachable(found));
                }
                if found.engine >= ENGINE
                    && let Some(wanted) = wanted
                {
                    let out = self.runner.run(&cmd::engine_rev(alias))?;
                    if out.status == 0 && out.stdout.trim() == wanted {
                        return Ok(Reach::Reachable(found));
                    }
                }
                (found.platform, Some(found.engine))
            }
            Some(unreachable) => return Ok(unreachable),
            None => (Facts::declared(&host.name, &host.platform, host.system.as_ref())?.platform(), None),
        };
        let tmp = tempfile::tempdir()?;
        let dest = tmp.path().join("pkg");
        match locked_engine(&lock, &platform) {
            Some(reference) => {
                eprintln!("fspec: {alias} {}, installing the locked fspec there first", runs(engine));
                let (fetch, scratch) = (LiveFetch::new(), tmp.path().join("oci"));
                fspec_store::pull_built(self.runner, &fetch, &lock, reference, &scratch, &dest, engine::NAME)
                    .context("pulling the locked fspec, which needs oras on this machine")?;
            }
            None => self.build_engine(host, alias, &platform, engine, &lock, tmp.path(), &dest)?,
        }
        // A build recipe installs into $FSPEC_OUT/bin, a detected one packs at the top.
        let exe = [dest.join("bin").join(engine::NAME), dest.join(engine::NAME)]
            .into_iter()
            .find(|p| p.is_file())
            .with_context(|| format!("the locked fspec build holds no {} executable", engine::NAME))?;
        // The temporary directory's random name, which is letters and digits after its dot.
        let token: String = tmp.path().file_name().map(|n| n.to_string_lossy().replace('.', "")).unwrap_or_default();
        self.runner.check(&cmd::upload_engine(alias, &exe, &token))?;
        let out = self.runner.run(&cmd::install_engine(alias, &token))?;
        if out.status != 0 {
            bail!("installing fspec on {alias} exited {}", out.status);
        }
        let reach = probe(self.runner, alias)?;
        if let Reach::Reachable(found) = &reach {
            verify(host, found)?;
            current(alias, found)?;
            if let Some(wanted) = wanted {
                let out = self.runner.run(&cmd::engine_rev(alias))?;
                if out.status != 0 || out.stdout.trim() != wanted {
                    bail!("{alias} still runs fspec at {}, the lock wants {wanted}", out.stdout.trim());
                }
            }
        }
        Ok(reach)
    }

    /// Has an older fspec build the locked engine, for a lock CI has not recorded a build in yet,
    /// and unpacks it into `dest`: the host's builders' own fspec in their order, or the host's
    /// when it names none, since a host that names builders is one that should not compile.
    #[allow(clippy::too_many_arguments)]
    fn build_engine(
        &self,
        host: &Host,
        alias: &str,
        platform: &str,
        engine: Option<u32>,
        lock: &Lock,
        tmp: &Path,
        dest: &Path,
    ) -> Result<()> {
        let pkg = engine::build_for(platform);
        let rev = lock.named(engine::NAME).find_map(|p| p.rev.clone()).with_context(|| {
            let has = match engine {
                Some(n) => format!("is older than this one (engine {n} < {ENGINE})"),
                None => "is not installed".into(),
            };
            format!(
                "fspec on {alias} {has} and fspec.lock pins no fspec; run `fspec update fspec`, or install a current fspec there first"
            )
        })?;
        let job = tmp.join("job.json");
        // What `fspec build --job` reads (fspec_build::builders::JobFile).
        std::fs::write(&job, serde_json::to_vec(&serde_json::json!({"pkg": pkg, "rev": rev}))?)?;
        let routes: Vec<&str> = match host.builders.as_slice() {
            [] => vec![alias],
            builders => builders.iter().flat_map(|b| b.routes()).collect(),
        };
        let archive = tmp.join("engine.tar.zst");
        let mut why = Vec::new();
        for route in routes {
            eprintln!(
                "fspec: {alias} {}, and fspec.lock has no CI build of fspec for {platform}, so {route} builds the locked one first",
                runs(engine)
            );
            let built = self
                .runner
                .check(&cmd::upload_engine_job(route, &job))
                .and_then(|_| self.runner.check(&cmd::build_engine(route, platform)))
                .and_then(|_| self.runner.check(&cmd::fetch_engine_build(route, platform, &archive)));
            let _ = self.runner.run(&cmd::clean_engine_job(route));
            match built {
                Ok(_) => return fspec_store::unpack_built(&archive, dest, engine::NAME),
                Err(e) => why.push(format!("{route}: {e:#}")),
            }
        }
        bail!("building the locked fspec for {alias}: {}", why.join("; "))
    }

    /// Copies the git-tracked files of the spec dir (and the untracked ones when it is dirty), plus
    /// `fspec.lock`, to the remote, and the
    /// `gh:` load files this machine has cached, so the remote evaluates without fetching them
    /// (it may have no GitHub token for a private repo). Returns the remote directory as a shell
    /// word.
    pub fn ship(&self, alias: &str) -> Result<String> {
        Ok(self.shipped(alias, false)?.0)
    }

    /// [`Remote::ship`], and the commit what it shipped is when that is one commit (not dirty).
    fn shipped(&self, alias: &str, passes: bool) -> Result<(String, Option<String>)> {
        let (commit, tree_dirty, files) = match &self.commit {
            Some(commit) => (commit.clone(), false, vec![".".to_string()]),
            None => self.tracked()?,
        };
        // Before anything is sent: a list that cannot be read is not one that is not there.
        let has_history = passes || !apps::lists(&self.spec_dir, &files)?.is_empty();
        let content = tree_dirty.then(|| content_hash(&self.spec_dir, &files)).transpose()?;
        let dest = cmd::spec_dir(&commit, content.as_deref());
        let tmp = tempfile::tempdir()?;
        let archive = tmp.path().join("spec.tar");
        self.runner.check(&cmd::tar_create(&self.spec_dir, &archive, &files))?;
        self.runner.check(&cmd::ship(alias, &commit, &dest, &archive, tree_dirty))?;
        if has_history {
            let repo = self.checkout.as_deref().unwrap_or(&self.spec_dir);
            let list = self.runner.check(&cmd::git_app_commits(repo, &commit))?.stdout;
            std::fs::write(tmp.path().join(APP_COMMITS), list)?;
            let archive = tmp.path().join("apps.tar");
            self.runner.check(&cmd::tar_create(tmp.path(), &archive, &[APP_COMMITS.to_string()]))?;
            self.runner.check(&cmd::ship_into(alias, &dest, &archive))?;
        }
        let lock = Lock::load(&self.spec_dir.join("fspec.lock"))?;
        if let Some(cache) = self.loads_cache.clone().or_else(loads_cache) {
            let loads: Vec<String> = lock
                .loads
                .iter()
                .flat_map(|(key, l)| l.rel_paths(key))
                .filter(|rel| cache.join(rel).is_file())
                .map(|rel| rel.display().to_string())
                .collect();
            if !loads.is_empty() {
                let archive = tmp.path().join("loads.tar");
                self.runner.check(&cmd::tar_create(&cache, &archive, &loads))?;
                self.runner.check(&cmd::ship_into(alias, &format!("{dest}/{SHIPPED_LOADS}"), &archive))?;
            }
        }
        if let Some(token) = self.runner.github_token() {
            self.runner.check(&cmd::ship_token(alias, &dest, &token))?;
        }
        Ok((dest, (!tree_dirty).then_some(commit)))
    }

    /// The commit, whether the tree is dirty, and the files of the working tree to ship.
    fn tracked(&self) -> Result<(String, bool, Vec<String>)> {
        let git = |c| self.runner.check(&c).context("the spec must live in a git repository to be shipped");
        let commit = git(cmd::git_commit(&self.spec_dir))?.stdout.trim().to_string();
        let tree_dirty = !git(cmd::git_status(&self.spec_dir))?.stdout.trim().is_empty();
        if tree_dirty && !self.dirty {
            bail!(
                "the spec tree has uncommitted changes; pass --rev HEAD to ship only what is committed, or --dirty to ship them too"
            );
        }
        let names = |out: Output| out.stdout.split('\0').filter(|f| !f.is_empty()).map(str::to_string).collect();
        let mut files: Vec<String> = names(git(cmd::git_files(&self.spec_dir))?);
        if tree_dirty {
            files.extend::<Vec<String>>(names(git(cmd::git_untracked(&self.spec_dir))?));
            files.retain(|f| self.spec_dir.join(f).exists());
        }
        if self.spec_dir.join("fspec.lock").exists() && !files.iter().any(|f| f == "fspec.lock") {
            files.push("fspec.lock".into());
        }
        Ok((commit, tree_dirty, files))
    }

    pub fn apply(&self, host: &Host, alias: &str, scope: Option<&str>) -> Result<()> {
        self.apply_after(host, alias, scope, &mut || Ok(()))
    }

    /// [`Remote::apply`] with `begin` called right before the host changes.
    pub fn apply_after(
        &self,
        host: &Host,
        alias: &str,
        scope: Option<&str>,
        begin: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        match self.reach(host, alias)? {
            Reach::Unreachable(why) => bail!("host {} is unreachable over ssh ({alias}): {why}", host.name),
            Reach::Reachable(found) => self.has_apps(host, &found)?,
        }
        let (dest, commit) = self.shipped(alias, host.user_scopes().next().is_some())?;
        let mut flags = vec![];
        flags.extend((!self.wait).then_some("--no-wait"));
        flags.extend(self.undo_installs.then_some("--undo-installs"));
        let apply = cmd::apply(alias, &dest, &self.spec_file, &host.name, scope, commit.as_deref(), &flags);
        begin()?;
        let out = self.runner.run(&self.tokened(apply, &dest))?;
        if out.status != 0 {
            bail!("apply on {} exited {}", host.name, out.status);
        }
        Ok(())
    }

    /// `run` reading the token [`Remote::ship`] left beside `dest`, when there is one.
    fn tokened(&self, run: Cmd, dest: &str) -> Cmd {
        if self.runner.github_token().is_some() { cmd::with_token(run, dest) } else { run }
    }

    /// Refuses a spec that lacks the commit `fspec app` last pushed from the host.
    fn has_apps(&self, host: &Host, found: &Probe) -> Result<()> {
        let Some(applied) = &found.apps else { return Ok(()) };
        let repo = self.checkout.as_deref().unwrap_or(&self.spec_dir);
        let ours = match &self.commit {
            Some(c) => c.clone(),
            None => self.runner.check(&cmd::git_commit(repo))?.stdout.trim().to_string(),
        };
        if !has_app(self.runner, repo, applied, &ours)? {
            bail!(
                "{} was last changed by `fspec app` at {}, which this checkout does not have; pull first",
                host.name,
                &applied[..12.min(applied.len())]
            );
        }
        Ok(())
    }

    pub fn plan(&self, host: &Host, alias: &str) -> Result<Planned> {
        if let Reach::Unreachable(_) = self.reach(host, alias)? {
            return Ok(Planned::Unreachable);
        }
        let dest = self.ship(alias)?;
        let out = self.runner.check(&self.tokened(cmd::plan(alias, &dest, &self.spec_file, &host.name), &dest))?;
        let plan = serde_json::from_str(&out.stdout)
            .with_context(|| format!("`fspec plan --json` on {alias} printed: {}", out.stdout.trim()))?;
        Ok(Planned::Plan(plan))
    }
}

/// The first 12 hex digits of a sha256 over each file's path and bytes, naming a dirty ship so
/// one edit never evaluates another's copy.
fn content_hash(dir: &std::path::Path, files: &[String]) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for f in files {
        let bytes = std::fs::read(dir.join(f)).with_context(|| format!("reading {f} to ship it"))?;
        h.update(f.as_bytes());
        h.update([0]);
        h.update((bytes.len() as u64).to_le_bytes());
        h.update(&bytes);
    }
    Ok(h.finalize().iter().take(6).map(|b| format!("{b:02x}")).collect())
}

fn failure(out: &Output) -> String {
    format!("exit {}: {}", out.status, out.stderr.trim())
}

/// Hosts in the order `--all` applies them: remote hosts as declared, then this machine.
pub fn order<'h>(hosts: &'h [Host], local_name: &str) -> Vec<&'h Host> {
    let (local, remote): (Vec<_>, Vec<_>) = hosts.iter().partition(|h| target(h, local_name) == Target::Local);
    remote.into_iter().chain(local).collect()
}

/// Runs `apply_one` per host in [`order`], stopping at the first failure.
pub fn apply_all(hosts: &[Host], local_name: &str, mut apply_one: impl FnMut(&Host) -> Result<()>) -> Result<()> {
    let ordered = order(hosts, local_name);
    let mut converged = Vec::new();
    for (i, host) in ordered.iter().enumerate() {
        if let Err(e) = apply_one(host) {
            let pending: Vec<_> = ordered[i + 1..].iter().map(|h| h.name.as_str()).collect();
            bail!(
                "host {} failed: {e:#}\nconverged: {}\nnot attempted: {}",
                host.name,
                list(&converged),
                list(&pending)
            );
        }
        converged.push(host.name.as_str());
    }
    Ok(())
}

fn list(names: &[&str]) -> String {
    if names.is_empty() { "none".into() } else { names.join(", ") }
}
