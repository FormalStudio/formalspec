//! The packages of one Aurora publication, from its pacman database.

use std::collections::BTreeMap;
use std::io::Read;

use anyhow::{Context, Result, bail};
use fspec_core::aurora::{REPO, snapshot_url};
use fspec_core::fetch::Fetch;
use sha2::{Digest, Sha256};

#[derive(Debug, Default)]
pub struct Package {
    pub version: String,
    pub groups: Vec<String>,
}

/// Where the publication `tag` has its database. Its signature is beside it, with `.sig`.
pub fn database_url(tag: &str) -> String {
    format!("{}/{REPO}.db", snapshot_url(tag))
}

/// The packages of a pacman database, which holds one `<name>-<version>-<release>/desc` per
/// package. One without the kernel is not a whole publication.
pub fn packages(db: &[u8]) -> Result<BTreeMap<String, Package>> {
    let mut found: BTreeMap<String, Package> = BTreeMap::new();
    for entry in tar::Archive::new(flate2::read::GzDecoder::new(db)).entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_string_lossy().into_owned();
        let mut path = path.trim_start_matches("./").split('/');
        let mut parts = path.next().unwrap_or_default().rsplitn(3, '-');
        let (Some(rel), Some(version), Some(name)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let package = found.entry(name.to_string()).or_default();
        package.version = format!("{version}-{rel}");
        if path.next() == Some("desc") {
            let mut desc = String::new();
            entry.read_to_string(&mut desc)?;
            let groups = desc.lines().skip_while(|l| *l != "%GROUPS%").skip(1).take_while(|l| !l.is_empty());
            package.groups = groups.map(str::to_string).collect();
        }
    }
    if !found.contains_key("linux-aurora") {
        bail!("it lists no linux-aurora");
    }
    Ok(found)
}

/// What `fspec.lock` pins a database by.
pub fn digest(db: &[u8]) -> String {
    Sha256::digest(db).iter().map(|b| format!("{b:02x}")).collect()
}

/// Each package of the publication `tag` with its version.
pub fn versions(fetch: &dyn Fetch, tag: &str) -> Result<BTreeMap<String, String>> {
    let url = database_url(tag);
    let found = packages(&fetch.get(&url)?).with_context(|| format!("reading {url}"))?;
    Ok(found.into_iter().map(|(name, p)| (name, p.version)).collect())
}
