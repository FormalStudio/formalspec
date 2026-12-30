//! Where a file waits until somebody starts or reads it, and what goes by the other places. `docs/aur-places.md` has the
//! source of every entry.

use std::collections::BTreeMap;

use anyhow::Result;

/// Under `usr`: programs, and data that a program opens for whoever started it. Nothing reads them by itself, so a file
/// that nobody was shown is only installed without a question here, in the few places of [`KINDS`] and in what is the
/// package's own.
const WAITS: [&str; 26] = [
    "bin",
    "include",
    "lib/cmake",
    "lib/pkgconfig",
    "share/aclocal",
    "share/appdata",
    "share/backgrounds",
    "share/bash-completion/completions",
    "share/cmake",
    "share/doc",
    "share/fonts",
    "share/gir-1.0",
    "share/gtk-doc",
    "share/help",
    "share/icons",
    "share/info",
    "share/licenses",
    "share/locale",
    "share/man",
    "share/metainfo",
    "share/pixmaps",
    "share/pkgconfig",
    "share/themes",
    "share/vala",
    "share/wallpapers",
    "share/zsh/site-functions/_",
];

/// Under `usr`: directories where only files with this end wait. Another one there is a setting for everybody.
const KINDS: [(&str, &str); 4] = [
    ("share/applications", ".desktop"),
    ("share/fish/vendor_completions.d", ".fish"),
    ("share/glib-2.0/schemas", ".gschema.xml"),
    ("share/mime/packages", ".xml"),
];

/// Names in `usr/lib`, `usr/share`, `var/lib` and `var/cache` that are never a package's own, in small letters: what runs
/// by itself looks there. Every name that ends in `.d` or starts with `python` is one too.
const READERS: [&str; 71] = [
    // systemd and udev
    "confexts",
    "credstore",
    "credstore.encrypted",
    "cryptsetup",
    "extensions",
    "extensions.mutable",
    "factory",
    "ipe",
    "kbd",
    "keymaps",
    "machines",
    "nvpcr",
    "portables",
    "private",
    "systemd",
    "udev",
    "userdb",
    "voa",
    "zoneinfo",
    // the kernel, its install and the initramfs
    "dkms",
    "dracut",
    "firmware",
    "grub",
    "initcpio",
    "kernel",
    "mkinitcpio",
    "modules",
    "plymouth",
    // PAM, D-Bus, polkit, accounts and trust
    "accountsservice",
    "ca-certificates",
    "dbus-1",
    "dbus-1.0",
    "p11-kit",
    "pkcs11",
    "polkit-1",
    "security",
    // services that run as root and load what is there
    "avahi",
    "bluetooth",
    "cups",
    "networkmanager",
    "pppd",
    "udisks2",
    "upower",
    // the login screen and the start of a session
    "autostart",
    "gdm",
    "gnome",
    "gnome-session",
    "lightdm",
    "sddm",
    "wayland-sessions",
    "x11",
    "xorg",
    "xsessions",
    // shells
    "bash",
    "bash-completion",
    "defaults",
    "fish",
    "zsh",
    // pacman and makepkg
    "libalpm",
    "makepkg",
    "pacman",
    // what every program loads
    "audit",
    "gconv",
    "gio",
    "glib-2.0",
    "glibc-hwcaps",
    "gvfs",
    "locale",
    "node_modules",
    "perl5",
    "terminfo",
];

/// What the AUR's guidelines put behind the name of the software for a package of upstream's binaries or of its repository.
const VARIANTS: [&str; 8] = ["-bin", "-git", "-svn", "-hg", "-bzr", "-cvs", "-darcs", "-fossil"];

/// The directories that belong to the packages of one build.
pub(crate) struct Own<'a> {
    names: Vec<String>,
    /// Whether a path is on this machine and of other packages than these.
    theirs: &'a dyn Fn(&str) -> Result<bool>,
    asked: BTreeMap<String, bool>,
}

/// The name of the software in the package `name`.
fn software(name: &str) -> String {
    let mut name = name;
    while let Some(less) = VARIANTS.iter().find_map(|end| name.strip_suffix(end)) {
        name = less;
    }
    name.to_lowercase()
}

impl<'a> Own<'a> {
    pub fn of<'n>(names: impl IntoIterator<Item = &'n str>, theirs: &'a dyn Fn(&str) -> Result<bool>) -> Own<'a> {
        Own { names: names.into_iter().map(software).collect(), theirs, asked: BTreeMap::new() }
    }

    fn free(&mut self, path: &str) -> Result<bool> {
        if let Some(free) = self.asked.get(path) {
            return Ok(*free);
        }
        let free = !(self.theirs)(path)?;
        self.asked.insert(path.to_string(), free);
        Ok(free)
    }

    /// Whether `path` is in the directory `root/<name of the package>`.
    fn has(&mut self, root: &str, path: &str) -> Result<bool> {
        let Some((name, _)) = path.strip_prefix(root).and_then(|p| p.strip_prefix('/')).and_then(|p| p.split_once('/'))
        else {
            return Ok(false);
        };
        let small = name.to_lowercase();
        let read = small.ends_with(".d") || small.starts_with("python") || READERS.contains(&small.as_str());
        Ok(!read && self.names.contains(&small) && self.free(&format!("{root}/{name}"))?)
    }

    /// Whether nothing acts on the file `path` before somebody starts or reads it.
    pub fn waits(&mut self, path: &str) -> Result<bool> {
        let Some(rest) = path.strip_prefix("usr/") else { return Ok(false) };
        let waits = |dir: &str| rest.strip_prefix(dir).is_some_and(|r| r.starts_with('/') || dir.ends_with("/_"));
        if WAITS.iter().any(|dir| waits(dir)) || KINDS.iter().any(|(dir, end)| waits(dir) && rest.ends_with(end)) {
            return Ok(true);
        }
        if let Some(module) = python(rest) {
            return self.waits_in_python(&path[..path.len() - module.len()], module);
        }
        if let Some(module) = rest.strip_prefix("lib/node_modules/") {
            let scope = if module.starts_with('@') { module.find('/').map_or(0, |at| at + 1) } else { 0 };
            let name = module[scope..].find('/').map(|at| &module[..scope + at]);
            return name.map_or(Ok(false), |name| self.free(&format!("usr/lib/node_modules/{name}")));
        }
        Ok(self.has("usr/lib", path)? || self.has("usr/share", path)?)
    }

    /// A module waits for a program that imports it. Python itself reads the other files beside the modules at every
    /// start, and imports two names.
    fn waits_in_python(&mut self, site: &str, module: &str) -> Result<bool> {
        if ["sitecustomize", "usercustomize"].iter().any(|name| module.starts_with(name)) {
            return Ok(false);
        }
        let (file, cached) = match module.strip_prefix("__pycache__/") {
            Some(file) => (file, true),
            None => (module, false),
        };
        let name = file.split(['/', '.']).next().unwrap_or_default();
        if !(cached || file.contains('/') || file.ends_with(".py") || file.ends_with(".so")) {
            return Ok(false);
        }
        // Python takes a directory before a library before a `.py`, so a module can take the place of another package's.
        let version = site.trim_start_matches("usr/lib/python3.").split('/').next().unwrap_or_default();
        let built = format!(".cpython-3{version}-{}-linux-gnu.so", std::env::consts::ARCH);
        for end in ["", ".py", ".so", ".abi3.so", &built] {
            if !self.free(&format!("{site}{name}{end}"))? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether `path` is a directory that a program of the package keeps its state in, which is there for that.
    pub fn keeps(&mut self, path: &str) -> Result<bool> {
        let inside = format!("{path}/");
        Ok(self.has("var/lib", &inside)? || self.has("var/cache", &inside)?)
    }
}

/// What is behind `site-packages/` in a path under `usr`.
fn python(rest: &str) -> Option<&str> {
    let (version, module) = rest.strip_prefix("lib/python3.")?.split_once("/site-packages/")?;
    version.bytes().all(|b| b.is_ascii_digit()).then_some(module)
}

const SYSTEMD: &str = "systemd or udev does what it says, also as root";
const KERNEL: &str = "the kernel loads it, or it says what the kernel loads";
const BOOT: &str = "it goes into what this machine starts from";
const PAM: &str = "every login and every sudo goes by it";
const DBUS: &str = "D-Bus starts what it says, or lets others in by it, also as root";
const POLKIT: &str = "polkit gives root's rights by it";
const NETWORK: &str = "NetworkManager reads or runs it as root";
const SHELL: &str = "shells run it when they start, also those of root";
const SESSION: &str = "it runs when somebody logs in on the desktop, or the login screen reads it";
const CRON: &str = "cron runs what it says, also as root";
const ACCOUNTS: &str = "it says who may do what on this machine";
const LIBRARY: &str = "every program that needs a library of its name loads it, also as root";
const DKMS: &str = "dkms runs what it says as root, and builds a kernel module from what is beside it";
const PACMAN: &str = "pacman or makepkg reads it";
const TRUST: &str = "programs trust or load what it names, also as root";

/// Who goes by what is not in [`WAITS`], as far as it is known. It only says why there is a question.
const KNOWN: [(&str, &str); 71] = [
    ("boot", BOOT),
    ("efi", BOOT),
    ("etc/NetworkManager", NETWORK),
    ("etc/X11", SESSION),
    ("etc/anacrontab", CRON),
    ("etc/bash.bash_logout", SHELL),
    ("etc/bash.bashrc", SHELL),
    ("etc/bash_completion.d", SHELL),
    ("etc/ca-certificates", TRUST),
    ("etc/cron.d", CRON),
    ("etc/cron.daily", CRON),
    ("etc/cron.hourly", CRON),
    ("etc/cron.monthly", CRON),
    ("etc/cron.weekly", CRON),
    ("etc/crontab", CRON),
    ("etc/dbus-1", DBUS),
    ("etc/default/grub", BOOT),
    ("etc/dkms", DKMS),
    ("etc/dracut.conf", BOOT),
    ("etc/dracut.conf.d", BOOT),
    ("etc/environment", SHELL),
    ("etc/fish", SHELL),
    ("etc/gdm", SESSION),
    ("etc/group", ACCOUNTS),
    ("etc/grub.d", BOOT),
    ("etc/gshadow", ACCOUNTS),
    ("etc/initcpio", BOOT),
    ("etc/ld.so.conf", LIBRARY),
    ("etc/ld.so.conf.d", LIBRARY),
    ("etc/lightdm", SESSION),
    ("etc/makepkg.conf", PACMAN),
    ("etc/makepkg.conf.d", PACMAN),
    ("etc/mkinitcpio.conf", BOOT),
    ("etc/mkinitcpio.conf.d", BOOT),
    ("etc/mkinitcpio.d", BOOT),
    ("etc/nsswitch.conf", ACCOUNTS),
    ("etc/pam.conf", PAM),
    ("etc/pam.d", PAM),
    ("etc/passwd", ACCOUNTS),
    ("etc/pkcs11", TRUST),
    ("etc/polkit-1", POLKIT),
    ("etc/profile", SHELL),
    ("etc/profile.d", SHELL),
    ("etc/sddm.conf", SESSION),
    ("etc/sddm.conf.d", SESSION),
    ("etc/security", PAM),
    ("etc/shadow", ACCOUNTS),
    ("etc/ssh", ACCOUNTS),
    ("etc/ssl", TRUST),
    ("etc/sudoers", ACCOUNTS),
    ("etc/sudoers.d", ACCOUNTS),
    ("etc/xdg/autostart", SESSION),
    ("etc/zsh", SHELL),
    ("usr/lib/NetworkManager", NETWORK),
    ("usr/lib/dracut", BOOT),
    ("usr/lib/initcpio", BOOT),
    ("usr/lib/pam.d", PAM),
    ("usr/lib/pkcs11", TRUST),
    ("usr/lib/security", PAM),
    ("usr/share/X11", SESSION),
    ("usr/share/ca-certificates", TRUST),
    ("usr/share/dbus-1", DBUS),
    ("usr/share/fish", SHELL),
    ("usr/share/makepkg", PACMAN),
    ("usr/share/p11-kit", TRUST),
    ("usr/share/polkit-1", POLKIT),
    ("usr/share/wayland-sessions", SESSION),
    ("usr/share/xsessions", SESSION),
    ("usr/share/zsh", SHELL),
    ("usr/lib/ld.so.conf.d", LIBRARY),
    ("var/spool/cron", CRON),
];

/// Names in `etc`, `run`, `usr/lib` and `usr/local/lib` that systemd, udev and kmod read, beside those whose files have to
/// be text.
const SYSTEMD_NAMES: [&str; 17] = [
    "confexts",
    "depmod.d",
    "dnssec-trust-anchors.d",
    "environment.d",
    "extension-release.d",
    "extensions",
    "kernel",
    "machine-tags.d",
    "machines",
    "pcrlock.d",
    "portables",
    "repart.d",
    "sysupdate.d",
    "systemd",
    "udev",
    "userdb",
    "verity.d",
];
/// Trees of so many files that they are asked about as one.
const LOADED: [&str; 2] = ["usr/lib/firmware", "usr/lib/modules"];

/// Why a file that does not wait is asked about, and the directory it is asked about with when there are many beside it.
pub(crate) fn asked(path: &str) -> (&'static str, Option<&str>) {
    let at = |dir: &str| path == dir || under(path, dir);
    if LOADED.iter().any(|dir| at(dir)) {
        return (KERNEL, tree(path));
    }
    if let Some((_, why)) = KNOWN.iter().find(|(dir, _)| at(dir)) {
        return (why, None);
    }
    let read = |root: &str| path.strip_prefix(root).and_then(|p| p.strip_prefix('/')).and_then(|p| p.split('/').next());
    let mut names = ROOTS.iter().filter_map(|root| read(root)).chain(read("var/lib")).chain(read("usr/share"));
    if names.any(|name| SYSTEMD_NAMES.contains(&name)) {
        return (SYSTEMD, None);
    }
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        ["usr", "lib" | "lib32", name] if name.contains(".so") => (LIBRARY, None),
        ["usr", "lib", "glibc-hwcaps", ..] => (LIBRARY, None),
        ["usr", "src", _, "dkms.conf"] => (DKMS, None),
        ["usr", "local", ..] => ("it stands above what the packages of the system have in /usr", None),
        ["etc", ..] => ("programs have their settings here, also those that run as root", None),
        _ => ("fspec does not know that nothing acts on it by itself", tree(path)),
    }
}

/// `opt/<name>/`, `usr/lib/<name>/` and the like, when `path` is in one.
fn tree(path: &str) -> Option<&str> {
    let depth = match path.split('/').next()? {
        "opt" | "srv" => 2,
        "usr" | "var" => 3,
        _ => return None,
    };
    let (end, _) = path.match_indices('/').nth(depth - 1)?;
    Some(&path[..=end])
}

/// Where systemd and kmod look for each of their directories.
pub(crate) const ROOTS: [&str; 4] = ["etc", "run", "usr/lib", "usr/local/lib"];

pub(crate) fn under(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}
