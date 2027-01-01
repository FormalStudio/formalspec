use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::lock::LockedAurora;
use crate::runner::{Cmd, Runner};

/// How to reverse one live mutation. Written to disk before the mutation happens, so a crash
/// mid-apply can be reverted on the next run.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "undo", rename_all = "snake_case")]
pub enum Undo {
    /// Put `backup` back at `path`, or remove `path` when nothing was there before. One marked
    /// `for_commands` may be written again to undo a command, so it goes again after each try.
    RestorePath {
        path: PathBuf,
        backup: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        for_commands: bool,
    },
    /// Move `from` back to `to`, if `from` is still there. Used for app data in and out of the trash.
    Move { from: PathBuf, to: PathBuf },
    /// Reverse a package manager, init or bootc operation.
    Run { cmd: Cmd },
    /// `cmd` with those of `names` that are not among the lines `present` prints: putting back the
    /// packages a removal took. It would fail, and is not needed, once all of `unless` are there,
    /// which replace them.
    RunMissing { cmd: Cmd, names: Vec<String>, present: Cmd, unless: Vec<String> },
    /// `cmd` with those of `names` that are among the lines `present` prints: taking away what an
    /// install said it would add. One stays when a line `<name>\t<what it needs>` of `users` has it
    /// needed by something that is not in `names`.
    RunPresent {
        cmd: Cmd,
        present: Cmd,
        names: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        users: Option<Cmd>,
    },
    /// A full system upgrade, which nothing takes back. Once `moves` are in, the file `kept` says that
    /// `commit` is what the system is at. One that moved no pin has no commit, and stops the recovery
    /// all the same while part of it is in.
    Upgraded {
        moves: Moves,
        kept: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
    },
    /// `cmd` goes back to the system state `from`, whose id is in the file `current`. Only from `to`,
    /// the state the change led to: from any other it would take away what someone did since.
    Activate { cmd: Cmd, current: PathBuf, from: String, to: Option<String> },
    /// Takes a system upgrade back after every other step, from the repositories those put back:
    /// `refresh` fetches their metadata, and `cmd` moves the packages where any of `moves` began.
    Reverse { refresh: Cmd, cmd: Cmd, moves: Option<Box<Moves>> },
    /// An install nobody could name the additions of ahead of it. Once `present` prints other lines
    /// than `before`, only a person can tell whose they are; `how` tells them what to run.
    Unsure { present: Cmd, before: Vec<String>, how: String },
    /// `cmd` puts back the packages `names` from the files they were installed from. Where that does
    /// not work, or there is no such file and so no `cmd`, their names go into the file `stale`, for
    /// the next apply to make them again.
    Remake { cmd: Option<Cmd>, names: Vec<String>, stale: PathBuf },
    /// A command that needs every other step undone first, run after them: loading a launchd job
    /// again once the plist and the store's `current` link are back.
    Late { cmd: Cmd },
}

/// What an upgrade said it would do, a line `<name> <version>` for each package as `present` prints
/// those that are there. Only these tell how far it came: anything else can be someone else's doing.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Moves {
    pub present: Cmd,
    /// Finishes an upgrade that was cut off partway.
    pub finish: Cmd,
    /// The versions that go.
    pub from: Vec<String>,
    pub to: Vec<String>,
    /// Prints what is still to be moved, in the same lines. The repositories can have moved on between
    /// the plan and the upgrade, and only they tell then what else goes with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<Cmd>,
    /// The upgrade said it succeeded, whatever versions it ended at.
    #[serde(default)]
    pub done: bool,
}

enum Progress {
    Ahead,
    Within,
    Whole,
    /// Every package has moved, and none to the version it was planned at.
    Elsewhere,
}

impl Moves {
    fn progress(&self, runner: &dyn Runner) -> Result<Progress> {
        if self.done {
            return Ok(Progress::Whole);
        }
        let now = lines(runner, &self.present)?;
        fn name(line: &str) -> &str {
            line.split(' ').next().unwrap_or_default()
        }
        let there = |line: &&String| now.contains(*line);
        let known: BTreeSet<&str> = self.from.iter().chain(&self.to).filter(there).map(|l| name(l)).collect();
        let present: BTreeSet<&str> = now.iter().map(|l| name(l)).collect();
        // Not a new name: rpm keeps several versions of a kernel, and an old one is no sign of the new.
        let elsewhere: BTreeSet<&str> =
            self.from.iter().map(|l| name(l)).filter(|n| present.contains(n) && !known.contains(n)).collect();
        let arrived = self.to.iter().any(|l| there(&l));
        if !arrived && elsewhere.is_empty() {
            return Ok(Progress::Ahead);
        }
        let over = !self.from.iter().any(|l| there(&l))
            && match &self.pending {
                Some(ask) => {
                    let out = runner.run(ask)?;
                    out.status == 0 && out.stdout.lines().all(|l| l.is_empty() || now.contains(l))
                }
                None => self.to.iter().all(|l| there(&l) || elsewhere.contains(name(l))),
            };
        Ok(match over {
            false => Progress::Within,
            true if arrived => Progress::Whole,
            true => Progress::Elsewhere,
        })
    }

    /// Whether all of it is in. Neither yes nor no is an error that says what to do.
    fn whole(&self, runner: &dyn Runner) -> Result<bool> {
        match self.progress(runner)? {
            Progress::Ahead => Ok(false),
            Progress::Whole | Progress::Elsewhere => Ok(true),
            Progress::Within => bail!(
                "a system upgrade was cut off partway, with part of its packages in; `{}` finishes it, and then this \
                 works again",
                self.finish
            ),
        }
    }
}

impl Undo {
    fn name(&self) -> String {
        match self {
            Undo::RestorePath { path, backup: Some(b), .. } => {
                format!("restoring {} from {}", path.display(), b.display())
            }
            Undo::RestorePath { path, backup: None, .. } => format!("removing {}", path.display()),
            Undo::Move { from, to } => format!("moving {} back to {}", from.display(), to.display()),
            Undo::RunMissing { cmd, names, .. } | Undo::RunPresent { cmd, names, .. } => {
                format!("`{}`", cmd.clone().args(names))
            }
            Undo::Upgraded { commit: Some(commit), .. } => format!("keeping the upgrade to {commit}"),
            Undo::Upgraded { .. } => "looking how far the upgrade came".into(),
            Undo::Reverse { refresh, cmd, .. } => format!("`{refresh} && {cmd}`"),
            Undo::Unsure { present, .. } => format!("comparing with `{present}`"),
            Undo::Remake { names, .. } => format!("putting {} back", names.join(" ")),
            Undo::Run { cmd } | Undo::Activate { cmd, .. } | Undo::Late { cmd } => format!("`{cmd}`"),
        }
    }

    fn is_late(&self) -> bool {
        matches!(self, Undo::Late { .. } | Undo::Reverse { .. })
    }

    /// Whether it puts back what a package manager reads to know its repositories.
    fn configures(&self) -> bool {
        const VERBS: [&str; 5] = ["modifyrepo", "addrepo", "removerepo", "addlock", "removelock"];
        match self {
            Undo::Run { cmd } => cmd.program == "zypper" && cmd.args.iter().any(|a| VERBS.contains(&a.as_str())),
            step => step.paths().next().is_some(),
        }
    }

    /// The paths it writes itself, none for a command.
    fn paths(&self) -> impl Iterator<Item = &Path> {
        let (a, b) = match self {
            Undo::RestorePath { path, .. } => (Some(path), None),
            Undo::Move { from, to } => (Some(from), Some(to)),
            Undo::Run { .. }
            | Undo::RunMissing { .. }
            | Undo::RunPresent { .. }
            | Undo::Upgraded { .. }
            | Undo::Activate { .. }
            | Undo::Reverse { .. }
            | Undo::Unsure { .. }
            | Undo::Remake { .. }
            | Undo::Late { .. } => (None, None),
        };
        a.into_iter().chain(b).map(PathBuf::as_path)
    }
}

/// How [`Journal::adding`] sees and undoes what an install adds.
pub struct Adds {
    /// Takes away the names after it, and nothing that needs them.
    pub cmd: Cmd,
    /// Prints a name per line for everything there is.
    pub present: Cmd,
    /// See [`Undo::RunPresent`].
    pub users: Option<Cmd>,
}

/// An install [`Journal::adds`] recorded.
pub struct Adding {
    cmd: Cmd,
    present: Cmd,
    before: BTreeSet<String>,
    names: BTreeSet<String>,
}

impl Adding {
    /// Says what came in beside the plan. It is left alone: it can as well be from someone who
    /// installed something in the same moment.
    pub fn unannounced(self, runner: &dyn Runner) {
        let Ok(after) = lines(runner, &self.present) else { return };
        let more: Vec<&String> =
            after.iter().filter(|n| !self.before.contains(*n) && !self.names.contains(*n)).collect();
        if !more.is_empty() {
            eprintln!(
                "fspec: more came in than was announced, which undoing the change would leave: `{}` takes it away",
                self.cmd.args(more)
            );
        }
    }
}

/// The undo log for one apply in one scope, at `<state dir>/journal.json`.
#[derive(Debug)]
pub struct Journal {
    path: PathBuf,
    backups: PathBuf,
    generation: u64,
    aurora: Option<LockedAurora>,
    /// The spec commit the apply converges to.
    commit: Option<String>,
    steps: Vec<Undo>,
}

#[derive(Serialize, Deserialize)]
struct OnDisk {
    generation: u64,
    /// The publication the apply prepared an Aurora host for. The lock can name another one by the
    /// time a crash is recovered from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    aurora: Option<LockedAurora>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    steps: Vec<Undo>,
}

impl Journal {
    fn paths(state_dir: &Path) -> (PathBuf, PathBuf) {
        (state_dir.join("journal.json"), state_dir.join("journal-backups"))
    }

    /// Start a journal. Fails if a previous apply left one behind; call [`Journal::recover`] first.
    pub fn begin(state_dir: &Path, generation: u64) -> Result<Journal> {
        Journal::begin_on(state_dir, generation, None, None)
    }

    /// [`Journal::begin`] for an apply of `commit` that prepared the publication `aurora`.
    pub fn begin_on(
        state_dir: &Path,
        generation: u64,
        aurora: Option<LockedAurora>,
        commit: Option<String>,
    ) -> Result<Journal> {
        let (path, backups) = Journal::paths(state_dir);
        if path.exists() {
            bail!("{} exists: a previous apply did not finish", path.display());
        }
        // Backups without a journal are what a crash inside `finish` leaves behind.
        remove_any(&backups)?;
        fs::create_dir_all(&backups).with_context(|| format!("creating {}", backups.display()))?;
        let j = Journal { path, backups, generation, aurora, commit, steps: vec![] };
        j.persist()?;
        Ok(j)
    }

    /// Revert whatever an interrupted apply left behind. Returns whether there was anything. An
    /// apply whose `state.json` already reached the journal's generation was committed and only
    /// missed its `finish`, so its journal is dropped instead of rolled back.
    pub fn recover(state_dir: &Path, runner: &dyn Runner) -> Result<bool> {
        let (path, backups) = Journal::paths(state_dir);
        let Some(on_disk) = read(&path)? else { return Ok(false) };
        let committed = committed_generation(&state_dir.join("state.json"))?.is_some_and(|g| g >= on_disk.generation);
        let OnDisk { generation, aurora, commit, steps } = on_disk;
        let journal = Journal { path, backups, generation, aurora, commit, steps };
        if committed {
            journal.finish()?
        } else {
            journal.rollback(runner)?
        }
        Ok(true)
    }

    /// The publication an interrupted apply had prepared.
    pub fn aurora(state_dir: &Path) -> Result<Option<LockedAurora>> {
        Ok(read(&Journal::paths(state_dir).0)?.and_then(|j| j.aurora))
    }

    /// Synced before it returns, since the next step only runs once its undo is on disk. On vfat
    /// (a journal on the ESP) fsync of the directory does not persist the rename, so the whole
    /// filesystem is synced.
    fn persist(&self) -> Result<()> {
        use std::io::Write;
        let tmp = self.path.with_extension("json.tmp");
        let on_disk = OnDisk {
            generation: self.generation,
            aurora: self.aurora.clone(),
            commit: self.commit.clone(),
            steps: self.steps.clone(),
        };
        let mut f = fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(&on_disk)?)?;
        f.sync_all()?;
        fs::rename(&tmp, &self.path)?;
        let dir = fs::File::open(self.path.parent().unwrap_or(Path::new(".")))?;
        dir.sync_all()?;
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            if unsafe { libc::syncfs(dir.as_raw_fd()) } != 0 {
                return Err(std::io::Error::last_os_error()).context("syncing the journal's filesystem");
            }
        }
        Ok(())
    }

    /// Record an undo step. Call before making the change it reverses.
    pub fn record(&mut self, undo: Undo) -> Result<()> {
        self.steps.push(undo);
        self.persist()
    }

    /// Records what takes away the `planned` additions of an install, for the install to come next.
    /// What is there already is not its own.
    pub fn adds(&mut self, runner: &dyn Runner, adds: Adds, planned: Vec<String>) -> Result<Adding> {
        let Adds { cmd, present, users } = adds;
        let before = lines(runner, &present)?;
        let names: BTreeSet<String> = planned.iter().filter(|n| !before.contains(*n)).cloned().collect();
        if !names.is_empty() {
            // A pin can switch an app to a different runtime. Undo them together or the
            // app itself will keep that runtime alive when the pin is undone first.
            if let Some(Undo::RunPresent { cmd: remove, present: query, names: prior, users: check }) =
                self.steps.last_mut()
                && users.is_some()
                && *remove == cmd
                && *query == present
                && *check == users
                && planned.iter().any(|name| prior.contains(name))
            {
                prior.extend(names.iter().cloned());
                self.persist()?;
            } else {
                let (cmd, present, names) = (cmd.clone(), present.clone(), names.iter().cloned().collect());
                self.record(Undo::RunPresent { cmd, present, names, users })?;
            }
        }
        Ok(Adding { cmd, present, before, names })
    }

    /// Runs `act` after [`Journal::adds`].
    pub fn adding<T>(
        &mut self,
        runner: &dyn Runner,
        adds: Adds,
        planned: Vec<String>,
        act: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let adding = self.adds(runner, adds, planned)?;
        let done = act();
        adding.unannounced(runner);
        done
    }

    /// Puts what is known once a change ran in place of the step recorded ahead of it.
    pub fn settle(&mut self, undo: Option<Undo>) -> Result<()> {
        self.steps.pop();
        self.steps.extend(undo);
        self.persist()
    }

    /// Records that a full upgrade comes next. See [`Undo::Upgraded`].
    pub fn upgrading(&mut self, moves: Moves) -> Result<()> {
        if moves.to.is_empty() {
            return Ok(());
        }
        let (kept, commit) = (self.path.with_file_name(UPGRADED), self.commit.clone());
        self.record(Undo::Upgraded { moves, kept, commit })
    }

    /// Says what the upgrade that comes next moves, for the [`Undo::Reverse`] recorded for it. One
    /// that came before it and failed moved nothing.
    pub fn reversible(&mut self, planned: Moves) -> Result<()> {
        for step in &mut self.steps {
            if let Undo::Reverse { moves, .. } = step {
                *moves = Some(Box::new(planned.clone()));
            }
        }
        self.persist()
    }

    /// Records that the upgrades announced so far succeeded.
    pub fn moved(&mut self) -> Result<()> {
        for step in &mut self.steps {
            match step {
                Undo::Upgraded { moves, .. } => moves.done = true,
                Undo::Reverse { moves: Some(moves), .. } => moves.done = true,
                _ => {}
            }
        }
        self.persist()
    }

    /// Runs `act`, which moves the system from the state in the file `current` to a new one, with
    /// `cmd` recorded first as the way back.
    pub fn activating<T>(
        &mut self,
        cmd: Cmd,
        current: &Path,
        from: String,
        act: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.record(Undo::Activate { cmd, current: current.into(), from, to: None })?;
        let done = act();
        let now = state_id(current);
        if let Some(Undo::Activate { to, .. }) = self.steps.last_mut() {
            *to = now;
        }
        self.persist()?;
        done
    }

    /// The commit an upgrade that did not end well left the system of `state_dir` at, also while its
    /// journal still waits to be undone.
    pub fn upgraded(state_dir: &Path, runner: &dyn Runner) -> Result<Option<String>> {
        for step in read(&Journal::paths(state_dir).0)?.map(|j| j.steps).unwrap_or_default() {
            if let Undo::Upgraded { moves, commit, .. } = step
                && moves.whole(runner)?
                && commit.is_some()
            {
                return Ok(commit);
            }
        }
        match fs::read_to_string(state_dir.join(UPGRADED)) {
            Ok(commit) => Ok(Some(commit.trim().to_string())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).context("reading what the last upgrade left"),
        }
    }

    /// Forgets [`Journal::upgraded`], once an apply has converged the system to a commit.
    pub fn forget_upgraded(state_dir: &Path) -> Result<()> {
        remove_any(&state_dir.join(UPGRADED))
    }

    /// Save whatever is at `path` (file, symlink or directory) so a rollback restores it, and
    /// record the step. Call before writing, replacing or removing `path`.
    pub fn backup(&mut self, path: &Path) -> Result<()> {
        self.save(path, false)
    }

    /// [`Journal::backup`] of a file that undoing a later command needs as this apply writes it.
    pub fn backup_for_commands(&mut self, path: &Path) -> Result<()> {
        self.save(path, true)
    }

    fn save(&mut self, path: &Path, for_commands: bool) -> Result<()> {
        let backup = match fs::symlink_metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
            Ok(_) => {
                let dest = self.backups.join(self.steps.len().to_string());
                copy_any(path, &dest).with_context(|| format!("backing up {}", path.display()))?;
                Some(dest)
            }
        };
        self.record(Undo::RestorePath { path: path.into(), backup, for_commands })
    }

    /// Replay the steps backwards, the late ones last. Keeps going past a failing step and
    /// reports all of them. A command that has run leaves the journal on disk before the next step,
    /// so a crash never runs it again on what later steps restored: a package reinstall ahead of
    /// the `pacman.conf` it needs would otherwise be replayed against the old one.
    ///
    /// A step that failed stays, with the backups, for [`Journal::recover`] to try again. So does an
    /// [`Undo::Reverse`] while the repositories it works from are not back.
    pub fn rollback(mut self, runner: &dyn Runner) -> Result<()> {
        let mut errors = Vec::new();
        self.steps.sort_by_key(|s| !s.is_late());
        let mut failed: Vec<PathBuf> = Vec::new();
        let mut command_failed = false;
        let mut unconfigured = false;
        for i in (0..self.steps.len()).rev() {
            let step = &self.steps[i];
            if unconfigured && matches!(step, Undo::Reverse { .. }) {
                errors.push(format!("{} waits until the repositories are back", step.name()));
                continue;
            }
            if let Err(e) = undo(step, runner) {
                let (name, e) = (step.name(), format!("{e:#}"));
                errors.push(if e.contains(&name) { e } else { format!("{name}: {e}") });
                failed.extend(step.paths().map(Path::to_path_buf));
                command_failed |= step.paths().next().is_none();
                unconfigured |= step.configures();
                continue;
            }
            // Tried again, a failed step would write over what an older backup of its path put
            // back here, so that one goes again after it. A late step needs all of them.
            let again = match step {
                step if step.is_late() => !errors.is_empty(),
                Undo::RestorePath { for_commands: true, .. } if command_failed => true,
                step => step.paths().any(|p| failed.iter().any(|f| p.starts_with(f) || f.starts_with(p))),
            };
            if again {
                continue;
            }
            let step = self.steps.remove(i);
            if step.paths().next().is_none()
                && let Err(e) = self.persist()
            {
                errors.push(format!("recording that {} was undone: {e:#}", step.name()));
            }
        }
        let list = errors.join("\n  ");
        if self.steps.is_empty() {
            self.finish()?;
            return if errors.is_empty() { Ok(()) } else { Err(anyhow!("rolled back, but\n  {list}")) };
        }
        self.persist()?;
        bail!(
            "rollback left {} step(s) undone, and the next run tries them again:\n  {list}\n{}",
            errors.len(),
            give_up(&self.path)
        )
    }

    /// The apply succeeded: drop the journal and its backups. The journal goes first, since a
    /// journal whose backups are gone would make `recover` delete the live files.
    pub fn finish(self) -> Result<()> {
        remove_any(&self.path)?;
        // Back after a power cut, it would undo what was done since.
        if let Some(dir) = self.path.parent() {
            fs::File::open(dir)?.sync_all()?;
        }
        remove_any(&self.backups)
    }
}

/// Beside the journal, with the commit of an upgrade whose packages stayed when the rest was undone.
const UPGRADED: &str = "upgraded";

fn lines(runner: &dyn Runner, cmd: &Cmd) -> Result<BTreeSet<String>> {
    Ok(runner.check(cmd)?.stdout.lines().filter(|l| !l.is_empty()).map(str::to_string).collect())
}

/// Leaves `names` in `stale`, a name per line.
fn remake(stale: &Path, names: &[String]) -> Result<()> {
    let mut all = remade(stale)?;
    all.extend(names.iter().cloned());
    eprintln!("fspec: {} could not be put back, so the next apply installs it again", names.join(", "));
    remaining(stale, &all)
}

/// Writes what [`remade`] reads.
pub fn remaining(stale: &Path, names: &BTreeSet<String>) -> Result<()> {
    match names.is_empty() {
        true => remove_any(stale),
        false => {
            crate::flock::write_synced(stale, names.iter().map(|n| format!("{n}\n")).collect::<String>().as_bytes())
        }
    }
}

/// The packages [`Undo::Remake`] left for this apply.
pub fn remade(stale: &Path) -> Result<BTreeSet<String>> {
    match fs::read_to_string(stale) {
        Ok(text) => Ok(text.lines().map(str::to_string).collect()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", stale.display())),
    }
}

/// The id in a file like moss's `/usr/.stateID`.
fn state_id(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|id| id.trim().to_string())
}

fn read(path: &Path) -> Result<Option<OnDisk>> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    serde_json::from_str(&text).map(Some).with_context(|| format!("parsing {}\n{}", path.display(), give_up(path)))
}

/// The one way past a journal that cannot be undone, since no apply runs while it is there.
fn give_up(journal: &Path) -> String {
    // SAFETY: geteuid has no preconditions.
    let sudo = if unsafe { libc::geteuid() } == 0 { "sudo " } else { "" };
    format!("To give up on that and keep the system as it is now: `{sudo}rm {}`", journal.display())
}

/// The generation in the `state.json` at `path`, `None` when there is none.
fn committed_generation(path: &Path) -> Result<Option<u64>> {
    #[derive(Deserialize)]
    struct Generation {
        #[serde(default)]
        generation: u64,
    }
    match fs::read(path) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice::<Generation>(&bytes)
                .with_context(|| format!("parsing {}", path.display()))?
                .generation,
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn undo(step: &Undo, runner: &dyn Runner) -> Result<()> {
    match step {
        Undo::RestorePath { path, backup, .. } => {
            if let Some(b) = backup.as_ref().filter(|b| fs::symlink_metadata(b).is_err()) {
                bail!("not restoring {}: its backup {} is missing", path.display(), b.display());
            }
            let is_file = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_file());
            match backup {
                // With a rename, so that a crash in a rollback leaves one of the two: without an
                // `/etc/pacman.conf` a Mac no longer passes for the host whose journal restores it.
                Some(b) if is_file(b) && is_file(path) => crate::flock::restore_synced(b, path),
                Some(b) => {
                    remove_any(path)?;
                    copy_any(b, path)
                }
                None => remove_any(path),
            }
            .with_context(|| step.name())
        }
        Undo::Move { from, to } => {
            if fs::symlink_metadata(from).is_ok() {
                move_any(from, to)?;
            }
            Ok(())
        }
        Undo::RunMissing { cmd, names, present, unless } => {
            let present = runner.check(present)?.stdout;
            let there = |name: &String| present.lines().any(|l| l == name);
            let missing: Vec<&String> = names.iter().filter(|n| !there(n)).collect();
            if missing.is_empty() || (!unless.is_empty() && unless.iter().all(there)) {
                return Ok(());
            }
            runner.check(&cmd.clone().args(missing)).map(drop)
        }
        Undo::RunPresent { cmd, present, names, users } => {
            let present = lines(runner, present)?;
            let used = match users {
                Some(users) => lines(runner, users)?,
                None => BTreeSet::new(),
            };
            let needed = |name: &String| {
                used.iter()
                    .filter_map(|l| l.split_once('\t'))
                    .any(|(by, needs)| needs == name && !names.iter().any(|n| n == by))
            };
            let (kept, gone): (Vec<&String>, Vec<&String>) =
                names.iter().filter(|n| present.contains(*n)).partition(|n| needed(n));
            for name in kept {
                eprintln!("fspec: {name} stays: something installed since needs it");
            }
            if gone.is_empty() {
                return Ok(());
            }
            runner.check(&cmd.clone().args(gone)).map(drop)
        }
        Undo::Upgraded { moves, kept, commit } => match (moves.whole(runner)?, commit) {
            (true, Some(commit)) => crate::flock::write_synced(kept, format!("{commit}\n").as_bytes()),
            _ => Ok(()),
        },
        Undo::Reverse { refresh, cmd, moves } => {
            runner.check(refresh)?;
            let Some(moves) = moves else { return Ok(()) };
            match moves.progress(runner)? {
                Progress::Ahead => Ok(()),
                Progress::Whole | Progress::Within => {
                    let ok: &[i32] = if cmd.program == "zypper" { &[0, crate::zypp::SCRIPT_FAILED] } else { &[0] };
                    runner.check_ok(cmd, ok).map(drop)
                }
                Progress::Elsewhere => bail!(
                    "a system upgrade was cut off, and the packages it was to move are at other versions than it \
                     knew or planned, so whether they are its own cannot be told; `{}` brings the system to one state",
                    moves.finish
                ),
            }
        }
        Undo::Unsure { present, before, how } => {
            let now = lines(runner, present)?;
            if now.iter().eq(before.iter().collect::<BTreeSet<_>>()) {
                return Ok(());
            }
            bail!(
                "the change was cut off while it installed something, and what `{present}` prints is not what it \
                   was before; {how}"
            )
        }
        Undo::Remake { cmd, names, stale } => {
            let Some(cmd) = cmd else { return remake(stale, names) };
            match runner.check(cmd) {
                Ok(_) => Ok(()),
                Err(e) => {
                    eprintln!("fspec: {e:#}");
                    remake(stale, names)
                }
            }
        }
        Undo::Activate { cmd, current, from, to } => match state_id(current) {
            Some(now) if now == *from => Ok(()),
            Some(now) if to.as_ref() == Some(&now) => runner.check(cmd).map(drop),
            now => bail!(
                "the system is at state {}, and not at the one the interrupted change is known to have led to, so \
                 going back to {from} could take away what was changed since; `{cmd}` does it anyway",
                now.as_deref().unwrap_or("unknown")
            ),
        },
        Undo::Run { cmd } | Undo::Late { cmd } => runner.check(cmd).map(drop),
    }
}

/// Rename `from` to `to`, copying across filesystems when a rename cannot.
pub fn move_any(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    copy_any(from, to).and_then(|()| remove_any(from)).with_context(|| format!("moving {}", from.display()))
}

/// Copy a file, symlink (as a symlink) or directory tree, preserving permissions.
pub fn copy_any(from: &Path, to: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(from)?;
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    if meta.file_type().is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(from)?, to)?;
    } else if meta.is_dir() {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            // A supervisor renames its status files in place, so an entry can vanish mid-copy.
            match copy_any(&entry.path(), &to.join(entry.file_name())) {
                Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == ErrorKind::NotFound) => {}
                r => r?,
            }
        }
        fs::set_permissions(to, meta.permissions())?;
    } else if meta.is_file() {
        fs::copy(from, to)?;
        // pacman downloads a database again only when the server's is newer than its own copy.
        // Best effort: a copy without write permission takes no new time.
        let times = fs::FileTimes::new().set_modified(meta.modified()?);
        let _ = fs::File::options().write(true).open(to).and_then(|f| f.set_times(times));
    }
    // FIFOs and sockets, like the `supervise/` pipes in a running runit or s6 service directory,
    // belong to the supervisor, which recreates them.
    Ok(())
}

/// Remove a file, symlink or directory tree; a missing path is fine.
pub fn remove_any(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(m) if m.is_dir() => fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display())),
        Ok(_) => fs::remove_file(path).with_context(|| format!("removing {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::RecordingRunner;

    #[test]
    fn a_restored_file_replaces_the_new_one_whole_and_keeps_its_time() {
        let dir = tempfile::tempdir().unwrap();
        let (path, new) = (dir.path().join("pacman.conf"), dir.path().join("new"));
        fs::write(&path, "old").unwrap();
        let then = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        fs::File::options().write(true).open(&path).unwrap().set_modified(then).unwrap();
        let mut j = Journal::begin(&dir.path().join("state"), 1).unwrap();
        j.backup(&path).unwrap();
        fs::write(&path, "new").unwrap();
        fs::hard_link(&path, &new).unwrap();
        j.rollback(&RecordingRunner::default()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(fs::read_to_string(&new).unwrap(), "new");
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), then);
    }

    #[test]
    fn a_rollback_touches_nothing_beside_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.conf");
        fs::write(&path, "old").unwrap();
        let beside = dir.path().join(".a.conf.fspec-undo");
        fs::create_dir(&beside).unwrap();
        fs::write(beside.join("theirs"), "kept").unwrap();
        let mut j = Journal::begin(&dir.path().join("state"), 1).unwrap();
        j.backup(&path).unwrap();
        fs::write(&path, "new").unwrap();
        j.rollback(&RecordingRunner::default()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(fs::read_to_string(beside.join("theirs")).unwrap(), "kept");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    /// Stops like a power cut at the command `cut`.
    struct Cut(RecordingRunner);

    impl Runner for Cut {
        fn run(&self, cmd: &Cmd) -> Result<crate::runner::Output> {
            assert_ne!(cmd.program, "cut");
            self.0.run(cmd)
        }
    }

    #[test]
    fn a_command_a_cut_off_rollback_ran_is_not_run_on_the_files_it_restored() {
        let dir = tempfile::tempdir().unwrap();
        let (state, conf) = (dir.path().join("state"), dir.path().join("pacman.conf"));
        fs::write(&conf, "old").unwrap();
        let mut j = Journal::begin(&state, 1).unwrap();
        j.record(Undo::Run { cmd: Cmd::new("cut") }).unwrap();
        j.backup(&conf).unwrap();
        j.record(Undo::Run { cmd: Cmd::new("reinstall") }).unwrap();
        fs::write(&conf, "new").unwrap();
        let cut = Cut(RecordingRunner::default());
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| j.rollback(&cut))).unwrap_err();
        assert_eq!((cut.0.lines(), fs::read_to_string(&conf).unwrap()), (vec!["reinstall".to_string()], "old".into()));
        let runner = RecordingRunner::default();
        assert!(Journal::recover(&state, &runner).unwrap());
        assert_eq!(runner.lines(), ["cut"]);
    }

    fn fails(line: &str) -> RecordingRunner {
        let runner = RecordingRunner::default();
        runner.respond(line, crate::runner::Output { status: 1, stderr: "offline".into(), ..Default::default() });
        runner
    }

    #[test]
    fn a_step_that_failed_is_kept_and_the_error_says_how_to_give_up_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let (state, conf) = (dir.path().join("state"), dir.path().join("a.conf"));
        fs::write(&conf, "old").unwrap();
        let mut j = Journal::begin(&state, 1).unwrap();
        j.backup(&conf).unwrap();
        j.record(Undo::Run { cmd: Cmd::new("reinstall") }).unwrap();
        j.record(Undo::Run { cmd: Cmd::new("other") }).unwrap();
        fs::write(&conf, "new").unwrap();
        j.rollback(&fails("reinstall")).unwrap_err();
        assert_eq!(fs::read_to_string(&conf).unwrap(), "old");

        // Changed since, by hand: what was undone is not undone again.
        fs::write(&conf, "mine").unwrap();
        let runner = fails("reinstall");
        let err = format!("{:#}", Journal::recover(&state, &runner).unwrap_err());
        assert_eq!(runner.lines(), ["reinstall"]);
        let journal = state.join("journal.json");
        for part in ["reinstall", "offline", &format!("rm {}`", journal.display())] {
            assert!(err.contains(part), "{part} in {err}");
        }
        assert!(Journal::begin(&state, 2).is_err());
        assert!(Journal::recover(&state, &RecordingRunner::default()).unwrap());
        assert_eq!((journal.exists(), fs::read_to_string(&conf).unwrap()), (false, "mine".into()));

        fs::write(&journal, "{").unwrap();
        let err = format!("{:#}", Journal::recover(&state, &runner).unwrap_err());
        assert!(err.contains(&format!("rm {}`", journal.display())), "{err}");
        fs::remove_file(&journal).unwrap();
        Journal::begin(&state, 2).unwrap();
    }

    #[test]
    fn a_restore_tried_again_ends_at_the_oldest_backup() {
        let dir = tempfile::tempdir().unwrap();
        let (state, conf) = (dir.path().join("state"), dir.path().join("a.conf"));
        fs::write(&conf, "oldest").unwrap();
        let mut j = Journal::begin(&state, 1).unwrap();
        j.record(Undo::Late { cmd: Cmd::new("reload") }).unwrap();
        for next in ["between", "new"] {
            j.backup(&conf).unwrap();
            fs::write(&conf, next).unwrap();
        }
        let (backup, away) = (state.join("journal-backups/2"), dir.path().join("away"));
        fs::rename(&backup, &away).unwrap();
        let err = format!("{:#}", j.rollback(&RecordingRunner::default()).unwrap_err());
        assert!(err.contains(&format!("restoring {} from {}", conf.display(), backup.display())), "{err}");
        assert_eq!(fs::read_to_string(&conf).unwrap(), "oldest");
        fs::rename(&away, &backup).unwrap();
        let runner = RecordingRunner::default();
        assert!(Journal::recover(&state, &runner).unwrap());
        assert_eq!((fs::read_to_string(&conf).unwrap(), runner.lines()), ("oldest".into(), vec!["reload".into()]));
    }

    #[test]
    fn a_removal_is_undone_for_what_is_gone_until_its_replacement_is_in() {
        let dir = tempfile::tempdir().unwrap();
        let undo = |installed: &str, unless: &[&str]| {
            let runner = RecordingRunner::default();
            runner.respond("query", crate::runner::Output { stdout: installed.into(), ..Default::default() });
            let mut j = Journal::begin(dir.path(), 1).unwrap();
            j.record(Undo::RunMissing {
                cmd: Cmd::new("reinstall"),
                names: vec!["rust".into(), "lts".into()],
                present: Cmd::new("query"),
                unless: unless.iter().map(|n| n.to_string()).collect(),
            })
            .unwrap();
            j.rollback(&runner).unwrap();
            runner.lines()[1..].to_vec()
        };
        assert_eq!(undo("rust-src\n", &["rustup"]), ["reinstall rust lts"]);
        assert_eq!(undo("lts\n", &["rustup"]), ["reinstall rust"]);
        assert_eq!(undo("lts\nrustup\n", &["rustup", "gcc"]), ["reinstall rust"]);
        assert!(undo("rustup\n", &["rustup"]).is_empty());
        assert!(undo("lts\nrust\n", &[]).is_empty());
        assert_eq!(undo("", &[]), ["reinstall rust lts"]);
    }

    /// A package manager whose packages are the lines `query` prints. It stops like a power cut
    /// ahead of the command `cut`.
    #[derive(Default)]
    struct Packages {
        there: std::sync::Mutex<BTreeSet<String>>,
        users: String,
        cut: &'static str,
    }

    impl Packages {
        fn with(names: &[&str]) -> Packages {
            let there = std::sync::Mutex::new(names.iter().map(ToString::to_string).collect());
            Packages { there, ..Packages::default() }
        }

        fn names(&self) -> Vec<String> {
            self.there.lock().unwrap().iter().cloned().collect()
        }

        fn install(&self, names: &[&str]) -> Result<()> {
            names.iter().for_each(|n| self.add(n));
            Ok(())
        }

        fn add(&self, name: &str) {
            self.there.lock().unwrap().insert(name.into());
        }
    }

    impl Runner for Packages {
        fn run(&self, cmd: &Cmd) -> Result<crate::runner::Output> {
            if cmd.program == self.cut {
                panic!("the power is cut");
            }
            let stdout = match cmd.program.as_str() {
                "query" => self.names().join("\n"),
                "users" => self.users.clone(),
                "install" => {
                    cmd.args.iter().for_each(|a| self.add(a));
                    String::new()
                }
                "remove" => {
                    self.there.lock().unwrap().retain(|n| !cmd.args.contains(n));
                    String::new()
                }
                other => panic!("{other}"),
            };
            Ok(crate::runner::Output { stdout, ..Default::default() })
        }
    }

    fn cut_off<T>(f: impl FnOnce() -> T) {
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err(), "nothing was cut off");
    }

    fn adds() -> Adds {
        Adds { cmd: Cmd::new("remove"), present: Cmd::new("query"), users: None }
    }

    fn planned() -> Vec<String> {
        ["app", "bash", "lib"].map(String::from).into()
    }

    #[test]
    fn an_install_cut_off_anywhere_is_undone_by_what_it_said_it_would_add() {
        let install = || Cmd::new("install").args(["app", "lib"]);
        // Ahead of the install, within it, and after it. The last is what an install that then fails is.
        for (at, landed) in [("before", &[][..]), ("within", &["lib"][..]), ("after", &["app", "lib"][..])] {
            let dir = tempfile::tempdir().unwrap();
            let machine = Packages::with(&["bash"]);
            cut_off(|| {
                let mut j = Journal::begin(dir.path(), 1).unwrap();
                j.adding(&machine, adds(), planned(), || -> Result<()> {
                    match at {
                        "after" => drop(machine.check(&install())?),
                        _ => landed.iter().for_each(|n| machine.add(n)),
                    }
                    panic!("the power is cut")
                })
            });
            // Installed by hand before anything recovers.
            machine.add("theirs");
            assert!(Journal::recover(dir.path(), &machine).unwrap());
            assert_eq!(machine.names(), ["bash", "theirs"], "{at}");
            assert!(!dir.path().join("journal.json").exists());
        }
    }

    #[test]
    fn a_recovery_cut_off_at_the_removal_does_it_the_next_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut machine = Packages::with(&[]);
        let mut j = Journal::begin(dir.path(), 1).unwrap();
        j.adding(&machine, adds(), planned(), || machine.install(&["app"])).unwrap();
        drop(j);
        machine.cut = "remove";
        cut_off(|| Journal::recover(dir.path(), &machine));
        assert_eq!(machine.names(), ["app"]);
        machine.cut = "";
        assert!(Journal::recover(dir.path(), &machine).unwrap());
        assert!(machine.names().is_empty());
    }

    #[test]
    fn nothing_is_installed_when_its_undo_cannot_be_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let machine = Packages::default();
        let mut j = Journal::begin(&dir.path().join("state"), 1).unwrap();
        fs::remove_dir_all(dir.path().join("state")).unwrap();
        j.adding(&machine, adds(), planned(), || machine.install(&["app"])).unwrap_err();
        assert!(machine.names().is_empty());
    }

    #[test]
    fn recovery_removes_the_dependency_a_pin_added_along_with_its_app() {
        let dir = tempfile::tempdir().unwrap();
        let mut machine = Packages::with(&[]);
        let mut j = Journal::begin(dir.path(), 1).unwrap();
        let with_users = || Adds { users: Some(Cmd::new("users")), ..adds() };
        for runtime in ["first", "pinned"] {
            let plan = vec!["app".into(), runtime.into()];
            j.adding(&machine, with_users(), plan, || machine.install(&["app", runtime])).unwrap();
        }
        drop(j);
        machine.add("theirs");
        machine.users = "app\tpinned\ntheirs\tfirst\n".into();
        assert!(Journal::recover(dir.path(), &machine).unwrap());
        assert_eq!(machine.names(), ["first", "theirs"]);
    }

    #[test]
    fn what_something_installed_since_needs_stays() {
        let dir = tempfile::tempdir().unwrap();
        let mut machine = Packages::with(&[]);
        let mut j = Journal::begin(dir.path(), 1).unwrap();
        let with_users = Adds { users: Some(Cmd::new("users")), ..adds() };
        j.adding(&machine, with_users, planned(), || machine.install(&["app", "lib"])).unwrap();
        machine.add("theirs");
        machine.users = "app\tlib\ntheirs\tlib\n".into();
        j.rollback(&machine).unwrap();
        assert_eq!(machine.names(), ["lib", "theirs"]);
    }

    fn moves(from: &[&str], to: &[&str]) -> Moves {
        let own = |of: &[&str]| of.iter().map(ToString::to_string).collect();
        let (present, finish) = (Cmd::new("query"), Cmd::new("finish"));
        Moves { present, finish, from: own(from), to: own(to), pending: None, done: false }
    }

    /// What there is at recovery after a cut at an upgrade of `linux` and `btop`, and whether it is in,
    /// `None` for a part of it.
    const LANDINGS: [(&[&str], Option<bool>); 10] = [
        (&["linux 1", "btop 1", "sl 1"], Some(false)),
        // Unrelated ones someone removed or moved since.
        (&["linux 1", "btop 1"], Some(false)),
        (&["linux 1", "btop 1", "sl 2"], Some(false)),
        // One of its own someone removed since.
        (&["linux 1", "sl 1"], Some(false)),
        (&["linux 2", "btop 2"], Some(true)),
        (&["linux 2", "btop 1", "sl 1"], None),
        // The repositories had moved on by the time it ran.
        (&["linux 1", "btop 3", "sl 1"], None),
        (&["linux 2", "btop 3", "sl 1"], Some(true)),
        (&["linux 3", "btop 3", "sl 1"], Some(true)),
        (&["linux 2", "sl 1"], None),
    ];

    #[test]
    fn an_upgrade_is_kept_with_its_commit_only_when_all_it_said_it_would_move_is_in() {
        for (now, whole) in LANDINGS {
            let dir = tempfile::tempdir().unwrap();
            let mut j = Journal::begin_on(dir.path(), 1, None, Some("abc".into())).unwrap();
            j.upgrading(moves(&["linux 1", "btop 1"], &["linux 2", "btop 2"])).unwrap();
            drop(j);
            let machine = Packages::with(now);
            let upgraded = || Journal::upgraded(dir.path(), &machine);
            let Some(whole) = whole else {
                for err in [upgraded().unwrap_err(), Journal::recover(dir.path(), &machine).unwrap_err()] {
                    assert!(format!("{err:#}").contains("`finish`"), "{now:?}: {err:#}");
                }
                assert!(dir.path().join("journal.json").exists());
                continue;
            };
            let kept = whole.then(|| "abc".to_string());
            assert_eq!(upgraded().unwrap(), kept, "with the journal still there: {now:?}");
            assert!(Journal::recover(dir.path(), &machine).unwrap());
            assert_eq!(upgraded().unwrap(), kept, "{now:?}");
            Journal::forget_upgraded(dir.path()).unwrap();
            assert_eq!(upgraded().unwrap(), None);
        }
    }

    #[test]
    fn an_upgrade_without_a_commit_is_looked_into_all_the_same() {
        for (now, whole) in LANDINGS {
            let dir = tempfile::tempdir().unwrap();
            let mut j = Journal::begin(dir.path(), 1).unwrap();
            j.upgrading(moves(&["linux 1", "btop 1"], &["linux 2", "btop 2"])).unwrap();
            drop(j);
            let machine = Packages::with(now);
            let asked = [
                Journal::upgraded(dir.path(), &machine).map(|commit| assert_eq!(commit, None)),
                Journal::recover(dir.path(), &machine).map(drop),
            ];
            for asked in asked {
                assert_eq!(asked.is_ok(), whole.is_some(), "{now:?}");
                assert!(asked.err().is_none_or(|e| format!("{e:#}").contains("`finish`")), "{now:?}");
            }
            assert_eq!(dir.path().join("journal.json").exists(), whole.is_none(), "{now:?}");
        }
    }

    #[test]
    fn an_upgrade_is_in_only_once_the_package_manager_has_nothing_left_to_move() {
        let ends = |now: &str, pending: &str, status: i32| {
            let runner = RecordingRunner::default();
            let said =
                |stdout: &str, status| crate::runner::Output { stdout: stdout.into(), status, ..Default::default() };
            runner.respond("query", said(now, 0));
            runner.respond("pending", said(pending, status));
            let planned = moves(&["linux 1", "btop 1"], &["linux 2", "btop 2", "fmt 2"]);
            Moves { pending: Some(Cmd::new("pending")), ..planned }.whole(&runner).ok()
        };
        // The lists that btop 3 came from have a new curl too.
        assert_eq!(ends("linux 2\nbtop 3\nfmt 2\ncurl 1", "curl 2", 0), None);
        assert_eq!(ends("linux 2\nbtop 3\nfmt 3\ncurl 2", "", 0), Some(true));
        assert_eq!(ends("linux 2\nbtop 2\nfmt 2", "", 1), None, "it cannot say");
        // The old repositories are back, and have nothing newer than the package that was left behind.
        assert_eq!(ends("linux 2\nbtop 1\nfmt 2", "", 0), None);
        assert_eq!(ends("linux 1\nbtop 1", "linux 2\nbtop 2\nfmt 2", 0), Some(false));
    }

    #[test]
    fn an_upgrade_that_said_it_succeeded_is_whole_at_whatever_versions() {
        let dir = tempfile::tempdir().unwrap();
        let mut j = Journal::begin_on(dir.path(), 1, None, Some("abc".into())).unwrap();
        j.upgrading(moves(&["btop 1"], &["btop 2"])).unwrap();
        j.moved().unwrap();
        j.rollback(&Packages::with(&["btop 3"])).unwrap();
        assert_eq!(Journal::upgraded(dir.path(), &Packages::default()).unwrap(), Some("abc".into()));
    }

    #[test]
    fn a_reversed_upgrade_runs_last_and_only_when_it_moved_packages() {
        for (now, whole) in LANDINGS {
            // All of it at versions nobody planned can as well be someone's own upgrade.
            let unclear = now.contains(&"linux 3");
            let dir = tempfile::tempdir().unwrap();
            let (state, repo) = (dir.path().join("state"), dir.path().join("oss.repo"));
            fs::write(&repo, "old").unwrap();
            let runner = RecordingRunner::default();
            let mut j = Journal::begin(&state, 1).unwrap();
            j.backup(&repo).unwrap();
            fs::write(&repo, "new").unwrap();
            j.record(Undo::Reverse { refresh: Cmd::new("refresh"), cmd: Cmd::new("downgrade"), moves: None }).unwrap();
            j.reversible(moves(&["linux 1", "btop 1"], &["linux 2", "btop 2"])).unwrap();
            j.record(Undo::Run { cmd: Cmd::new("removelock") }).unwrap();
            runner.respond("query", crate::runner::Output { stdout: now.join("\n"), ..Default::default() });
            drop(j);
            let undone = Journal::recover(&state, &runner);
            assert_eq!(fs::read_to_string(&repo).unwrap(), "old");
            let lines = runner.lines();
            assert_eq!(lines[..3], ["removelock", "refresh", "query"], "{now:?}");
            let down = lines.iter().any(|l| l == "downgrade");
            assert_eq!((undone.is_ok(), down), (!unclear, whole != Some(false) && !unclear), "{now:?}");
        }
    }

    #[test]
    fn a_reversal_waits_for_the_repositories_and_for_nothing_else() {
        let (zypper, npm) = (Cmd::new("zypper").args(["modifyrepo", "--enable", "oss"]), Cmd::new("npm").arg("i"));
        for (step, waits) in [(zypper, true), (npm, false)] {
            let dir = tempfile::tempdir().unwrap();
            let mut j = Journal::begin(dir.path(), 1).unwrap();
            j.record(Undo::Run { cmd: step.clone() }).unwrap();
            j.record(Undo::Reverse { refresh: Cmd::new("refresh"), cmd: Cmd::new("downgrade"), moves: None }).unwrap();
            j.reversible(Moves { done: true, ..moves(&[], &[]) }).unwrap();
            let runner = fails(&step.to_string());
            let err = format!("{:#}", j.rollback(&runner).unwrap_err());
            assert_eq!(runner.lines().contains(&"downgrade".to_string()), !waits, "{err}");
            assert_eq!(err.contains("waits until the repositories are back"), waits, "{err}");
            let runner = RecordingRunner::default();
            assert!(Journal::recover(dir.path(), &runner).unwrap());
            assert_eq!(runner.lines(), [&step.to_string(), "refresh", "downgrade"]);
        }
    }

    #[test]
    fn an_install_without_a_plan_is_refused_once_something_changed() {
        let dir = tempfile::tempdir().unwrap();
        let machine = Packages::with(&["a"]);
        let mut j = Journal::begin(dir.path(), 1).unwrap();
        let how = "run `remove <name>`".to_string();
        j.record(Undo::Unsure { present: Cmd::new("query"), before: vec!["a".into()], how }).unwrap();
        machine.add("b");
        let err = format!("{:#}", j.rollback(&machine).unwrap_err());
        assert!(err.contains("run `remove <name>`") && err.contains("rm "), "{err}");
        assert_eq!(machine.names(), ["a", "b"]);
        machine.there.lock().unwrap().remove("b");
        assert!(Journal::recover(dir.path(), &machine).unwrap(), "back as it was, there is nothing to ask");
    }

    #[test]
    fn a_package_that_cannot_be_put_back_is_left_for_the_next_apply() {
        for cmd in [None, Some(Cmd::new("reinstall"))] {
            let dir = tempfile::tempdir().unwrap();
            let stale = dir.path().join("stale");
            let mut j = Journal::begin(&dir.path().join("state"), 1).unwrap();
            for name in ["lib", "app"] {
                j.record(Undo::Remake { cmd: cmd.clone(), names: vec![name.into()], stale: stale.clone() }).unwrap();
            }
            j.rollback(&fails("reinstall")).unwrap();
            assert_eq!(remade(&stale).unwrap().into_iter().collect::<Vec<_>>(), ["app", "lib"]);
        }
    }

    #[test]
    fn a_system_state_is_left_only_when_the_change_is_known_to_have_led_to_it() {
        // Where the change got to before the power went, and where the system is at recovery.
        for (reached, recorded, now, back) in [
            ("7", false, "7", Some(false)),
            ("8", true, "8", Some(true)),
            ("8", false, "8", None),
            ("8", true, "9", None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let id = dir.path().join("id");
            fs::write(&id, "7\n").unwrap();
            let state = dir.path().join("state");
            let mut j = Journal::begin(&state, 1).unwrap();
            let act = || {
                fs::write(&id, reached).unwrap();
                if !recorded {
                    panic!("the power is cut");
                }
                Ok(())
            };
            let run = std::panic::AssertUnwindSafe(|| j.activating(Cmd::new("activate"), &id, "7".into(), act));
            assert_eq!(std::panic::catch_unwind(run).is_ok(), recorded);
            fs::write(&id, now).unwrap();
            let runner = RecordingRunner::default();
            let undone = Journal::recover(&state, &runner);
            assert_eq!(undone.is_ok(), back.is_some(), "{now}");
            assert_eq!(runner.lines().len(), usize::from(back == Some(true)), "{now}");
        }
    }

    #[test]
    fn a_file_a_pending_command_writes_is_restored_after_each_try() {
        let dir = tempfile::tempdir().unwrap();
        let (state, conf) = (dir.path().join("state"), dir.path().join("pacman.conf"));
        fs::write(&conf, "old").unwrap();
        let mut j = Journal::begin(&state, 1).unwrap();
        j.backup_for_commands(&conf).unwrap();
        j.record(Undo::Run { cmd: Cmd::new("reinstall") }).unwrap();
        j.rollback(&fails("reinstall")).unwrap_err();
        for runner in [fails("reinstall"), RecordingRunner::default()] {
            fs::write(&conf, "new").unwrap();
            let done = Journal::recover(&state, &runner);
            assert_eq!(
                (done.is_ok(), fs::read_to_string(&conf).unwrap()),
                (!state.join("journal.json").exists(), "old".into())
            );
        }
        assert!(!state.join("journal.json").exists());
    }

    #[test]
    fn rollback_restores_files_and_runs_commands() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let existing = dir.path().join("etc/existing");
        let created = dir.path().join("etc/created");
        fs::create_dir_all(existing.parent().unwrap()).unwrap();
        fs::write(&existing, "old").unwrap();

        let mut j = Journal::begin(&state, 1).unwrap();
        j.backup(&existing).unwrap();
        fs::write(&existing, "new").unwrap();
        j.backup(&created).unwrap();
        fs::write(&created, "new").unwrap();
        j.record(Undo::Run { cmd: Cmd::new("flatpak").args(["uninstall", "-y", "x"]) }).unwrap();

        let runner = RecordingRunner::default();
        // A crash here leaves the journal on disk; the next run recovers from it.
        drop(j);
        assert!(Journal::begin(&state, 2).is_err());
        assert!(Journal::recover(&state, &runner).unwrap());
        assert_eq!(fs::read_to_string(&existing).unwrap(), "old");
        assert!(!created.exists());
        assert_eq!(runner.lines(), ["flatpak uninstall -y x"]);
        assert!(!state.join("journal.json").exists());
        assert!(!Journal::recover(&state, &runner).unwrap());
    }

    #[test]
    fn late_steps_run_after_every_other_step_even_after_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let mut j = Journal::begin(&state, 1).unwrap();
        j.record(Undo::Run { cmd: Cmd::new("a") }).unwrap();
        j.record(Undo::Late { cmd: Cmd::new("reload") }).unwrap();
        j.record(Undo::Run { cmd: Cmd::new("c") }).unwrap();
        drop(j);
        let runner = RecordingRunner::default();
        assert!(Journal::recover(&state, &runner).unwrap());
        assert_eq!(runner.lines(), ["c", "a", "reload"]);
    }

    #[test]
    fn recover_keeps_an_apply_whose_state_was_saved() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let file = dir.path().join("etc/file");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "old").unwrap();

        let mut j = Journal::begin(&state, 3).unwrap();
        j.backup(&file).unwrap();
        fs::write(&file, "new").unwrap();
        fs::write(state.join("state.json"), r#"{"version":1,"generation":3}"#).unwrap();
        // A crash after the state is saved, before `finish` drops the journal.
        drop(j);
        let runner = RecordingRunner::default();
        assert!(Journal::recover(&state, &runner).unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), "new");
        assert!(!state.join("journal.json").exists() && !state.join("journal-backups").exists());
    }

    #[test]
    fn rollback_keeps_a_file_whose_backup_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let file = dir.path().join("etc/file");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "old").unwrap();

        let mut j = Journal::begin(&state, 1).unwrap();
        j.backup(&file).unwrap();
        fs::write(&file, "new").unwrap();
        remove_any(&state.join("journal-backups")).unwrap();
        drop(j);
        assert!(Journal::recover(&state, &RecordingRunner::default()).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "new");
    }

    #[test]
    fn backup_skips_fifos_in_a_service_directory() {
        let dir = tempfile::tempdir().unwrap();
        let svc = dir.path().join("sv/web");
        fs::create_dir_all(svc.join("supervise")).unwrap();
        fs::write(svc.join("run"), "#!/bin/sh\n").unwrap();
        let fifo = svc.join("supervise/control");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());

        let mut j = Journal::begin(&dir.path().join("state"), 1).unwrap();
        j.backup(&svc).unwrap();
        remove_any(&svc).unwrap();
        j.rollback(&RecordingRunner::default()).unwrap();
        assert_eq!(fs::read_to_string(svc.join("run")).unwrap(), "#!/bin/sh\n");
        assert!(svc.join("supervise").is_dir() && !fifo.exists());
    }
}
