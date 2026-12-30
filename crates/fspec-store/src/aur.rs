//! The files of one AUR package base at one commit: fetched, hashed, read and written out. The
//! resolver reads what a build needs from them, the caller is shown them, and the build runs on
//! them, so all three are the same bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use fspec_core::alpm::Dep;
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

impl File {
    /// In hex, as sha256sum prints it.
    pub fn sha256(&self) -> String {
        Sha256::digest(&self.bytes).iter().map(|b| format!("{b:02x}")).collect()
    }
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
        bail!("`{}` is not a commit", rev.escape_debug());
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
        let Some((_, path)) = path.split_once('/') else {
            bail!("{} is outside the archive's directory", path.escape_debug())
        };
        if path.split('/').any(|p| matches!(p, "" | "." | "..")) {
            bail!("{} is not a path inside the package", path.escape_debug());
        }
        if kind.is_symlink() {
            let to = entry.link_name_bytes().context("a link to nothing")?.into_owned();
            links.push((path.to_string(), String::from_utf8(to).context("a link to a name that is not text")?));
            continue;
        }
        if !kind.is_file() {
            bail!("{} is not a regular file", path.escape_debug());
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
        let file = named.cloned().with_context(|| {
            format!("{} links to {}, which is no file of the package", path.escape_debug(), to.escape_debug())
        })?;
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

    /// Fails when a file that runs by itself, the PKGBUILD or an install script, is not text: bash runs it all the
    /// same, and nobody can be shown what it does.
    pub fn check_scripts(&self) -> Result<()> {
        // An install script can have any name. makepkg takes it from the PKGBUILD, whatever the .SRCINFO says.
        let mut named = self.srcinfo()?.installs();
        named.extend(self.text("PKGBUILD").map(installs).unwrap_or_default());
        let runs = |path: &str| path == "PKGBUILD" || path.ends_with(".install") || named.contains(path);
        let Some((path, file)) = self.0.iter().find(|(path, _)| runs(path) && self.text(path).is_none()) else {
            return Ok(());
        };
        let why = if file.bytes.contains(&0) { "it has a NUL byte" } else { "it is not valid UTF-8" };
        bail!(
            "its {} is not text ({why}), so nobody can read what it would run; update to a revision that corrects it \
             once the AUR has one",
            path.escape_debug()
        )
    }

    /// Fails when pacman would run an install script that is not one of these files as text, which is what someone was
    /// shown. `scripts` is a tar with every `.INSTALL` of a package built from them.
    pub fn check_installs(&self, scripts: &[u8]) -> Result<()> {
        for entry in tar::Archive::new(scripts).entries()? {
            let mut entry = entry?;
            let mut script = Vec::new();
            entry.read_to_end(&mut script)?;
            let shown = |(path, file): (&String, &File)| file.bytes == script && self.text(path).is_some();
            // pacman follows a link to what else the package has.
            if !entry.header().entry_type().is_file() || !self.0.iter().any(shown) {
                bail!(
                    "pacman would run an install script as root that is not one of the text files you were shown: the \
                     build writes or changes it, or the PKGBUILD names a file that is not text"
                );
            }
        }
        Ok(())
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

    /// The files [`Tree::write`] wrote into `dir`.
    pub fn read(dir: &Path) -> Result<Tree> {
        use std::os::unix::fs::PermissionsExt;
        let mut files = BTreeMap::new();
        let mut dirs = vec![dir.to_path_buf()];
        while let Some(at) = dirs.pop() {
            for entry in std::fs::read_dir(&at).with_context(|| format!("reading {}", at.display()))? {
                let path = entry?.path();
                let meta = std::fs::symlink_metadata(&path)?;
                if meta.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
                let name = path.strip_prefix(dir)?.to_str().context("a file name that is not text")?.to_string();
                files.insert(name, File { bytes, executable: meta.permissions().mode() & 0o111 != 0 });
            }
        }
        Ok(Tree(files))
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

/// The files that each `install=` in the text of a PKGBUILD names, as far as it writes them out. What bash puts together
/// only shows in the package it makes: [`Tree::check_installs`].
fn installs(pkgbuild: &str) -> BTreeSet<String> {
    let code = pkgbuild.lines().filter(|l| !l.trim_start().starts_with('#'));
    let named = code.flat_map(|line| {
        line.match_indices("install=").filter_map(|(at, key)| {
            let before = line[..at].chars().next_back();
            let assigns = before.is_none_or(|c| c.is_whitespace() || ";&|({".contains(c));
            assigns.then(|| beside("PKGBUILD", &word(&line[at + key.len()..])))?
        })
    });
    named.collect()
}

/// The first word of `text` as bash reads it, without its quotes.
fn word(text: &str) -> String {
    let (mut word, mut quote) = (String::new(), None);
    for c in text.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            None if matches!(c, '"' | '\'') => quote = Some(c),
            None if c.is_whitespace() || ";&|)".contains(c) => break,
            _ => word.push(c),
        }
    }
    word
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
                bail!(".SRCINFO has a line without `=`: {}", line.escape_debug());
            };
            if matches!(key.split('_').next(), Some("depends" | "makedepends")) && !value.is_empty() {
                check_need(value)?;
            }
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
        let version = match self.one("epoch") {
            Some(epoch) if epoch != "0" => format!("{epoch}:{ver}-{rel}"),
            _ => format!("{ver}-{rel}"),
        };
        if !is_version(&version) {
            bail!("`{}` is not a version", version.escape_debug());
        }
        Ok(version)
    }

    fn installs(&self) -> BTreeSet<String> {
        let all = self.global.iter().chain(self.packages.values().flatten());
        all.filter(|(key, _)| key == "install").filter_map(|(_, path)| beside("PKGBUILD", path)).collect()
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

/// A name, or a name with the version it is held to, in the characters pacman and makepkg allow.
fn check_need(text: &str) -> Result<()> {
    let dep = Dep::parse(text);
    // The colon is of a library with the kind of directory it is in: `lib:libfoo.so.1`.
    let known = |c: char| c.is_ascii_alphanumeric() || "@._+-:".contains(c);
    let named = !dep.name.is_empty() && !dep.name.starts_with(['-', '.']) && dep.name.chars().all(known);
    if !named || dep.wants.is_some_and(|(_, version)| !is_version(version)) {
        bail!("`{}` is not a dependency", text.escape_debug());
    }
    Ok(())
}

fn is_version(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_graphic() && !"/<>=".contains(c))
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

    #[test]
    fn a_need_or_a_version_with_characters_pacman_does_not_know_is_refused() {
        let needs = |key: &str, need: &str| Srcinfo::parse(&format!("pkgbase = a\n{key} = {need}\npkgname = a\n"));
        for need in ["cmake", "cmake>=1:3.1~rc1-2", "libfoo.so=1-64", "lib:libfoo.so.1", "gtk+", "a<2", "a==2_b+c", ""]
        {
            needs("depends", need).unwrap_or_else(|e| panic!("{need}: {e}"));
        }
        for need in [
            "cmake\u{1b}[2K",
            "cmake>=3\u{1b}[2K",
            "cmake>=3\u{9b}2K",
            "cmake\rqt",
            "cmake qt",
            "cmake>= 3",
            "cmake\u{202e}",
            "cmake\u{a0}3",
            "cmake>=",
            ">=3",
            "--overwrite=1",
            "cmake=>3",
        ] {
            for key in ["depends", "makedepends", "depends_x86_64", "makedepends_x86_64"] {
                let err = needs(key, need).expect_err(need).to_string();
                assert!(err.contains("is not a dependency") && !err.contains(char::is_control), "{err:?}");
            }
        }
        for (ver, epoch) in [("1\u{1b}[2K", "0"), ("1 2", "0"), ("1", "\u{1b}[2K")] {
            let text = format!("pkgbase = a\npkgver = {ver}\npkgrel = 1\nepoch = {epoch}\npkgname = a\n");
            let err = Srcinfo::parse(&text).unwrap().version().unwrap_err().to_string();
            assert!(err.contains("is not a version") && !err.contains(char::is_control), "{err:?}");
        }
        for text in ["\u{1b}[2K", "pkgbase = a\npkgname = \u{1b}[2K"] {
            assert!(!Srcinfo::parse(text).unwrap_err().to_string().contains(char::is_control));
        }
    }

    #[test]
    fn a_script_that_is_not_text_is_named_and_another_file_that_is_not_is_let_through() {
        let info = "pkgbase = foo\npkgname = foo\ninstall = setup\n";
        let check = |path: &str, bytes: &[u8]| {
            let mut tree = Tree::default();
            for (path, bytes) in
                [("PKGBUILD", &b"a"[..]), (".SRCINFO", info.as_bytes()), ("setup", b"b"), (path, bytes)]
            {
                tree.0.insert(path.into(), File { bytes: bytes.to_vec(), executable: false });
            }
            tree.check_scripts()
        };
        for path in ["PKGBUILD", "foo.install", "sub/bar.install", "setup"] {
            check(path, "caf\u{e9}".as_bytes()).unwrap();
            for (bytes, why) in [
                (&b"true\0"[..], "it has a NUL byte"),
                (b"caf\xe9", "it is not valid UTF-8"),
                (b"\xff\xfet\0", "it has a NUL byte"),
            ] {
                let err = check(path, bytes).unwrap_err().to_string();
                assert!(err.contains(&format!("its {path} is not text ({why})")), "{err}");
                assert!(err.contains("update to a revision that corrects it"), "{err}");
            }
        }
        check("logo.png", b"\x89PNG\0").unwrap();
    }

    fn tree(files: &[(&str, &[u8])]) -> Tree {
        let file = |bytes: &[u8]| File { bytes: bytes.to_vec(), executable: false };
        Tree(files.iter().map(|(path, bytes)| (path.to_string(), file(bytes))).collect())
    }

    #[test]
    fn an_install_script_the_srcinfo_does_not_name_is_found_in_the_pkgbuild() {
        let check = |pkgbuild: &str, install: &str| {
            let info = format!("pkgbase = foo\n{install}pkgname = foo\n");
            let files = [("PKGBUILD", pkgbuild.as_bytes()), (".SRCINFO", info.as_bytes()), ("hook.bin", b"true\0")];
            tree(&files).check_scripts().map_err(|e| e.to_string())
        };
        for pkgbuild in [
            "install=hook.bin",
            "install=./hook.bin",
            "install='hook.bin' # runs at install",
            "install=\"./hook\".bin; pkgver=1",
            "pkgver=1;install=hook.bin",
            "package_foo() {\n\tinstall=hook.bin\n}",
            "package_foo() { install=hook.bin; }",
        ] {
            let err = check(pkgbuild, "").expect_err(pkgbuild);
            assert!(err.contains("its hook.bin is not text"), "{pkgbuild}: {err}");
        }
        assert!(check("", "install = ./hook.bin\n").unwrap_err().contains("its hook.bin is not text"));
        for pkgbuild in [
            "source=(hook.bin)",
            "# install=hook.bin",
            "_install=hook.bin",
            "make --install=hook.bin",
            "install=foo.install",
            "install=",
            "install=../hook.bin",
        ] {
            check(pkgbuild, "").unwrap_or_else(|e| panic!("{pkgbuild}: {e}"));
        }
    }

    #[test]
    fn a_built_package_runs_nothing_at_install_but_a_text_of_its_files() {
        use tar::EntryType::{Link, Regular, Symlink};
        let files = tree(&[("PKGBUILD", b"a"), ("sub/setup", b"b"), ("hook.bin", b"true\0"), ("empty", b"")]);
        let dir = tempfile::tempdir().unwrap();
        files.write(dir.path()).unwrap();
        assert_eq!(Tree::read(dir.path()).unwrap(), files);
        let check = |scripts: &[(tar::EntryType, &[u8])]| {
            let mut tar = tar::Builder::new(Vec::new());
            for (kind, bytes) in scripts {
                let mut h = tar::Header::new_ustar();
                h.set_entry_type(*kind);
                h.set_size(bytes.len() as u64);
                h.set_mode(0o644);
                match kind {
                    Regular => tar.append_data(&mut h, ".INSTALL", *bytes).unwrap(),
                    _ => tar.append_link(&mut h, ".INSTALL", "usr/bin/foo").unwrap(),
                }
            }
            files.check_installs(&tar.into_inner().unwrap()).map_err(|e| e.to_string())
        };
        check(&[]).unwrap();
        check(&[(Regular, b"b")]).unwrap();
        for scripts in [
            &[(Regular, &b"true\0"[..])][..],
            &[(Regular, b"c")],
            &[(Regular, b"b\n")],
            &[(Symlink, b"")],
            &[(Link, b"")],
            &[(Regular, b"b"), (Regular, b"c")],
        ] {
            let err = check(scripts).unwrap_err();
            assert!(err.contains("not one of the text files you were shown"), "{err}");
        }
    }
}
