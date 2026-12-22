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
    /// A command that needs every other step undone first, run after them: loading a launchd job
    /// again once the plist and the store's `current` link are back.
    Late { cmd: Cmd },
}

impl Undo {
    fn name(&self) -> String {
        match self {
            Undo::RestorePath { path, backup: Some(b), .. } => {
                format!("restoring {} from {}", path.display(), b.display())
            }
            Undo::RestorePath { path, backup: None, .. } => format!("removing {}", path.display()),
            Undo::Move { from, to } => format!("moving {} back to {}", from.display(), to.display()),
            Undo::RunMissing { cmd, names, .. } => format!("`{}`", cmd.clone().args(names)),
            Undo::Run { cmd } | Undo::Late { cmd } => format!("`{cmd}`"),
        }
    }

    /// The paths it writes itself, none for a command.
    fn paths(&self) -> impl Iterator<Item = &Path> {
        let (a, b) = match self {
            Undo::RestorePath { path, .. } => (Some(path), None),
            Undo::Move { from, to } => (Some(from), Some(to)),
            Undo::Run { .. } | Undo::RunMissing { .. } | Undo::Late { .. } => (None, None),
        };
        a.into_iter().chain(b).map(PathBuf::as_path)
    }
}

/// The undo log for one apply in one scope, at `<state dir>/journal.json`.
#[derive(Debug)]
pub struct Journal {
    path: PathBuf,
    backups: PathBuf,
    generation: u64,
    aurora: Option<LockedAurora>,
    steps: Vec<Undo>,
}

#[derive(Serialize, Deserialize)]
struct OnDisk {
    generation: u64,
    /// The publication the apply prepared an Aurora host for. The lock can name another one by the
    /// time a crash is recovered from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    aurora: Option<LockedAurora>,
    steps: Vec<Undo>,
}

impl Journal {
    fn paths(state_dir: &Path) -> (PathBuf, PathBuf) {
        (state_dir.join("journal.json"), state_dir.join("journal-backups"))
    }

    /// Start a journal. Fails if a previous apply left one behind; call [`Journal::recover`] first.
    pub fn begin(state_dir: &Path, generation: u64) -> Result<Journal> {
        Journal::begin_on(state_dir, generation, None)
    }

    /// [`Journal::begin`] for an apply that prepared the publication `aurora`.
    pub fn begin_on(state_dir: &Path, generation: u64, aurora: Option<LockedAurora>) -> Result<Journal> {
        let (path, backups) = Journal::paths(state_dir);
        if path.exists() {
            bail!("{} exists: a previous apply did not finish", path.display());
        }
        // Backups without a journal are what a crash inside `finish` leaves behind.
        remove_any(&backups)?;
        fs::create_dir_all(&backups).with_context(|| format!("creating {}", backups.display()))?;
        let j = Journal { path, backups, generation, aurora, steps: vec![] };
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
        let OnDisk { generation, aurora, steps } = on_disk;
        let journal = Journal { path, backups, generation, aurora, steps };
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
        let on_disk = OnDisk { generation: self.generation, aurora: self.aurora.clone(), steps: self.steps.clone() };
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

    /// Replay the steps backwards, [`Undo::Late`] ones last. Keeps going past a failing step and
    /// reports all of them. A command that has run leaves the journal on disk before the next step,
    /// so a crash never runs it again on what later steps restored: a package reinstall ahead of
    /// the `pacman.conf` it needs would otherwise be replayed against the old one.
    ///
    /// A step that failed stays, with the backups, for [`Journal::recover`] to try again.
    pub fn rollback(mut self, runner: &dyn Runner) -> Result<()> {
        let mut errors = Vec::new();
        self.steps.sort_by_key(|s| !matches!(s, Undo::Late { .. }));
        let mut failed: Vec<PathBuf> = Vec::new();
        let mut command_failed = false;
        for i in (0..self.steps.len()).rev() {
            let step = &self.steps[i];
            if let Err(e) = undo(step, runner) {
                let (name, e) = (step.name(), format!("{e:#}"));
                errors.push(if e.contains(&name) { e } else { format!("{name}: {e}") });
                failed.extend(step.paths().map(Path::to_path_buf));
                command_failed |= step.paths().next().is_none();
                continue;
            }
            // Tried again, a failed step would write over what an older backup of its path put
            // back here, so that one goes again after it. A late step needs all of them.
            let again = match step {
                Undo::Late { .. } => !errors.is_empty(),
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
