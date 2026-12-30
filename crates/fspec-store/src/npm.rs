//! npm packages: the registry tarball is the artifact. One without runtime dependencies is
//! unpacked and its `bin` entries linked directly; one with dependencies needs `npm install`,
//! so the host must have npm on PATH, in a Homebrew `node@N` keg or in a store package named `node`.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fspec_core::journal::remove_any;
use fspec_core::runner::{Cmd, Runner};
use serde::Deserialize;

#[derive(Deserialize)]
struct Manifest {
    #[serde(default)]
    bin: Option<Bin>,
    #[serde(default)]
    dependencies: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Bin {
    One(String),
    Many(BTreeMap<String, String>),
}

fn manifest(path: &Path) -> Result<Manifest> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Where a Node that is not on PATH can live: Homebrew's kegs on Apple silicon and on Intel, and
/// the store's own packages.
pub const NODE_HOMES: &[&str] = &["/opt/homebrew/opt", "/usr/local/opt", "/opt/fspec/current/pkgs"];

/// npm as an apply finds it: on `path`, else in the newest `node@N` under `homes`, else in a
/// `node` there. Homebrew links nothing of a versioned formula, so a Mac that installs one has npm
/// with nothing on PATH. A store package named `node` is an upstream release whose commands the
/// spec chose not to link; its `bin` sits at the top or one directory down, as the release packs
/// it. That directory goes on the command's PATH too, since npm starts through `env node`.
pub fn find(path: &str, homes: &[&str]) -> Option<Cmd> {
    if std::env::split_paths(path).any(|d| d.join("npm").is_file()) {
        return Some(Cmd::new("npm"));
    }
    let bin_of = |node: PathBuf| -> Option<PathBuf> {
        let nested = fs::read_dir(&node).ok()?.flatten().map(|e| e.path().join("bin"));
        std::iter::once(node.join("bin")).chain(nested).find(|bin| bin.join("npm").is_file())
    };
    let home = |opt: &&str| -> Option<(u32, PathBuf)> {
        let found = fs::read_dir(opt).ok()?.flatten().filter_map(|e| {
            let name = e.file_name();
            let name = name.to_str()?;
            let version = if name == "node" { 0 } else { name.strip_prefix("node@")?.parse().ok()? };
            Some((version, bin_of(e.path())?))
        });
        found.max()
    };
    let (_, bin) = homes.iter().filter_map(home).max()?;
    Some(Cmd::new(bin.join("npm").display().to_string()).env("PATH", format!("{}:{path}", bin.display())))
}

/// Turn the freshly unpacked tarball in `dir` into an installed tree. With runtime
/// dependencies, `npm install` replaces it with a `node_modules` tree.
pub fn finish(runner: &dyn Runner, dir: &Path, tarball: &Path, npm_name: &str) -> Result<()> {
    let m = manifest(&dir.join("package/package.json"))?;
    if !m.dependencies.is_empty() {
        remove_any(dir)?;
        fs::create_dir_all(dir)?;
        let path = std::env::var("PATH").unwrap_or_default();
        let npm = find(&path, NODE_HOMES).unwrap_or_else(|| Cmd::new("npm"));
        let cmd = npm.args(["install", "--omit=dev", "--prefix"]).arg(dir.display().to_string());
        runner.check(&cmd.arg(tarball.display().to_string())).with_context(|| format!("installing {npm_name}"))?;
        return Ok(());
    }
    for rel in bins(dir, npm_name)?.values() {
        let path = dir.join(rel);
        if path.is_file() {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

/// Executable name to path inside the installed tree.
pub fn bins(dir: &Path, npm_name: &str) -> Result<BTreeMap<String, String>> {
    let short = npm_name.rsplit('/').next().unwrap_or(npm_name);
    let installed = dir.join("node_modules").join(npm_name).join("package.json");
    let (m, prefix) = if installed.exists() {
        (manifest(&installed)?, None)
    } else {
        (manifest(&dir.join("package/package.json"))?, Some("package"))
    };
    let named: BTreeMap<String, String> = match m.bin {
        None => BTreeMap::new(),
        Some(Bin::One(path)) => BTreeMap::from([(short.to_string(), path)]),
        Some(Bin::Many(map)) => map,
    };
    Ok(named
        .into_iter()
        .map(|(name, path)| {
            let rel = match prefix {
                Some(p) => format!("{p}/{}", path.trim_start_matches("./")),
                None => format!("node_modules/.bin/{name}"),
            };
            (name, rel)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_comes_from_the_path_or_the_newest_node_keg() {
        let tmp = tempfile::tempdir().unwrap();
        let (opt, bin) = (tmp.path().join("opt"), tmp.path().join("bin"));
        for dir in ["node@22/bin", "node@24/bin", "node@26/bin", "openssl@3/bin"] {
            fs::create_dir_all(opt.join(dir)).unwrap();
        }
        fs::write(opt.join("node@22/bin/npm"), "").unwrap();
        fs::write(opt.join("node@24/bin/npm"), "").unwrap();
        let kegs = [opt.to_str().unwrap()];
        let keg = opt.join("node@24/bin");

        fs::create_dir_all(&bin).unwrap();
        let path = bin.to_str().unwrap();

        let cmd = find(path, &kegs).unwrap();
        assert_eq!(cmd.program, keg.join("npm").display().to_string());
        assert_eq!(cmd.env, [("PATH".to_string(), format!("{}:{path}", keg.display()))]);

        assert!(find(path, &[tmp.path().join("none").to_str().unwrap()]).is_none());

        fs::write(bin.join("npm"), "").unwrap();
        let cmd = find(path, &kegs).unwrap();
        assert_eq!((cmd.program.as_str(), cmd.env.len()), ("npm", 0));
    }

    #[test]
    fn npm_comes_from_a_store_package_named_node() {
        let tmp = tempfile::tempdir().unwrap();
        let pkgs = tmp.path().join("pkgs");
        let release = pkgs.join("node/node-v26.14.0-linux-x64/bin");
        fs::create_dir_all(&release).unwrap();
        fs::create_dir_all(pkgs.join("nodemon/bin")).unwrap();
        fs::write(pkgs.join("nodemon/bin/npm"), "").unwrap();
        let homes = [pkgs.to_str().unwrap()];
        assert!(find("", &homes).is_none());

        fs::write(release.join("npm"), "").unwrap();
        assert_eq!(find("", &homes).unwrap().program, release.join("npm").display().to_string());

        fs::create_dir_all(pkgs.join("node/bin")).unwrap();
        fs::write(pkgs.join("node/bin/npm"), "").unwrap();
        assert_eq!(find("", &homes).unwrap().program, pkgs.join("node/bin/npm").display().to_string());
    }
}
