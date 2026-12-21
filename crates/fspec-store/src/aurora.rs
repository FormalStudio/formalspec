//! The packages of one Aurora publication, from its pacman database.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use fspec_core::aurora::{REPO, snapshot_url};
use fspec_core::fetch::Fetch;

/// Each package of the publication `tag` with its version. The database holds one
/// `<name>-<version>-<release>/` directory per package.
pub fn versions(fetch: &dyn Fetch, tag: &str) -> Result<BTreeMap<String, String>> {
    let url = format!("{}/{REPO}.db", snapshot_url(tag));
    let body = fetch.get(&url)?;
    let mut found = BTreeMap::new();
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(&body[..]));
    for entry in tar.entries().with_context(|| format!("reading {url}"))? {
        let path = entry.with_context(|| format!("reading {url}"))?.path()?.to_string_lossy().into_owned();
        let dir = path.trim_start_matches("./").split('/').next().unwrap_or_default();
        let mut parts = dir.rsplitn(3, '-');
        if let (Some(rel), Some(version), Some(name)) = (parts.next(), parts.next(), parts.next()) {
            found.insert(name.to_string(), format!("{version}-{rel}"));
        }
    }
    if !found.contains_key("linux-aurora") {
        bail!("{url} lists no linux-aurora");
    }
    Ok(found)
}
