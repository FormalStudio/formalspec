//! What of a package built from the AUR can act before anybody starts it: every file outside the places where one waits,
//! and files that carry rights with them.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{ErrorKind, Read};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::places::{self, Member, Own, ROOTS, under};
use crate::repack::{self, INSTALL};
use crate::{Build, Machine, Shown};

/// A built package with something in it that can act before anybody starts it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Unseen {
    pub package: String,
    pub version: String,
    /// The package file, and its hash.
    pub file: String,
    pub hash: String,
    pub items: Vec<Item>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// Ends in a slash for a directory.
    pub path: String,
    pub why: String,
    pub mode: String,
    pub owner: String,
    pub size: u64,
    pub sha256: String,
    /// Where a link leads.
    pub link: Option<String>,
    /// For a link, the text it leads to when the package has it. For the many files of one directory, a list of them.
    /// `None` for what is not text, or longer than is read without being asked for.
    pub text: Option<String>,
    /// How many files there are in the directory `path`, when they are asked about as one.
    #[serde(default)]
    pub files: Option<u64>,
    /// Whether what is in it was among the files someone was shown. Where it goes to was not.
    #[serde(default)]
    pub shown: bool,
}

impl Unseen {
    /// Names all of it, for a yes to exactly this.
    pub fn id(&self) -> Result<String> {
        Ok(format!("sha256-{}", hex(Sha256::new_with_prefix(serde_json::to_vec(self)?))))
    }
}

fn hex(hash: Sha256) -> String {
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// More than anyone reads, and less than fills the memory.
const MAX_TEXT: u64 = 1 << 20;
/// The same for a file of which nobody knows that something reads it.
const MAX_ASIDE: u64 = 1 << 16;
/// For all that is shown of one package.
const MAX_SHOWN: usize = 32 << 20;
/// Of the first line of a completion of zsh, and all of them together have [`MAX_TEXT`].
const MAX_LINE: usize = 4096;
/// As many files of one directory are shown one by one.
const FEW: u64 = 8;

/// How root comes to a file.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// It does what the file says, so the file has to be readable.
    Text,
    /// It runs the file.
    Program,
    /// It is a unit, or a link that starts one.
    Unit,
}

const HOOK: &str = "pacman runs what it says as root, at this install and at later ones";
const PACMAN: &str = "pacman reads it whenever it runs as root";
const PRELOAD: &str = "every program loads what it names, also as root";
const SYSTEMD: &str = "systemd or udev does what it says as root, from this install on";
const CREDENTIAL: &str = "systemd hands it to its services as root, and some do what it says";
const RUN: &str = "systemd runs it as root without anybody enabling it";
const UNIT: &str = "systemd goes by it without anybody enabling it";
const WANTED: &str = "systemd runs what it says as root once anything here wants a unit of its name, enabled or not";
const USER: &str = "systemd runs what it says for users that want a unit of its name, root among them";
const MOUNT: &str = "systemd mounts what it says at every boot, over any file";
const LINGER: &str = "systemd starts the units of the user of this name at every boot, those of root as root";
const LOOSE: &str = "can be changed by others than root";

/// Where systemd and kmod look in each of [`ROOTS`]. The hooks of systemd's own package have them read at the install.
const READ: [&str; 7] =
    ["tmpfiles.d", "sysusers.d", "sysctl.d", "binfmt.d", "modules-load.d", "modprobe.d", "udev/rules.d"];
/// Where systemd looks for programs, in `systemd` in each of [`ROOTS`].
const RUNS: [&str; 6] = [
    "system-generators",
    "system-environment-generators",
    "system-shutdown",
    "system-sleep",
    "user-generators",
    "user-environment-generators",
];
/// Where packages have their units.
const UNITS: &str = "usr/lib/systemd/system";
/// Where systemd looks for a unit, the first one first.
const UNIT_DIRS: [&str; 4] = ["etc/systemd/system", "run/systemd/system", "usr/local/lib/systemd/system", UNITS];
/// The same for a unit of users.
const USER_UNIT_DIRS: [&str; 6] = [
    "etc/systemd/user",
    "run/systemd/user",
    "usr/local/share/systemd/user",
    "usr/share/systemd/user",
    "usr/local/lib/systemd/user",
    "usr/lib/systemd/user",
];
const TABLES: [&str; 4] = ["etc/fstab", "etc/crypttab", "etc/veritytab", "etc/integritytab"];
/// Beside each `credstore`. What is in it only the machine it was made for can read, or every machine and no person.
const ENCRYPTED: &str = "credstore.encrypted";
const HOOK_DIRS: [&str; 2] = ["usr/share/libalpm/hooks", "etc/pacman.d/hooks"];
/// What pacman and fspec keep for themselves and trust, the install script pacman is about to run included.
const STATE: [&str; 6] =
    ["var/lib/pacman", "var/cache/pacman", "var/lib/fspec", "var/cache/fspec", "var/opt/fspec", "etc/fspec"];

/// Every directory whose files root goes by, of those that have to be shown whole and to stay root's.
fn dirs() -> impl Iterator<Item = (String, Kind, &'static str)> {
    let read = ROOTS.into_iter().flat_map(|root| READ.map(|dir| (format!("{root}/{dir}"), Kind::Text, SYSTEMD)));
    let secrets = ROOTS.into_iter().map(|root| (format!("{root}/credstore"), Kind::Text, CREDENTIAL));
    let run = ROOTS.into_iter().flat_map(|root| RUNS.map(|dir| (format!("{root}/systemd/{dir}"), Kind::Program, RUN)));
    let users = USER_UNIT_DIRS.into_iter().map(|dir| (dir.to_string(), Kind::Unit, USER));
    // Packages leave these to the administrator and to systemd, so what is in them stands above every package's.
    let own = [
        ("etc/pacman.d", Kind::Text, PACMAN),
        ("var/lib/systemd/linger", Kind::Text, LINGER),
        ("etc/systemd", Kind::Unit, UNIT),
        ("run/systemd", Kind::Unit, UNIT),
        ("usr/local/lib/systemd", Kind::Unit, UNIT),
        (UNITS, Kind::Unit, WANTED),
    ];
    read.chain(secrets).chain(run).chain(users).chain(own.map(|(dir, kind, why)| (dir.to_string(), kind, why)))
}

fn place(path: &str) -> Option<(Kind, &'static str)> {
    // Wherever it is: which directories pacman reads can change after the install.
    if path.ends_with(".hook") {
        return Some((Kind::Text, HOOK));
    }
    match path {
        "etc/pacman.conf" => return Some((Kind::Text, PACMAN)),
        "etc/ld.so.preload" => return Some((Kind::Text, PRELOAD)),
        _ if TABLES.contains(&path) => return Some((Kind::Text, MOUNT)),
        _ => {}
    }
    // In the directory of the units too, and nothing has to want those by name.
    if path.rsplit_once('/').is_some_and(|(dir, _)| acts(dir)) {
        return Some((Kind::Unit, UNIT));
    }
    dirs().find(|(dir, ..)| under(path, dir)).map(|(_, kind, why)| (kind, why))
}

/// Whether systemd goes by what is in `dir` without anybody enabling it.
fn acts(dir: &str) -> bool {
    let of = |root: &str| dir.strip_prefix(root).is_some_and(|dir| dir.starts_with("/systemd/"));
    let read = ROOTS.into_iter().chain(["usr/share", "usr/local/share"]).any(of);
    read && [".wants", ".requires", ".upholds", ".d"].iter().any(|end| dir.ends_with(end))
}

/// What of `file`, which [`repack::write`] made from `build`, somebody has to say yes to who was shown `shown`.
pub(crate) fn items(machine: &Machine, file: &Path, shown: &Shown, build: Build) -> Result<Vec<Item>> {
    let conf = |what: &str| -> Result<Vec<String>> {
        let set = said(machine, "pacman-conf", &[what])?;
        let dirs = set.lines().map(|dir| dir.trim().trim_matches('/').to_string());
        Ok(dirs.filter(|dir| !dir.is_empty()).collect())
    };
    let state = [conf("DBPath")?, conf("CacheDir")?, conf("GPGDir")?].concat();
    let theirs = |path: &str| theirs(machine, path, build.names);
    let own = Own::of(build, shown, &theirs);
    find(|| repack::read(file), &conf("HookDir")?, &state, shown, own)
}

fn said(machine: &Machine, program: &str, args: &[&str]) -> Result<String> {
    let said = (machine.run)(program, args)?;
    if said.status != 0 {
        bail!("`{program} {}` exited {}: {}", args.join(" "), said.status, said.stderr.trim());
    }
    Ok(said.stdout)
}

/// Whether `path` is on this machine, and not of the packages `names` alone. One that only has the name of its software in
/// common with them is another package, which goes on reading what is there.
fn theirs(machine: &Machine, path: &str, names: &[String]) -> Result<bool> {
    if let Some(dir) = path.strip_suffix('/') {
        return theirs_inside(machine, dir, names);
    }
    if machine.root.join(path).symlink_metadata().is_err() {
        return Ok(false);
    }
    // It fails for what is of no package at all.
    let owners = (machine.run)("pacman", &["-Qqo", "--", &format!("/{path}")])?.stdout;
    let ours = |owner: &str| names.iter().any(|name| name == owner.trim());
    Ok(owners.trim().is_empty() || !owners.lines().all(ours))
}

/// Whether something of another package is in `dir` or below it, or would come somewhere else than there.
fn theirs_inside(machine: &Machine, dir: &str, names: &[String]) -> Result<bool> {
    for (at, _) in dir.match_indices('/').chain([(dir.len(), "")]) {
        match machine.root.join(&dir[..at]).symlink_metadata() {
            Ok(about) if about.is_dir() => {}
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e).with_context(|| format!("reading /{}", &dir[..at])),
        }
    }
    let all = said(machine, "pacman", &["-Ql"])?;
    let inside = format!("/{dir}/");
    let mut owners = all.lines().filter_map(|line| line.split_once(' ')).filter(|(_, path)| path.starts_with(&inside));
    let ours = |owner: &str| names.iter().any(|name| name == owner);
    // One that is of no package at all somebody made for something else.
    Ok(owners.next().is_none_or(|(owner, _)| !ours(owner)) || owners.any(|(owner, _)| !ours(owner)))
}

/// All in the tar that `open` starts anew each time that somebody has to say yes to.
pub(crate) fn find<R: Read>(
    open: impl Fn() -> Result<R>,
    hook_dirs: &[String],
    state: &[String],
    shown: &Shown,
    mut own: Own,
) -> Result<Vec<Item>> {
    own.look(members(open()?)?)?;
    let mut package = open()?;
    let found = read(&mut package, hook_dirs, state, shown, own)?;
    repack::check_end(package)?;
    match found.leads.is_empty() {
        true => Ok(found.all),
        false => found.with_texts(open()?),
    }
}

fn members(package: impl Read) -> Result<Vec<Member>> {
    let mut all = Vec::new();
    let mut left = MAX_TEXT as usize;
    for entry in tar::Archive::new(package).entries()? {
        let mut entry = entry?;
        let path = String::from_utf8(entry.path_bytes().into_owned())?.trim_end_matches('/').to_string();
        // pacman reads the others for itself.
        if path.starts_with('.') && path != INSTALL {
            continue;
        }
        let mut first = None;
        if places::of_zsh(&path) && entry.header().entry_type().is_file() {
            first = first_line(&mut entry)?.filter(|line| line.len() <= left);
            left -= first.as_ref().map_or(0, String::len);
        }
        let dir = entry.header().entry_type().is_dir();
        all.push(Member { acts: place(&path).is_some(), path, dir, first });
    }
    Ok(all)
}

/// `None` for one that is not text, or longer than [`MAX_LINE`].
fn first_line(from: impl Read) -> Result<Option<String>> {
    let mut bytes = Vec::new();
    from.take(MAX_LINE as u64 + 1).read_to_end(&mut bytes)?;
    let line = bytes.split(|b| *b == b'\n').next().unwrap_or_default();
    Ok(text(line).filter(|line| line.len() <= MAX_LINE).map(str::to_string))
}

/// What [`read`] found, and where in the package each link of it leads.
pub(crate) struct Found {
    pub all: Vec<Item>,
    /// The index of the link in `all`, the file, and whether nobody can go without its text.
    leads: Vec<(usize, String, bool)>,
}

impl Found {
    /// Adds what is in the files that links lead to, from the same `package` again.
    pub fn with_texts(mut self, package: impl Read) -> Result<Vec<Item>> {
        let mut shown = self.all.iter().map(size_shown).sum::<usize>();
        let mut leads: BTreeMap<String, Vec<(usize, bool)>> = BTreeMap::new();
        for (link, to, must) in self.leads {
            leads.entry(to).or_default().push((link, must));
        }
        for entry in tar::Archive::new(package).entries()? {
            let mut entry = entry?;
            let path = String::from_utf8(entry.path_bytes().into_owned())?;
            let Some(links) = leads.get(&path) else { continue };
            let mut bytes = Vec::new();
            if entry.size() <= MAX_TEXT {
                entry.read_to_end(&mut bytes)?;
            }
            let text = whole(&bytes, entry.size());
            for &(link, must) in links {
                if must && text.is_none() {
                    bail!("nobody can be shown the unit that its {} starts", self.all[link].path);
                }
                shown += text.as_ref().map_or(0, String::len);
                if shown > MAX_SHOWN {
                    bail!(TOO_MUCH);
                }
                self.all[link].text = text.clone();
            }
        }
        Ok(self.all)
    }
}

fn who(name: Option<&[u8]>, id: u64) -> String {
    match name {
        Some(name) if !name.is_empty() => String::from_utf8_lossy(name).into_owned(),
        _ => id.to_string(),
    }
}

const TOO_MUCH: &str = "it brings more than anybody can be asked about";

/// What `item` takes of [`MAX_SHOWN`].
fn size_shown(item: &Item) -> usize {
    256 + item.path.len() + item.link.as_ref().map_or(0, String::len) + item.text.as_ref().map_or(0, String::len)
}

/// What someone can be shown of `bytes`.
pub(crate) fn text(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes).ok().filter(|text| !text.contains('\0'))
}

/// The same of a file of `size` bytes, when `bytes` is all of it.
fn whole(bytes: &[u8], size: u64) -> Option<String> {
    text(bytes).filter(|text| text.len() as u64 == size).map(str::to_string)
}

/// Whether `bytes` are those of a file someone was shown as text.
pub(crate) fn shows(shown: &Shown, bytes: &[u8]) -> bool {
    text(bytes).is_some() && shown.values().any(|file| file == bytes)
}

/// [`find`] in the tar `package`, without the texts behind links.
fn read(package: impl Read, hook_dirs: &[String], state: &[String], shown: &Shown, own: Own) -> Result<Found> {
    let watched = dirs().map(|(dir, ..)| dir).chain(HOOK_DIRS.map(Into::into)).chain(hook_dirs.iter().cloned());
    let units = ROOTS.map(|root| format!("{root}/systemd/system"));
    let encrypted = ROOTS.map(|root| format!("{root}/{ENCRYPTED}"));
    let state: Vec<String> = STATE.map(Into::into).into_iter().chain(state.iter().cloned()).collect();
    let mut reader = Reader {
        dirs: watched.chain(units).chain(encrypted).chain(state.clone()).collect(),
        state,
        shown,
        own,
        files: BTreeMap::new(),
        links: BTreeMap::new(),
        loose: BTreeSet::new(),
        found: BTreeMap::new(),
        filled: BTreeSet::new(),
        items: Vec::new(),
        trees: BTreeMap::new(),
        size: 0,
    };
    for entry in tar::Archive::new(package).entries()? {
        reader.entry(entry?)?;
    }
    reader.finish()
}

struct Reader<'a> {
    /// What has to stay a directory of root, with everything above it.
    dirs: Vec<String>,
    state: Vec<String>,
    shown: &'a Shown,
    own: Own<'a>,
    /// The files so far, and whether a hard link may lead to each.
    files: BTreeMap<String, bool>,
    links: BTreeMap<String, String>,
    /// What others than root can change.
    loose: BTreeSet<String>,
    /// The mode and owner of each directory, and whether others than root can change it.
    found: BTreeMap<String, (String, String, bool)>,
    /// The directories that something is in.
    filled: BTreeSet<String>,
    items: Vec<Item>,
    /// What is asked about by directory.
    trees: BTreeMap<String, Many>,
    /// What all of it takes of [`MAX_SHOWN`].
    size: usize,
}

/// What of one directory is asked about.
#[derive(Default)]
struct Many {
    why: &'static str,
    /// Each of them, as long as there are few.
    few: Vec<Item>,
    count: u64,
    size: u64,
    open: u64,
    list: String,
    /// How many are not in the list, which is long enough.
    left: u64,
    /// Of what the list would be without an end, and of the hash of each file.
    hash: Sha256,
}

impl Reader<'_> {
    fn entry(&mut self, mut entry: tar::Entry<impl Read>) -> Result<()> {
        let path = String::from_utf8(entry.path_bytes().into_owned())?.trim_end_matches('/').to_string();
        let kind = entry.header().entry_type();
        let mode = entry.header().mode()?;
        let (uid, gid) = (entry.header().uid()?, entry.header().gid()?);
        let header = entry.header();
        let (user, group) = (who(header.username_bytes(), uid), who(header.groupname_bytes(), gid));
        let (mode_text, owner) = (format!("{mode:04o}"), format!("{user}:{group} ({uid}:{gid})"));
        // Whoever else can write to it says what root goes by later on, when nobody looks at it any more.
        let loose = ((uid, gid) != (0, 0) || mode & 0o022 != 0) && !kind.is_symlink();
        // What has a dot in front pacman does not install.
        let installed = !path.starts_with('.');
        let changes = uid != 0 || mode & 0o002 != 0 || (gid != 0 && mode & 0o020 != 0);
        let open = changes && installed && !kind.is_symlink();
        if loose {
            self.loose.insert(path.clone());
        }
        if let Some((dir, _)) = path.rsplit_once('/') {
            self.filled.insert(dir.to_string());
        }
        let others = || format!("others than root can change its /{path} once it is installed, and root goes by it");
        if kind.is_dir() {
            let watched = |dir: &String| *dir == path || under(dir, &path) || under(&path, dir);
            if loose && (self.dirs.iter().any(watched) || acts(&path)) {
                bail!(others());
            }
            self.found.insert(path, (mode_text, owner, open));
            return Ok(());
        }
        if let Some(dir) = self.dirs.iter().find(|dir| **dir == path || under(dir, &path)) {
            bail!("its /{path} takes the place of a directory, and root would go by whatever is in /{dir} then");
        }
        if acts(&path) {
            bail!("its /{path} takes the place of a directory, and systemd would go by whatever is in it");
        }
        if let Some(dir) = self.state.iter().find(|dir| under(&path, dir)) {
            bail!("its /{path} is in /{dir}, where only pacman and fspec write");
        }
        if ROOTS.iter().any(|root| under(&path, &format!("{root}/{ENCRYPTED}"))) {
            bail!("its /{path} is encrypted, so nobody can be shown what systemd hands to its services there");
        }
        let device = kind.is_character_special() || kind.is_block_special();
        let mut capable = false;
        for more in entry.pax_extensions()?.into_iter().flatten() {
            capable |= more?.key()? == "LIBARCHIVE.xattr.security.capability";
        }
        let rights = [
            (mode & 0o4000 != 0, "runs with the rights of its owner, whoever starts it"),
            (mode & 0o2000 != 0, "runs with the rights of its group, whoever starts it"),
            (capable, "runs with rights of root, whoever starts it"),
            (device, "is a device, for whoever its mode lets in"),
        ];
        let (place, right) = (place(&path), rights.iter().find(|(has, _)| *has).map(|(_, why)| *why));
        let waits = !installed || (place.is_none() && self.own.waits(&path)?);
        let link = entry.link_name_bytes().filter(|_| kind.is_symlink() || kind.is_hard_link());
        let link = link.map(|to| String::from_utf8(to.into_owned())).transpose()?;
        if let Some(to) = &link {
            let hard = kind.is_hard_link();
            if hard && (place.is_some() || right.is_some() || self.files.get(to) != Some(&true)) {
                bail!(repack::second_name(&path, to));
            }
            self.links.insert(path.clone(), if hard { format!("/{to}") } else { to.clone() });
        }
        if kind.is_file() || kind.is_hard_link() {
            self.files.insert(path.clone(), installed && place.is_none() && right.is_none());
        }
        let size = entry.size();
        let mut bytes = Vec::new();
        if path == INSTALL {
            entry.read_to_end(&mut bytes)?;
            if !shows(self.shown, &bytes) {
                bail!(
                    "pacman would run an install script as root that is not one of the text files you were shown: the \
                     build writes or changes it, or the PKGBUILD names a file that is not text"
                );
            }
        }
        if place.is_some() && loose {
            bail!(others());
        }
        if waits && right.is_none() && !open {
            return Ok(());
        }
        if !waits && size <= MAX_TEXT {
            entry.read_to_end(&mut bytes)?;
        }
        let content = whole(&bytes, size).filter(|_| kind.is_file());
        let must = place.is_some_and(|(kind, _)| kind != Kind::Program);
        if let Some(to) = &link {
            // A link is how a unit is started. A setting of one is read through it.
            let starts = place.is_some_and(|(kind, _)| kind == Kind::Unit)
                && !path.rsplit_once('/').is_some_and(|(dir, _)| dir.ends_with(".d"));
            if must && to != "/dev/null" && !starts {
                bail!("its /{path} is a link, so nobody can be shown what root would go by there");
            }
        } else if must && (!kind.is_file() || size > MAX_TEXT) {
            bail!("its /{path} is no plain file of a size to read, so nobody can be shown what root would go by there");
        } else if must && content.is_none() {
            bail!("its /{path} is not text, so nobody can be shown what root would go by there");
        }
        // An empty one is what its name says, and nobody was shown that.
        let shown = content.as_ref().is_some_and(|text| !text.is_empty()) && shows(self.shown, &bytes);
        let mut hash = Sha256::new_with_prefix(&bytes);
        let mut rest = vec![0; 1 << 16];
        loop {
            match entry.read(&mut rest)? {
                0 => break,
                n => hash.update(&rest[..n]),
            }
        }
        let (asked, tree) = if waits { places::asked(&path) } else { self.own.asked(&path)? };
        let why = place.map(|(_, why)| why).or((!waits).then_some(asked));
        let whys: Vec<&str> = why.into_iter().chain(right).chain(open.then_some(LOOSE)).collect();
        let tree = tree.filter(|_| place.is_none() && right.is_none());
        let limit = if tree.is_some() { MAX_ASIDE } else { MAX_TEXT };
        let item = Item {
            path: format!("/{path}"),
            why: whys.join(", and it "),
            mode: mode_text,
            owner,
            size,
            sha256: hex(hash),
            link,
            text: content.filter(|_| !waits && size <= limit),
            files: None,
            shown,
        };
        self.ask(tree.map(|tree| (tree, asked)), item, open)
    }

    /// Asks about `item`, with the others of the directory `tree` when it is in one.
    fn ask(&mut self, tree: Option<(&str, &'static str)>, item: Item, open: bool) -> Result<()> {
        let Some((tree, why)) = tree else {
            self.takes(size_shown(&item), 0)?;
            self.items.push(item);
            return Ok(());
        };
        let to = item.link.as_ref().map(|to| format!(" -> {to}")).unwrap_or_default();
        let line = format!("{} {} {:>10} {}{to}\n", item.mode, item.owner, item.size, item.path);
        let many = self.trees.entry(tree.to_string()).or_default();
        many.why = why;
        many.count += 1;
        many.size += item.size;
        many.open += u64::from(open);
        many.hash.update(&line);
        many.hash.update(&item.sha256);
        let (mut more, mut less) = (0, 0);
        if many.count <= FEW {
            more += size_shown(&item);
            many.few.push(item);
        } else {
            less = many.few.drain(..).map(|item| size_shown(&item)).sum();
        }
        if many.left == 0 && (many.list.len() + line.len()) as u64 <= MAX_TEXT {
            more += line.len();
            many.list += &line;
        } else {
            many.left += 1;
        }
        self.takes(more, less)
    }

    fn takes(&mut self, more: usize, less: usize) -> Result<()> {
        self.size = self.size + more - less;
        if self.size > MAX_SHOWN {
            bail!(TOO_MUCH);
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Found> {
        for (dir, (mode, owner, open)) in self.found.clone() {
            let inside = format!("{dir}/");
            let (asked, tree) = places::asked(&inside);
            let waits = self.filled.contains(&dir) || self.own.waits(&inside)? || self.own.keeps(&dir)?;
            if waits && !open {
                continue;
            }
            let why = if waits { String::new() } else { format!("{asked}, and it is empty") };
            let whys: Vec<&str> =
                Some(why.as_str()).filter(|why| !why.is_empty()).into_iter().chain(open.then_some(LOOSE)).collect();
            let item = Item {
                path: format!("/{inside}"),
                why: whys.join(", and it "),
                mode,
                owner,
                size: 0,
                sha256: hex(Sha256::new()),
                link: None,
                text: None,
                files: None,
                shown: false,
            };
            self.ask(tree.map(|tree| (tree, asked)), item, open)?;
        }
        let mut all = Vec::new();
        for (dir, many) in std::mem::take(&mut self.trees) {
            if many.count <= FEW {
                self.items.extend(many.few);
                continue;
            }
            let mut why = many.why.to_string();
            if many.open > 0 {
                write!(why, ", and {} of them can be changed by others than root", many.open)?;
            }
            let mut text = many.list;
            if many.left > 0 {
                writeln!(text, "and {} more", many.left)?;
            }
            let of_root = || ("0755".to_string(), "root:root (0:0)".to_string(), false);
            let (mode, owner, _) = self.found.get(dir.trim_end_matches('/')).cloned().unwrap_or_else(of_root);
            let (path, sha256) = (format!("/{dir}"), hex(many.hash));
            let (size, files) = (many.size, Some(many.count));
            let (link, text, shown) = (None, Some(text), false);
            all.push(Item { path, why, mode, owner, size, sha256, link, text, files, shown });
        }
        // Behind the long lists, where someone who is asked looks first.
        all.append(&mut self.items);
        let mut leads = Vec::new();
        for (index, item) in all.iter().enumerate().filter(|(_, item)| item.link.is_some()) {
            let path = item.path.trim_start_matches('/');
            if place(path).is_some() {
                let real = self.real(path);
                let above = real.match_indices('/').map(|(at, _)| &real[..at]).chain([real.as_str()]);
                if let Some(loose) = above.into_iter().find(|dir| self.loose.contains(*dir)) {
                    bail!("its {} leads to /{real}, and others than root can change /{loose}", item.path);
                }
            }
            leads.extend(self.leads(path).map(|(to, unit)| (index, to, unit)));
        }
        Ok(Found { all, leads })
    }

    /// Where in the package `path` leads, through every link of it.
    fn real(&self, path: &str) -> String {
        let mut left: Vec<&str> = path.split('/').rev().collect();
        let (mut at, mut followed) = (Vec::new(), 0);
        while let Some(part) = left.pop() {
            match part {
                "" | "." => continue,
                ".." => {
                    at.pop();
                    continue;
                }
                part => at.push(part),
            }
            // As many as Linux follows.
            if let Some(to) = self.links.get(&at.join("/")).filter(|_| followed < 40) {
                followed += 1;
                at.pop();
                if to.starts_with('/') {
                    at.clear();
                }
                left.extend(to.split('/').rev());
            }
        }
        at.join("/")
    }

    /// The file of the package that the link at `path` leads to, and whether systemd starts it as a unit.
    fn leads(&self, path: &str) -> Option<(String, bool)> {
        let (dir, name) = path.rsplit_once('/')?;
        let mut files = vec![path.to_string()];
        if acts(dir) {
            // systemd goes by the name of such a link, wherever it leads. `a@b.service` is one of `a@.service`.
            let template =
                name.split_once('@').and_then(|(unit, of)| Some(format!("{unit}@{}", &of[of.rfind('.')?..])));
            let names: Vec<&str> = template.as_deref().into_iter().chain([name]).collect();
            let dirs = if dir.contains("/systemd/user/") { &USER_UNIT_DIRS[..] } else { &UNIT_DIRS[..] };
            files.extend(names.iter().flat_map(|name| dirs.iter().rev().map(move |dir| format!("{dir}/{name}"))));
        }
        let unit = place(path).is_some_and(|(kind, _)| kind == Kind::Unit);
        files
            .iter()
            .rev()
            .map(|file| self.real(file))
            .find(|file| self.files.contains_key(file))
            .map(|file| (file, unit))
    }
}
