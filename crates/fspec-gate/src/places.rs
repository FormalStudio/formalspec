//! Where a file waits until somebody starts or reads it, and what goes by the other places. `docs/aur-places.md` has the
//! source of every entry.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;

use crate::unseen::text;
use crate::{Build, Shown};

/// Under `usr`: data that a program opens for whoever started it. Nothing reads it by itself, so a file is only installed
/// without a question here, in the few places of [`KINDS`] and where [`Own`] says so.
const WAITS: [&str; 23] = [
    "include",
    "lib/cmake",
    "lib/pkgconfig",
    "share/aclocal",
    "share/appdata",
    "share/backgrounds",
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
];

/// Under `usr`: directories where only files with this end wait. Another one there is a setting for everybody.
const KINDS: [(&str, &str); 3] =
    [("share/applications", ".desktop"), ("share/glib-2.0/schemas", ".gschema.xml"), ("share/mime/packages", ".xml")];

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

/// The same in `opt`: what the filesystem standard keeps for the administrator, and where programs of the system look for
/// their own plugins, settings and certificates.
const OPT_READERS: [&str; 23] = [
    "bin",
    "cni",
    "containerd",
    "cups",
    "doc",
    "freeware",
    "gnome",
    "gnu",
    "homebrew",
    "include",
    "info",
    "lib",
    "local",
    "man",
    "nri",
    "openssl",
    "pkg",
    "rh",
    "sbin",
    "sfw",
    "share",
    "var",
    "virtualbox",
];

/// Programs that root's own look for by name and do without when they are not there. One that ends in a dot stands for every
/// name that starts with it.
const HELPERS: [&str; 34] = [
    // mount, umount, fsck and mkfs, by the type of a file system
    "fsck.",
    "mkfs.",
    "mount.",
    "umount.",
    // the kernel
    "bridge-stp",
    "critical_overtemp",
    "drbdadm",
    "hotplug",
    "init",
    "modprobe",
    "nfs_cache_getent",
    "nfsdcltrack",
    "ocfs2_hb_ctl",
    "poweroff",
    "reboot",
    "request-key",
    "tomoyo-init",
    // request-key, by its settings
    "cifs.",
    "key.",
    "nfsidmap",
    // what changes accounts, cron, dkms, the start of auditd, the end of a session and whoever sets up a network
    "invoke-rc.d",
    "multipathd",
    "netconfig",
    "nscd",
    "pam_tally2",
    "rc-service",
    "resolvconf",
    "restorecon",
    "sendmail",
    "service",
    "sss_cache",
    "sv",
    "vdo",
    "weak-modules",
];
/// Directories under `usr` that are in `PATH`.
const PATH: [&str; 4] = ["bin", "bin/core_perl", "bin/site_perl", "bin/vendor_perl"];

/// Where each shell looks for what completes a command, and what stands around the name of the command there.
const COMPLETIONS: [(&str, &[&str], &[&str]); 3] = [
    ("share/bash-completion/completions/", &[""], &["", ".bash"]),
    (ZSH, &["_"], &[""]),
    ("share/fish/vendor_completions.d/", &[""], &[".fish"]),
];
const ZSH: &str = "share/zsh/site-functions/";
/// What zsh has of its own beside the completions of commands, its builtins included, without the `_` in front. A file of
/// one of these names takes the place of zsh's.
const ZSH_OWN: &str = include_str!("zsh-own.txt");

/// What the AUR's guidelines put behind the name of the software for a package of upstream's binaries or of its repository.
const VARIANTS: [&str; 8] = ["-bin", "-git", "-svn", "-hg", "-bzr", "-cvs", "-darcs", "-fossil"];

/// Something in a package, as far as it says what else of it waits.
pub(crate) struct Member {
    pub path: String,
    /// Whether something acts on it, also where files wait.
    pub acts: bool,
    pub dir: bool,
    /// The first line of a completion of zsh, when it is text in a plain file.
    pub first: Option<String>,
}

/// What of the packages of one build is their own.
pub(crate) struct Own<'a> {
    /// Without [`VARIANTS`].
    names: Vec<String>,
    /// The one there is, or `None` where another package of the build can have what acts on something in this one.
    only: Option<&'a str>,
    /// The programs that were named, by their path, in what was shown.
    named: BTreeSet<String>,
    /// Whether a path is on this machine and of other packages than these. With a slash behind it: whether anything in that
    /// directory is.
    theirs: &'a dyn Fn(&str) -> Result<bool>,
    asked: BTreeMap<String, bool>,
    /// The programs in the package that is looked at.
    programs: BTreeSet<String>,
    /// The first lines of its completions of zsh.
    firsts: BTreeMap<String, String>,
    /// Whether nothing in it acts but what may be in its directory in `opt`.
    quiet: bool,
}

/// The name of the software in the package `name`.
fn software(name: &str) -> &str {
    let mut name = name;
    while let Some(less) = VARIANTS.iter().find_map(|end| name.strip_suffix(end)) {
        name = less;
    }
    name
}

/// The names behind each `bin/` in `text`.
fn named(text: &str) -> impl Iterator<Item = String> {
    let part = |c: char| c.is_ascii_alphanumeric() || "@._+-".contains(c);
    let names = text.match_indices("bin/").map(move |(at, bin)| {
        let rest = &text[at + bin.len()..];
        rest[..rest.find(|c| !part(c)).unwrap_or(rest.len())].to_string()
    });
    names.filter(|name| !name.is_empty())
}

/// The file in `PATH` that `rest`, a path under `usr`, is.
pub(crate) fn program(rest: &str) -> Option<&str> {
    let (dir, name) = rest.rsplit_once('/')?;
    PATH.contains(&dir).then_some(name)
}

/// Whether [`Member::first`] is what a shell goes by for `path`.
pub(crate) fn of_zsh(path: &str) -> bool {
    path.strip_prefix("usr/").is_some_and(|rest| rest.starts_with(ZSH))
}

/// Whether something of root's starts a program of this name by itself.
fn helps(name: &str) -> bool {
    HELPERS.iter().any(|helper| name == *helper || (helper.ends_with('.') && name.starts_with(helper)))
}

impl<'a> Own<'a> {
    pub fn of(build: Build<'a>, shown: &Shown, theirs: &'a dyn Fn(&str) -> Result<bool>) -> Own<'a> {
        let texts = shown.values().filter_map(|bytes| text(bytes));
        Own {
            names: build
                .names
                .iter()
                .map(String::as_str)
                .chain([build.base])
                .map(|n| software(n).to_string())
                .collect(),
            only: Some(build.names).filter(|names| names.len() == 1).map(|names| names[0].as_str()),
            named: texts.flat_map(named).collect(),
            theirs,
            asked: BTreeMap::new(),
            programs: BTreeSet::new(),
            firsts: BTreeMap::new(),
            quiet: false,
        }
    }

    /// Takes in all that is in the package, before anything is asked about one of its files.
    pub fn look(&mut self, members: Vec<Member>) -> Result<()> {
        let files = || members.iter().filter(|m| !m.dir);
        let program = |m: &Member| m.path.strip_prefix("usr/").and_then(program).map(str::to_string);
        self.programs = files().filter_map(program).collect();
        self.firsts = files().filter_map(|m| Some((m.path.clone(), m.first.clone()?))).collect();
        self.quiet = true;
        for m in files() {
            if m.acts || !self.waits(&m.path)? {
                self.quiet = false;
                break;
            }
        }
        Ok(())
    }

    fn free(&mut self, path: &str) -> Result<bool> {
        if let Some(free) = self.asked.get(path) {
            return Ok(*free);
        }
        let free = !(self.theirs)(path)?;
        self.asked.insert(path.to_string(), free);
        Ok(free)
    }

    /// Whether `name` is one of the package's, or one that it starts, in any case.
    fn tied(&self, name: &str) -> bool {
        let name = name.to_lowercase();
        let rest = |own: &String| name.strip_prefix(own.to_lowercase().as_str()).map(str::to_string);
        self.names.iter().filter_map(rest).any(|rest| rest.is_empty() || rest.starts_with(['-', '_', '.']))
    }

    /// Whether a file waits in `PATH` until somebody starts it. Under a name that nobody was told of it can be what a
    /// program of root's looks for and has done without so far.
    fn starts(&self, name: &str) -> bool {
        name.is_empty() || !helps(name) && (self.tied(name) || self.named.contains(name))
    }

    /// Whether `rest`, a path under `usr`, completes a program of this package and nothing else. `None` for what is in no
    /// directory of completions.
    fn completes(&self, rest: &str) -> Option<bool> {
        let (dir, before, behind) = COMPLETIONS.iter().find(|(dir, ..)| rest.starts_with(dir))?;
        let name = &rest[dir.len()..];
        if name.is_empty() {
            return Some(true);
        }
        let commands = before.iter().flat_map(|b| behind.iter().map(move |e| (b, e)));
        let mut commands = commands.filter_map(|(b, e)| name.strip_prefix(b)?.strip_suffix(e));
        Some(commands.any(|name| match *dir == ZSH {
            true => self.completes_in_zsh(name, &format!("usr/{rest}")),
            false => self.programs.contains(name),
        }))
    }

    /// zsh goes by the first line of the file and not by its name: what commands it completes, or that it is for everything.
    fn completes_in_zsh(&self, name: &str, path: &str) -> bool {
        let Some(first) = self.firsts.get(path) else { return false };
        if !self.programs.contains(name) || ZSH_OWN.lines().any(|own| own == name) {
            return false;
        }
        let mut words = first.split([' ', '\t']).filter(|word| !word.is_empty());
        match words.next() {
            Some("#compdef") => words.all(|word| {
                let command = word.split('=').next().unwrap_or_default();
                self.programs.contains(command.strip_prefix('_').unwrap_or(command))
            }),
            Some("#autoload") => words.next().is_none(),
            _ => true,
        }
    }

    /// The package's directory in `opt` that `path` is in, when it is that of a package of just this name.
    pub fn bundle(&self, path: &str) -> Option<String> {
        let (name, _) = path.strip_prefix("opt/")?.split_once('/')?;
        let ours = self.only.is_some_and(|only| name == only || name == software(only));
        (ours && !reads(name) && !OPT_READERS.contains(&name.to_lowercase().as_str())).then(|| format!("opt/{name}/"))
    }

    /// Whether `path` is in the directory `root/<name of the package>`.
    fn has(&mut self, root: &str, path: &str) -> Result<bool> {
        let Some((name, _)) = path.strip_prefix(root).and_then(|p| p.strip_prefix('/')).and_then(|p| p.split_once('/'))
        else {
            return Ok(false);
        };
        let ours = self.names.iter().any(|own| own.to_lowercase() == name.to_lowercase());
        Ok(ours && !reads(name) && self.free(&format!("{root}/{name}"))?)
    }

    /// Whether nothing acts on the file `path` before somebody starts or reads it.
    pub fn waits(&mut self, path: &str) -> Result<bool> {
        if let Some(dir) = self.bundle(path) {
            // Something else in the package can start what is in there.
            return Ok(self.quiet && self.free(&dir)?);
        }
        let Some(rest) = path.strip_prefix("usr/") else { return Ok(false) };
        if let Some(name) = program(rest) {
            return Ok(self.starts(name));
        }
        if let Some(completes) = self.completes(rest) {
            return Ok(completes);
        }
        let waits = |dir: &str| rest.strip_prefix(dir).is_some_and(|r| r.starts_with('/'));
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

/// Whether something looks in every directory of this name, whatever package it is of.
fn reads(name: &str) -> bool {
    let name = name.to_lowercase();
    name.ends_with(".d") || name.starts_with("python") || READERS.contains(&name.as_str())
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
const HELPER: &str = "programs of root's start one of this name by themselves when there is one";
const PROGRAM: &str =
    "none of the files you were shown names it, and whatever looks for a program of this name finds it";
const COMPLETION: &str = "shells load it when somebody completes a command, also those of root";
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
    if let Some(rest) = path.strip_prefix("usr/") {
        match program(rest) {
            Some(name) if helps(name) => return (HELPER, None),
            Some("") | None => {}
            Some(_) => return (PROGRAM, Some("usr/bin/")),
        }
        if let Some((dir, ..)) = COMPLETIONS.iter().find(|(dir, ..)| rest.starts_with(dir)) {
            return (COMPLETION, Some(&path[.."usr/".len() + dir.len()]));
        }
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
