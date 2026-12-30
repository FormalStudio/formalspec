//! `fspec app result`: how each of the last operations ended, for a caller that was not listening
//! when it did.

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fspec_core::Paths;
use fspec_core::activity::{Ended, Ending, Line, Message, Operation, State, VERSION};

const KEPT: usize = 100;

fn dir(paths: &Paths) -> PathBuf {
    paths.user_state_dir().join("apps/results")
}

/// Where the operation `id` is kept. `None` for an id that is no file name.
pub fn path(paths: &Paths, id: &str) -> Option<PathBuf> {
    let plain = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    plain.then(|| dir(paths).join(format!("{id}.json")))
}

pub fn prune(paths: &Paths) {
    let Ok(files) = std::fs::read_dir(dir(paths)) else { return };
    let mut files: Vec<_> =
        files.flatten().filter_map(|f| Some((f.metadata().ok()?.modified().ok()?, f.path()))).collect();
    files.sort();
    let extra = (files.len() + 1).saturating_sub(KEPT);
    for (_, file) in files.into_iter().take(extra) {
        let _ = std::fs::remove_file(file);
    }
}

pub fn print(paths: &Paths, id: &str, json: bool) -> Result<()> {
    let op = find(paths, &fspec_core::activity::dir(), id)?;
    match json {
        true => println!("{}", serde_json::to_string(&Line { v: VERSION, message: Message::Result { op } })?),
        false => {
            println!("{}", crate::activity::describe(&op));
            if let Some(Ending { commit: Some(commit), pushed, .. }) = &op.outcome {
                println!("commit {commit}{}", if *pushed { "" } else { ", not pushed yet" });
            }
        }
    }
    Ok(())
}

/// The operation `id` as it is now: live from its socket in `sockets` while it runs, else as it ended.
fn find(paths: &Paths, sockets: &Path, id: &str) -> Result<Operation> {
    let file = path(paths, id).with_context(|| format!("`{id}` is not the id of an operation"))?;
    let kept = || -> Result<Operation> {
        let text = match std::fs::read_to_string(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                bail!("no operation {id} is kept; the last {KEPT} are")
            }
            text => text.with_context(|| format!("reading {}", file.display()))?,
        };
        match serde_json::from_str::<Line>(&text).with_context(|| format!("reading {}", file.display()))?.message {
            Message::Result { op } => Ok(op),
            _ => bail!("{} holds no operation", file.display()),
        }
    };
    let op = kept()?;
    if op.state != State::Running {
        return Ok(op);
    }
    if let Some(op) = live(&sockets.join(format!("{id}.sock"))) {
        return Ok(op);
    }
    // It may have ended since the file was read.
    let op = kept()?;
    Ok(if op.state == State::Running { killed(op) } else { op })
}

fn live(sock: &Path) -> Option<Operation> {
    let mut line = String::new();
    BufReader::new(UnixStream::connect(sock).ok()?).read_line(&mut line).ok()?;
    match serde_json::from_str::<Line>(&line).ok()?.message {
        Message::Snapshot { op } | Message::Update { op } => Some(op),
        _ => None,
    }
}

/// `op`, which says it runs while nothing does.
fn killed(mut op: Operation) -> Operation {
    let (state, why) = match op.cancellable {
        true => (Ended::Failed, "it was stopped before it changed anything"),
        false => (Ended::Unknown, "it was killed while it changed the machine; the next apply repairs that first"),
    };
    op.state = State::Failed;
    op.error = Some(why.into());
    op.cancellable = false;
    op.outcome.get_or_insert(Ending { state, commit: None, pushed: false, code: None, packages: None });
    op
}

#[cfg(test)]
mod tests {
    use fspec_core::activity::Kind;

    use super::*;

    fn kept(paths: &Paths, id: &str, change: impl FnOnce(&mut Operation)) {
        let mut op = Operation::new(Kind::Install, "pacman:btop", "Installing btop", Some("desk"));
        op.id = id.into();
        op.cancellable = true;
        change(&mut op);
        let text = serde_json::to_vec(&Line { v: VERSION, message: Message::Result { op } }).unwrap();
        fspec_core::flock::write_atomic(&path(paths, id).unwrap(), &text).unwrap();
    }

    #[test]
    fn an_operation_that_is_gone_ended_as_it_said_or_as_far_as_it_had_got() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(root.path().into(), root.path().join("home"));
        let sockets = root.path().join("sockets");
        let ended = |id: &str| find(&paths, &sockets, id).unwrap().outcome.unwrap().state;
        let applied =
            Ending { state: Ended::Applied, commit: Some("abc".into()), pushed: true, code: None, packages: None };
        kept(&paths, "1-1", |op| (op.state, op.outcome) = (State::Succeeded, Some(applied.clone())));
        assert_eq!(ended("1-1"), Ended::Applied);
        kept(&paths, "1-2", |_| {});
        assert_eq!(ended("1-2"), Ended::Failed, "stopped while it could be");
        kept(&paths, "1-3", |op| op.cancellable = false);
        assert_eq!(ended("1-3"), Ended::Unknown);
        kept(&paths, "1-4", |op| (op.cancellable, op.outcome) = (false, Some(applied)));
        assert_eq!(ended("1-4"), Ended::Applied, "it had said how it ended");
        assert!(find(&paths, &sockets, "1-5").unwrap_err().to_string().contains("no operation 1-5"));
        assert!(find(&paths, &sockets, "../1-1").is_err());
    }

    #[test]
    fn the_oldest_operations_make_room() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(root.path().into(), root.path().join("home"));
        for i in 0..KEPT + 5 {
            kept(&paths, &format!("{i}"), |_| {});
            let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(i as u64);
            std::fs::File::options()
                .write(true)
                .open(path(&paths, &format!("{i}")).unwrap())
                .unwrap()
                .set_modified(at)
                .unwrap();
        }
        prune(&paths);
        assert_eq!(std::fs::read_dir(dir(&paths)).unwrap().count(), KEPT - 1);
        assert!(!path(&paths, "5").unwrap().exists() && path(&paths, "6").unwrap().exists());
    }
}
