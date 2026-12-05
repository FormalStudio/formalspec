//! npm packages: the registry tarball is the artifact. One without runtime dependencies is
//! unpacked and its `bin` entries linked directly; one with dependencies needs `npm install`,
//! so the host must have npm on PATH, or in a Homebrew `node@N` keg.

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

/// Where Homebrew keeps its kegs, on Apple silicon and on Intel.
const BREW: &[&str] = &["/opt/homebrew/opt", "/usr/local/opt"];

/// npm as an apply finds it: on `path`, else in the newest `node@N` keg under `kegs`. Homebrew
/// links nothing of a versioned formula, so a Mac that installs one has npm with nothing on PATH,
/// and a first apply over ssh runs before any shell config adds the keg. The keg goes on the
/// command's PATH too, since npm starts through `env node`.
fn npm(path: &str, kegs: &[&str]) -> Cmd {
    if std::env::split_paths(path).any(|d| d.join("npm").is_file()) {
        return Cmd::new("npm");
    }
    let keg = |opt: &&str| -> Option<(u32, PathBuf)> {
        let found = fs::read_dir(opt).ok()?.flatten().filter_map(|e| {
            let version = e.file_name().to_str()?.strip_prefix("node@")?.parse().ok()?;
            let bin = e.path().join("bin");
            bin.join("npm").is_file().then_some((version, bin))
        });
        found.max()
    };
    match kegs.iter().filter_map(keg).max() {
        Some((_, bin)) => {
            Cmd::new(bin.join("npm").display().to_string()).env("PATH", format!("{}:{path}", bin.display()))
        }
        None => Cmd::new("npm"),
    }
}

/// Turn the freshly unpacked tarball in `dir` into an installed tree. With runtime
/// dependencies, `npm install` replaces it with a `node_modules` tree.
pub fn finish(runner: &dyn Runner, dir: &Path, tarball: &Path, npm_name: &str) -> Result<()> {
    let m = manifest(&dir.join("package/package.json"))?;
    if !m.dependencies.is_empty() {
        remove_any(dir)?;
        fs::create_dir_all(dir)?;
        let path = std::env::var("PATH").unwrap_or_default();
        let cmd = npm(&path, BREW).args(["install", "--omit=dev", "--prefix"]).arg(dir.display().to_string());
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

        let cmd = npm(path, &kegs);
        assert_eq!(cmd.program, keg.join("npm").display().to_string());
        assert_eq!(cmd.env, [("PATH".to_string(), format!("{}:{path}", keg.display()))]);

        let cmd = npm(path, &[tmp.path().join("none").to_str().unwrap()]);
        assert_eq!((cmd.program.as_str(), cmd.env.len()), ("npm", 0));

        fs::write(bin.join("npm"), "").unwrap();
        let cmd = npm(path, &kegs);
        assert_eq!((cmd.program.as_str(), cmd.env.len()), ("npm", 0));
    }
}
