//! `[aurora.<host>]`: the publication each Aurora Silicon host's `[aurora]` repo points at. Every
//! publication is a GitHub release with its own pacman database, so an old one stays installable.

use std::collections::BTreeMap;

use anyhow::{Context, Result, anyhow};
use fspec_core::aurora::{PUBLICATION, PUBLISHER};
use fspec_core::lock::LockedAurora;
use fspec_core::resource::Host;
use fspec_store::aurora::{database_url, digest, packages, versions};

use crate::Cx;
use crate::age::{parse_age, parse_time};

const KERNEL: &str = "linux-aurora";

/// A release names some 285 files, and GitHub times out on a page of a hundred of them.
const PER_PAGE: usize = 10;

fn page(n: usize) -> String {
    format!("https://api.github.com/repos/{PUBLISHER}/releases?per_page={PER_PAGE}&page={n}")
}

/// The releases read so far, each tag with its publication time, by page.
#[derive(Default)]
struct Listing {
    pages: Vec<Vec<(String, i64)>>,
}

impl Listing {
    fn page(&mut self, n: usize, cx: &Cx) -> Result<&[(String, i64)]> {
        while self.pages.len() < n {
            let list = cx.fetch.get_json(&page(self.pages.len() + 1)).context("listing Aurora's publications")?;
            let list = list.as_array().context("listing Aurora's publications: not a list")?;
            let dated = |r: &serde_json::Value| {
                Some((r["tag_name"].as_str()?.to_string(), parse_time(r["published_at"].as_str()?)?))
            };
            self.pages.push(list.iter().filter_map(dated).collect());
        }
        Ok(&self.pages[n - 1])
    }

    /// The newest publication old enough for the host's `release_age`, or `before` when that is
    /// newer. GitHub lists the releases of one day by name, where .9 comes ahead of .10, so the
    /// search ends at the first page without a newer release than the one found.
    fn newest(&mut self, host: &Host, before: Option<&str>, cx: &Cx) -> Result<String> {
        let age = host.release_age.as_deref().map(parse_age).transpose()?;
        let mut best: Option<(String, i64)> = None;
        let mut current: Option<i64> = None;
        for n in 1.. {
            let releases = self.page(n, cx)?;
            let newest = releases.iter().map(|(_, at)| *at).max();
            if newest.is_none() || best.as_ref().is_some_and(|(_, at)| newest <= Some(*at)) {
                break;
            }
            for (tag, at) in releases.iter().filter(|(tag, _)| tag.starts_with(PUBLICATION)) {
                if before == Some(tag) {
                    current = Some(*at);
                }
                if age.is_none_or(|a| *at <= cx.now - a) && best.as_ref().is_none_or(|(_, b)| at > b) {
                    best = Some((tag.clone(), *at));
                }
            }
        }
        let (tag, at) =
            best.ok_or_else(|| anyhow!("no publication of {PUBLISHER} is old enough for the release_age policy"))?;
        Ok(match before {
            Some(before) if current.is_some_and(|c| c > at) => before.to_string(),
            _ => tag,
        })
    }
}

/// The pins for every Aurora host, with one change line per moved pin that names the kernel's
/// move. A host that fails keeps its old pin and adds an error. Without `moving` only a host that
/// has no pin yet gets one: Aurora ships several kernels a day, and an update of the packages is
/// no reason to boot an hour-old one. A pin without its database's hash, as one written by hand is,
/// stays where it is and gets it.
pub fn update(
    hosts: &[Host],
    old: &BTreeMap<String, LockedAurora>,
    moving: bool,
    cx: &Cx,
    changes: &mut Vec<String>,
    errors: &mut Vec<String>,
) -> BTreeMap<String, LockedAurora> {
    let mut pins = BTreeMap::new();
    let mut listing = Listing::default();
    for host in hosts.iter().filter(|h| h.is_aurora()) {
        let before = old.get(&host.name);
        let wanted = match before {
            Some(b) if !moving => Ok(b.snapshot.clone()),
            _ => listing.newest(host, before.map(|b| b.snapshot.as_str()), cx),
        };
        let moved = wanted.and_then(|snapshot| {
            if let Some(b) = before.filter(|b| b.snapshot == snapshot && !b.sha256.is_empty()) {
                return Ok(b.clone());
            }
            let (pin, line) = pinned(&host.name, before, snapshot, cx)?;
            changes.push(line);
            Ok(pin)
        });
        match moved {
            Ok(pin) => {
                pins.insert(host.name.clone(), pin);
            }
            Err(e) => {
                errors.push(format!("host {}: {e:#}", host.name));
                if let Some(b) = before {
                    pins.insert(host.name.clone(), b.clone());
                }
            }
        }
    }
    for (name, gone) in old.iter().filter(|(n, _)| !pins.contains_key(*n)) {
        changes.push(format!("- snapshot {name} {}", gone.snapshot));
    }
    pins
}

/// One line per Aurora host in `pins` that a newer publication exists for.
pub fn newer(hosts: &[Host], pins: &BTreeMap<String, LockedAurora>, cx: &Cx) -> Vec<String> {
    let mut lines = Vec::new();
    let mut listing = Listing::default();
    for host in hosts.iter().filter(|h| h.is_aurora()) {
        let Some(pin) = pins.get(&host.name) else { continue };
        let line = listing.newest(host, Some(&pin.snapshot), cx).and_then(|tag| {
            if tag == pin.snapshot {
                return Ok(None);
            }
            let kernel = versions(cx.fetch, &tag)?.remove(KERNEL).unwrap_or_default();
            let at = listing.pages.iter().flatten().find(|(t, _)| *t == tag).map_or(cx.now, |(_, at)| *at);
            Ok(Some(format!(
                "host {} stays at {}: {tag} is out ({} old, {KERNEL} {kernel}), and `fspec update --snapshots` moves to it",
                host.name,
                pin.snapshot,
                age(cx.now - at)
            )))
        });
        match line {
            Ok(line) => lines.extend(line),
            Err(e) => lines.push(format!("host {}: cannot look for a newer publication: {e:#}", host.name)),
        }
    }
    lines
}

fn age(seconds: i64) -> String {
    match seconds / 3600 {
        0 => format!("{}m", seconds / 60),
        hours @ 1..48 => format!("{hours}h"),
        hours => format!("{}d", hours / 24),
    }
}

/// The pin on `snapshot` and its change line. Reads the publication's database, so a pin never moves
/// to one pacman cannot install.
fn pinned(host: &str, before: Option<&LockedAurora>, snapshot: String, cx: &Cx) -> Result<(LockedAurora, String)> {
    let url = database_url(&snapshot);
    let db = cx.fetch.get(&url)?;
    let kernel = packages(&db).with_context(|| format!("reading {url}"))?.remove(KERNEL).unwrap_or_default().version;
    let line = match before {
        None => format!("+ snapshot {host} {snapshot}, {KERNEL} {kernel}"),
        Some(b) if b.snapshot == snapshot => format!("snapshot {host} {snapshot}: added its sha256"),
        Some(b) => moved(host, &b.snapshot, &snapshot, &kernel, cx),
    };
    Ok((LockedAurora { snapshot, sha256: digest(&db) }, line))
}

fn moved(host: &str, from: &str, snapshot: &str, kernel: &str, cx: &Cx) -> String {
    // The old release can be gone, which must not hold the pin on it.
    let was = versions(cx.fetch, from).ok().and_then(|mut v| v.remove(KERNEL));
    let kernel = match was {
        Some(was) if was == kernel => format!("{KERNEL} stays {kernel}"),
        Some(was) => format!("{KERNEL} {was} -> {kernel}"),
        None => format!("{KERNEL} {kernel}"),
    };
    format!("snapshot {host} {from} -> {snapshot}, {kernel}")
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use fspec_core::aurora::snapshot_url;
    use fspec_core::fetch::MapFetch;
    use fspec_core::lock::Lock;
    use fspec_core::runner::RecordingRunner;
    use serde_json::json;

    use super::*;

    fn db(kernel: &str) -> Vec<u8> {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        let mut h = tar::Header::new_gnu();
        h.set_size(0);
        tar.append_data(&mut h, format!("linux-aurora-{kernel}/desc"), &b""[..]).unwrap();
        let mut gz = tar.into_inner().unwrap();
        gz.flush().unwrap();
        gz.finish().unwrap()
    }

    fn at(day_time: &str) -> String {
        format!("2026-12-{day_time}:00Z")
    }

    /// Pages as GitHub lists them, then an empty one.
    fn web(pages: &[&[(&str, &str)]]) -> MapFetch {
        let mut web = MapFetch::default().with(&page(pages.len() + 1), "[]");
        for (i, releases) in pages.iter().enumerate() {
            let list: Vec<_> =
                releases.iter().map(|(tag, t)| json!({"tag_name": tag, "published_at": at(t)})).collect();
            web = web.with(&page(i + 1), json!(list).to_string());
            for (n, (tag, _)) in releases.iter().enumerate() {
                web = web.with(&format!("{}/aurora.db", snapshot_url(tag)), db(&format!("7.{i}-{n}")));
            }
        }
        web
    }

    fn run(web: &MapFetch, age: Option<&str>, old: Option<&str>) -> (Option<String>, Vec<String>, Vec<String>) {
        let host: Host = serde_json::from_value(json!({
            "name": "mac", "platform": "aarch64-linux", "release_age": age,
            "system": {"kind": "distro", "distro": "arch", "init": "systemd", "hardware": "aurora-silicon"},
        }))
        .unwrap();
        let runner = RecordingRunner::default();
        let mut cx = Cx::new(web, &runner);
        cx.now = parse_time(&at("21T22:00")).unwrap();
        let old = old
            .map(|s| ("mac".to_string(), LockedAurora { snapshot: s.into(), sha256: "of it".into() }))
            .into_iter()
            .collect();
        let (mut changes, mut errors) = (vec![], vec![]);
        let pins = update(&[host], &old, true, &cx, &mut changes, &mut errors);
        (pins.get("mac").map(|p| p.snapshot.clone()), changes, errors)
    }

    const PAGES: [&[(&str, &str)]; 3] = [
        &[("testing-20261221.9", "21T20:15"), ("testing-20261221.8", "21T16:44"), ("payload-1", "21T21:59")],
        &[("testing-20261221.10", "21T20:38"), ("testing-20261221.1", "21T00:10")],
        &[("testing-20261220.3", "20T12:00")],
    ];

    #[test]
    fn the_newest_publication_goes_by_its_time_not_its_name() {
        let (pin, changes, errors) = run(&web(&PAGES), None, Some("testing-20261221.9"));
        assert_eq!((pin.as_deref(), errors), (Some("testing-20261221.10"), vec![]));
        let line = "snapshot mac testing-20261221.9 -> testing-20261221.10, linux-aurora 7.0-0 -> 7.1-0";
        assert_eq!(changes, [line]);
        let (_, changes, _) = run(&web(&PAGES), None, None);
        assert_eq!(changes, ["+ snapshot mac testing-20261221.10, linux-aurora 7.1-0"]);
    }

    #[test]
    fn release_age_holds_a_publication_back_and_never_moves_the_pin_back() {
        let pin = |age, old| run(&web(&PAGES), Some(age), old).0.unwrap();
        assert_eq!(pin("2h", None), "testing-20261221.8");
        assert_eq!(pin("1d", None), "testing-20261220.3");
        assert_eq!(pin("1d", Some("testing-20261220.3")), "testing-20261220.3");
        let (kept, changes, errors) = run(&web(&PAGES), Some("1d"), Some("testing-20261221.8"));
        assert_eq!((kept.as_deref(), changes, errors), (Some("testing-20261221.8"), vec![], vec![]));
    }

    #[test]
    fn a_failed_lookup_keeps_the_pin_and_says_so() {
        let old = Some("testing-20261221.8");
        let (pin, changes, errors) = run(&MapFetch::default(), None, old);
        assert_eq!((pin.as_deref(), changes), (old, vec![]));
        assert!(errors[0].starts_with("host mac: listing Aurora's publications"), "{errors:?}");
        // A release whose database is not there yet.
        let mut web = web(&PAGES);
        web.bodies.remove(&format!("{}/aurora.db", snapshot_url("testing-20261221.10")));
        let (pin, changes, errors) = run(&web, None, old);
        assert_eq!((pin.as_deref(), changes, errors.len()), (old, vec![], 1));
    }

    #[test]
    fn a_plain_update_keeps_the_pin_and_names_what_is_newer() {
        let web = web(&PAGES);
        let host = |age: Option<&str>| -> Host {
            serde_json::from_value(json!({
                "name": "mac", "platform": "aarch64-linux", "release_age": age,
                "system": {"kind": "distro", "distro": "arch", "init": "systemd", "hardware": "aurora-silicon"},
            }))
            .unwrap()
        };
        let runner = RecordingRunner::default();
        let mut cx = Cx::new(&web, &runner);
        cx.now = parse_time(&at("21T22:00")).unwrap();
        let lock = |tag: &str| Lock {
            aurora: [(
                "mac".to_string(),
                LockedAurora { snapshot: tag.into(), sha256: digest(&web.bodies[&database_url(tag)]) },
            )]
            .into(),
            ..Lock::default()
        };
        let old = lock("testing-20261221.8");
        let u = crate::update::update(&[host(None)], &old, &[], &cx).unwrap();
        assert_eq!((u.lock.aurora, u.changes, u.errors), (old.aurora.clone(), vec![], vec![]));
        assert_eq!(
            newer(&[host(None)], &old.aurora, &cx),
            ["host mac stays at testing-20261221.8: testing-20261221.10 is out (1h old, linux-aurora 7.1-0), and \
              `fspec update --snapshots` moves to it"]
        );
        // Nothing newer, or nothing newer that is old enough.
        assert!(newer(&[host(None)], &lock("testing-20261221.10").aurora, &cx).is_empty());
        assert!(newer(&[host(Some("1d"))], &old.aurora, &cx).is_empty());
        // A failed lookup is no reason to fail an update of packages.
        let offline = MapFetch::default();
        let u = crate::update::update(&[host(None)], &old, &[], &Cx::new(&offline, &runner)).unwrap();
        assert_eq!((u.lock.aurora, u.errors), (old.aurora.clone(), vec![]));
        assert!(newer(&[host(None)], &old.aurora, &Cx::new(&offline, &runner))[0].contains("cannot look for"));

        // Written by hand, a pin gets its hash and stays, and a failed download leaves it as it is.
        let mut bare = old.clone();
        bare.aurora.get_mut("mac").unwrap().sha256.clear();
        let u = crate::update::update(&[host(None)], &bare, &[], &cx).unwrap();
        assert_eq!((u.lock.aurora, u.errors), (old.aurora.clone(), vec![]));
        assert_eq!(u.changes, ["snapshot mac testing-20261221.8: added its sha256"]);
        let u = crate::update::update(&[host(None)], &bare, &[], &Cx::new(&offline, &runner)).unwrap();
        assert_eq!((u.lock.aurora, u.errors.len()), (bare.aurora, 1));

        let first = crate::update::update(&[host(None)], &Lock::default(), &[], &cx).unwrap();
        assert_eq!(first.lock.aurora, lock("testing-20261221.10").aurora);
        let moved = crate::update::snapshots(&[host(None)], &old, &cx);
        assert_eq!(moved.lock.aurora, lock("testing-20261221.10").aurora);
    }
}
