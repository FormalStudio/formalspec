use anyhow::{Context, Result, anyhow, bail};
use fspec_core::fetch::is_not_found;
use fspec_core::lock::{Artifact, LockedPkg};
use serde::Deserialize;

use crate::Cx;
use crate::age::parse_time;
use crate::fex::NoBuild;
use crate::hash::hash_of;

#[derive(Deserialize, Clone, Debug)]
pub struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    pub published_at: Option<String>,
    #[serde(default)]
    pub assets: Vec<Asset>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
    /// `sha256:<hex>`, absent on releases published before GitHub added digests.
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct Platform {
    pub goos: &'static str,
    pub goarch: &'static str,
}

impl Platform {
    pub fn parse(platform: &str) -> Result<Platform> {
        let goarch = match platform.split_once('-').map(|(a, _)| a) {
            Some("x86_64") => "amd64",
            Some("aarch64") => "arm64",
            _ => bail!("unknown platform `{platform}`"),
        };
        let goos = match platform.split_once('-').map(|(_, o)| o) {
            Some("linux") => "linux",
            Some("darwin") => "darwin",
            _ => bail!("unknown platform `{platform}`"),
        };
        Ok(Platform { goos, goarch })
    }
}

pub fn trim_v(tag: &str) -> &str {
    tag.strip_prefix('v').filter(|r| r.starts_with(|c: char| c.is_ascii_digit())).unwrap_or(tag)
}

/// The release to lock: the latest stable one, or the newest stable one published before `cutoff`.
/// `prefix` restricts monorepo tags (`cli-v1.2.3`). With an `asset` glob it is the newest of those
/// that has such an asset: a repository that releases two products under one name (a Mac app and
/// its iOS build) has a latest release with none of the first. `prerelease` takes those as well,
/// and then the newest is the one published last.
pub fn pick_release(
    repo: &str,
    prerelease: bool,
    cutoff: Option<i64>,
    prefix: Option<&str>,
    asset: Option<&str>,
    cx: &Cx,
) -> Result<Release> {
    let release = newest(repo, prerelease, cutoff, prefix, asset, cx)?;
    cx.releases.lock().unwrap().push(release.clone());
    Ok(release)
}

fn newest(
    repo: &str,
    prerelease: bool,
    cutoff: Option<i64>,
    prefix: Option<&str>,
    asset: Option<&str>,
    cx: &Cx,
) -> Result<Release> {
    let has_asset = |r: &Release| asset.is_none_or(|g| r.assets.iter().any(|a| glob_match(g, &a.name)));
    let mut latest = None;
    if cutoff.is_none() && prefix.is_none() && !prerelease {
        let url = format!("https://api.github.com/repos/{repo}/releases/latest");
        let release: Release =
            serde_json::from_value(cx.fetch.get_json(&url)?).with_context(|| format!("parsing {url}"))?;
        if has_asset(&release) {
            return Ok(release);
        }
        latest = Some(release);
    }
    let url = format!("https://api.github.com/repos/{repo}/releases?per_page=100");
    let mut all: Vec<Release> =
        serde_json::from_value(cx.fetch.get_json(&url)?).with_context(|| format!("parsing {url}"))?;
    if prerelease {
        all.sort_by_key(|r| std::cmp::Reverse(r.published_at.as_deref().and_then(parse_time)));
    }
    let mut wanted = all
        .into_iter()
        .filter(|r| !r.draft && (prerelease || !r.prerelease))
        .filter(|r| prefix.is_none_or(|p| r.tag_name.starts_with(p)))
        .filter(|r| match cutoff {
            Some(c) => r.published_at.as_deref().and_then(parse_time).is_some_and(|t| t <= c),
            None => true,
        })
        .peekable();
    // No release has the asset: the newest one is returned, for an error that names its assets.
    let newest = latest.or_else(|| wanted.peek().cloned());
    let kind = if prerelease { "release" } else { "stable release" };
    wanted.find(has_asset).or(newest).ok_or_else(|| match cutoff {
        Some(_) => anyhow!("no {kind} of {repo} is old enough for the release_age policy"),
        None => anyhow!("{repo} has no {kind}"),
    })
}

fn release(repo: &str, tag: &str, cx: &Cx) -> Result<Release> {
    let url = format!("https://api.github.com/repos/{repo}/releases/tags/{tag}");
    let release: Release =
        serde_json::from_value(cx.fetch.get_json(&url)?).with_context(|| format!("parsing {url}"))?;
    cx.releases.lock().unwrap().push(release.clone());
    Ok(release)
}

/// `(owner/repo, tag, asset)` of a GitHub release download.
pub(crate) fn release_asset(url: &str) -> Option<(&str, &str, &str)> {
    let path = url.strip_prefix("https://github.com/")?;
    let (repo, rest) = path.split_once("/releases/download/")?;
    let (tag, name) = rest.split_once('/')?;
    Some((repo, tag, name))
}

/// The release the download `url` is in, as this update read it, else asked for by its tag. None
/// for a url that is no release download.
pub(crate) fn release_of(url: &str, cx: &Cx) -> Result<Option<Release>> {
    let has = |r: &&Release| r.assets.iter().any(|a| a.browser_download_url == url);
    if let Some(read) = cx.releases.lock().unwrap().iter().find(has) {
        return Ok(Some(read.clone()));
    }
    release_asset(url).map(|(repo, tag, _)| release(repo, tag, cx)).transpose()
}

/// The release a crate version was tagged as (`1.2.3`, `v1.2.3`, `name-v1.2.3`).
pub fn pick_release_tagged(repo: &str, version: &str, cx: &Cx) -> Result<Release> {
    for tag in [format!("v{version}"), version.to_string()] {
        match release(repo, &tag, cx) {
            Err(e) if is_not_found(&e) => continue,
            r => return r,
        }
    }
    bail!("{repo} has no release tagged v{version} or {version}")
}

#[allow(clippy::too_many_arguments)]
pub fn resolve(
    repo: &str,
    glob: Option<&str>,
    prerelease: bool,
    version: Option<&str>,
    platforms: &[String],
    cutoff: Option<i64>,
    cx: &Cx,
    out: &mut LockedPkg,
) -> Result<()> {
    let release = match version {
        Some(v) => pick_release_tagged(repo, v, cx)?,
        None => pick_release(repo, prerelease, cutoff, None, glob, cx)?,
    };
    out.version = Some(trim_v(&release.tag_name).to_string());
    for p in platforms {
        let asset = match_asset(&release.assets, glob, Platform::parse(p)?)
            .with_context(|| format!("{repo} {} for {p}", release.tag_name))?;
        out.artifacts.insert(p.clone(), artifact(asset, cx)?);
    }
    Ok(())
}

pub fn artifact(asset: &Asset, cx: &Cx) -> Result<Artifact> {
    Ok(Artifact {
        url: Some(asset.browser_download_url.clone()),
        hash: Some(hash_of(&asset.browser_download_url, asset.digest.as_deref(), cx)?),
        ..Default::default()
    })
}

const SKIP_EXT: &[&str] = &[
    ".sha256", ".sha512", ".sha1", ".md5", ".sig", ".asc", ".pem", ".sbom", ".json", ".jsonl", ".txt", ".minisig",
    ".bundle", ".crt", ".pub", ".att", ".yml", ".yaml", ".sh", ".ps1", ".md",
];
const PACKAGE_EXT: &[&str] =
    &[".deb", ".rpm", ".apk", ".pkg", ".dmg", ".msi", ".appimage", ".snap", ".flatpak", ".exe"];
const OTHER_OS: &[&str] =
    &["windows", "win", "win32", "win64", "freebsd", "netbsd", "openbsd", "android", "ios", "illumos", "solaris"];
const OTHER_ARCH: &[&str] = &[
    "i386", "i686", "386", "x86", "armv5", "armv6", "armv7", "armhf", "arm", "ppc64", "ppc64le", "s390x", "riscv64",
    "mips", "mips64", "mipsle", "loong64", "wasm",
];

/// Lowercased name split into tokens, with the common arch spellings folded to `x8664` and `arm64`.
fn tokens(name: &str) -> Vec<String> {
    let n = name.to_lowercase().replace("x86_64", "x8664").replace("x86-64", "x8664");
    n.split(|c: char| !c.is_ascii_alphanumeric())
        .map(|t| match t {
            "amd64" | "x64" => "x8664".to_string(),
            "aarch64" => "arm64".to_string(),
            t => t.to_string(),
        })
        .filter(|t| !t.is_empty())
        .collect()
}

/// Whether an asset's name says it is for x86_64.
pub(crate) fn names_x86(name: &str) -> bool {
    tokens(name).iter().any(|t| t == "x8664")
}

/// The ARM asset named like the x86_64 asset `x86` but for the architecture, which either name may
/// leave out (`nixfmt` and `nixfmt-aarch64`), or, when there is none, but for the libc too.
pub(crate) fn sibling<'a>(assets: &'a [Asset], x86: &str) -> Option<&'a Asset> {
    let without = |name: &str, drop: &[&str]| -> Vec<String> {
        tokens(name).into_iter().filter(|t| !drop.contains(&t.as_str())).collect()
    };
    let arm = |a: &&Asset| {
        let t = tokens(&a.name);
        t.iter().any(|t| t == "arm64") && !t.iter().any(|t| t == "x8664")
    };
    [&["x8664", "arm64"][..], &["x8664", "arm64", "gnu", "musl", "static"]].into_iter().find_map(|drop| {
        let want = without(x86, drop);
        assets.iter().filter(arm).find(|a| without(&a.name, drop) == want)
    })
}

fn ext_score(name: &str) -> i32 {
    let n = name.to_lowercase();
    match () {
        _ if n.ends_with(".tar.gz") || n.ends_with(".tgz") => 8,
        _ if n.ends_with(".tar.xz") || n.ends_with(".txz") => 7,
        _ if n.ends_with(".tar.zst") => 6,
        _ if n.ends_with(".tar.bz2") || n.ends_with(".tbz") => 5,
        _ if n.ends_with(".zip") => 4,
        _ if !n.rsplit('/').next().unwrap_or("").contains('.') => 2,
        _ => 1,
    }
}

/// `*` and `?` over the whole name.
pub fn glob_match(glob: &str, name: &str) -> bool {
    fn go(p: &[u8], n: &[u8]) -> bool {
        match p.split_first() {
            None => n.is_empty(),
            Some((b'*', rest)) => (0..=n.len()).any(|i| go(rest, &n[i..])),
            Some((b'?', rest)) => !n.is_empty() && go(rest, &n[1..]),
            Some((c, rest)) => n.first() == Some(c) && go(rest, &n[1..]),
        }
    }
    go(glob.as_bytes(), name.as_bytes())
}

/// With `globbed` the spec's `asset` glob already chose the format and the OS, so a distro
/// package is fine and the name need not say `linux` (Arch's `.pkg.tar.zst` names only the arch).
fn score(name: &str, p: Platform, globbed: bool) -> Option<i32> {
    let lower = name.to_lowercase();
    if SKIP_EXT.iter().any(|e| lower.ends_with(e)) || !globbed && PACKAGE_EXT.iter().any(|e| lower.ends_with(e)) {
        return None;
    }
    let toks = tokens(name);
    let has = |words: &[&str]| toks.iter().any(|t| words.contains(&t.as_str()));
    let (want_os, want_arch, other_arch) = match (p.goos, p.goarch) {
        ("linux", "amd64") => (&["linux"][..], "x8664", "arm64"),
        ("linux", _) => (&["linux"][..], "arm64", "x8664"),
        (_, "amd64") => (&["darwin", "macos", "apple", "osx", "mac"][..], "x8664", "arm64"),
        _ => (&["darwin", "macos", "apple", "osx", "mac"][..], "arm64", "x8664"),
    };
    let os_match = toks.iter().any(|t| want_os.iter().any(|w| t == w || t.starts_with("linux") && *w == "linux"));
    if !os_match && !globbed || has(OTHER_OS) {
        return None;
    }
    let universal = p.goos == "darwin" && has(&["universal", "universal2"]);
    let mut s = ext_score(name);
    if has(&[want_arch]) {
        s += 100;
        if has(&[other_arch]) {
            // Both architectures named: a fat or universal build.
            if !universal {
                return None;
            }
        }
    } else if universal {
        s += 50;
    } else if has(&[other_arch]) || has(OTHER_ARCH) || p.goarch != "amd64" {
        return None;
    }
    if p.goos == "linux" && has(&["musl", "static"]) {
        s += 20;
    }
    if has(&["debug", "dbg", "dbgsym"]) {
        s -= 40;
    }
    Some(s)
}

pub fn match_asset<'a>(assets: &'a [Asset], glob: Option<&str>, p: Platform) -> Result<&'a Asset> {
    let pool: Vec<&Asset> = assets.iter().filter(|a| glob.is_none_or(|g| glob_match(g, &a.name))).collect();
    if pool.is_empty() {
        let names: Vec<_> = assets.iter().map(|a| a.name.as_str()).collect();
        bail!("no asset matches glob `{}`; assets: {}", glob.unwrap_or("*"), names.join(", "));
    }
    let scored: Vec<(i32, &Asset)> =
        pool.iter().filter_map(|a| score(&a.name, p, glob.is_some()).map(|s| (s, *a))).collect();
    let Some(best) = scored.iter().map(|(s, _)| *s).max() else {
        if glob.is_some() && pool.len() == 1 {
            return Ok(pool[0]);
        }
        let names: Vec<_> = pool.iter().map(|a| a.name.as_str()).collect();
        bail!(NoBuild(format!("no asset for {}/{}; candidates: {}", p.goos, p.goarch, names.join(", "))));
    };
    let top: Vec<&Asset> = scored.iter().filter(|(s, _)| *s == best).map(|(_, a)| *a).collect();
    if top.len() > 1 {
        let names: Vec<_> = top.iter().map(|a| a.name.as_str()).collect();
        bail!(
            "{} assets match {}/{}, set `asset` to a glob that picks one: {}",
            top.len(),
            p.goos,
            p.goarch,
            names.join(", ")
        );
    }
    Ok(top[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assets(names: &[&str]) -> Vec<Asset> {
        names
            .iter()
            .map(|n| Asset { name: n.to_string(), browser_download_url: format!("https://x/{n}"), digest: None })
            .collect()
    }

    const FD: &[&str] = &[
        "fd-v10.2.0-aarch64-apple-darwin.tar.gz",
        "fd-v10.2.0-aarch64-unknown-linux-gnu.tar.gz",
        "fd-v10.2.0-aarch64-unknown-linux-musl.tar.gz",
        "fd-v10.2.0-x86_64-apple-darwin.tar.gz",
        "fd-v10.2.0-x86_64-pc-windows-msvc.zip",
        "fd-v10.2.0-x86_64-unknown-linux-gnu.tar.gz",
        "fd-v10.2.0-x86_64-unknown-linux-musl.tar.gz",
        "fd-v10.2.0-i686-unknown-linux-gnu.tar.gz",
        "fd-v10.2.0-arm-unknown-linux-gnueabihf.tar.gz",
        "fd_10.2.0_amd64.deb",
        "fd_10.2.0_arm64.deb",
        "fd-v10.2.0-x86_64-unknown-linux-musl.tar.gz.sha256",
    ];

    fn pick(names: &[&str], glob: Option<&str>, platform: &str) -> Result<String> {
        let a = assets(names);
        match_asset(&a, glob, Platform::parse(platform)?).map(|a| a.name.clone())
    }

    #[test]
    fn matches_each_platform() {
        assert_eq!(pick(FD, None, "x86_64-linux").unwrap(), "fd-v10.2.0-x86_64-unknown-linux-musl.tar.gz");
        assert_eq!(pick(FD, None, "aarch64-linux").unwrap(), "fd-v10.2.0-aarch64-unknown-linux-musl.tar.gz");
        assert_eq!(pick(FD, None, "aarch64-darwin").unwrap(), "fd-v10.2.0-aarch64-apple-darwin.tar.gz");
        assert_eq!(pick(FD, None, "x86_64-darwin").unwrap(), "fd-v10.2.0-x86_64-apple-darwin.tar.gz");
    }

    #[test]
    fn other_spellings() {
        let a =
            &["tool-linux-amd64.tar.gz", "tool-linux-arm64.tar.gz", "tool-macos-universal.zip", "tool-windows-x64.zip"];
        assert_eq!(pick(a, None, "x86_64-linux").unwrap(), "tool-linux-amd64.tar.gz");
        assert_eq!(pick(a, None, "aarch64-linux").unwrap(), "tool-linux-arm64.tar.gz");
        assert_eq!(pick(a, None, "aarch64-darwin").unwrap(), "tool-macos-universal.zip");
    }

    #[test]
    fn ambiguity_and_glob() {
        let a = &["t-linux-x86_64-a.tar.gz", "t-linux-x86_64-b.tar.gz"];
        let err = pick(a, None, "x86_64-linux").unwrap_err().to_string();
        assert!(err.contains("t-linux-x86_64-a.tar.gz") && err.contains("t-linux-x86_64-b.tar.gz"), "{err}");
        assert_eq!(pick(a, Some("*-b.tar.gz"), "x86_64-linux").unwrap(), "t-linux-x86_64-b.tar.gz");
    }

    #[test]
    fn an_arm_sibling_differs_in_its_architecture_only() {
        let find = |names: &[&str], x86: &str| sibling(&assets(names), x86).map(|a| a.name.clone());
        let kopuz = &["Kopuz_1.2_x86_64.AppImage", "Kopuz_1.2_aarch64.dmg", "Kopuz_1.2_arm64.AppImage"];
        assert_eq!(find(kopuz, kopuz[0]).as_deref(), Some(kopuz[2]));
        assert_eq!(find(&kopuz[..2], kopuz[0]), None);
        assert_eq!(find(&["nixfmt", "nixfmt-aarch64"], "nixfmt").as_deref(), Some("nixfmt-aarch64"));
        assert_eq!(find(&["nixfmt"], "nixfmt"), None);
        let bun = &["bun-linux-x64.zip", "bun-darwin-aarch64.zip"];
        assert_eq!(find(bun, bun[0]), None);
        let libc = &["t-x86_64-unknown-linux-musl.tar.gz", "t-aarch64-unknown-linux-gnu.tar.gz"];
        assert_eq!(find(libc, libc[0]).as_deref(), Some(libc[1]));
    }

    #[test]
    fn a_glob_takes_a_distro_package_and_skips_its_debug_build() {
        let a = &[
            "asusctl-6.5.0.r0.gec09e762-1-x86_64.pkg.tar.zst",
            "asusctl-debug-6.5.0.r0.gec09e762-1-x86_64.pkg.tar.zst",
            "rog-control-center-6.5.0.r0.gec09e762-1-x86_64.pkg.tar.zst",
        ];
        let glob = Some("asusctl-*-x86_64.pkg.tar.zst");
        assert_eq!(pick(a, glob, "x86_64-linux").unwrap(), a[0]);
        assert!(pick(a, None, "x86_64-linux").is_err());
        assert!(pick(&["t_1.0_amd64.deb"], None, "x86_64-linux").is_err());
    }

    #[test]
    fn no_match_lists_candidates() {
        let err = pick(&["t-linux-x86_64.tar.gz"], None, "aarch64-darwin").unwrap_err().to_string();
        assert!(err.contains("t-linux-x86_64.tar.gz"), "{err}");
    }
}
