//! The lists `fspec app` keeps in a spec: what one looks like, and which files of a spec are one.
//! The CLI that edits them and a remote apply that ships them ask here, so both see the same lists.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const ASSIGNMENT: &str = "APPS = ";

/// One app in a list, which is in `apps.star` unless `--file` names another file.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The `pkg(...)` name, unique per host.
    pub name: String,
    /// `flatpak`, `zypper`, `aqua`, ...: the source builtin the module calls.
    pub source: String,
    /// What that builtin takes: the Flathub id (`<id>/<arch>/<branch>` for one ref of it), the
    /// distro package, the npm name.
    #[serde(rename = "ref")]
    pub reference: String,
    /// The Flatpak remote, when it is not Flathub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// The `.flatpakrepo` file that adds `remote`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// The day it was installed, `YYYY-MM-DD`.
    pub added: String,
}

impl Entry {
    /// `<source>:<ref>`, with the remote between them for a Flatpak that is not Flathub's.
    pub fn id(&self) -> String {
        match &self.remote {
            Some(remote) => format!("{}:{remote}:{}", self.source, self.reference),
            None => format!("{}:{}", self.source, self.reference),
        }
    }
}

/// The entries per key: `<host>`, or `<host>/<user>` for one person's.
pub type Apps = BTreeMap<String, Vec<Entry>>;

/// What the text of a list assigns: everything from the assignment on, which nothing but comments
/// comes before. `None` for a file that is no list.
fn assigned(text: &str) -> Option<&str> {
    let mut rest = text;
    loop {
        if let Some(body) = rest.strip_prefix(ASSIGNMENT) {
            return Some(body);
        }
        let (line, after) = rest.split_once('\n')?;
        if !(line.trim().is_empty() || line.starts_with('#')) {
            return None;
        }
        rest = after;
    }
}

/// Whether `text` is a list, by the assignment it holds and with or without `fspec app`'s comment
/// line. One whose contents do not parse still is one: what it lists is only unreadable.
pub fn is_list(text: &str) -> bool {
    assigned(text).is_some()
}

pub fn parse(text: &str) -> Result<Apps> {
    let body =
        assigned(text).context("the list of apps has no `APPS = ` line; it is written by `fspec app`, not by hand")?;
    serde_json::from_str(body).context("the list of apps is not in the shape `fspec app` writes")
}

/// The lists among `files`, paths from `dir` as an archive of it is given them: a directory stands
/// for everything in it, hidden files included. A file that cannot be read is an error, since what
/// it holds is then unknown.
pub fn lists(dir: &Path, files: &[String]) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for file in files {
        visit(dir, Path::new(file), &mut found)?;
    }
    Ok(found)
}

fn visit(dir: &Path, rel: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
    let path = dir.join(rel);
    let read = || format!("reading {}", path.display());
    let kind = std::fs::symlink_metadata(&path).with_context(read)?.file_type();
    if kind.is_dir() {
        for entry in std::fs::read_dir(&path).with_context(read)? {
            visit(dir, &rel.join(entry.with_context(read)?.file_name()), found)?;
        }
        return Ok(());
    }
    if rel.extension().is_none_or(|x| x != "star") {
        return Ok(());
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        // An archive carries the link, and nothing it points at.
        Err(e) if kind.is_symlink() && e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(read),
    };
    if is_list(&String::from_utf8_lossy(&bytes)) {
        found.push(rel.to_path_buf());
    }
    Ok(())
}

/// `rel`, a file of the spec in `dir`, as a path to read or write. Refuses one that leaves the spec
/// through `..`, or at any step through a symlink, wherever that leads: git commits the link as a
/// link, so what is written behind it would be another file than the one named.
pub fn inside(dir: &Path, rel: &str) -> Result<PathBuf> {
    let mut path = dir.to_path_buf();
    for part in rel.split('/') {
        if matches!(part, "" | "." | "..") {
            bail!("{rel} is not a path inside the spec");
        }
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                bail!("{} is a symlink; `fspec app` keeps its files in the spec itself", path.display())
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn a_list_is_known_by_its_assignment_with_or_without_the_comment() {
        assert!(is_list("APPS = {}\n"));
        assert!(is_list("# Written by `fspec app install` and more\nAPPS = {\n    \"h\": []\n}\n"));
        assert!(is_list("\n# mine\n\nAPPS = {}\n"));
        assert!(is_list("APPS = not json"), "an unreadable list is no reason to take it for something else");
        assert!(!is_list("load(\"//apps.star\", \"APPS\")\n"));
        assert!(!is_list("x = 1\nAPPS = {}\n"), "code comes first, so fspec did not write it");
        assert!(!is_list("# APPS = {}\n"));
        assert!(!is_list(""));
        assert!(parse("APPS = {}\n").unwrap().is_empty());
        assert!(parse("x = 1").is_err());
    }

    #[test]
    fn only_the_files_given_are_looked_at_hidden_ones_too() {
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, text: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write(".hosts/desk.star", "APPS = {}\n");
        write("ignored/old.star", "APPS = {}\n");
        write("apps.txt", "APPS = {}\n");
        write("spec.star", "hosts = []\n");
        let names = |files: &[&str]| {
            let files: Vec<String> = files.iter().map(ToString::to_string).collect();
            let mut found = lists(dir.path(), &files).unwrap();
            found.sort();
            found.iter().map(|p| p.display().to_string()).collect::<Vec<_>>()
        };
        assert_eq!(names(&["spec.star", ".hosts/desk.star", "apps.txt"]), [".hosts/desk.star"]);
        assert_eq!(names(&["."]), ["./.hosts/desk.star", "./ignored/old.star"]);
        let err = lists(dir.path(), &["gone.star".into()]).unwrap_err();
        assert!(format!("{err:#}").contains("gone.star"), "{err:#}");
    }

    #[test]
    fn a_path_leaves_the_spec_neither_by_dots_nor_by_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("hosts")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("hosts/out")).unwrap();
        std::os::unix::fs::symlink("hosts", dir.path().join("in")).unwrap();
        assert_eq!(inside(dir.path(), "hosts/desk/apps.star").unwrap(), dir.path().join("hosts/desk/apps.star"));
        for bad in ["../apps.star", "hosts/../../apps.star", "./apps.star", "/etc/apps.star", "hosts//apps.star"] {
            assert!(inside(dir.path(), bad).is_err(), "{bad}");
        }
        for link in ["hosts/out/apps.star", "in/apps.star"] {
            let err = inside(dir.path(), link).unwrap_err().to_string();
            assert!(err.contains("is a symlink"), "{err}");
        }
    }
}
