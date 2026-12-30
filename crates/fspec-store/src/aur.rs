//! The files of one AUR package base at one commit: fetched, hashed, read and written out. The
//! resolver reads what a build needs from them, the caller is shown them, and the build runs on
//! them, so all three are the same bytes.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use fspec_core::fetch::Fetch;
use sha2::{Digest, Sha256};

pub const AUR: &str = "https://aur.archlinux.org";

/// More than any package base ships, and less than fills a disk.
const MAX_BYTES: u64 = 64 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    pub bytes: Vec<u8>,
    pub executable: bool,
}

/// Every file of the commit by its path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tree(pub BTreeMap<String, File>);

/// The archive of the commit `rev`. All package bases share one repository behind it.
pub fn snapshot_url(rev: &str) -> String {
    format!("{AUR}/cgit/aur.git/snapshot/aur-{rev}.tar.gz")
}

pub fn fetch(fetch: &dyn Fetch, rev: &str) -> Result<Tree> {
    if rev.len() != 40 || !rev.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("`{rev}` is not a commit");
    }
    let url = snapshot_url(rev);
    unpack(&fetch.get(&url)?).with_context(|| format!("reading {url}"))
}

fn unpack(archive: &[u8]) -> Result<Tree> {
    let mut files = BTreeMap::new();
    let mut links = Vec::new();
    let mut left = MAX_BYTES;
    for entry in tar::Archive::new(flate2::read::GzDecoder::new(archive)).entries()? {
        let mut entry = entry?;
        let path = String::from_utf8(entry.path_bytes().into_owned()).context("a file name that is not text")?;
        let kind = entry.header().entry_type();
        if kind.is_dir() || kind.is_pax_global_extensions() || kind.is_pax_local_extensions() {
            continue;
        }
        // The first part is the archive's own directory.
        let Some((_, path)) = path.split_once('/') else { bail!("{path} is outside the archive's directory") };
        if path.split('/').any(|p| matches!(p, "" | "." | "..")) {
            bail!("{path} is not a path inside the package");
        }
        if kind.is_symlink() {
            let to = entry.link_name_bytes().context("a link to nothing")?.into_owned();
            links.push((path.to_string(), String::from_utf8(to).context("a link to a name that is not text")?));
            continue;
        }
        if !kind.is_file() {
            bail!("{path} is not a regular file");
        }
        left = left.checked_sub(entry.size()).context("the package's files are too large")?;
        let executable = entry.header().mode()? & 0o111 != 0;
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        files.insert(path.to_string(), File { bytes, executable });
    }
    // Written as a link, one would have the build read, or fspec write, somewhere else. The file it
    // names stands in for it, as with the licence texts that link to the LICENSE beside the PKGBUILD.
    for (path, to) in links {
        let named = beside(&path, &to).and_then(|to| files.get(&to));
        let file = named.cloned().with_context(|| format!("{path} links to {to}, which is no file of the package"))?;
        left = left.checked_sub(file.bytes.len() as u64).context("the package's files are too large")?;
        files.insert(path, file);
    }
    for needed in ["PKGBUILD", ".SRCINFO"] {
        if !files.contains_key(needed) {
            bail!("it has no {needed}");
        }
    }
    Ok(Tree(files))
}

/// Where the link `path` to `to` leads, `None` for out of the package.
fn beside(path: &str, to: &str) -> Option<String> {
    let mut at: Vec<&str> = path.split('/').collect();
    at.pop();
    for part in to.split('/') {
        match part {
            // An absolute path starts with an empty part.
            "" => return None,
            "." => {}
            ".." => drop(at.pop()?),
            part => at.push(part),
        }
    }
    Some(at.join("/"))
}

impl Tree {
    /// `sha256-<base64>` over each file's path, mode and content.
    pub fn hash(&self) -> String {
        use base64::Engine;
        let mut h = Sha256::new();
        for (path, file) in &self.0 {
            for part in [path.as_bytes(), if file.executable { b"x" } else { b"-" }, file.bytes.as_slice()] {
                h.update((part.len() as u64).to_le_bytes());
                h.update(part);
            }
        }
        format!("sha256-{}", base64::engine::general_purpose::STANDARD.encode(h.finalize()))
    }

    pub fn text(&self, path: &str) -> Option<&str> {
        std::str::from_utf8(&self.0.get(path)?.bytes).ok().filter(|t| !t.contains('\0'))
    }

    pub fn srcinfo(&self) -> Result<Srcinfo> {
        Srcinfo::parse(self.text(".SRCINFO").context(".SRCINFO is not text")?)
    }

    /// The paths in the order to read them: the PKGBUILD, what runs at install, the rest, and the
    /// generated summary last.
    pub fn reading_order(&self) -> Vec<&str> {
        let rank = |p: &str| match p {
            "PKGBUILD" => 0,
            _ if p.ends_with(".install") => 1,
            ".SRCINFO" => 4,
            _ if p.starts_with('.') => 3,
            _ => 2,
        };
        let mut paths: Vec<&str> = self.0.keys().map(String::as_str).collect();
        paths.sort_by_key(|p| (rank(p), *p));
        paths
    }

    /// Write the files into `dir`, which must be empty.
    pub fn write(&self, dir: &Path) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        for (path, file) in &self.0 {
            let dest = dir.join(path);
            std::fs::create_dir_all(dest.parent().context("the file has a parent")?)?;
            std::fs::write(&dest, &file.bytes).with_context(|| format!("writing {}", dest.display()))?;
            let mode = if file.executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }
}

/// A `.SRCINFO`: the values of the package base, and of each package in it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Srcinfo {
    pub base: String,
    global: Vec<(String, String)>,
    pub packages: BTreeMap<String, Vec<(String, String)>>,
}

impl Srcinfo {
    pub fn parse(text: &str) -> Result<Srcinfo> {
        let mut info = Srcinfo::default();
        let mut package: Option<String> = None;
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            // `key = ` alone empties the base's value for one package.
            let Some((key, value)) = line.split_once('=').map(|(k, v)| (k.trim(), v.trim())) else {
                bail!(".SRCINFO has a line without `=`: {line}");
            };
            match key {
                "pkgbase" => info.base = value.into(),
                "pkgname" => {
                    fspec_core::resource::check_aur_name(value)?;
                    info.packages.entry(value.into()).or_default();
                    package = Some(value.into());
                }
                _ => match &package {
                    Some(name) => {
                        info.packages.entry(name.clone()).or_default().push((key.into(), value.into()));
                    }
                    None => info.global.push((key.into(), value.into())),
                },
            }
        }
        if info.base.is_empty() || info.packages.is_empty() {
            bail!(".SRCINFO names no package");
        }
        fspec_core::resource::check_aur_name(&info.base)?;
        Ok(info)
    }

    fn one(&self, key: &str) -> Option<&str> {
        self.global.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// `epoch:pkgver-pkgrel`, as pacman writes it.
    pub fn version(&self) -> Result<String> {
        let (Some(ver), Some(rel)) = (self.one("pkgver"), self.one("pkgrel")) else {
            bail!(".SRCINFO has no pkgver and pkgrel")
        };
        Ok(match self.one("epoch") {
            Some(epoch) if epoch != "0" => format!("{epoch}:{ver}-{rel}"),
            _ => format!("{ver}-{rel}"),
        })
    }

    pub fn builds_for(&self, arch: &str) -> bool {
        self.global.iter().filter(|(k, _)| k == "arch").any(|(_, a)| a == "any" || a == arch)
    }

    fn listed(values: &[(String, String)], key: &str, arch: &str) -> Vec<String> {
        let of_arch = format!("{key}_{arch}");
        let of = values.iter().filter(|(k, v)| (k == key || *k == of_arch) && !v.is_empty());
        of.map(|(_, v)| v.clone()).collect()
    }

    /// What `makepkg` checks for before it builds, as it is written: names with versions.
    pub fn build_needs(&self, arch: &str) -> Vec<String> {
        [Self::listed(&self.global, "depends", arch), Self::listed(&self.global, "makedepends", arch)].concat()
    }

    /// What the package `name` needs to run. A package's own list replaces the base's.
    pub fn run_needs(&self, name: &str, arch: &str) -> Vec<String> {
        let own = self.packages.get(name).map(Vec::as_slice).unwrap_or_default();
        let of_arch = format!("depends_{arch}");
        match own.iter().any(|(k, _)| k == "depends" || *k == of_arch) {
            true => Self::listed(own, "depends", arch),
            false => Self::listed(&self.global, "depends", arch),
        }
    }

    /// What the package `name` answers for besides itself, as it is written: names with versions.
    pub fn provides(&self, name: &str, arch: &str) -> Vec<String> {
        let own = self.packages.get(name).map(Vec::as_slice).unwrap_or_default();
        [Self::listed(own, "provides", arch), Self::listed(&self.global, "provides", arch)].concat()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(files: &[(&str, &str, u32)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        for (path, text, mode) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(text.len() as u64);
            h.set_mode(*mode);
            tar.append_data(&mut h, format!("aur-abc/{path}"), text.as_bytes()).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    const SRCINFO: &str = "pkgbase = foo\n\tpkgver = 1.2\n\tpkgrel = 3\n\tepoch = 2\n\tarch = x86_64\n\tmakedepends = \
                           cmake>=3\n\tdepends = glibc\n\tdepends_x86_64 = lib32\n\npkgname = foo\n\npkgname = \
                           foo-docs\n\tdepends = \n\tprovides = docs=1.2\n";

    #[test]
    fn a_tree_is_its_files_and_any_change_of_them_changes_the_hash() {
        let files = [("PKGBUILD", "a", 0o644), (".SRCINFO", SRCINFO, 0o644), ("foo.install", "x", 0o644)];
        let tree = unpack(&archive(&files)).unwrap();
        assert_eq!(tree.reading_order(), ["PKGBUILD", "foo.install", ".SRCINFO"]);
        assert_eq!(unpack(&archive(&files)).unwrap().hash(), tree.hash());
        for other in [
            [("PKGBUILD", "b", 0o644), files[1], files[2]],
            [("PKGBUILD", "a", 0o755), files[1], files[2]],
            [files[0], files[1], ("fox.install", "x", 0o644)],
        ] {
            assert_ne!(unpack(&archive(&other)).unwrap().hash(), tree.hash());
        }
        let dir = tempfile::tempdir().unwrap();
        tree.write(dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("PKGBUILD")).unwrap(), "a");
    }

    #[test]
    fn a_link_is_the_file_of_the_package_it_names_or_the_archive_is_refused() {
        let linked = |path: &str, to: &str| {
            let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
            let mut link = tar::Header::new_gnu();
            link.set_entry_type(tar::EntryType::Symlink);
            link.set_size(0);
            tar.append_link(&mut link, format!("aur-abc/{path}"), to).unwrap();
            for (path, text) in [("PKGBUILD", "a"), (".SRCINFO", SRCINFO), ("LICENSE", "0BSD")] {
                let mut h = tar::Header::new_gnu();
                h.set_size(text.len() as u64);
                h.set_mode(0o644);
                tar.append_data(&mut h, format!("aur-abc/{path}"), text.as_bytes()).unwrap();
            }
            unpack(&tar.into_inner().unwrap().finish().unwrap())
        };
        let tree = linked("LICENSES/0BSD.txt", "../LICENSE").unwrap();
        assert_eq!(tree.text("LICENSES/0BSD.txt"), Some("0BSD"), "what is read is what the build finds there");
        let dir = tempfile::tempdir().unwrap();
        tree.write(dir.path()).unwrap();
        assert!(std::fs::symlink_metadata(dir.path().join("LICENSES/0BSD.txt")).unwrap().is_file());
        for to in ["/etc/shadow", "../../LICENSE", "../LICENSES", "../gone", "0BSD.txt"] {
            let err = linked("LICENSES/0BSD.txt", to).unwrap_err();
            assert!(err.to_string().contains("no file of the package"), "{to}: {err}");
        }
    }

    #[test]
    fn an_archive_without_a_pkgbuild_is_refused() {
        let err = unpack(&archive(&[(".SRCINFO", SRCINFO, 0o644)])).unwrap_err();
        assert!(err.to_string().contains("no PKGBUILD"), "{err}");
        assert!(fetch(&fspec_core::fetch::MapFetch::default(), "main").is_err());
    }

    #[test]
    fn needs_follow_the_architecture_and_a_package_s_own_list() {
        let info = Srcinfo::parse(SRCINFO).unwrap();
        assert_eq!(info.version().unwrap(), "2:1.2-3");
        assert_eq!(info.build_needs("x86_64"), ["glibc", "lib32", "cmake>=3"]);
        assert_eq!(info.build_needs("aarch64"), ["glibc", "cmake>=3"]);
        assert_eq!(info.run_needs("foo", "x86_64"), ["glibc", "lib32"]);
        assert!(info.run_needs("foo-docs", "x86_64").is_empty());
        assert_eq!(info.provides("foo-docs", "x86_64"), ["docs=1.2"]);
        assert!(info.builds_for("x86_64") && !info.builds_for("aarch64"));
        assert!(Srcinfo::parse("pkgbase = a\npkgname = ../b\n").is_err());
    }
}
