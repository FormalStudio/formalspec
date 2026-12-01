//! Compiles in the commit this fspec was built from, which `fspec facts --engine-rev` prints and
//! an apply compares with the engine the lock pins.

use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it"));
    let rev = manifest.ancestors().find_map(head).unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=FSPEC_ENGINE_REV={rev}");
}

/// The commit `dir`'s checkout is at, read from the files, since the build container has no git.
/// A `git(...)` build checks out a detached FETCH_HEAD, so HEAD there is the commit itself.
fn head(dir: &Path) -> Option<String> {
    let dot = dir.join(".git");
    // A linked worktree's `.git` is a file naming its directory under the main checkout's.
    let git = match fs::read_to_string(&dot) {
        Ok(text) => dir.join(text.trim().strip_prefix("gitdir: ")?),
        Err(_) if dot.is_dir() => dot,
        Err(_) => return None,
    };
    println!("cargo:rerun-if-changed={}", git.join("HEAD").display());
    let head = fs::read_to_string(git.join("HEAD")).ok()?;
    let Some(name) = head.trim().strip_prefix("ref: ") else { return commit(head.trim()) };
    let common = match fs::read_to_string(git.join("commondir")) {
        Ok(rel) => git.join(rel.trim()),
        Err(_) => git.clone(),
    };
    println!("cargo:rerun-if-changed={}", common.join(name).display());
    println!("cargo:rerun-if-changed={}", common.join("packed-refs").display());
    if let Ok(text) = fs::read_to_string(common.join(name)) {
        return commit(text.trim());
    }
    let packed = fs::read_to_string(common.join("packed-refs")).ok()?;
    packed.lines().find_map(|l| l.strip_suffix(name).and_then(|sha| commit(sha.trim())))
}

fn commit(text: &str) -> Option<String> {
    (text.len() == 40 && text.bytes().all(|b| b.is_ascii_hexdigit())).then(|| text.to_string())
}
