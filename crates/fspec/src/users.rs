//! The other declared users of a shared host. A full `apply` or `plan` converges the system scope
//! and the running account's own user scope, then runs fspec again as each other user with a
//! user scope (given modules, or the host's first user): in that user's launchd context, over a copy of the spec every
//! account can read, with that user's home and its own state in `~/.local/state/fspec`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fspec_core::facts::Os;
use fspec_core::lock::{Lock, SHIPPED_LOADS};
use fspec_core::runner::{Cmd, Runner};
use fspec_core::{Facts, Host};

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
    let mut cmd = match root {
        true => Cmd::new(inner[0]).args(inner[1..].iter().copied()),
        false => Cmd::new("sudo").args(inner),
    };
    cmd = cmd.arg(how.exe.display().to_string()).arg("--spec").arg(how.spec.display().to_string());
    cmd = cmd.arg("--checkout").arg(how.checkout.display().to_string());
    if let Some(commit) = &how.commit {
        cmd = cmd.args(["--commit", commit.as_str()]);
    }
    cmd.args(args.iter().copied())
}

/// [`share`] into a fresh directory under `/tmp`, removed when the returned guard drops, and the
/// path of `spec_file` in it.
pub fn shared_copy(spec_dir: &Path, spec_file: &str, cache: Option<&Path>) -> Result<(tempfile::TempDir, PathBuf)> {
    let tmp = tempfile::Builder::new().prefix("fspec-users-").tempdir_in("/tmp")?;
    readable(tmp.path(), true)?;
    let dest = tmp.path().join("spec");
    share(spec_dir, cache, &dest)?;
    Ok((tmp, dest.join(spec_file)))
}

/// Copy `spec_dir`, without its `.git`, into `dest`, readable by every account, with the `gh:`
/// load files `cache` holds for the lock, so another user evaluates exactly this spec without
/// reading the caller's home or fetching.
pub fn share(spec_dir: &Path, cache: Option<&Path>, dest: &Path) -> Result<()> {
    copy_tree(spec_dir, dest, true)?;
    let lock = Lock::load(&spec_dir.join("fspec.lock"))?;
    if let Some(cache) = cache {
        for rel in lock.loads.iter().flat_map(|(key, l)| l.rel_paths(key)) {
            let from = cache.join(&rel);
            if from.is_file() {
                let to = dest.join(SHIPPED_LOADS).join(&rel);
                create_shared_dirs(dest, to.parent().context("a load file has a directory")?)?;
                std::fs::copy(&from, &to).with_context(|| format!("copying {}", from.display()))?;
                readable(&to, false)?;
            }
        }
    }
    readable(dest, true)
}

fn copy_tree(from: &Path, to: &Path, top: bool) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    readable(to, true)?;
    for entry in std::fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let entry = entry?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if top && entry.file_name() == ".git" {
            continue;
        }
        if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(&src)?, &dst)?;
        } else if kind.is_dir() {
            copy_tree(&src, &dst, false)?;
        } else {
            std::fs::copy(&src, &dst).with_context(|| format!("copying {}", src.display()))?;
            readable(&dst, false)?;
        }
    }
    Ok(())
}

fn create_shared_dirs(base: &Path, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut at = PathBuf::from(dir);
    while at.starts_with(base) && at != base {
        readable(&at, true)?;
        at.pop();
    }
    Ok(())
}

fn readable(path: &Path, dir: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)?.permissions().mode();
    let want = mode | if dir { 0o555 } else { 0o444 };
    if want != mode {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(want))?;
    }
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
    fn the_shared_copy_leaves_git_out_and_every_account_can_read_it() {
        use std::os::unix::fs::PermissionsExt;
        let src = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(src.path().join(".git")).unwrap();
        std::fs::create_dir_all(src.path().join("modules")).unwrap();
        std::fs::write(src.path().join("spec.star"), "hosts = []").unwrap();
        std::fs::write(src.path().join("modules/a.star"), "").unwrap();
        std::fs::set_permissions(src.path().join("modules/a.star"), std::fs::Permissions::from_mode(0o600)).unwrap();
        let dest = tempfile::tempdir().unwrap();
        let to = dest.path().join("spec");
        share(src.path(), None, &to).unwrap();
        assert!(to.join("spec.star").is_file() && !to.join(".git").exists());
        let mode = std::fs::metadata(to.join("modules/a.star")).unwrap().permissions().mode();
        assert_eq!(mode & 0o444, 0o444);
        assert_eq!(std::fs::metadata(to.join("modules")).unwrap().permissions().mode() & 0o555, 0o555);
    }
}
