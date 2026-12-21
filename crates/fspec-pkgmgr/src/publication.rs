//! The publication of Aurora's packages `fspec.lock` pins, and its place in pacman. Everything that
//! depends on what Aurora ships (the plan's versions, what is never removed, which name to install)
//! reads this one database, and pacman runs on the same bytes.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use fspec_core::apply::Cx;
use fspec_core::aurora::{self, PACMAN_CONF, REPO};
use fspec_core::flock::write_synced;
use fspec_core::journal::Journal;
use fspec_core::runner::Cmd;
use fspec_store::aurora::{Package, database_url, packages};

use crate::step;

pub(crate) struct Publication {
    pub tag: String,
    db: Vec<u8>,
    sig: Vec<u8>,
    packages: BTreeMap<String, Package>,
}

pub(crate) fn conf(cx: &Cx) -> Result<String> {
    let path = cx.paths.system(PACMAN_CONF);
    fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
}

/// The publication `fspec.lock` pins this host to. pacman upgrades the whole system with every
/// install, so without a pin any apply could change the kernel.
pub(crate) fn pin<'a>(cx: &'a Cx) -> Result<&'a str> {
    match cx.lock.aurora.get(&cx.facts.name) {
        Some(p) => aurora::check_tag(&p.snapshot).map(|()| p.snapshot.as_str()),
        None => bail!("fspec.lock pins no Aurora publication for host {}; run `fspec update`", cx.facts.name),
    }
}

/// Whether `pacman.conf` reads Aurora's packages from the pin.
pub(crate) fn at_pin(cx: &Cx) -> Result<bool> {
    Ok(aurora::server(&conf(cx)?) == Some(aurora::snapshot_url(pin(cx)?)))
}

impl Publication {
    /// The pinned publication, downloaded once and kept in the cache.
    pub fn load(cx: &Cx) -> Result<Publication> {
        let tag = pin(cx)?.to_string();
        let url = database_url(&tag);
        let cached = cx.paths.system("/var/cache/fspec/aurora").join(&tag);
        let [db_file, sig_file] = [cached.join("aurora.db"), cached.join("aurora.db.sig")];
        if let (Ok(db), Ok(sig)) = (fs::read(&db_file), fs::read(&sig_file))
            && let Ok(packages) = packages(&db)
        {
            return Ok(Publication { tag, db, sig, packages });
        }
        let (db, sig) = (cx.fetch.get(&url)?, cx.fetch.get(&format!("{url}.sig"))?);
        verify(cx, &db, &sig).with_context(|| format!("verifying {url}"))?;
        let packages = packages(&db).with_context(|| format!("reading {url}"))?;
        // A plan by someone who cannot write the cache downloads it again.
        let _ = write_synced(&sig_file, &sig).and_then(|()| write_synced(&db_file, &db));
        Ok(Publication { tag, db, sig, packages })
    }

    /// The version it has of the package `name`.
    pub fn version(&self, name: &str) -> Option<&str> {
        self.packages.get(name).map(|p| p.version.as_str())
    }

    pub fn has(&self, name: &str) -> bool {
        self.packages.contains_key(name)
    }

    /// The packages in the group `name`.
    pub fn group(&self, name: &str) -> Vec<&str> {
        self.packages.iter().filter(|(_, p)| p.groups.iter().any(|g| g == name)).map(|(n, _)| n.as_str()).collect()
    }

    fn files(&self, cx: &Cx) -> [(PathBuf, &[u8]); 2] {
        let sync = cx.paths.system("/var/lib/pacman/sync");
        [(sync.join(format!("{REPO}.db")), &self.db), (sync.join(format!("{REPO}.db.sig")), &self.sig)]
    }

    /// Whether pacman runs on this publication: its server, and the database it already has.
    pub fn in_place(&self, cx: &Cx) -> Result<bool> {
        Ok(at_pin(cx)? && self.files(cx).iter().all(|(path, bytes)| fs::read(path).is_ok_and(|b| b == *bytes)))
    }

    /// Makes pacman run on this publication, a hand-run one too. The database goes in with the
    /// server, since `pacman -Sy` keeps its own copy when the server's is not newer.
    pub fn place(&self, cx: &Cx, journal: &mut Journal) -> Result<()> {
        let path = cx.paths.system(PACMAN_CONF);
        if fs::symlink_metadata(&path).is_ok_and(|m| m.is_symlink()) {
            bail!("{PACMAN_CONF} is a symlink; put the file itself there");
        }
        let text = aurora::pinned_conf(&conf(cx)?, &self.tag)?;
        let mut files = vec![(path, text.as_bytes())];
        files.extend(self.files(cx));
        for (path, _) in &files {
            journal.backup(path)?;
        }
        for (path, bytes) in &files {
            step()?;
            write_synced(path, bytes)?;
        }
        step()
    }
}

#[cfg(test)]
pub(crate) fn is_whole(db: &[u8]) -> bool {
    packages(db).is_ok()
}

/// Checks the signature with pacman's own keyring, as pacman does when it reads the database.
fn verify(cx: &Cx, db: &[u8], sig: &[u8]) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let [db_file, sig_file] = ["aurora.db", "aurora.db.sig"].map(|n| dir.path().join(n));
    fs::write(&db_file, db)?;
    fs::write(&sig_file, sig)?;
    let files = [&sig_file, &db_file].map(|p| p.display().to_string());
    cx.runner.check(&Cmd::new("pacman-key").arg("--verify").args(files)).map(drop)
}
