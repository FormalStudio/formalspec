//! This machine's pacman repos as they are now, in a directory of their own. pacman works from the
//! databases of its last refresh, and only root can refresh those. What an upgrade would do, and
//! which file of a package it leaves installed, both have to be asked of the newest ones, and both
//! of the same.

use std::path::Path;

use anyhow::{Context, Result, anyhow};
use fspec_core::aurora::{REPO, snapshot_url};
use fspec_core::lock::Lock;
use fspec_core::resource::Host;
use fspec_core::runner::Cmd;

use crate::Cx;

pub struct Staged {
    dir: tempfile::TempDir,
}

/// One package `pacman -Su` would put in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Incoming {
    pub name: String,
    pub version: String,
    /// What it replaces, installed here or not, as its maintainer wrote it.
    pub replaces: Vec<String>,
}

impl Staged {
    /// The repos `pacman.conf` names, Aurora's own at the publication `lock` pins `host` to.
    pub(crate) fn fetch(host: &Host, lock: &Lock, cx: &Cx) -> Result<Staged> {
        let conf = |args: &[&str]| -> Result<String> {
            Ok(cx.runner.check(&Cmd::new("pacman-conf").args(args.iter().copied()))?.stdout)
        };
        let dir = tempfile::tempdir()?;
        let sync = dir.path().join("sync");
        std::fs::create_dir(&sync)?;
        // What is installed is still read from where pacman keeps it.
        std::os::unix::fs::symlink(Path::new(conf(&["DBPath"])?.trim()).join("local"), dir.path().join("local"))?;
        for repo in conf(&["--repo-list"])?.lines().map(str::trim).filter(|r| !r.is_empty()) {
            let servers = match lock.aurora.get(&host.name).filter(|_| repo == REPO) {
                Some(pin) => snapshot_url(&pin.snapshot),
                None => conf(&["--repo", repo, "Server"])?,
            };
            let mut found = Err(anyhow!("pacman.conf gives it no server"));
            for server in servers.lines().map(|s| s.trim().trim_end_matches('/')).filter(|s| !s.is_empty()) {
                let url = format!("{server}/{repo}.db");
                found = read(&url, cx).map(|db| (url, db));
                if found.is_ok() {
                    break;
                }
            }
            let (url, db) = found.with_context(|| format!("reading the package list of [{repo}]"))?;
            std::fs::write(sync.join(format!("{repo}.db")), db)?;
            // Few repos sign their list. pacman says so where one has to and does not.
            if let Ok(sig) = read(&format!("{url}.sig"), cx) {
                std::fs::write(sync.join(format!("{repo}.db.sig")), sig)?;
            }
        }
        Ok(Staged { dir })
    }

    pub(crate) fn pacman(&self) -> Cmd {
        Cmd::new("pacman").arg("--dbpath").arg(self.dir.path().display().to_string())
    }

    /// pacman's own answer to what a full upgrade installs, replacements and new dependencies
    /// included.
    pub fn upgrade(&self, cx: &Cx) -> Result<Vec<Incoming>> {
        let ask = self.pacman().args(["-Sup", "--noconfirm", "--print-format", "%n|%v|%R"]);
        let incoming = |line: &str| {
            let mut fields = line.splitn(3, '|');
            let (name, version, replaces) = (fields.next()?, fields.next()?, fields.next()?);
            Some(Incoming {
                name: name.into(),
                version: version.into(),
                replaces: replaces.split_whitespace().map(str::to_string).collect(),
            })
        };
        Ok(cx.runner.check(&ask)?.stdout.lines().filter_map(incoming).collect())
    }
}

fn read(url: &str, cx: &Cx) -> Result<Vec<u8>> {
    match url.strip_prefix("file://") {
        Some(path) => std::fs::read(path).with_context(|| format!("reading {path}")),
        None => cx.fetch.get(url),
    }
}
