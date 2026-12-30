//! `apps.json`: which commit of `fspec app` a machine has. A spec that lacks it is not applied, since
//! that would undo the change. What an apply is about to bring is written ahead of it, so that one
//! cut off can be told from the state it left.

use std::io::ErrorKind;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::apply::state_dir;
use crate::flock;
use crate::journal::Journal;
use crate::runner::Runner;
use crate::{Paths, Scope, State};

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Marker {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applying: Option<Applying>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Applying {
    commit: String,
    scope: Scope,
}

fn path(paths: &Paths) -> PathBuf {
    paths.user_state_dir().join("apps.json")
}

/// Whether the running account is the one `paths.home` belongs to. The root end of an apply is given
/// that of whoever started it, who keeps the marker.
fn own(paths: &Paths) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions.
    std::fs::metadata(&paths.home).is_ok_and(|m| m.uid() == unsafe { libc::geteuid() })
}

impl Marker {
    /// Held from reading the marker until the apply that was checked against it is done, so no other
    /// one brings a change in between. `None` for an account that is not to write there.
    pub fn hold(paths: &Paths, wait: bool) -> Result<Option<flock::Held>> {
        if !own(paths) {
            return Ok(None);
        }
        flock::acquire(&path(paths).with_extension("lock"), "apply of this machine", wait).map(Some)
    }

    fn load(paths: &Paths) -> Result<Marker> {
        let path = path(paths);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Marker::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn save(&self, paths: &Paths) -> Result<()> {
        flock::write_synced(&path(paths), &serde_json::to_vec(self)?)
    }

    /// The machine has `commit`.
    pub fn set(paths: &Paths, commit: &str) -> Result<()> {
        Marker::put(paths, Some(commit))
    }

    /// [`Marker::set`], or with `None` that it has no change to look after.
    pub fn put(paths: &Paths, commit: Option<&str>) -> Result<()> {
        Marker { commit: commit.map(str::to_string), applying: None }.save(paths)
    }

    /// An apply of `commit` in `scope` comes next.
    pub fn begin(paths: &Paths, runner: &dyn Runner, commit: &str, scope: Scope) -> Result<()> {
        let there = Marker::settle(paths, runner)?;
        Marker { commit: there, applying: Some(Applying { commit: commit.into(), scope }) }.save(paths)
    }

    /// The commit the machine has. An apply that is still running is waited for.
    pub fn read(paths: &Paths, runner: &dyn Runner) -> Result<Option<String>> {
        Marker::load(paths)?.there(paths, runner)
    }

    /// [`Marker::read`] of a marker read already.
    pub fn there(self, paths: &Paths, runner: &dyn Runner) -> Result<Option<String>> {
        Ok(match self.applying {
            Some(a) if landed(paths, runner, &a)? => Some(a.commit),
            _ => self.commit,
        })
    }

    /// [`Marker::read`], written down: the state tells only until the next apply moves it on.
    pub fn settle(paths: &Paths, runner: &dyn Runner) -> Result<Option<String>> {
        let marker = Marker::load(paths)?;
        let there = marker.clone().there(paths, runner)?;
        if there != marker.commit
            && let Some(commit) = &there
        {
            Marker::set(paths, commit)?;
        }
        Ok(there)
    }
}

/// Whether the apply `a` was cut off, if it was, only once the machine had its commit.
fn landed(paths: &Paths, runner: &dyn Runner, a: &Applying) -> Result<bool> {
    let dir = state_dir(paths, a.scope);
    flock::wait(&dir.join("apply.lock"))?;
    let has = State::commits_at(&dir.join("state.json"))?;
    if [has.rev, has.app].iter().flatten().any(|c| *c == a.commit) {
        return Ok(true);
    }
    Ok(Journal::upgraded(&dir, runner)?.as_ref() == Some(&a.commit))
}

/// The last change of `fspec app` that the machine's system has, whichever account made it.
pub fn of_system(paths: &Paths, runner: &dyn Runner) -> Result<Option<String>> {
    let dir = paths.system_state_dir();
    match Journal::upgraded(&dir, runner)? {
        Some(commit) => Ok(Some(commit)),
        None => Ok(State::commits_at(&dir.join("state.json"))?.app),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Moves;
    use crate::runner::{Output, RecordingRunner};

    struct Machine {
        _dir: tempfile::TempDir,
        paths: Paths,
        runner: RecordingRunner,
    }

    impl Machine {
        fn new() -> Machine {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths::new(dir.path().into(), dir.path().join("home/ana"));
            std::fs::create_dir_all(&paths.home).unwrap();
            Machine { _dir: dir, paths, runner: RecordingRunner::default() }
        }

        fn begin(&self, commit: &str, scope: Scope) {
            Marker::begin(&self.paths, &self.runner, commit, scope).unwrap();
        }

        fn converged(&self, commit: &str, scope: Scope) {
            let path = state_dir(&self.paths, scope).join("state.json");
            State { rev: Some(commit.into()), ..State::load(&path).unwrap() }.save(&path).unwrap();
        }

        fn has(&self) -> Option<String> {
            Marker::read(&self.paths, &self.runner).unwrap()
        }
    }

    #[test]
    fn a_change_counts_from_the_state_its_apply_saved() {
        for scope in [Scope::System, Scope::User] {
            let m = Machine::new();
            assert_eq!(m.has(), None);
            m.begin("aaa", scope);
            assert_eq!(m.has(), None, "cut off before the state was saved");
            m.converged("aaa", scope);
            assert_eq!(m.has().as_deref(), Some("aaa"), "cut off before it was marked");
            Marker::set(&m.paths, "aaa").unwrap();
            m.begin("bbb", scope);
            assert_eq!(m.has().as_deref(), Some("aaa"));
        }
    }

    #[test]
    fn a_change_that_was_never_marked_outlives_the_state_that_tells_of_it() {
        let m = Machine::new();
        m.begin("aaa", Scope::User);
        m.converged("aaa", Scope::User);
        assert_eq!(Marker::settle(&m.paths, &m.runner).unwrap().as_deref(), Some("aaa"));
        m.converged("ccc", Scope::User);
        assert_eq!(m.has().as_deref(), Some("aaa"));
        // The next change does that itself.
        m.begin("bbb", Scope::User);
        m.converged("bbb", Scope::User);
        m.begin("ddd", Scope::System);
        m.converged("ccc", Scope::User);
        assert_eq!(m.has().as_deref(), Some("bbb"));
    }

    #[test]
    fn a_state_that_cannot_be_read_is_no_answer() {
        let m = Machine::new();
        m.begin("aaa", Scope::User);
        m.converged("aaa", Scope::User);
        let state = m.paths.user_state_dir().join("state.json");
        let text = std::fs::read(&state).unwrap();
        std::fs::write(&state, "{").unwrap();
        let err = format!("{:#}", Marker::read(&m.paths, &m.runner).unwrap_err());
        assert!(err.contains("state.json"), "{err}");
        std::fs::write(&state, text).unwrap();
        assert_eq!(m.has().as_deref(), Some("aaa"));
    }

    #[test]
    fn an_upgrade_counts_once_its_packages_are_in() {
        let mut m = Machine::new();
        let dir = m.paths.system_state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        m.begin("aaa", Scope::System);
        m.runner.respond("pacman -Q", Output { stdout: "btop 1-1\n".into(), ..Output::default() });
        let mut journal = Journal::begin_on(&dir, 1, None, Some("aaa".into())).unwrap();
        let cmd = |op: &str| crate::runner::Cmd::new("pacman").arg(op);
        let (from, to) = (vec!["btop 1-1".into()], vec!["btop 2-1".into()]);
        let (present, finish) = (cmd("-Q"), cmd("-Su"));
        journal.upgrading(Moves { present, finish, from, to, pending: None, done: false }).unwrap();
        assert_eq!(m.has(), None, "cut off before pacman changed anything");
        m.runner = RecordingRunner::default();
        m.runner.respond("pacman -Q", Output { stdout: "btop 2-1\n".into(), ..Output::default() });
        assert_eq!(m.has().as_deref(), Some("aaa"), "with the journal still there");
        journal.rollback(&m.runner).unwrap();
        assert_eq!(m.has().as_deref(), Some("aaa"), "and once it was undone");
    }

    #[test]
    fn a_machine_with_part_of_an_upgrade_does_not_say_what_it_has() {
        // btop is newer than planned: the repositories moved on in between.
        for commit in [Some("aaa".to_string()), None] {
            let m = Machine::new();
            let dir = m.paths.system_state_dir();
            std::fs::create_dir_all(&dir).unwrap();
            m.begin("aaa", Scope::System);
            m.runner.respond("pacman -Q", Output { stdout: "linux 1-1\nbtop 3-1\n".into(), ..Output::default() });
            let mut journal = Journal::begin_on(&dir, 1, None, commit).unwrap();
            let cmd = |op: &str| crate::runner::Cmd::new("pacman").arg(op);
            let at = |linux: &str, btop: &str| vec![format!("linux {linux}"), format!("btop {btop}")];
            let (present, finish, from, to) = (cmd("-Q"), cmd("-Su"), at("1-1", "1-1"), at("2-1", "2-1"));
            journal.upgrading(Moves { present, finish, from, to, pending: None, done: false }).unwrap();
            for asked in [Marker::read(&m.paths, &m.runner), of_system(&m.paths, &m.runner)] {
                let err = format!("{:#}", asked.unwrap_err());
                assert!(err.contains("`pacman -Su` finishes it"), "{err}");
            }
        }
    }

    #[test]
    fn a_marker_from_before_reads_as_it_did() {
        let m = Machine::new();
        std::fs::create_dir_all(m.paths.user_state_dir()).unwrap();
        std::fs::write(path(&m.paths), r#"{"commit":"abc"}"#).unwrap();
        assert_eq!(m.has().as_deref(), Some("abc"));
        std::fs::write(path(&m.paths), "{").unwrap();
        assert!(Marker::read(&m.paths, &m.runner).is_err());
    }
}
