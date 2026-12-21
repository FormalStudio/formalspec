//! Aurora Silicon: Linux on Apple's M-series Macs. It is a layer under a distro, not one: Aurora
//! brings the kernel, the boot chain, the firmware and patched builds of some packages, and the
//! distro (Arch Linux ARM here) brings the rest. A host names it with
//! `arch(hardware = "aurora-silicon")`.

use std::path::Path;

use anyhow::{Result, bail};

/// The `hardware` value of a distro on Aurora, and of `host.hardware`.
pub const HARDWARE: &str = "aurora-silicon";
/// Arch Linux ARM's os-release ID, which an `arch(hardware = ...)` host runs.
pub const OS_ID: &str = "archarm";
/// Aurora's pacman repo. Its channel overlays (`aurora-edge`) share the prefix.
pub const REPO: &str = "aurora";
/// What Aurora's replacement of a stock package adds to its name (`mesa-aurora`).
pub const SUFFIX: &str = "-aurora";

pub const PACMAN_CONF: &str = "/etc/pacman.conf";
/// Where Aurora serves its newest publication.
const FEED: &str = "https://aurorasilicon.org/alarm-aurora/";
/// The GitHub repository whose releases are Aurora's publications, each a complete pacman repo.
pub const PUBLISHER: &str = "aurora-silicon/alarm-aurora";
/// The tags that are publications of packages. The same list holds images (`payload-*`).
pub const PUBLICATION: &str = "testing-";
/// The packages whose change can leave the Mac without a boot or a picture.
pub const WATCHED: [&str; 4] = ["linux-aurora", "aura", "uboot-aurora", "mesa-aurora"];
const COMPATIBLE: &str = "/proc/device-tree/compatible";

/// Each repo of an Aurora host in `pacman.conf`'s order, with the directory its sync database is
/// in. Arch Linux ARM's mirror redirector answers plain http only; `fspec update` reads which
/// names exist from it, and pacman checks the signature of what it installs.
pub const REPOS: [(&str, &str); 6] = [
    ("aurora", "https://aurorasilicon.org/alarm-aurora/testing/aarch64"),
    ("asahi-alarm", "https://github.com/asahi-alarm/asahi-alarm/releases/download/aarch64"),
    ("core", "http://mirror.archlinuxarm.org/aarch64/core"),
    ("extra", "http://mirror.archlinuxarm.org/aarch64/extra"),
    ("alarm", "http://mirror.archlinuxarm.org/aarch64/alarm"),
    ("aur", "http://mirror.archlinuxarm.org/aarch64/aur"),
];

/// Whether the machine under `root` is an Apple Silicon Mac, whichever Linux it runs.
pub fn apple_silicon(root: &Path) -> bool {
    std::fs::read(root.join(COMPATIBLE.trim_start_matches('/')))
        .is_ok_and(|b| b.split(|c| *c == 0).any(|s| s == b"apple,arm-platform"))
}

/// [`HARDWARE`] when the machine under `root` is a Mac whose pacman reads Aurora's repo.
pub fn probe(root: &Path) -> Option<String> {
    let conf = std::fs::read_to_string(root.join(PACMAN_CONF.trim_start_matches('/'))).ok()?;
    (apple_silicon(root) && sections(&conf).iter().any(|(n, _)| n == REPO)).then(|| HARDWARE.to_string())
}

/// Refuses what would repartition the disk or write the boot chain of a Mac: its first stage lives
/// in macOS's own partitions, and Aurora's packages own the ESP.
pub fn refuse(root: &Path, what: &str) -> Result<()> {
    if apple_silicon(root) {
        bail!(
            "{what} does not run on an Apple Silicon Mac: its disk holds macOS's boot partitions, and Aurora's \
             packages own the boot chain"
        );
    }
    Ok(())
}

/// A pacman hook only the snapshot behind the `previous` boot entry has: it stops every
/// transaction there, and tells that system from the normal one.
pub const PREVIOUS_GUARD: &str = "/etc/pacman.d/hooks/00-fspec-previous.hook";

/// Whether the system under `root` is the one behind the `previous` boot entry.
pub fn on_previous(root: &Path) -> bool {
    root.join(PREVIOUS_GUARD.trim_start_matches('/')).exists()
}

/// Refuses to change the system behind the `previous` entry. `/boot` is shared with the normal
/// one, so a package change there would write a default entry neither can start.
pub fn refuse_previous(root: &Path) -> Result<()> {
    if on_previous(root) {
        bail!(
            "this Mac runs its previous system, which fspec does not change, since the normal boot entry would then \
             start a kernel without its modules; `fspec plan` still works. Reboot into the normal system, or repair \
             it from here: https://os.formalsnake.dev/docs/guides/system-layer (Go back to the previous kernel)"
        );
    }
    Ok(())
}

/// The sections of a `pacman.conf` in order, each with its `key = value` lines.
fn sections(conf: &str) -> Vec<(String, Vec<(String, String)>)> {
    let mut out: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for line in conf.lines().map(|l| l.split('#').next().unwrap_or_default().trim()) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            out.push((name.trim().to_string(), vec![]));
        } else if let (Some((_, keys)), Some((k, v))) = (out.last_mut(), line.split_once('=')) {
            keys.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    out
}

fn is_aurora(repo: &str) -> bool {
    repo == REPO || repo.strip_prefix(REPO).is_some_and(|r| r.starts_with('-'))
}

fn releases() -> String {
    format!("https://github.com/{PUBLISHER}/releases/download/")
}

/// The files a `pacman.conf` can take `[aurora]` from besides itself: what its `Include`s outside
/// the other repos name, or the directory of one with a wildcard.
pub fn includes(conf: &str) -> Vec<String> {
    let ours = sections(conf).into_iter().filter(|(n, _)| n == "options" || is_aurora(n));
    let named = ours.flat_map(|(_, keys)| keys).filter(|(k, _)| k == "Include").map(|(_, v)| v);
    let path = |v: String| match v.split_once(['*', '?', '[']) {
        Some((before, _)) => before.rsplit_once('/').map_or(String::new(), |(dir, _)| dir.to_string()),
        None => v,
    };
    named.map(path).collect()
}

/// Refuses a tag that is not a publication's: it becomes a path and a line of `pacman.conf`.
pub fn check_tag(tag: &str) -> Result<()> {
    if !tag.starts_with(PUBLICATION) || !tag.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        bail!("`{tag}` in fspec.lock is not the name of an Aurora publication");
    }
    Ok(())
}

/// The directory pacman reads the publication `tag` from.
pub fn snapshot_url(tag: &str) -> String {
    format!("{}{tag}", releases())
}

/// `[aurora]`'s one `Server` in a `pacman.conf`.
pub fn server(conf: &str) -> Option<String> {
    let (_, keys) = sections(conf).into_iter().find(|(n, _)| n == REPO)?;
    keys.into_iter().find(|(k, _)| k == "Server").map(|(_, v)| v)
}

/// `conf` with `[aurora]`'s `Server` at the publication `tag`, every other byte as it was.
pub fn pinned_conf(conf: &str, tag: &str) -> Result<String> {
    check_tag(tag)?;
    check_conf(conf)?;
    let mut out = String::with_capacity(conf.len());
    let mut ours = false;
    for line in conf.split_inclusive('\n') {
        let code = line.split('#').next().unwrap_or_default().trim();
        if let Some(name) = code.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            ours = name.trim() == REPO;
        }
        match line.split_once('=').filter(|(k, _)| ours && k.trim() == "Server") {
            Some((key, value)) => {
                let lead = value.len() - value.trim_start().len();
                out.extend([key, "=", &value[..lead], &snapshot_url(tag), &value[value.trim_end().len()..]]);
            }
            None => out.push_str(line),
        }
    }
    Ok(out)
}

/// Checks the `pacman.conf` Aurora ships: its repo ahead of every other one, or a stock mesa wins
/// over Aurora's, its packages and database both signed, and read from Aurora alone.
pub fn check_conf(conf: &str) -> Result<()> {
    let sections = sections(conf);
    let repos: Vec<_> = sections.iter().filter(|(n, _)| n != "options").collect();
    let Some(at) = repos.iter().position(|(n, _)| n == REPO) else {
        bail!("{PACMAN_CONF} has no [{REPO}] repo, so this is not Aurora's Arch Linux ARM");
    };
    if let Some((before, _)) = repos[..at].iter().find(|(n, _)| !is_aurora(n)) {
        bail!(
            "{PACMAN_CONF} lists [{before}] before [{REPO}], so its packages would replace Aurora's; put [{REPO}] first"
        );
    }
    if let Some((overlay, _)) = repos.iter().find(|(n, _)| is_aurora(n) && n != REPO) {
        bail!(
            "{PACMAN_CONF} has the overlay [{overlay}], whose packages fspec.lock cannot pin, so any install could \
             change the kernel; remove [{overlay}]"
        );
    }
    if let Some((name, keys)) = repos.iter().find(|(n, _)| n == REPO) {
        let levels: Vec<&str> =
            keys.iter().filter(|(k, _)| k == "SigLevel").flat_map(|(_, v)| v.split_whitespace()).collect();
        let weak = levels.iter().any(|l| ["Never", "Optional", "TrustAll"].iter().any(|w| l.ends_with(w)));
        if weak || !levels.contains(&"DatabaseRequired") || !(levels.contains(&"Required")) {
            bail!("[{name}] in {PACMAN_CONF} needs `SigLevel = Required DatabaseRequired`, which Aurora ships");
        }
        let servers: Vec<&str> =
            keys.iter().filter(|(k, _)| matches!(k.as_str(), "Server" | "Include")).map(|(_, v)| v.as_str()).collect();
        let auroras = |s: &str| s.starts_with(FEED) || s.starts_with(&releases());
        if !matches!(servers[..], [one] if auroras(one)) {
            bail!(
                "[{name}] in {PACMAN_CONF} needs one Server, Aurora's own ({FEED}...) or a publication ({}...), not {}",
                releases(),
                if servers.is_empty() { "none".into() } else { servers.join(" and ") }
            );
        }
    }
    Ok(())
}

/// Aurora's boot chain, firmware, speaker protection and keys: without one of them the Mac does
/// not boot, or its next update does not verify.
const PROTECTED: [&str; 24] = [
    "archlinux-keyring",
    "archlinuxarm-keyring",
    "asahi-alarm-keyring",
    "aura",
    "aurora-audio",
    "aurora-bless",
    "aurora-boot",
    "aurora-cec",
    "aurora-firstboot",
    "aurora-keyring",
    "aurora-m5-platform-config",
    "aurora-neo-platform-config",
    "aurora-nvram",
    "aurora-power-budget",
    "aurora-sep",
    "aurora-speaker-upgrade",
    "aurora-stub-tools",
    "aurora-userpages",
    "grub",
    "limine",
    "linux-aurora",
    "mkinitcpio",
    "speakerguardd-v2",
    "update-aura",
];
const PROTECTED_PREFIXES: [&str; 4] = ["aurora-firmware", "aurora-wifi-firmware", "linux-firmware", "uboot-aurora"];

/// Whether fspec never removes `name` from an Aurora host.
pub fn protected(name: &str) -> bool {
    PROTECTED.contains(&name) || PROTECTED_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Whether `name` is the kernel or boot chain of another ARM platform, or Asahi's, which Aurora's
/// packages replace.
pub fn foreign(name: &str) -> bool {
    const PREFIXES: [&str; 5] = ["linux-aarch64", "linux-asahi", "linux-rpi", "m1n1", "uboot-asahi"];
    matches!(name, "linux" | "linux-headers" | "asahi-scripts") || PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Refuses a declared package name that would remove or replace what the Mac boots with.
pub fn check_name(name: &str) -> Result<()> {
    if let Some(gone) = name.strip_prefix('!') {
        if protected(gone) {
            bail!("`!{gone}` would remove part of what this Mac boots, updates or protects its speakers with");
        }
        return Ok(());
    }
    if foreign(name) {
        bail!("`{name}` is another platform's kernel or boot chain; Aurora's own packages are installed, leave it out");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONF: &str = "[options]\nSigLevel = Required DatabaseOptional\n\n[aurora] # testing\n\
                        SigLevel = Required DatabaseRequired\n\
                        Server = https://aurorasilicon.org/alarm-aurora/testing/aarch64\n\n[asahi-alarm]\nServer = https://b/\n\n\
                        [core]\nInclude = /etc/pacman.d/mirrorlist\n";

    #[test]
    fn auroras_pacman_conf_passes_and_an_overlay_is_refused() {
        check_conf(CONF).unwrap();
        let edge = "[aurora-edge]\nSigLevel = Required DatabaseRequired\n[aurora]";
        let err = check_conf(&CONF.replace("[aurora]", edge)).unwrap_err().to_string();
        assert!(err.contains("remove [aurora-edge]"), "{err}");
    }

    #[test]
    fn only_the_aurora_server_moves_to_the_pin() {
        let url = "https://aurorasilicon.org/alarm-aurora/testing/aarch64";
        // Odd spacing, a carriage return, another repo's Server, comments and a missing last newline.
        let conf = format!(
            "# Server = x\n[options]\nSigLevel = Required\n\n[aurora]\r\nSigLevel = Required DatabaseRequired\n\
             #Server = old\n  Server  =\t{url} \r\n[asahi-alarm]\nServer = {url}\n[core]\nInclude = /m"
        );
        let want =
            conf.replacen(url, "https://github.com/aurora-silicon/alarm-aurora/releases/download/testing-1.10", 1);
        let pinned = pinned_conf(&conf, "testing-1.10").unwrap();
        assert_eq!(pinned, want);
        assert_eq!(server(&pinned), Some(snapshot_url("testing-1.10")));
        assert_eq!(pinned_conf(&pinned, "testing-1.10").unwrap(), pinned);
        assert!(pinned_conf(&conf, "x\nServer = https://evil/").is_err());
    }

    #[test]
    fn aurora_packages_come_from_aurora_alone() {
        let feed = "Server = https://aurorasilicon.org/alarm-aurora/testing/aarch64";
        let err = |new: &str| check_conf(&CONF.replace(feed, new)).unwrap_err().to_string();
        let near = "Server = https://github.com/someone/alarm-aurora/releases/download/testing-1.1";
        for other in
            ["Server = https://a/", near, "Include = /etc/pacman.d/aurora", "", &format!("{feed}\nServer = https://a/")]
        {
            assert!(err(other).contains("needs one Server"), "{other}");
        }
    }

    #[test]
    fn a_reordered_or_unsigned_aurora_repo_is_refused() {
        let err = |c: &str| check_conf(c).unwrap_err().to_string();
        assert!(err("[core]\n").contains("no [aurora] repo"));
        assert!(err(&format!("[extra]\n{CONF}")).contains("lists [extra] before [aurora]"));
        for level in ["Optional DatabaseRequired", "Required", "Required DatabaseRequired TrustAll", "Never"] {
            let conf = CONF.replace("Required DatabaseRequired", level);
            assert!(err(&conf).contains("needs `SigLevel = Required DatabaseRequired`"), "{level}");
        }
        let none = CONF.replace("SigLevel = Required DatabaseRequired\n", "");
        assert!(err(&none).contains("needs `SigLevel"), "the global level leaves the database unsigned");
    }

    #[test]
    fn the_boot_chain_is_never_removed_or_swapped() {
        for name in ["linux-aurora", "aura", "limine", "linux-firmware-broadcom", "aurora-keyring"] {
            assert!(check_name(&format!("!{name}")).is_err(), "{name}");
            check_name(name).unwrap();
        }
        for name in ["linux", "linux-asahi", "linux-aarch64-rc", "m1n1"] {
            assert!(check_name(name).is_err(), "{name}");
        }
        check_name("!power-profiles-daemon").unwrap();
        check_name("linux-aurora-headers").unwrap();
    }

    #[test]
    fn a_mac_is_known_by_its_device_tree() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!apple_silicon(dir.path()));
        refuse(dir.path(), "x").unwrap();
        std::fs::create_dir_all(dir.path().join("proc/device-tree")).unwrap();
        std::fs::write(
            dir.path().join("proc/device-tree/compatible"),
            b"apple,j604\0apple,t8132\0apple,arm-platform\0",
        )
        .unwrap();
        assert!(refuse(dir.path(), "fspec disk").unwrap_err().to_string().starts_with("fspec disk does not run"));
        assert_eq!(probe(dir.path()), None, "a Mac without Aurora's repo");
        std::fs::create_dir_all(dir.path().join("etc")).unwrap();
        std::fs::write(dir.path().join("etc/pacman.conf"), CONF).unwrap();
        assert_eq!(probe(dir.path()).as_deref(), Some(HARDWARE));
    }
}
