//! The other declared users of a shared host. A full `apply` or `plan` converges the system scope
//! and the running account's own user scope, then runs fspec again as each other user with a
//! user scope (given modules, or the host's first user): in that user's launchd context, over a
//! private copy of the spec staged for that account alone, with that user's home and its own state
//! in `~/.local/state/fspec`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fspec_core::facts::Os;
use fspec_core::lock::{Lock, SHIPPED_LOADS};
use fspec_core::marker::Marker;
use fspec_core::runner::{Cmd, LiveRunner, Runner};
use fspec_core::{Facts, Host, Paths, Resource, Scope};

/// A user to run fspec as.
#[derive(Debug, PartialEq, Eq)]
pub struct Pass {
    pub name: String,
    pub uid: u32,
}

/// The users other than `me` with a user scope of their own, with their uid. `None` for a user
/// whose account does not exist yet.
pub fn others(runner: &dyn Runner, host: &Host, me: &str) -> Result<Vec<(String, Option<u32>)>> {
    let mut found = Vec::new();
    for u in host.user_scopes().filter(|u| u.name != me) {
        let out = runner.run(&Cmd::new("id").args(["-u", &u.name]))?;
        let uid = match out.status {
            0 => Some(out.stdout.trim().parse().with_context(|| format!("`id -u {}` printed {}", u.name, out.stdout))?),
            _ => None,
        };
        found.push((u.name.clone(), uid));
    }
    Ok(found)
}

/// Whether this platform runs other users' passes. On Linux each user applies their own with
/// `fspec apply --scope user`, since a user manager reached through sudo has no session bus.
pub fn supported(host: &Host) -> Result<bool> {
    Ok(Facts::declared(&host.name, &host.platform, host.system.as_ref())?.os == Os::Darwin)
}

/// The fspec a pass runs and the spec it reads.
pub struct Invocation {
    pub exe: PathBuf,
    pub spec: PathBuf,
    /// The working tree `mode = "link"` files point into.
    pub checkout: PathBuf,
    pub commit: Option<String>,
}

/// fspec run as `pass`: `launchctl asuser` puts it in the user's bootstrap namespace, so
/// `launchctl bootstrap gui/<uid>` reaches that user's session, and `sudo -u -H` gives it the
/// user's identity and `HOME`. Both need root, so a non-root caller goes through sudo.
pub fn command(root: bool, pass: &Pass, how: &Invocation, args: &[&str]) -> Cmd {
    let uid = pass.uid.to_string();
    let inner = ["launchctl", "asuser", &uid, "sudo", "-u", &pass.name, "-H"];
    let mut cmd = as_root(root, &inner);
    cmd = cmd.arg(how.exe.display().to_string()).arg("--spec").arg(how.spec.display().to_string());
    cmd = cmd.arg("--checkout").arg(how.checkout.display().to_string());
    if let Some(commit) = &how.commit {
        cmd = cmd.args(["--commit", commit.as_str()]);
    }
    cmd.args(args.iter().copied())
}

fn as_root(root: bool, args: &[&str]) -> Cmd {
    match root {
        true => Cmd::new(args[0]).args(args[1..].iter().copied()),
        false => Cmd::new("sudo").args(args.iter().copied()),
    }
}

/// The commit `fspec app` last recorded in `pass`'s own `apps.json`, under the home directory
/// services says the account has, read by `exe` run as that account (see [`read_marker`]).
pub fn marker(runner: &dyn Runner, exe: &Path, pass: &Pass) -> Result<Option<String>> {
    let out =
        runner.check(&Cmd::new("dscl").args([".", "-read", &format!("/Users/{}", pass.name), "NFSHomeDirectory"]))?;
    let home = out.stdout.split_once(':').map(|(_, h)| h.trim()).context("dscl printed no home directory")?;
    let path = format!("{home}/.local/state/fspec/apps.json");
    let read = Cmd::new("sudo").args(["-u", &pass.name]).arg(exe.display().to_string());
    let out = runner.run(&read.args(["read-marker", &path]))?;
    Ok((out.status == 0)
        .then(|| serde_json::from_str::<serde_json::Value>(&out.stdout).ok())
        .flatten()
        .and_then(|v| v.get("commit")?.as_str().map(str::to_string)))
}

/// What the `apps.json` at `path` tells (see [`Marker::there`]), when it is a regular file of at most 4 KiB, through one open that neither follows a
/// symlink nor waits on a fifo, so whatever the account puts there cannot hold up the apply.
pub fn read_marker(path: &Path) -> Result<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let meta = f.metadata()?;
    if !meta.is_file() || meta.len() > 4096 {
        bail!("{} is not a regular file of at most 4 KiB", path.display());
    }
    let mut text = String::new();
    f.by_ref().take(4096).read_to_string(&mut text)?;
    let home = path.ancestors().nth(4).with_context(|| format!("{} is in no home directory", path.display()))?;
    let paths = Paths::new("/".into(), home.into());
    let commit = serde_json::from_str::<Marker>(&text)?.there(&paths, &LiveRunner)?;
    Ok(serde_json::json!({ "commit": commit }).to_string())
}

/// A copy of the spec only one pass's account can read, in a 0700 directory under `/tmp` that
/// account owns. [`Staged::release`] removes it.
pub struct Staged {
    dir: tempfile::TempDir,
    pub spec: PathBuf,
    owner: String,
}

/// Stage `spec_dir` for `pass` (see [`copy`]), leaving out every `.age` file but the sources of
/// the secrets that account's own pass on this host decrypts, so it evaluates exactly this spec without reading the caller's home or fetching.
pub fn stage(
    runner: &dyn Runner,
    root: bool,
    host: &Host,
    pass: &Pass,
    spec_dir: &Path,
    spec_file: &str,
) -> Result<Staged> {
    let dir = tempfile::Builder::new().prefix("fspec-user-").tempdir_in("/tmp")?;
    private(dir.path(), true)?;
    let dest = dir.path().join("spec");
    copy(spec_dir, &dest, &own_secrets(host, &pass.name))?;
    runner.check(&as_root(root, &["chown", "-R", &pass.uid.to_string(), &dir.path().display().to_string()]))?;
    Ok(Staged { spec: dest.join(spec_file), dir, owner: pass.name.clone() })
}

impl Staged {
    /// Remove the copy as the account that owns it. The account could write there during its
    /// pass, so a chown back to the caller would also take whatever it hard-linked into the tree.
    pub fn release(self, runner: &dyn Runner) -> Result<()> {
        let path = self.dir.path().display().to_string();
        runner.check(&Cmd::new("sudo").args(["-u", &self.owner, "rm", "-rf", &path]))?;
        Ok(())
    }
}

/// The `.age` files `name`'s user scope on this host decrypts.
fn own_secrets(host: &Host, name: &str) -> BTreeSet<PathBuf> {
    host.desired_for(name)
        .into_iter()
        .filter_map(|d| match d.resource {
            Resource::Secret(s) if Resource::Secret(s.clone()).scope() == Scope::User => Some(normal(&s.src)),
            _ => None,
        })
        .collect()
}

/// A repo-relative path without `.` parts, as [`copy_tree`] spells the paths it walks.
fn normal(path: &str) -> PathBuf {
    Path::new(path).components().filter(|c| *c != std::path::Component::CurDir).collect()
}

/// Copy `spec_dir` into `dest`, leaving out `.git` and every `.age` file but `keep` (paths
/// relative to `spec_dir`), with the `gh:` load files the lock names, every directory 0700 and
/// every file 0600 or 0700.
pub fn copy(spec_dir: &Path, dest: &Path, keep: &BTreeSet<PathBuf>) -> Result<()> {
    copy_tree(spec_dir, dest, Path::new(""), keep)?;
    if let Some(cache) = fspec_core::lock::loads_cache() {
        let lock = Lock::load(&spec_dir.join("fspec.lock"))?;
        for rel in lock.loads.iter().flat_map(|(key, l)| l.rel_paths(key)) {
            let from = cache.join(&rel);
            if from.is_file() {
                let to = dest.join(SHIPPED_LOADS).join(&rel);
                create_private_dirs(dest, to.parent().context("a load file has a directory")?)?;
                std::fs::copy(&from, &to).with_context(|| format!("copying {}", from.display()))?;
                private(&to, false)?;
            }
        }
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path, rel: &Path, keep: &BTreeSet<PathBuf>) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    private(to, true)?;
    for entry in std::fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let entry = entry?;
        let (src, dst, rel) = (entry.path(), to.join(entry.file_name()), rel.join(entry.file_name()));
        let kind = entry.file_type()?;
        let secret = rel.extension().is_some_and(|e| e == "age") && !keep.contains(&rel);
        if rel == Path::new(".git") || secret {
            continue;
        }
        if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(&src)?, &dst)?;
        } else if kind.is_dir() {
            copy_tree(&src, &dst, &rel, keep)?;
        } else {
            std::fs::copy(&src, &dst).with_context(|| format!("copying {}", src.display()))?;
            private(&dst, false)?;
        }
    }
    Ok(())
}

fn create_private_dirs(base: &Path, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut at = PathBuf::from(dir);
    while at.starts_with(base) && at != base {
        private(&at, true)?;
        at.pop();
    }
    Ok(())
}

/// Owner-only: 0700 for a directory or an executable, 0600 for any other file.
fn private(path: &Path, dir: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)?.permissions().mode();
    let want = if dir || mode & 0o111 != 0 { 0o700 } else { 0o600 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(want))?;
    Ok(())
}

/// Fails with every pass that failed, after all of them ran.
pub fn finish(failed: &[String]) -> Result<()> {
    if !failed.is_empty() {
        bail!("the pass of {} failed", failed.join(", "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use fspec_core::runner::{Output, RecordingRunner};

    use super::*;

    #[test]
    fn a_pass_runs_in_the_users_launchd_context_through_sudo() {
        let how = Invocation {
            exe: "/usr/local/bin/fspec".into(),
            spec: "/tmp/s/spec.star".into(),
            checkout: "/Users/kyan/spec".into(),
            commit: Some("abc".into()),
        };
        let pass = Pass { name: "ana".into(), uid: 503 };
        let args = ["apply", "--local", "--scope", "user", "--host", "mac"];
        assert_eq!(
            command(false, &pass, &how, &args).to_string(),
            "sudo launchctl asuser 503 sudo -u ana -H /usr/local/bin/fspec --spec /tmp/s/spec.star \
             --checkout /Users/kyan/spec --commit abc apply --local --scope user --host mac"
        );
        assert!(command(true, &pass, &how, &args).to_string().starts_with("launchctl asuser 503 sudo -u ana -H "));
    }

    #[test]
    fn the_others_are_the_users_with_a_user_scope_except_the_caller() {
        let host: Host = serde_json::from_value(serde_json::json!({
            "name": "mac", "platform": "aarch64-darwin", "home_user": "carl",
            "users": [
                {"name": "kyan", "modules": true, "resources": [{"kind": "file", "path": "~/.a", "content": "a"}]},
                {"name": "ana", "modules": true, "resources": [{"kind": "file", "path": "~/.a", "content": "a"}]},
                {"name": "ben", "modules": true, "resources": [{"kind": "file", "path": "~/.a", "content": "a"}]},
                {"name": "carl"},
            ],
        }))
        .unwrap();
        let runner = RecordingRunner::default();
        runner.respond("id -u ana", Output { stdout: "503\n".into(), ..Output::default() });
        runner.respond("id -u ben", Output { status: 1, ..Output::default() });
        runner.respond("id -u carl", Output { stdout: "505\n".into(), ..Output::default() });
        let found = others(&runner, &host, "kyan").unwrap();
        assert_eq!(found, [("ana".into(), Some(503)), ("ben".into(), None), ("carl".into(), Some(505))]);
        assert!(supported(&host).unwrap());
    }

    #[test]
    fn a_pass_reads_its_own_accounts_app_marker_as_that_account_from_a_regular_file() {
        let pass = Pass { name: "ana".into(), uid: 503 };
        let runner = RecordingRunner::default();
        runner.respond("dscl", Output { stdout: "NFSHomeDirectory: /Volumes/Home/ana\n".into(), ..Output::default() });
        runner.respond("sudo -u ana", Output { stdout: r#"{"commit":"abc"}"#.into(), ..Output::default() });
        let exe = Path::new("/usr/local/bin/fspec");
        assert_eq!(marker(&runner, exe, &pass).unwrap().as_deref(), Some("abc"));
        assert_eq!(
            runner.lines()[1],
            "sudo -u ana /usr/local/bin/fspec read-marker /Volumes/Home/ana/.local/state/fspec/apps.json"
        );
        let none = RecordingRunner::default();
        none.respond("dscl", Output { stdout: "NFSHomeDirectory: /Users/ana\n".into(), ..Output::default() });
        none.respond("sudo", Output { status: 1, ..Output::default() });
        assert_eq!(marker(&none, exe, &pass).unwrap(), None);
    }

    #[test]
    fn a_marker_is_read_only_from_a_small_regular_file_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join(".local/state/fspec");
        std::fs::create_dir_all(&state).unwrap();
        let at = |n: &str| state.join(n);
        std::fs::write(at("ok"), r#"{"commit":"abc"}"#).unwrap();
        assert_eq!(read_marker(&at("ok")).unwrap(), r#"{"commit":"abc"}"#);
        std::fs::write(at("big"), "x".repeat(5000)).unwrap();
        std::os::unix::fs::symlink(at("ok"), at("link")).unwrap();
        let fifo = std::ffi::CString::new(at("fifo").display().to_string()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        for bad in ["big", "link", "fifo"] {
            assert!(read_marker(&at(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_pass_gets_a_private_copy_without_git_or_other_peoples_secrets() {
        use std::os::unix::fs::PermissionsExt;
        let src = tempfile::tempdir().unwrap();
        for dir in [".git", "modules", "secrets"] {
            std::fs::create_dir_all(src.path().join(dir)).unwrap();
        }
        std::fs::write(src.path().join("spec.star"), "hosts = []").unwrap();
        std::fs::write(src.path().join("modules/a.star"), "").unwrap();
        std::fs::set_permissions(src.path().join("modules/a.star"), std::fs::Permissions::from_mode(0o664)).unwrap();
        std::fs::write(src.path().join("secrets/ana.age"), "x").unwrap();
        std::fs::write(src.path().join("secrets/kyan.age"), "x").unwrap();
        // Declared only on another host.
        std::fs::write(src.path().join("secrets/server.age"), "x").unwrap();
        let secret = |path: &str, src: &str| serde_json::json!({"kind": "secret", "path": path, "src": src});
        let host: Host = serde_json::from_value(serde_json::json!({
            "name": "mac", "platform": "aarch64-darwin", "home_user": "kyan",
            "resources": [secret("~/.kyan", "secrets/kyan.age"), secret("/etc/x", "secrets/sys.age")],
            "users": [
                {"name": "kyan"},
                {"name": "ana", "modules": true, "resources": [secret("~/.ana", "./secrets/ana.age")]},
            ],
        }))
        .unwrap();
        let runner = RecordingRunner::default();
        let pass = Pass { name: "ana".into(), uid: 503 };
        let staged = stage(&runner, false, &host, &pass, src.path(), "spec.star").unwrap();
        let to = staged.spec.parent().unwrap().to_path_buf();
        assert!(staged.spec.is_file() && !to.join(".git").exists());
        assert!(to.join("secrets/ana.age").is_file() && !to.join("secrets/kyan.age").exists());
        assert!(!to.join("secrets/server.age").exists());
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&to.join("modules/a.star")), 0o600);
        assert_eq!(mode(&to.join("modules")), 0o700);
        assert_eq!(mode(to.parent().unwrap()), 0o700);
        let top = to.parent().unwrap().display().to_string();
        assert_eq!(runner.lines(), [format!("sudo chown -R 503 {top}")]);
        staged.release(&runner).unwrap();
        assert_eq!(runner.lines()[1], format!("sudo -u ana rm -rf {top}"));
        assert!(!Path::new(&top).exists(), "a copy the account left behind goes when the caller still owns it");
    }
}
