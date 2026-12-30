//! `fspec app`: installs and uninstalls that land in the spec, for FormalShell's launcher
//! (docs/shell-install.md). An install is a commit to the spec's `apps.star`, applied for this
//! host and then pushed; nothing is installed behind the spec's back.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand, ValueEnum};
use fspec_core::activity::{self, Ended, Ending, Kind, Operation, Phase};
use fspec_core::apply::lock_scope;
use fspec_core::apps::{self, Apps, Entry, parse};
use fspec_core::facts::local_hostname;
use fspec_core::journal::Journal;
use fspec_core::marker::Marker;
use fspec_core::resource::{Pkg, Source, System, check_aur_name};
use fspec_core::runner::{Cmd, LiveRunner, Runner};
use fspec_core::{Host, Lock, Paths, Resource, Scope, State};
use fspec_eval::Spec;
use serde::{Deserialize, Serialize};

use crate::{ScopeArg, account, state_dir};
use land::{Landing, Made};

mod ask;
pub(crate) mod aur;
mod land;
mod results;
mod upgrade;

pub const APPS: &str = "apps.star";

pub fn module(file: &str) -> String {
    format!("modules/{file}")
}

/// `--file`: a Starlark file named from the spec's directory and inside it.
fn list_file(given: &str) -> Result<String, String> {
    let plain = given.split('/').all(|part| !matches!(part, "" | "." | ".."));
    // It ends up in a `load("//...")`, so nothing that would need quoting there.
    let quiet = given.chars().all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c));
    match plain && quiet && given.ends_with(".star") {
        true => Ok(given.to_string()),
        false => Err("give a .star file by its path from the spec's directory, such as hosts/desk/apps.star".into()),
    }
}

/// Which list an app goes in.
#[derive(Args, Clone, Debug)]
pub struct Place {
    /// The file the lists are in, from the spec's directory. `fspec app init --file` writes one with
    /// the module that reads it.
    #[arg(long, value_name = "PATH", default_value = APPS, value_parser = list_file)]
    file: String,
    /// The machine's list or your own. Default: your own where the spec gives you modules, else the
    /// machine's.
    #[arg(long = "for", value_enum)]
    whose: Option<Whose>,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Whose {
    Machine,
    User,
}

impl Place {
    fn args(&self) -> Vec<&str> {
        let whose = match self.whose {
            None => None,
            Some(Whose::Machine) => Some("machine"),
            Some(Whose::User) => Some("user"),
        };
        ["--file", &self.file].into_iter().chain(whose.into_iter().flat_map(|w| ["--for", w])).collect()
    }

    fn key(&self, host: &Host, account: &str) -> Result<String> {
        match self.whose {
            None => Ok(list_key(host, account)),
            Some(Whose::Machine) => Ok(host.name.clone()),
            Some(Whose::User) if host.user(account).is_some_and(|u| u.modules) => {
                Ok(format!("{}/{account}", host.name))
            }
            Some(Whose::User) => bail!(
                "host {h} has no list for {account}: give it `user(\"{account}\", modules = [apps])`, or use \
                 `--for machine`",
                h = host.name
            ),
        }
    }
}

/// Where an install's commit waits for the push a network failure stopped.
fn pending_ref(host: &str) -> String {
    format!("refs/fspec/apps/{host}")
}

/// Where a commit is while it is being applied, before anyone knows whether the host will have it.
fn applying_ref(host: &str) -> String {
    format!("refs/fspec/applying/{host}")
}

/// Where a change goes and how it runs.
#[derive(Args, Clone, Debug)]
pub struct Go {
    /// The host whose list it is, default this machine; another host is applied over ssh.
    #[arg(long)]
    host: Option<String>,
    #[command(flatten)]
    place: Place,
    /// Start it in a process of its own, print its operation as JSON once it publishes on the
    /// operation stream, and return.
    #[arg(long)]
    detach: bool,
    #[arg(long, hide = true)]
    op: Option<String>,
}

impl Go {
    fn host(&self) -> String {
        self.host.clone().unwrap_or_else(local_hostname)
    }
}

#[derive(Args, Clone, Debug)]
pub struct Approve {
    /// The files of an AUR package that may be built, as `fspec app review` names them.
    #[arg(long, value_name = "REVIEW")]
    approve: Option<String>,
    /// What came out of a build and can act before anybody starts it, as `fspec app review` names it once an install
    /// failed for it. Given once for each package.
    #[arg(long, value_name = "NAME")]
    approve_built: Vec<String>,
}

#[derive(Subcommand)]
pub enum AppCommand {
    /// Write apps.star and modules/apps.star next to the spec, for a host to load.
    Init {
        /// Another file for the lists, from the spec's directory; its module is modules/PATH.
        #[arg(long, value_name = "PATH", default_value = APPS, value_parser = list_file)]
        file: String,
    },
    /// Add a package to this host's apps.star by its search id (`flatpak:org.mozilla.firefox`,
    /// `zypper:btop`), commit that, apply it for this host and push the commit.
    Install {
        id: String,
        /// The .flatpakrepo file that adds the remote of a Flatpak that is not Flathub's.
        #[arg(long, value_name = "URL")]
        repo: Option<String>,
        #[command(flatten)]
        approve: Approve,
        #[command(flatten)]
        go: Go,
    },
    /// Take a package out of apps.star the same way. One the spec declares anywhere else is
    /// refused.
    #[command(alias = "remove")]
    Uninstall {
        id: String,
        #[command(flatten)]
        go: Go,
    },
    /// Resolve a listed package's newest version into fspec.lock, commit that, apply it for this host
    /// and push the commit.
    Update {
        id: String,
        #[command(flatten)]
        approve: Approve,
        #[command(flatten)]
        go: Go,
    },
    /// Make the inverse of the last `fspec app` change on the host, or the last one of ID: an
    /// install is uninstalled, an uninstall installed again.
    Undo {
        id: Option<String>,
        /// The change to undo, by its commit.
        #[arg(long)]
        commit: Option<String>,
        #[command(flatten)]
        go: Go,
    },
    /// Upgrade every package of this machine's distribution together: move its pin in fspec.lock,
    /// commit that, apply it with the distribution's full upgrade and push the commit.
    Upgrade {
        /// Print what is newer and change nothing.
        #[arg(long, conflicts_with = "detach")]
        dry_run: bool,
        #[arg(long, requires = "dry_run")]
        json: bool,
        #[arg(long)]
        detach: bool,
        #[arg(long, hide = true)]
        op: Option<String>,
    },
    /// The list an install goes in, and whether the host loads it.
    Where {
        #[arg(long)]
        host: Option<String>,
        #[command(flatten)]
        place: Place,
        #[arg(long)]
        json: bool,
    },
    /// Who manages each package on the host: this list, something else in the spec, or nothing.
    Managed {
        #[arg(required = true)]
        ids: Vec<String>,
        #[arg(long)]
        host: Option<String>,
        #[command(flatten)]
        place: Place,
        #[arg(long)]
        json: bool,
    },
    /// Every file an AUR package would be built from, and the name `--approve` takes for them.
    Review {
        id: String,
        #[arg(long)]
        host: Option<String>,
        #[command(flatten)]
        place: Place,
        #[arg(long)]
        json: bool,
    },
    /// How an operation of `fspec app` ended, or where it is.
    Result {
        op: String,
        #[arg(long)]
        json: bool,
    },
    /// Which package put an installed file there (a path, or a desktop file id such as
    /// `org.mozilla.firefox`), and whether `fspec app uninstall` can take it out.
    Owner {
        target: String,
        /// The file the lists are in, from the spec's directory.
        #[arg(long, value_name = "PATH", default_value = APPS, value_parser = list_file)]
        file: String,
        #[arg(long)]
        json: bool,
    },
    /// Record COMMIT, or `none`, as the last `fspec app` change of this account; run over ssh by an
    /// install with `--host`. `none` as root forgets the system's too.
    #[command(hide = true)]
    Mark { commit: String },
    /// This host's apps.star entries.
    List {
        #[arg(long)]
        host: Option<String>,
        #[command(flatten)]
        place: Place,
        #[arg(long)]
        json: bool,
    },
}

/// Sources the module writes, per platform family.
const LINUX: &[&str] = &["flatpak", "zypper", "pacman", "aur", "apt", "dnf", "aqua", "github", "npm", "cargo"];
const MACOS: &[&str] = &["brew", "cask", "aqua", "github", "npm", "cargo"];

/// Whether `fspec app install` can write `source` for a host of `platform` running `distro`.
pub fn installable(source: &str, platform: &str, distro: &str) -> bool {
    if platform.ends_with("-darwin") {
        return MACOS.contains(&source);
    }
    match distro_manager(distro) {
        Some(m) if source == m => true,
        Some("pacman") if source == "aur" => true,
        _ => LINUX.contains(&source) && !DISTROS.contains(&source),
    }
}

const DISTROS: &[&str] = &["zypper", "pacman", "aur", "apt", "dnf"];

fn distro_manager(distro: &str) -> Option<&'static str> {
    if distro.contains("suse") {
        Some("zypper")
    } else if matches!(distro, "arch" | "archarm" | "cachyos" | "endeavouros" | "manjaro") {
        Some("pacman")
    } else if matches!(distro, "debian" | "ubuntu" | "linuxmint" | "pop" | "raspbian") {
        Some("apt")
    } else if matches!(distro, "fedora" | "rhel" | "centos" | "rocky" | "almalinux") {
        Some("dnf")
    } else {
        None
    }
}

/// [`entry`] for an install, with the file that adds the Flatpak remote.
fn wanted(id: &str, repo: Option<&str>, today: &str) -> Result<Entry> {
    let mut e = entry(id, today)?;
    if let Some(repo) = repo {
        if e.remote.is_none() {
            bail!("--repo is for a Flatpak from another remote than Flathub, `flatpak:<remote>:<app id>`");
        }
        if !repo.starts_with("https://") || repo.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("--repo takes the https:// address of a .flatpakrepo file, not {repo}");
        }
        e.repo = Some(repo.into());
    }
    Ok(e)
}

/// The entry a search id makes, `added` today.
pub fn entry(id: &str, today: &str) -> Result<Entry> {
    let Some((source, reference)) = id.split_once(':') else {
        bail!("`{id}` is not a search id; take one from `fspec search --json`, such as flatpak:org.mozilla.firefox")
    };
    if reference.is_empty() || reference.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("`{id}` names no package");
    }
    if !LINUX.contains(&source) && !MACOS.contains(&source) {
        bail!("fspec app installs {} packages, not {source}", [LINUX, MACOS].concat().join(", "));
    }
    let (remote, reference) = match source {
        "flatpak" => flatpak_ref(reference)?,
        "aur" | "pacman" => (None, check_aur_name(reference).map(|()| reference)?),
        _ if names_one(source, reference) => (None, reference),
        _ => bail!("`{reference}` is not the name of a package of {source}"),
    };
    let name = match source {
        // A tapped formula, `owner/repo/name`, is named by its last part.
        "npm" | "github" | "aqua" | "brew" | "cask" => reference.rsplit('/').next().unwrap_or(reference),
        "flatpak" => app_id(reference),
        _ => reference,
    };
    Ok(Entry {
        name: name.into(),
        source: source.into(),
        reference: reference.into(),
        remote: remote.map(str::to_string),
        repo: None,
        added: today.into(),
    })
}

/// Whether `reference` can only be a package of `source`. It becomes an argument of the package
/// manager, and several read more there than a name: `foo-` removes foo to apt, as `!foo` and `-foo` do
/// to zypper, and dnf and zypper take `foo>=2`, globs and groups.
fn names_one(source: &str, reference: &str) -> bool {
    let word = |w: &str, more: &str| {
        w.starts_with(|c: char| c.is_ascii_alphanumeric())
            && w.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c) || more.contains(c))
    };
    let parts: Vec<&str> = reference.split('/').collect();
    match source {
        "apt" => word(reference, "+") && !reference.ends_with('-'),
        "zypper" | "dnf" => word(reference, "+"),
        "cargo" => word(reference, ""),
        "npm" => match reference.strip_prefix('@').map(|scoped| scoped.split_once('/')) {
            Some(scoped) => scoped.is_some_and(|(scope, name)| word(scope, "~") && word(name, "~")),
            None => word(reference, "~"),
        },
        "brew" | "cask" => matches!(parts.len(), 1 | 3) && parts.iter().all(|p| word(p, "+@")),
        _ => parts.iter().all(|p| word(p, "+")),
    }
}

/// The app id of a Flatpak ref, `<id>` or `<id>/<arch>/<branch>`.
fn app_id(reference: &str) -> &str {
    reference.split('/').next().unwrap_or(reference)
}

/// The remote, unless it is Flathub, and the ref of `[<remote>:]<id>[/<arch>/<branch>]`.
fn flatpak_ref(given: &str) -> Result<(Option<&str>, &str)> {
    let (remote, reference) = match given.split_once(':') {
        Some((remote, reference)) => (Some(remote), reference),
        None => (None, given),
    };
    let word = |w: &str| {
        !w.trim_matches('.').is_empty()
            && !w.starts_with('-')
            && w.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    };
    let reference = reference.strip_prefix("app/").unwrap_or(reference);
    let parts: Vec<&str> = reference.split('/').collect();
    if !matches!(parts.len(), 1 | 3) || !crate::run::flatpak::is_app_id(parts[0]) || !parts.iter().all(|p| word(p)) {
        bail!("`{reference}` is not a Flatpak app id like org.mozilla.firefox, or one with /<arch>/<branch>");
    }
    if remote.is_some_and(|r| !word(r)) {
        bail!("`{}` is not the name of a Flatpak remote", remote.unwrap_or_default());
    }
    Ok((remote.filter(|r| *r != "flathub"), reference))
}

/// `apps.star` as `fspec app` writes it: one assignment of a JSON-shaped literal, which is valid
/// Starlark and reads back without evaluating anything.
pub fn render(apps: &Apps, file: &str) -> Result<String> {
    let mut buf = Vec::new();
    let mut ser =
        serde_json::Serializer::with_formatter(&mut buf, serde_json::ser::PrettyFormatter::with_indent(b"    "));
    apps.serialize(&mut ser)?;
    Ok(format!(
        "# Written by `fspec app install` and `uninstall`, whole, so edits here are not kept. \
         {} turns it into packages.\nAPPS = {}\n",
        module(file),
        String::from_utf8(buf)?
    ))
}

/// `modules/<file>`, written once by `fspec app init` and the spec author's from then on.
pub fn module_text(file: &str) -> String {
    MODULE_TEXT.replace("apps.star", file)
}

const MODULE_TEXT: &str = r#"# The apps installed from the shell. `fspec app` keeps the lists in //apps.star; a host gets
# its own entries by adding `apps` to its modules, and a user its own by adding it to theirs.
load("//apps.star", "APPS")

def _source(a):
    s, r = a["source"], a["ref"]
    if s == "flatpak":
        return flatpak(r, remote = a.get("remote", "flathub"), repo = a.get("repo"))
    if s == "zypper":
        return zypper(r)
    if s == "pacman":
        return pacman(r)
    if s == "aur":
        return aur(r)
    if s == "apt":
        return apt(r)
    if s == "dnf":
        return dnf(r)
    if s == "aqua":
        return aqua(r)
    if s == "github":
        return github(r)
    if s == "npm":
        return npm(r)
    if s == "cargo":
        return cargo(r)
    if s == "brew" or s == "cask":
        parts = r.split("/")
        if len(parts) == 3:
            return brew(parts[2], tap = parts[0] + "/" + parts[1], cask = s == "cask")
        return brew(r, cask = s == "cask")
    fail("apps.star: no source " + s)

def apps(host):
    key = host.name if host.user == None else host.name + "/" + host.user.name
    return [pkg(a["name"], source = _source(a)) for a in APPS.get(key, [])]
"#;

/// Whether `p` is the package that is called `reference` in `source`, however the spec declared it: a
/// Flatpak app from any remote, and a name pacman has from the repos or built from the AUR, since
/// only one of them can be installed.
pub fn same(p: &Pkg, source: &str, reference: &str) -> bool {
    let own =
        |names: &[String]| if names.is_empty() { p.name == reference } else { names.iter().any(|n| n == reference) };
    match &p.source {
        Source::Flatpak { id, .. } => {
            source == "flatpak" && app_id(id.as_deref().unwrap_or(&p.name)) == app_id(reference)
        }
        Source::Zypper(d) => source == "zypper" && own(&d.names),
        Source::Pacman(d) => matches!(source, "pacman" | "aur") && own(&d.names),
        Source::Aur { name } => matches!(source, "pacman" | "aur") && name == reference,
        Source::Apt(d) => source == "apt" && own(&d.names),
        Source::Dnf(d) => source == "dnf" && own(&d.names),
        Source::Aqua { name } => source == "aqua" && (name == reference || p.name == reference),
        Source::Github { repo, .. } => source == "github" && repo == reference,
        Source::Npm { name } => source == "npm" && name == reference,
        Source::Cargo { name } => source == "cargo" && name == reference,
        Source::Brew { name, cask, tap, .. } => {
            let name = name.as_deref().unwrap_or(&p.name);
            (source == "cask") == *cask
                && matches!(source, "brew" | "cask")
                && match tap {
                    Some(tap) => reference == format!("{tap}/{name}"),
                    None => name == reference,
                }
        }
        _ => false,
    }
}

/// The list `account`'s changes on `host` go in: `host/account` when the host gives that account
/// modules of its own, so each person on a shared machine keeps their own apps, else the host's.
pub fn list_key(host: &Host, account: &str) -> String {
    match host.user(account).is_some_and(|u| u.modules) {
        true => format!("{}/{account}", host.name),
        false => host.name.clone(),
    }
}

/// Whether `p` is what the module makes of `e`, to the remote and ref.
fn exactly(p: &Pkg, e: &Entry) -> bool {
    p.name == e.name
        && match &p.source {
            Source::Flatpak { id, remote, repo } => {
                e.source == "flatpak"
                    && id.as_deref().unwrap_or(&p.name) == e.reference
                    && remote == e.remote.as_deref().unwrap_or("flathub")
                    && *repo == e.repo
            }
            Source::Aur { .. } if e.source != "aur" => false,
            Source::Pacman(_) if e.source != "pacman" => false,
            _ => same(p, &e.source, &e.reference),
        }
}

/// The id `p` has, for one that answers to `reference`.
fn id_of(p: &Pkg, reference: &str) -> String {
    match &p.source {
        Source::Flatpak { id, remote, .. } => {
            let id = id.as_deref().unwrap_or(&p.name);
            match remote.as_str() {
                "flathub" => format!("flatpak:{id}"),
                remote => format!("flatpak:{remote}:{id}"),
            }
        }
        Source::Zypper(_) => format!("zypper:{reference}"),
        Source::Pacman(_) => format!("pacman:{reference}"),
        Source::Apt(_) => format!("apt:{reference}"),
        Source::Dnf(_) => format!("dnf:{reference}"),
        Source::Brew { cask, .. } => format!("{}:{reference}", if *cask { "cask" } else { "brew" }),
        other => other.to_string(),
    }
}

pub struct Declaration<'a> {
    /// Whose modules it is in, `None` for the host's.
    user: Option<&'a str>,
    name: &'a str,
    /// `None` for a name in the `packages` of the distribution itself.
    pkg: Option<&'a Pkg>,
    /// The manager of a name without a [`Pkg`].
    manager: &'static str,
    /// Where it is written, from the spec's directory.
    file: Option<&'a str>,
    /// The file and the key of the list it comes from, where someone looked that up.
    list: Option<(String, String)>,
}

impl Declaration<'_> {
    fn is(&self, e: &Entry) -> bool {
        match self.pkg {
            Some(p) => same(p, &e.source, &e.reference),
            None => {
                self.name == e.reference
                    && (self.manager == e.source || (self.manager, e.source.as_str()) == ("pacman", "aur"))
            }
        }
    }

    /// Whether it is also there for the owner of the list `key`: Homebrew keeps one user's packages
    /// theirs, every other manager installs for the machine.
    fn reaches(&self, key: &str) -> bool {
        let owner = key.split_once('/').map(|(_, user)| user);
        self.user.is_none()
            || self.user == owner
            || self.pkg.is_none_or(|p| Resource::Pkg(p.clone()).scope() == Scope::System)
    }

    fn id(&self, e: &Entry) -> String {
        match self.pkg {
            Some(p) => id_of(p, &e.reference),
            None => format!("{}:{}", self.manager, self.name),
        }
    }

    fn at(&self) -> String {
        match (&self.list, self.file) {
            (Some((file, key)), _) => format!(" in {key}'s {file}"),
            (None, Some(file)) => format!(" in {file}"),
            (None, None) => String::new(),
        }
    }
}

/// Every package `host` declares, its users' and the names of its distribution included.
fn declarations<'a>(spec: &'a Spec, host: &str) -> Result<Vec<Declaration<'a>>> {
    let h = spec.host(host)?;
    let at = |user: Option<&str>, pkg: Option<&Pkg>| {
        let pkg = pkg.map(|p| (p.name.clone(), p.source.to_string()));
        let mut here = spec.declared.iter().filter(|d| d.host == h.name);
        here.find(|d| d.user.as_deref() == user && d.pkg == pkg).and_then(|d| d.file.as_deref())
    };
    let lists =
        std::iter::once((None, &h.resources)).chain(h.users.iter().map(|u| (Some(u.name.as_str()), &u.resources)));
    let mut all: Vec<Declaration> = lists
        .flat_map(|(user, resources)| resources.iter().map(move |r| (user, r)))
        .filter_map(|(user, r)| match r {
            Resource::Pkg(p) => Some(Declaration {
                user,
                name: &p.name,
                pkg: Some(p),
                manager: "",
                file: at(user, Some(p)),
                list: None,
            }),
            _ => None,
        })
        .collect();
    if let Some(System::Distro(d)) = &h.system
        && let Some(manager) = distro_manager(&d.distro)
    {
        let file = at(None, None);
        let names = d.packages.iter().filter(|n| !n.starts_with('!'));
        all.extend(names.map(|name| Declaration { user: None, name, pkg: None, manager, file, list: None }));
    }
    Ok(all)
}

/// The one package that `with` declares and `without` does not, when that is all they differ in on
/// any host: what the entry `e` of the list `key` puts on `host`.
fn contribution<'a>(without: &Spec, with: &'a Spec, host: &str, key: &str, e: &Entry, file: &str) -> Result<&'a Pkg> {
    let bare = |h: &Host| {
        let users = h.users.iter().map(|u| fspec_core::resource::User { resources: vec![], ..u.clone() }).collect();
        Host { resources: vec![], users, ..h.clone() }
    };
    let owned = |spec: &'a Spec| {
        let of = |h: &'a Host| {
            let mine = h.resources.iter().map(|r| (None, r));
            let theirs = h.users.iter().flat_map(|u| u.resources.iter().map(|r| (Some(u.name.as_str()), r)));
            mine.chain(theirs).map(|(user, r)| (h.name.as_str(), user, r)).collect::<Vec<_>>()
        };
        spec.hosts.iter().flat_map(of).collect::<Vec<_>>()
    };
    let mut new = owned(with);
    let mut other = without.hosts.iter().map(bare).ne(with.hosts.iter().map(bare));
    for h in &without.hosts {
        let mine = h.resources.iter().map(|r| (None, r));
        let theirs = h.users.iter().flat_map(|u| u.resources.iter().map(|r| (Some(u.name.as_str()), r)));
        for (user, r) in mine.chain(theirs) {
            match new.iter().position(|n| *n == (h.name.as_str(), user, r)) {
                Some(i) => drop(new.swap_remove(i)),
                None => other = true,
            }
        }
    }
    let owner = key.split_once('/').map(|(_, user)| user);
    match new.as_slice() {
        [] if !other => {
            let whose = match owner {
                Some(user) => format!("user({user})"),
                None => format!("host {host}"),
            };
            bail!("{whose} does not load {}; add `apps` to its modules so its {file} entries reach it", module(file))
        }
        [(on, user, Resource::Pkg(p))] if !other && *on == host && *user == owner => match exactly(p, e) {
            true => Ok(p),
            false => bail!(
                "{} declares {} ({}) for {}, so it does not know this kind of entry; `fspec app init --file \
                 <another path>` writes one that does, to take its `_source` from",
                module(file),
                p.name,
                p.source,
                e.id()
            ),
        },
        _ => bail!(
            "the entry {} of {key} in {file} changes more of the spec than that one package on {host}, so `fspec \
             app` leaves it; {} has to make one pkg(...) of each entry and nothing else",
            e.id(),
            module(file)
        ),
    }
}

/// The packages the list `key` is checked against: the host's, and its user's for a user's list.
fn pkgs<'a>(host: &'a Host, key: &str) -> impl Iterator<Item = &'a Pkg> {
    let user = key.split_once('/').and_then(|(_, u)| host.user(u));
    host.resources.iter().chain(user.into_iter().flat_map(|u| &u.resources)).filter_map(|r| match r {
        Resource::Pkg(p) => Some(p),
        _ => None,
    })
}

/// Every package declared on `host`, every user's included: Homebrew's prefix is shared, so what
/// capture finds may be anyone's.
fn host_pkgs(host: &Host) -> Vec<&Pkg> {
    host.declared()
        .filter_map(|r| match r {
            Resource::Pkg(p) => Some(p),
            _ => None,
        })
        .collect()
}

/// Whether this account can apply the system scope now: it is root, sudo needs no password,
/// polkit can ask, or there is a terminal to ask in and the account is an administrator.
pub fn can_change_system(runner: &dyn Runner, terminal: bool, has_pkexec: bool) -> Result<bool> {
    let id = |arg: &str| runner.check(&Cmd::new("id").arg(arg)).map(|o| o.stdout);
    if id("-u")?.trim() == "0" || has_pkexec || runner.run(&Cmd::new("sudo").args(["-n", "true"]))?.status == 0 {
        return Ok(true);
    }
    Ok(terminal && id("-Gn")?.split_whitespace().any(|g| matches!(g, "admin" | "wheel" | "sudo")))
}

/// The day `secs` after the epoch falls on, `YYYY-MM-DD` in UTC.
pub fn day(secs: u64) -> String {
    // Howard Hinnant's civil_from_days.
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

fn today() -> String {
    day(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Edit {
    Install,
    Uninstall,
    /// The list stays as it is and the package's lock entry moves.
    Update,
}

impl Edit {
    fn verb(self) -> &'static str {
        match self {
            Edit::Install => "install",
            Edit::Uninstall => "uninstall",
            Edit::Update => "update",
        }
    }
}

/// The new list for `key`, or why the edit is refused. `declared` is every package its host declares
/// at the base commit, those of `file`, which holds the list, included.
pub fn edited(apps: &Apps, file: &str, key: &str, e: &Entry, edit: Edit, declared: &[Declaration]) -> Result<Apps> {
    let mut apps = apps.clone();
    let host = key.split('/').next().unwrap_or(key);
    let list = apps.entry(key.to_string()).or_default();
    let listed = list.iter().position(|a| a.id() == e.id());
    let found = declared.iter().find(|d| d.reaches(key) && d.is(e));
    match (edit, listed) {
        (Edit::Install, Some(_)) => bail!("{} is already in {key}'s {file}", e.id()),
        (Edit::Install, None) => {
            let named = || declared.iter().find(|d| d.pkg.is_some() && d.name == e.name && d.reaches(key));
            if let Some(d) = found.or_else(named) {
                bail!("host {host} already declares {} ({}){}; it is installed by the spec", d.name, d.id(e), d.at());
            }
            list.push(e.clone());
            list.sort_by(|a, b| a.name.cmp(&b.name));
        }
        (Edit::Uninstall, Some(i)) => {
            list.remove(i);
        }
        (Edit::Update, Some(_)) => {}
        (Edit::Uninstall | Edit::Update, None) => {
            if let Some(a) = list.iter().find(|a| a.source == e.source && a.name == e.name) {
                bail!("{} is not in {key}'s {file}, which has it as {}; name that", e.id(), a.id());
            }
            let Some(d) = found else { bail!("{} is not in {key}'s {file}", e.id()) };
            let there = match edit {
                Edit::Update => format!("`fspec update {}` updates it there", d.name),
                _ => "take it out there".into(),
            };
            if d.list.is_some() {
                bail!("{} ({}) is not in {key}'s {file} but{}; {there}", d.name, d.id(e), d.at());
            }
            bail!("{} ({}) is declared in host {host}'s spec outside {file}{}; {there}", d.name, d.id(e), d.at())
        }
    }
    if apps.get(key).is_some_and(Vec::is_empty) {
        apps.remove(key);
    }
    Ok(apps)
}

/// The spec's repository and the branch installs are pushed to.
struct Repo {
    top: PathBuf,
    /// The spec directory inside it, `""` at the top.
    rel: String,
    remote: String,
    branch: String,
}

/// The commit of a change is what gets it back after a power cut, so what git writes is on disk
/// before it says so.
fn git(top: &Path) -> Cmd {
    Cmd::new("git").args(["-c", "core.fsync=all", "-C"]).arg(top.display().to_string())
}

impl Repo {
    fn find(spec_dir: &Path) -> Result<Repo> {
        let r = &LiveRunner;
        let top = r
            .check(&git(spec_dir).args(["rev-parse", "--show-toplevel"]))
            .with_context(|| format!("{} is not in a git repository, which installs commit to", spec_dir.display()))?;
        let top = PathBuf::from(top.stdout.trim());
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let rel =
            canon(spec_dir).strip_prefix(canon(&top)).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let up = r.run(&git(&top).args(["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"]))?;
        let Some((remote, branch)) = up.stdout.trim().split_once('/').filter(|_| up.status == 0) else {
            bail!("the spec checkout's branch has no upstream to push installs to (`git branch -u origin/main`)")
        };
        Ok(Repo { top, rel, remote: remote.into(), branch: branch.into() })
    }

    fn path(&self, file: &str) -> String {
        match self.rel.as_str() {
            "" => file.to_string(),
            rel => format!("{rel}/{file}"),
        }
    }

    fn rev(&self, rev: &str) -> Option<String> {
        let out = LiveRunner
            .run(&git(&self.top).args(["rev-parse", "--verify", "--quiet"]).arg(format!("{rev}^{{commit}}")))
            .ok()?;
        (out.status == 0).then(|| out.stdout.trim().to_string())
    }

    fn contains(&self, ancestor: &str, of: &str) -> bool {
        LiveRunner.run(&git(&self.top).args(["merge-base", "--is-ancestor", ancestor, of])).is_ok_and(|o| o.status == 0)
    }

    /// The upstream tip after a fetch, or the last fetched one when the fetch fails, then a commit
    /// of this host's a push has not taken yet when it is built on that.
    fn base(&self, host: &str) -> Result<String> {
        self.fetch()?;
        self.known(host)
    }

    fn fetch(&self) -> Result<()> {
        let fetched = LiveRunner.run(&git(&self.top).args(["fetch", "--quiet", &self.remote, &self.branch]))?;
        if fetched.status != 0 {
            eprintln!(
                "fspec: fetching {} failed, building on the last fetched tip: {}",
                self.remote,
                fetched.stderr.trim()
            );
        }
        Ok(())
    }

    /// The upstream branch as last fetched.
    fn tip(&self) -> Result<String> {
        self.rev(&format!("refs/remotes/{}/{}", self.remote, self.branch))
            .with_context(|| format!("{}/{} has never been fetched", self.remote, self.branch))
    }

    fn tree_of(&self, commit: &str) -> Option<String> {
        let out = LiveRunner
            .run(&git(&self.top).args(["rev-parse", "--verify", "--quiet"]).arg(format!("{commit}^{{tree}}")));
        out.ok().filter(|o| o.status == 0).map(|o| o.stdout.trim().to_string())
    }

    /// [`Repo::base`] without a fetch.
    fn known(&self, host: &str) -> Result<String> {
        let tip = self.tip()?;
        Ok(match self.rev(&pending_ref(host)) {
            Some(p) if self.contains(&tip, &p) => p,
            Some(p) if !self.contains(&p, &tip) => bail!(
                "{pending} holds an install that was never pushed, and {r}/{b} has moved on without it; put it \
                 on the tip, merged so this host's record of it still holds, and push it (`git switch -c apps-{host} {pending} && git merge {r}/{b} && git push \
                 {r} HEAD:{b} && git update-ref -d {pending}`), or drop it with `git update-ref -d {pending}`",
                pending = pending_ref(host),
                r = self.remote,
                b = self.branch,
            ),
            _ => tip,
        })
    }

    fn show(&self, rev: &str, file: &str) -> Result<Option<String>> {
        let out = LiveRunner.run(&git(&self.top).arg("show").arg(format!("{rev}:{}", self.path(file))))?;
        Ok((out.status == 0).then_some(out.stdout))
    }

    /// `base`'s tree unpacked into `dir`.
    fn unpack(&self, base: &str, dir: &Path) -> Result<()> {
        let tar = dir.join("spec.tar");
        let tree = dir.join("tree");
        std::fs::create_dir_all(&tree)?;
        LiveRunner
            .check(&git(&self.top).args(["archive", "--format=tar", "-o"]).arg(tar.display().to_string()).arg(base))?;
        LiveRunner.check(
            &Cmd::new("tar").args(["-xf"]).arg(tar.display().to_string()).arg("-C").arg(tree.display().to_string()),
        )?;
        Ok(())
    }

    /// A commit on `base` with `files` (spec-relative name, new content) replaced, written through a
    /// throwaway index so no ref moves and the checkout's own index and edits are never touched.
    fn commit(&self, base: &str, files: &[(&str, &Path)], message: &str, scratch: &Path) -> Result<String> {
        let index = scratch.join("index").display().to_string();
        let ix = |c: Cmd| c.env("GIT_INDEX_FILE", index.clone());
        LiveRunner.check(&ix(git(&self.top).args(["read-tree", base])))?;
        for (file, content) in files {
            let path = self.path(file);
            let sha = LiveRunner
                .check(&git(&self.top).args(["hash-object", "-w", "--path", &path]).arg(content.display().to_string()))?
                .stdout
                .trim()
                .to_string();
            LiveRunner.check(&ix(git(&self.top)
                .args(["update-index", "--add", "--cacheinfo"])
                .arg(format!("100644,{sha},{path}"))))?;
        }
        let tree = LiveRunner.check(&ix(git(&self.top).arg("write-tree")))?.stdout.trim().to_string();
        self.commit_tree(&tree, base, message)
    }

    fn commit_tree(&self, tree: &str, parent: &str, message: &str) -> Result<String> {
        let mut cmd = git(&self.top).args(["commit-tree", tree, "-p", parent, "-m", message]);
        for (k, v) in fallback_identity(&|| git(&self.top), &local_hostname()) {
            cmd = cmd.env(k, v);
        }
        let out = LiveRunner.check(&cmd)?;
        Ok(out.stdout.trim().to_string())
    }
}

/// The identity a commit to the user's spec takes where git config names none: `fspec` for a
/// missing name and `fspec@host` for a missing email, as env on that one commit, per role and per
/// field. Whatever git would read itself (`GIT_<ROLE>_*`, `<role>.*` and `user.*` config, `EMAIL`
/// for an email) is left to it, and git config is never written. `git var` is no test here: it
/// passes an empty email that `commit-tree` then refuses.
fn fallback_identity(git: &dyn Fn() -> Cmd, host: &str) -> Vec<(String, String)> {
    let configured = |key: &str| {
        LiveRunner
            .run(&git().args(["config", "--get", key]))
            .is_ok_and(|o| o.status == 0 && !o.stdout.trim().is_empty())
    };
    let set = |var: &str| std::env::var_os(var).is_some();
    let mut env = vec![];
    for (role, var) in [("author", "AUTHOR"), ("committer", "COMMITTER")] {
        let name = format!("GIT_{var}_NAME");
        if !set(&name) && !configured(&format!("{role}.name")) && !configured("user.name") {
            env.push((name, "fspec".to_string()));
        }
        let email = format!("GIT_{var}_EMAIL");
        if !set(&email)
            && std::env::var_os("EMAIL").is_none_or(|v| v.is_empty())
            && !configured(&format!("{role}.email"))
            && !configured("user.email")
        {
            env.push((email, format!("fspec@{host}")));
        }
    }
    env
}

enum Pushed {
    Done,
    /// The branch moved on: build the edit again on its new tip.
    Rejected,
    Offline(String),
}

impl Repo {
    fn push(&self, commit: &str) -> Result<Pushed> {
        let out = LiveRunner.run(
            &git(&self.top).args(["push", "--quiet", &self.remote]).arg(format!("{commit}:refs/heads/{}", self.branch)),
        )?;
        let err = out.stderr.trim().to_string();
        Ok(match out.status {
            0 => Pushed::Done,
            _ if ["rejected", "non-fast-forward", "fetch first"].iter().any(|w| err.contains(w)) => Pushed::Rejected,
            _ => Pushed::Offline(err),
        })
    }

    /// Before a change, bring the checkout to `base` (the upstream tip, or this host's unpushed
    /// commit on it), so the machine's own copy of the spec is never older than what it applies.
    /// A checkout with commits of its own, or an edit in a file the fast-forward changes, is
    /// refused rather than merged.
    fn sync(&self, base: &str) -> Result<()> {
        let head = LiveRunner.run(&git(&self.top).args(["symbolic-ref", "--short", "-q", "HEAD"]))?;
        if head.status != 0 || head.stdout.trim() != self.branch {
            return Ok(());
        }
        if !self.contains("HEAD", base) {
            bail!(
                "{} in {} has commits {}/{} does not; push them (or take them off the branch) before `fspec app`",
                self.branch,
                self.top.display(),
                self.remote,
                self.branch
            );
        }
        let out = LiveRunner.run(&git(&self.top).args(["merge", "--ff-only", "--quiet", base]))?;
        if out.status != 0 {
            bail!("fast-forwarding {} in {} failed: {}", self.branch, self.top.display(), out.stderr.trim());
        }
        Ok(())
    }

    /// Fast-forward the checked-out branch onto `commit` when it tracks the pushed branch and has
    /// nothing of its own; git refuses where an uncommitted edit would be overwritten, and that
    /// edit is left as it is.
    fn catch_up(&self, commit: &str) {
        let head = LiveRunner.run(&git(&self.top).args(["symbolic-ref", "--short", "-q", "HEAD"]));
        if !head.is_ok_and(|h| h.status == 0 && h.stdout.trim() == self.branch) || !self.contains("HEAD", commit) {
            return;
        }
        match LiveRunner.run(&git(&self.top).args(["merge", "--ff-only", "--quiet", commit])) {
            Ok(o) if o.status == 0 => {}
            Ok(o) => eprintln!("fspec: left {} as it is: {}", self.branch, o.stderr.trim()),
            Err(e) => eprintln!("fspec: left {} as it is: {e:#}", self.branch),
        }
    }
}

/// Notes `commit` as what this account's machine has, `none` to forget it. Of the system only root can
/// forget one. It has a commit from the apply that brought it, and by now perhaps a later one of someone
/// else's, whose push is still to come.
fn mark(paths: &Paths, commit: &str, root: bool) -> Result<()> {
    let commit = (commit != "none").then_some(commit);
    let own = Marker::hold(paths, true)?;
    if root && commit.is_none() {
        let dir = paths.system_state_dir();
        let _held = lock_scope(&dir, true)?;
        let state = dir.join("state.json");
        // A state that is not there yet has nothing to forget.
        if state.exists() {
            State { app: None, ..State::load(&state)? }.save(&state)?;
        }
        Journal::forget_upgraded(&dir)?;
    }
    if own.is_some() {
        Marker::put(paths, commit)?;
    }
    Ok(())
}

pub fn run(paths: &Paths, spec_path: &Path, cmd: &AppCommand) -> Result<()> {
    let spec_dir = spec_path.parent().context("spec has no parent directory")?;
    match cmd {
        AppCommand::Init { file } => init(spec_dir, file),
        AppCommand::Install { id, repo, approve, go } => {
            let entry = wanted(id, repo.as_deref(), &today())?;
            change(paths, spec_path, Change { entry, edit: Edit::Install, approval: Approval::of(approve) }, go)
        }
        AppCommand::Uninstall { id, go } => {
            let entry = entry(id, &today())?;
            change(paths, spec_path, Change { entry, edit: Edit::Uninstall, approval: Approval::None }, go)
        }
        AppCommand::Update { id, approve, go } => {
            let entry = entry(id, &today())?;
            change(paths, spec_path, Change { entry, edit: Edit::Update, approval: Approval::of(approve) }, go)
        }
        AppCommand::Undo { id, commit, go } => {
            let host = go.host();
            // Detached before the inverse is looked up, since that fetches.
            if go.detach {
                let mut words = vec!["undo"];
                words.extend(id.as_deref());
                words.extend(commit.iter().flat_map(|c| ["--commit", c]));
                words.extend(["--host", &host]);
                words.extend(go.place.args());
                return self::detach(spec_path, &words);
            }
            // Published before the inverse is looked up, since that fetches; the change runs
            // inside this operation.
            let title = format!("Undoing the last change on {host}");
            let undo = operation(paths, Kind::Undo, &host, title, &host, go.op.as_deref());
            let op_id = undo.id.clone();
            conclude(paths, undo, || {
                activity::phase(Phase::Resolving, None);
                let me = account(paths)?;
                // A change that was cut off can be the last one, which only its recovery tells.
                let (edit, entry) = land::recovered(paths, spec_path, &host, &op_id, &mut || {
                    last_change(spec_path, &host, &me, &go.place, id.as_deref(), commit.as_deref())
                })?;
                eprintln!("fspec: undoing with `fspec app {} {}`", edit.verb(), entry.id());
                activity::retitle(self::title(edit, &entry, paths));
                let change = Change { entry, edit, approval: Approval::Locked };
                make(paths, spec_path, &change, &host, &go.place, &op_id, go.op.is_some())
            })
        }
        AppCommand::Upgrade { dry_run: true, json, .. } => upgrade::preview(spec_path, *json),
        AppCommand::Upgrade { detach: true, .. } => detach(spec_path, &["upgrade"]),
        AppCommand::Upgrade { op, .. } => upgrade::run(paths, spec_path, op.as_deref()),
        AppCommand::Where { host, place, json } => ask::place(paths, spec_path, host.as_deref(), place, *json),
        AppCommand::Managed { ids, host, place, json } => {
            ask::managed(paths, spec_path, ids, host.as_deref(), place, *json)
        }
        AppCommand::Review { id, host, place, json } => {
            let host = host.clone().unwrap_or_else(local_hostname);
            let review = aur::review(paths, spec_path, &entry(id, &today())?, &host, place)?;
            match json {
                true => println!("{}", review.json()?),
                false => print!("{}", review.printed()),
            }
            Ok(())
        }
        AppCommand::Result { op, json } => results::print(paths, op, *json),
        AppCommand::Owner { target, file, json } => {
            let o = owner(paths, spec_path, file, target)?;
            if *json {
                println!("{}", serde_json::to_string(&o)?);
            } else {
                match (&o.id, o.owner) {
                    (Some(id), Some(by)) => println!(
                        "{}: {id}, installed by {by}{}",
                        o.path,
                        if o.removable { ", `fspec app uninstall` removes it" } else { "" }
                    ),
                    _ => println!("{}: no package owns it", o.path),
                }
            }
            Ok(())
        }
        AppCommand::Mark { commit } => mark(paths, commit, crate::is_root(&LiveRunner)?),
        AppCommand::List { host, place, json } => {
            let host = host.clone().unwrap_or_else(local_hostname);
            let apps = read_list(spec_dir, &place.file)?.with_context(|| {
                format!("no {} beside {}; run `{}`", place.file, spec_path.display(), init_command(&place.file))
            })?;
            let spec = crate::bootstrap::evaluate(spec_path)?;
            for e in apps.get(&place.key(spec.host(&host)?, &account(paths)?)?).into_iter().flatten() {
                match json {
                    true => println!("{}", serde_json::json!({"id": e.id(), "name": e.name, "added": e.added})),
                    false => println!("{}  {}  added {}", e.id(), e.name, e.added),
                }
            }
            Ok(())
        }
    }
}

/// Where the lists called `file` and the module that reads them are in the spec in `dir`. Every
/// command asks here, so none reads through a link that another refuses to write through.
fn list_paths(dir: &Path, file: &str) -> Result<(PathBuf, PathBuf)> {
    Ok((apps::inside(dir, file)?, apps::inside(dir, &module(file))?))
}

fn read_list(dir: &Path, file: &str) -> Result<Option<Apps>> {
    let (list, _) = list_paths(dir, file)?;
    match std::fs::read_to_string(&list) {
        Ok(text) => parse(&text).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", list.display())),
    }
}

fn init_command(file: &str) -> String {
    match file {
        APPS => "fspec app init".into(),
        _ => format!("fspec app init --file {file}"),
    }
}

fn init(spec_dir: &Path, file: &str) -> Result<()> {
    let module = module(file);
    let (list, reads) = list_paths(spec_dir, file)?;
    if list.exists() && !apps::is_list(&std::fs::read_to_string(&list)?) {
        bail!("{} is there and is no list of apps; give another file", list.display());
    }
    for (path, text) in [(list, render(&Apps::new(), file)?), (reads, module_text(file))] {
        if !path.exists() {
            std::fs::create_dir_all(path.parent().context("the file has a parent")?)?;
            std::fs::write(&path, text)?;
            println!("wrote {}", path.display());
        }
    }
    println!(
        "Commit both, then give each host that installs from the shell its entries:\n  \
         load(\"//{module}\", \"apps\")\n  host(..., modules = [..., apps])"
    );
    Ok(())
}

fn title(edit: Edit, e: &Entry, paths: &Paths) -> String {
    let name = match e.source.as_str() {
        "flatpak" => crate::search::flathub_title(paths, &e.name)
            .unwrap_or_else(|| e.name.rsplit('.').next().unwrap_or(&e.name).to_string()),
        _ => e.name.clone(),
    };
    match edit {
        Edit::Install => format!("Installing {name}"),
        Edit::Uninstall => format!("Uninstalling {name}"),
        Edit::Update => format!("Updating {name}"),
    }
}

struct Change {
    entry: Entry,
    edit: Edit,
    approval: Approval,
}

/// Which files of the AUR a change may put in the lock.
enum Approval {
    /// None the lock does not have.
    None,
    /// Those of the review of this name.
    Review(String),
    /// The ones the lock kept from the last time the package was installed.
    Locked,
}

impl Approval {
    fn of(given: &Approve) -> Approval {
        aur::approve_built(&given.approve_built);
        given.approve.clone().map_or(Approval::None, Approval::Review)
    }
}

impl Change {
    fn args(&self) -> Vec<String> {
        let mut args = vec![self.edit.verb().to_string(), self.entry.id()];
        args.extend(self.entry.repo.iter().flat_map(|r| ["--repo".to_string(), r.clone()]));
        if let Approval::Review(review) = &self.approval {
            args.extend(["--approve".to_string(), review.clone()]);
        }
        args.extend(aur::built_args());
        args
    }
}

/// An operation that can be cancelled until it changes the machine and whose end is kept.
fn operation(paths: &Paths, kind: Kind, subject: &str, title: String, host: &str, id: Option<&str>) -> Operation {
    let mut op = Operation::new(kind, subject, title, Some(host));
    if let Some(id) = id {
        op.id = id.into();
    }
    op.cancellable = true;
    op.keep = results::path(paths, &op.id);
    op
}

/// Runs `body` as `op`, which ends as `body` says, or as failed.
fn conclude(paths: &Paths, op: Operation, body: impl FnOnce() -> Result<Ending>) -> Result<()> {
    results::prune(paths);
    activity::run(op, || match body() {
        Ok(ending) => {
            activity::ended(ending);
            Ok(())
        }
        Err(e) => {
            // One that failed with its commit already in said so itself.
            if !activity::has_ended() {
                let code = aur::code(&e);
                activity::ended(Ending { state: Ended::Failed, commit: None, pushed: false, code, packages: None });
            }
            Err(e)
        }
    })
}

/// From here on the machine changes. A detached operation then sees itself through: whoever ends
/// its session has no terminal to say so in.
fn no_way_back(detached: bool) {
    extern "C" fn stay(_: libc::c_int) {}
    if detached {
        // A handler, since an ignored signal would stay ignored in every program the apply starts.
        // SAFETY: `stay` does nothing, which is async-signal-safe.
        unsafe { libc::signal(libc::SIGTERM, stay as *const () as libc::sighandler_t) };
    }
    activity::committed();
}

fn change(paths: &Paths, spec_path: &Path, mut change: Change, go: &Go) -> Result<()> {
    let host = go.host();
    let id = change.entry.id();
    if go.detach {
        let args = change.args();
        let mut words: Vec<&str> = args.iter().map(String::as_str).collect();
        words.extend(["--host", &host]);
        words.extend(go.place.args());
        return detach(spec_path, &words);
    }
    if change.entry.source == "aur"
        && change.edit != Edit::Uninstall
        && matches!(change.approval, Approval::None)
        && std::io::stdin().is_terminal()
    {
        change.approval = Approval::Review(aur::ask(paths, spec_path, &change.entry, &host, &go.place)?);
    }
    let kind = match change.edit {
        Edit::Install => Kind::Install,
        Edit::Uninstall => Kind::Uninstall,
        Edit::Update => Kind::Update,
    };
    let op = operation(paths, kind, &id, title(change.edit, &change.entry, paths), &host, go.op.as_deref());
    let op_id = op.id.clone();
    conclude(paths, op, || make(paths, spec_path, &change, &host, &go.place, &op_id, go.op.is_some()))
}

fn make(
    paths: &Paths,
    spec_path: &Path,
    change: &Change,
    host: &str,
    place: &Place,
    op_id: &str,
    detached: bool,
) -> Result<Ending> {
    let me = account(paths)?;
    let landing = Landing { paths, spec_path, host, op_id, detached, upgrade: false };
    let (made, ending) = landing.run(&mut |repo, base, scratch| {
        let tree = Tree::unpack(repo, spec_path, base, scratch)?;
        prepare(paths, repo, &tree, host, &me, place, change, scratch)
    })?;
    if ending.state == Ended::Recorded {
        println!(
            "{} is recorded in {}'s apps. It is machine-wide and this account cannot change the system, so it \
             lands on the next system apply by an administrator.",
            change.entry.name, made.key
        );
    }
    Ok(ending)
}

/// Refuses a user's list over an ssh login of another account: the apply there would converge,
/// and `apps.json` record, that login's user scope instead of the list owner's.
fn same_login(runner: &dyn Runner, alias: &str, key: &str) -> Result<()> {
    let Some((host, owner)) = key.split_once('/') else { return Ok(()) };
    let login = runner.check(&fspec_remote::cmd::batch(alias).arg("id -un"))?.stdout.trim().to_string();
    if login != owner {
        bail!(
            "{key} is {owner}'s list, but ssh {alias} logs in as {login}, whose user scope an apply there would \
             change; run it on {host} as {owner}, or point the ssh alias at {owner}"
        );
    }
    Ok(())
}

fn has_pkexec() -> bool {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|d| d.join("pkexec").is_file())
}

/// What a `feat(apps): <verb> <name> on <list>` subject says, `<list>` a host or `host/user`.
pub fn subject(s: &str) -> Option<(Edit, &str, &str)> {
    let rest = s.strip_prefix("feat(apps): ")?;
    let (verb, rest) = rest.split_once(' ')?;
    let (name, host) = rest.rsplit_once(" on ")?;
    let edit = match verb {
        "install" => Edit::Install,
        "uninstall" => Edit::Uninstall,
        "update" => Edit::Update,
        _ => return None,
    };
    Some((edit, name, host))
}

/// The inverse of the newest install or uninstall in the list `place` means for `account` on the
/// upstream branch, of the package `id` names and the commit `commit` starts when given: the edit
/// and the entry to run it with.
/// An update has no inverse here and leaves the list alone, so the log does not have it.
fn last_change(
    spec_path: &Path,
    host: &str,
    account: &str,
    place: &Place,
    id: Option<&str>,
    commit: Option<&str>,
) -> Result<(Edit, Entry)> {
    if let Some(c) = commit
        && !((7..=64).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        bail!("`{c}` is not a commit; `fspec app result` and the change itself print one");
    }
    let spec_dir = spec_path.parent().context("spec has no parent directory")?;
    list_paths(spec_dir, &place.file)?;
    let key = place.key(crate::bootstrap::evaluate(spec_path)?.host(host)?, account)?;
    let file = place.file.as_str();
    let repo = Repo::find(spec_dir)?;
    let base = repo.base(host)?;
    let want = id.map(|i| entry(i, "")).transpose()?;
    let log =
        LiveRunner.check(&git(&repo.top).args(["log", "--format=%H %s", &base, "--"]).arg(repo.path(file)))?.stdout;
    for line in log.lines() {
        let Some((made, s)) = line.split_once(' ') else { continue };
        let Some((edit, name, on)) = subject(s) else { continue };
        if on != key
            || want.as_ref().is_some_and(|w| w.name != name)
            || commit.is_some_and(|c| !made.starts_with(&c.to_ascii_lowercase()))
        {
            continue;
        }
        // The entry as it stood where it was listed: after an install, before an uninstall.
        let (at, inverse) = match edit {
            Edit::Install => (made.to_string(), Edit::Uninstall),
            Edit::Uninstall => (format!("{made}^"), Edit::Install),
            Edit::Update => continue,
        };
        let text = repo.show(&at, file)?.with_context(|| format!("{} has no {file}", &made[..12]))?;
        let e = parse(&text)?
            .remove(&key)
            .unwrap_or_default()
            .into_iter()
            .find(|e| e.name == name)
            .with_context(|| format!("{} names {name}, which its {file} does not list", &made[..12]))?;
        // A name can move between sources; an id given names one of them.
        if want.as_ref().is_some_and(|w| w.id() != e.id()) {
            continue;
        }
        return Ok((inverse, Entry { added: today(), ..e }));
    }
    let of = id.map(|id| format!(" of {id}")).unwrap_or_default();
    let by = commit.map(|c| format!(" in {c}")).unwrap_or_default();
    bail!("no `fspec app` change{of}{by} on {key} to undo")
}

/// The spec as one commit has it, unpacked to try an edit on.
struct Tree {
    base: String,
    dir: PathBuf,
    spec_file: PathBuf,
    spec: Spec,
}

impl Tree {
    fn unpack(repo: &Repo, spec_path: &Path, base: &str, scratch: &Path) -> Result<Tree> {
        repo.unpack(base, scratch)?;
        let dir = scratch.join("tree").join(&repo.rel);
        let spec_file = dir.join(spec_path.file_name().context("spec has no file name")?);
        let spec = crate::bootstrap::evaluate(&spec_file)?;
        Ok(Tree { base: base.into(), dir, spec_file, spec })
    }

    fn list(&self, host: &str, account: &str, place: &Place) -> Result<List<'_>> {
        let file = place.file.as_str();
        let (path, _) = list_paths(&self.dir, file)?;
        if !path.exists() {
            bail!(
                "{} has no {file}; run `{}`, commit what it writes and add `apps` to host {host}'s modules",
                &self.base[..12],
                init_command(file)
            );
        }
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {file}"))?;
        let key = place.key(self.spec.host(host)?, account)?;
        Ok(List { tree: self, file: file.into(), path, key, host: host.into(), apps: parse(&text)?, text })
    }
}

struct List<'t> {
    tree: &'t Tree,
    file: String,
    path: PathBuf,
    text: String,
    apps: Apps,
    key: String,
    host: String,
}

impl List<'_> {
    fn own(&self) -> &[Entry] {
        self.apps.get(&self.key).map(Vec::as_slice).unwrap_or_default()
    }

    /// The spec with `apps` in the list's place, which stays there.
    fn with(&self, apps: &Apps) -> Result<Spec> {
        std::fs::write(&self.path, render(apps, &self.file)?)?;
        crate::bootstrap::evaluate(&self.tree.spec_file)
    }

    /// What `spec` declares on the host, with the lists that name what `e` could be.
    fn declarations<'a>(&self, spec: &'a Spec, e: &Entry) -> Result<Vec<Declaration<'a>>> {
        let mut all = declarations(spec, &self.host)?;
        for d in all.iter_mut().filter(|d| d.name == e.name || d.is(e)) {
            d.list = ask::listed(&self.tree.dir, &self.host, d)?.map(|(file, key, _)| (file, key));
        }
        Ok(all)
    }

    /// Makes `edit` of `e` in the tree, after making sure that it is one package that comes or goes,
    /// and returns that package as the spec declares it.
    fn edit(&self, e: &Entry, edit: Edit) -> Result<Pkg> {
        let before = &self.tree.spec;
        let new = edited(&self.apps, &self.file, &self.key, e, edit, &self.declarations(before, e)?)?;
        let listed = |id: &str| self.own().iter().find(|a| a.id() == id).cloned();
        let of = |without: &Spec, with: &Spec, e: &Entry| {
            contribution(without, with, &self.host, &self.key, e, &self.file).cloned()
        };
        if edit == Edit::Install {
            let after = self.with(&new).with_context(|| {
                format!(
                    "with {} in {} the spec does not evaluate; {} makes the package of it",
                    e.id(),
                    self.file,
                    module(&self.file)
                )
            })?;
            return of(before, &after, e);
        }
        let e = listed(&e.id()).context("the edit found it in the list")?;
        let gone = edited(&self.apps, &self.file, &self.key, &e, Edit::Uninstall, &[])?;
        let after = self.with(&gone)?;
        let p = of(&after, before, &e)?;
        if let Some(d) = self.declarations(&after, &e)?.iter().find(|d| d.reaches(&self.key) && d.is(&e)) {
            bail!(
                "{} is also declared as {} ({}){}, so what {} says does not decide it; take one of the two out",
                e.id(),
                d.name,
                d.id(&e),
                d.at(),
                self.file
            );
        }
        if edit == Edit::Update {
            self.restore()?;
        }
        Ok(p)
    }

    fn restore(&self) -> Result<()> {
        std::fs::write(&self.path, &self.text).with_context(|| format!("writing {}", self.file))
    }
}

/// The commit on the tree's base that makes the change: the list rewritten and, for an install, the
/// new package resolved into `fspec.lock`; for an update, that alone.
#[allow(clippy::too_many_arguments)]
fn prepare(
    paths: &Paths,
    repo: &Repo,
    tree: &Tree,
    host: &str,
    account: &str,
    place: &Place,
    change: &Change,
    scratch: &Path,
) -> Result<Made> {
    let list = tree.list(host, account, place)?;
    let (e, edit) = (&change.entry, change.edit);
    let p = list.edit(e, edit)?;
    if edit == Edit::Update {
        moves_alone(&p, host)?;
    }
    let mut files: Vec<(&str, PathBuf)> = Vec::new();
    if edit != Edit::Update {
        files.push((&list.file, list.path.clone()));
    }
    if edit != Edit::Uninstall {
        activity::step(|s| s.item = Some(format!("{} into fspec.lock", p.name)));
        let id = (p.name.clone(), p.source.to_string());
        let moved = resolve(paths, &tree.dir, &tree.spec_file, &[id], &change.approval)?;
        if edit == Edit::Update && !moved {
            bail!("fspec.lock already has the newest {} it can take; `fspec apply` brings this machine to it", p.name);
        }
        files.push(("fspec.lock", tree.dir.join("fspec.lock")));
    }
    activity::phase(Phase::Committing, None);
    activity::step(|s| s.item = Some("spec".into()));
    let message = format!("feat(apps): {} {} on {}", edit.verb(), e.name, list.key);
    let refs: Vec<(&str, &Path)> = files.iter().map(|(f, p)| (*f, p.as_path())).collect();
    let commit = repo.commit(&tree.base, &refs, &message, scratch)?;
    let scope = match Resource::Pkg(p).scope() {
        Scope::System => ScopeArg::System,
        Scope::User => ScopeArg::User,
    };
    Ok(Made { commit, message, scope, key: list.key, new: true })
}

/// Refuses to move one package of a pacman distribution's repos: the new build is made against the
/// libraries beside it there, which the machine then lacks.
fn moves_alone(p: &Pkg, host: &str) -> Result<()> {
    match &p.source {
        Source::Pacman(d) if d.file.is_none() => bail!(
            "{} moves with the rest of {host}'s distribution, which `fspec app upgrade` upgrades whole; pacman \
             supports no upgrade of one package",
            p.name
        ),
        _ => Ok(()),
    }
}

/// Resolves the packages of `ids`, name and source, into the unpacked tree's lock, whose other
/// entries stay, and returns whether it changed.
fn resolve(paths: &Paths, dir: &Path, spec_file: &Path, ids: &[(String, String)], approval: &Approval) -> Result<bool> {
    let lock_path = dir.join("fspec.lock");
    let old = Lock::load(&lock_path)?;
    let kept = |(name, source): &(String, String)| old.pkg(name, source).is_some();
    if matches!(approval, Approval::Locked) && ids.iter().all(|id| id.1.starts_with("aur:") && kept(id)) {
        return Ok(false);
    }
    let result = aur::reviewed(paths, dir, spec_file, ids, approval, &old)?;
    let names: Vec<&str> = ids.iter().map(|(name, _)| name.as_str()).collect();
    if !result.errors.is_empty() {
        bail!("resolving {}: {}", names.join(", "), result.errors.join("; "));
    }
    if result.lock != old {
        result.lock.save_over(&old, &lock_path)?;
    }
    Ok(ids.iter().any(|(name, source)| result.lock.pkg(name, source) != old.pkg(name, source)))
}

/// [`fspec_sources::update::exact`] on an unpacked tree, whose `gh:` loads stay at their commits.
fn exact(
    paths: &Paths,
    dir: &Path,
    spec_file: &Path,
    ids: &[(String, String)],
    old: &Lock,
    pins: Option<std::collections::BTreeMap<String, String>>,
    ask: fspec_sources::aur::Ask,
) -> Result<fspec_sources::update::Update> {
    let (fetch, runner) = (fspec_core::fetch::LiveFetch::new(), LiveRunner);
    let spec = fspec_eval::evaluate_resolving(spec_file, &runner, &fetch, &old.loads, true)?;
    let sources = fspec_sources::Cx::new(&fetch, &runner)
        .with_spec_dir(dir)
        .with_catalog(crate::search::catalog(paths, true))
        .with_aur_pins(pins)
        .with_aur_ask(ask);
    fspec_sources::update::exact(&spec.hosts, old, ids, &sources)
}

/// What Homebrew holds because someone asked for it: every formula installed on request, which
/// leaves out what was pulled in only as a dependency (but not one also asked for by name), and
/// every cask, tap-qualified where they come from a tap.
pub fn brew_installed(runner: &dyn Runner, today: &str) -> Result<Vec<Entry>> {
    #[derive(Deserialize)]
    struct Inventory {
        formulae: Vec<Formula>,
        casks: Vec<Cask>,
    }
    #[derive(Deserialize)]
    struct Formula {
        full_name: String,
        installed: Vec<Keg>,
    }
    #[derive(Deserialize)]
    struct Keg {
        #[serde(default)]
        installed_on_request: bool,
    }
    #[derive(Deserialize)]
    struct Cask {
        full_token: String,
    }
    let out = runner.check(&Cmd::new("brew").args(["info", "--json=v2", "--installed"]))?;
    let inv: Inventory = serde_json::from_str(&out.stdout).context("reading `brew info --json=v2 --installed`")?;
    let formulae = inv.formulae.into_iter().filter(|f| f.installed.iter().any(|k| k.installed_on_request));
    formulae
        .map(|f| entry(&format!("brew:{}", f.full_name), today))
        .chain(inv.casks.into_iter().map(|c| entry(&format!("cask:{}", c.full_token), today)))
        .collect()
}

/// The `installed` entries no package on the host installs (`anywhere`, matched by what it
/// installs) and whose name is free among the packages `there` it would join and `listed`; and,
/// apart, the ones left out only because another package already has their name.
pub fn missing(installed: Vec<Entry>, anywhere: &[&Pkg], there: &[&Pkg], listed: &[Entry]) -> (Vec<Entry>, Vec<Entry>) {
    let (mut out, mut clashes): (Vec<Entry>, Vec<Entry>) = (Vec::new(), Vec::new());
    for e in installed {
        if anywhere.iter().any(|p| same(p, &e.source, &e.reference)) || listed.iter().any(|a| a.id() == e.id()) {
            continue;
        }
        match there.iter().any(|p| p.name == e.name) || listed.iter().chain(&out).any(|a| a.name == e.name) {
            true => clashes.push(e),
            false => out.push(e),
        }
    }
    (out, clashes)
}

/// The packages a capture into `key` must not share a name with: those of the list, and with
/// `brew_user` every system-scope package on the host, since its brew packages join that scope.
fn taken<'a>(h: &'a Host, key: &str) -> Vec<&'a Pkg> {
    let mut all: Vec<&Pkg> = pkgs(h, key).collect();
    if h.brew_user.is_some() {
        all.extend(host_pkgs(h).into_iter().filter(|p| Resource::Pkg((*p).clone()).scope() == Scope::System));
    }
    all
}

fn skipped(clashes: &[Entry], host: &str) {
    for e in clashes {
        eprintln!("fspec: skipped {}: another package on {host} is already named {}", e.id(), e.name);
    }
}

/// `fspec capture`: what Homebrew installed by hand on this Mac, added to the caller's list in
/// apps.star, committed and pushed. Nothing on the machine changes; the next apply finds the
/// packages already there.
pub fn capture(paths: &Paths, spec_path: &Path, dry_run: bool) -> Result<()> {
    let host = local_hostname();
    let spec = crate::bootstrap::evaluate(spec_path)?;
    let h = spec.host(&host)?;
    if !h.platform.ends_with("-darwin") {
        bail!("fspec capture reads what Homebrew installed, so it runs on macOS; host {host} is {}", h.platform);
    }
    let key = list_key(h, &account(paths)?);
    let installed = brew_installed(&LiveRunner, &today())?;
    let spec_dir = spec_path.parent().context("spec has no parent directory")?;
    if dry_run {
        let apps = read_list(spec_dir, APPS)?.unwrap_or_default();
        let listed = apps.get(&key).map(Vec::as_slice).unwrap_or_default();
        let (new, clashes) = missing(installed, &host_pkgs(h), &taken(h, &key), listed);
        skipped(&clashes, &host);
        for e in &new {
            println!("{}  {}", e.id(), e.name);
        }
        println!("{} to capture into {key}'s apps", new.len());
        return Ok(());
    }
    let repo = Repo::find(spec_dir)?;
    let spec_name = spec_path.file_name().context("spec has no file name")?;
    land::recover(paths, spec_path, &host, &repo)?;
    for tries in 1..=4 {
        let base = repo.base(&host)?;
        if tries == 1 {
            repo.sync(&base)?;
        }
        let scratch = tempfile::tempdir()?;
        let text = repo.show(&base, APPS)?.with_context(|| {
            format!("{} has no {}; run `fspec app init` and commit what it writes", &base[..12], repo.path(APPS))
        })?;
        let mut apps = parse(&text)?;
        repo.unpack(&base, scratch.path())?;
        let dir = scratch.path().join("tree").join(&repo.rel);
        list_paths(&dir, APPS)?;
        let spec_file = dir.join(spec_name);
        let before = crate::bootstrap::evaluate(&spec_file)?;
        let h = before.host(&host)?;
        let list = apps.entry(key.clone()).or_default();
        let (new, clashes) = missing(installed.clone(), &host_pkgs(h), &taken(h, &key), list);
        skipped(&clashes, &host);
        if new.is_empty() {
            println!("nothing to capture: the spec already has everything Homebrew installed on request");
            return Ok(());
        }
        let names: Vec<String> = new.iter().map(|e| e.name.clone()).collect();
        list.extend(new);
        list.sort_by(|a, b| a.name.cmp(&b.name));
        std::fs::write(dir.join(APPS), render(&apps, APPS)?)?;
        let after = crate::bootstrap::evaluate(&spec_file)?;
        let ids: Vec<(String, String)> = pkgs(after.host(&host)?, &key)
            .filter(|p| names.contains(&p.name))
            .map(|p| (p.name.clone(), p.source.to_string()))
            .collect();
        if names.iter().any(|n| !ids.iter().any(|(name, _)| name == n)) {
            bail!("{key}'s modules do not load {}; add `apps` to them so its {APPS} entries reach it", module(APPS));
        }
        resolve(paths, &dir, &spec_file, &ids, &Approval::None)?;
        let message = format!("feat(apps): capture {} apps on {key}", names.len());
        let files = [(APPS, dir.join(APPS)), ("fspec.lock", dir.join("fspec.lock"))];
        let refs: Vec<(&str, &Path)> = files.iter().map(|(f, p)| (*f, p.as_path())).collect();
        let commit = repo.commit(&base, &refs, &message, scratch.path())?;
        match repo.push(&commit)? {
            Pushed::Done => {
                let _ = LiveRunner.run(&git(&repo.top).args(["update-ref", "-d", &pending_ref(&host)]));
                repo.catch_up(&commit);
            }
            Pushed::Rejected => continue,
            Pushed::Offline(why) => {
                LiveRunner.check(&git(&repo.top).args(["update-ref", &pending_ref(&host), &commit]))?;
                eprintln!(
                    "fspec: pushing failed, so {} keeps the commit and the next `fspec app` pushes it: {why}",
                    pending_ref(&host)
                );
            }
        }
        println!("{message} {}: {}", &commit[..12], names.join(", "));
        return Ok(());
    }
    bail!("{}/{} kept moving; nothing was captured", repo.remote, repo.branch)
}

/// Start the change in a session of its own and return once it is on the operation stream. The
/// child stays in this process's cgroup, and so in its login session, which is where polkit
/// looks for the agent that answers a pkexec prompt.
fn detach(spec_path: &Path, words: &[&str]) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis() as u64;
    let op = format!("{started:x}-{}", std::process::id());
    let dir = fspec_core::activity::dir();
    let mut c = std::process::Command::new(std::env::current_exe()?);
    c.arg("--spec").arg(spec_path).arg("app").args(words).args(["--op", &op]);
    let what = words.iter().take(2).copied().collect::<Vec<_>>().join(" ");
    // A file rather than a pipe: the child outlives this process and must not write to a closed end.
    let mut said = tempfile::tempfile()?;
    c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(said.try_clone()?);
    // SAFETY: setsid is async-signal-safe and touches no memory of the parent.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = c.spawn().context("starting fspec app in the background")?;
    let sock = dir.join(format!("{op}.sock"));
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while std::time::Instant::now() < until {
        if sock.exists() {
            println!("{}", serde_json::json!({ "op": op, "dir": dir, "socket": sock }));
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            bail!("fspec app {what} ended before it published on the operation stream: {}", why(&mut said, status)?);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    bail!("fspec app {what} did not publish on the operation stream within 20s")
}

/// The reason a child gave on stderr, or how it exited when it gave none.
fn why(said: &mut std::fs::File, status: std::process::ExitStatus) -> Result<String> {
    use std::io::{Read, Seek};
    said.rewind()?;
    let mut bytes = Vec::new();
    said.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim();
    let text = text.strip_prefix("Error: ").unwrap_or(text);
    Ok(if text.is_empty() { status.to_string() } else { text.to_owned() })
}

#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct Owner {
    pub path: String,
    /// `<source>:<ref>`, what `fspec app uninstall` takes.
    pub id: Option<String>,
    /// The `pkg(...)` name when the spec declares it.
    pub pkg: Option<String>,
    pub source: Option<String>,
    /// Who installed it: `spec`, `flatpak` or `distro`.
    pub owner: Option<&'static str>,
    /// In a list of this host's, so `fspec app uninstall` takes it out.
    pub removable: bool,
    /// The file the spec has it in: the list's, when it comes from one.
    pub file: Option<String>,
    /// The key of that list.
    pub list: Option<String>,
}

/// The desktop file a bare id names, from the XDG data directories in order.
fn desktop_file(paths: &Paths, id: &str) -> Option<PathBuf> {
    let file = if id.ends_with(".desktop") { id.to_string() } else { format!("{id}.desktop") };
    let home = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| paths.home.join(".local/share"));
    let dirs = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    std::iter::once(home)
        .chain([paths.home.join(".local/share/flatpak/exports/share"), "/var/lib/flatpak/exports/share".into()])
        .chain(dirs.split(':').filter(|d| !d.is_empty()).map(PathBuf::from))
        .map(|d| d.join("applications").join(&file))
        .find(|p| p.exists())
}

/// The native package behind `path`: a Flatpak export's app id, or the distro package that owns
/// the file.
fn native(runner: &dyn Runner, path: &Path, distro: &str) -> Result<Option<(String, String)>> {
    let s = path.display().to_string();
    if s.contains("/exports/share/applications/") {
        let stem = path.file_stem().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        return Ok(Some(("flatpak".into(), stem)));
    }
    let (manager, cmd) = match distro_manager(distro) {
        Some(m @ ("zypper" | "dnf")) => (m, Cmd::new("rpm").args(["-qf", "--qf", "%{NAME}\\n"]).arg(&s)),
        Some("pacman") => ("pacman", Cmd::new("pacman").args(["-Qoq"]).arg(&s)),
        Some("apt") => ("apt", Cmd::new("dpkg").arg("-S").arg(&s)),
        _ => return Ok(None),
    };
    let out = runner.run(&cmd)?;
    let name = out.stdout.lines().next().unwrap_or("").trim();
    let name = if manager == "apt" { name.split(':').next().unwrap_or("") } else { name };
    Ok((out.status == 0 && !name.is_empty()).then(|| (manager.to_string(), name.to_string())))
}

/// `store/<dir>` for a file inside a store package under `root` (`/opt/fspec`, or the user store
/// `~/.local/share/fspec`), however many links lead there: the key a package's state record
/// keeps its store path under.
pub fn store_dir(target: &Path, root: &Path) -> Option<String> {
    let real = std::fs::canonicalize(target).ok()?;
    let root = std::fs::canonicalize(root).ok()?;
    let dir = real.strip_prefix(root.join("store")).ok()?.components().next()?;
    Some(format!("store/{}", dir.as_os_str().to_string_lossy()))
}

/// The `mac(...)` package whose atoll install wrote the desktop file at `path`, as its record
/// names it.
pub fn mac_owner<'a>(state: &'a State, path: &Path) -> Option<&'a Pkg> {
    let real = std::fs::canonicalize(path).ok();
    let same = |d: &str| Path::new(d) == path || real.is_some() && std::fs::canonicalize(d).ok() == real;
    state.entries.values().find_map(|e| match &e.resource {
        Resource::Pkg(p @ Pkg { source: Source::Mac { .. }, .. })
            if e.record.get("desktop").and_then(|v| v.as_str()).is_some_and(same) =>
        {
            Some(p)
        }
        _ => None,
    })
}

pub fn owner(paths: &Paths, spec_path: &Path, file: &str, target: &str) -> Result<Owner> {
    let path = match target.contains('/') {
        true => PathBuf::from(target),
        false => {
            desktop_file(paths, target).with_context(|| format!("no desktop file {target} in the data directories"))?
        }
    };
    list_paths(spec_path.parent().context("spec has no parent directory")?, file)?;
    let mut o = Owner {
        path: path.display().to_string(),
        id: None,
        pkg: None,
        source: None,
        owner: None,
        removable: false,
        file: None,
        list: None,
    };
    let states: Vec<(Scope, State)> = [Scope::System, Scope::User]
        .into_iter()
        .map(|scope| (scope, State::load(&state_dir(paths, scope).join("state.json")).unwrap_or_default()))
        .collect();
    let spec_pkg = |p: &Pkg, o: &mut Owner| {
        o.pkg = Some(p.name.clone());
        o.owner = Some("spec");
        match ask::holder(paths, spec_path, file, p) {
            Ok(held) => {
                if let Some(e) = held.entry {
                    o.id = Some(e.id());
                    o.source = Some(e.source);
                }
                (o.removable, o.file, o.list) = (held.removable, held.file, held.list);
            }
            Err(e) => eprintln!("fspec: where the spec has {} is not known: {e:#}", p.name),
        }
    };
    let roots = [(Scope::System, paths.system("/opt/fspec")), (Scope::User, paths.home.join(".local/share/fspec"))];
    for (scope, root) in &roots {
        let Some(dir) = store_dir(&path, root) else { continue };
        let state = &states.iter().find(|(s, _)| s == scope).expect("both scopes loaded").1;
        let found = state.entries.values().find_map(|e| match &e.resource {
            Resource::Pkg(p) if e.record.get("store").and_then(|v| v.as_str()) == Some(dir.as_str()) => Some(p),
            _ => None,
        });
        if let Some(p) = found {
            o.id = Some(p.source.to_string());
            o.source = p.source.to_string().split(':').next().map(str::to_string);
            spec_pkg(p, &mut o);
        }
        return Ok(o);
    }
    let user = &states.iter().find(|(s, _)| *s == Scope::User).expect("both scopes loaded").1;
    if let Some(p) = mac_owner(user, &path) {
        o.id = Some(p.source.to_string());
        o.source = Some("mac".into());
        spec_pkg(p, &mut o);
        return Ok(o);
    }
    let (_, distro) = fspec_core::facts::Facts::probe_local();
    let Some((source, reference)) = native(&LiveRunner, &path, &distro)? else { return Ok(o) };
    o.id = Some(format!("{source}:{reference}"));
    o.source = Some(source.clone());
    o.owner = Some(if source == "flatpak" { "flatpak" } else { "distro" });
    let declared = states.iter().find_map(|(_, state)| {
        state.entries.values().find_map(|e| match &e.resource {
            Resource::Pkg(p) if same(p, &source, &reference) => Some(p),
            _ => None,
        })
    });
    if let Some(p) = declared {
        spec_pkg(p, &mut o);
    }
    Ok(o)
}

/// Whether the system scope can be changed with no prompt, from a terminal, or only through
/// polkit.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Escalate {
    Sudo,
    Pkexec,
}

/// `sudo` when it needs no password or there is a terminal to ask in; with neither, `pkexec`,
/// whose prompt is the session's polkit agent's.
pub fn escalation(sudo_without_password: bool, terminal: bool, has_pkexec: bool) -> Escalate {
    match (sudo_without_password, terminal, has_pkexec) {
        (true, _, _) | (false, true, _) | (false, false, false) => Escalate::Sudo,
        (false, false, true) => Escalate::Pkexec,
    }
}

pub fn escalate() -> Escalate {
    let quiet = |c: &mut std::process::Command| {
        c.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    let sudo = quiet(std::process::Command::new("sudo").args(["-n", "true"]));
    let pkexec =
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|d| d.join("pkexec").is_file());
    escalation(sudo, std::io::stdin().is_terminal(), pkexec)
}

/// `/usr/libexec/fspec/fspec` when a spec declares it and `/opt/fspec/current/bin/fspec` is the
/// running binary: the file the polkit action `dev.formalsnake.fspec.system-scope` names. pkexec
/// matches that path after resolving links, so neither the link nor the store path it reaches
/// could be named.
pub fn stable_exe(exe: PathBuf) -> PathBuf {
    match (std::fs::canonicalize(CURRENT_EXE), std::fs::canonicalize(&exe)) {
        (Ok(a), Ok(b)) if a == b && Path::new(PKEXEC_EXE).is_file() => PKEXEC_EXE.into(),
        _ => exe,
    }
}

const CURRENT_EXE: &str = "/opt/fspec/current/bin/fspec";
pub const PKEXEC_EXE: &str = "/usr/libexec/fspec/fspec";

/// What a pkexec exit status means, by pkexec(1).
pub fn pkexec_failure(status: i32) -> Option<&'static str> {
    match status {
        126 => Some("authorisation cancelled; nothing in the system scope changed"),
        127 => Some("not authorised to change system software (no polkit agent answered, or the password was refused)"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use fspec_core::runner::{Output, RecordingRunner};

    use super::*;

    /// A spec in a directory of its own, with the module that reads `apps.star`.
    pub(super) struct Sample(tempfile::TempDir);

    impl Sample {
        pub(super) fn new(files: &[(&str, &str)]) -> Sample {
            let s = Sample(tempfile::tempdir().unwrap());
            init(s.0.path(), APPS).unwrap();
            files.iter().for_each(|(path, text)| s.write(path, text));
            s
        }

        pub(super) fn dir(&self) -> &Path {
            self.0.path()
        }

        pub(super) fn write(&self, path: &str, text: &str) {
            let path = self.0.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        pub(super) fn list(&self, file: &str, lists: &[(&str, &[&str])]) {
            let entries = |ids: &[&str]| ids.iter().map(|id| e(id)).collect();
            let apps = lists.iter().map(|(key, ids)| (key.to_string(), entries(ids))).collect();
            self.write(file, &render(&apps, file).unwrap());
        }

        pub(super) fn tree(&self) -> Tree {
            let dir = self.0.path().to_path_buf();
            let spec_file = dir.join("spec.star");
            let spec = fspec_eval::evaluate(&spec_file).unwrap();
            Tree { base: "0".repeat(40), dir, spec_file, spec }
        }

        /// Commits what is there and gives it an upstream in `root`.
        pub(super) fn publish(&self, root: &Path) {
            let sh = |args: &[&str]| {
                let who = ["-c", "user.name=t", "-c", "user.email=t@t"];
                LiveRunner.check(&git(self.dir()).args(who).args(args.iter().copied())).unwrap();
            };
            let (here, origin) = (self.dir().display().to_string(), root.display().to_string());
            sh(&["init", "-q", "-b", "main"]);
            sh(&["add", "-A"]);
            sh(&["commit", "-q", "-m", "feat(apps): install btop on desk"]);
            sh(&["clone", "-q", "--bare", &here, &origin]);
            sh(&["remote", "add", "origin", &origin]);
            sh(&["fetch", "-q"]);
            sh(&["branch", "-q", "-u", "origin/main"]);
        }

        /// What `edit` of `id` in the machine's list of `desk` makes of it.
        fn edit(&self, id: &str, edit: Edit) -> Result<Pkg> {
            let tree = self.tree();
            tree.list("desk", "ana", &place(&["--for", "machine"]).unwrap())?.edit(&e(id), edit)
        }

        fn refused(&self, id: &str, edit: Edit) -> String {
            format!("{:#}", self.edit(id, edit).unwrap_err())
        }
    }

    const LOADED: &str = r#"load("//modules/apps.star", "apps")
hosts = [host("desk", platform = "x86_64-linux", system = arch(), modules = [apps],
              users = [user("ana", admin = True, modules = [apps])]),
         host("den", platform = "x86_64-linux", system = arch(), modules = [apps],
              users = [user("ana", admin = True, modules = [apps])])]
"#;

    #[test]
    fn an_edit_is_one_package_that_comes_or_goes_on_that_host() {
        let s = Sample::new(&[("spec.star", LOADED)]);
        s.list(APPS, &[("den", &["pacman:btop"]), ("desk", &["pacman:btop"])]);
        let p = s.edit("aur:yay", Edit::Install).unwrap();
        assert_eq!((p.name.as_str(), p.source.to_string().as_str()), ("yay", "aur:yay"));
        s.list(APPS, &[("den", &["pacman:btop"]), ("desk", &["pacman:btop"])]);
        let text = std::fs::read_to_string(s.0.path().join(APPS)).unwrap();
        assert_eq!(s.edit("pacman:btop", Edit::Update).unwrap().name, "btop");
        assert_eq!(std::fs::read_to_string(s.0.path().join(APPS)).unwrap(), text, "an update leaves the list");
        assert_eq!(s.edit("pacman:btop", Edit::Uninstall).unwrap().name, "btop");
        assert_eq!(s.tree().list("desk", "ana", &place(&["--for", "machine"]).unwrap()).unwrap().own().len(), 0);
    }

    #[test]
    fn a_package_of_pacmans_repos_moves_only_with_the_whole_distribution() {
        let of = |source: serde_json::Value| -> Pkg {
            serde_json::from_value(serde_json::json!({"name": "btop", "source": source})).unwrap()
        };
        let err = moves_alone(&of(serde_json::json!({"kind": "pacman"})), "desk").unwrap_err().to_string();
        assert!(err.contains("fspec app upgrade"), "{err}");
        let file = serde_json::json!({"kind": "url", "url": "https://x/btop.pkg.tar.zst"});
        for other in [
            serde_json::json!({"kind": "pacman", "file": file}),
            serde_json::json!({"kind": "aur", "name": "btop"}),
            serde_json::json!({"kind": "zypper"}),
        ] {
            moves_alone(&of(other), "desk").unwrap();
        }
    }

    #[test]
    fn every_command_refuses_a_list_behind_a_link() {
        let real = Sample::new(&[("spec.star", LOADED)]);
        real.list("hosts/apps.star", &[("desk", &["pacman:btop"])]);
        real.write("modules/hosts/apps.star", &module_text("hosts/apps.star"));
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::new(root.path().to_path_buf(), root.path().join("home/ana"));
        let link = |from: &Path, to: &str, s: &Sample| {
            let at = s.dir().join(to);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(from, at).unwrap();
        };
        // The directory the list is in, the list itself, and the module that reads it.
        let parent = Sample::new(&[("spec.star", LOADED)]);
        link(&real.dir().join("hosts"), "hosts", &parent);
        let list = Sample::new(&[("spec.star", LOADED)]);
        link(&real.dir().join("hosts/apps.star"), "hosts/apps.star", &list);
        let reads = Sample::new(&[("spec.star", LOADED)]);
        reads.list("hosts/apps.star", &[]);
        link(&real.dir().join("modules/hosts/apps.star"), "modules/hosts/apps.star", &reads);
        for (i, s) in [&parent, &list, &reads].into_iter().enumerate() {
            s.publish(&root.path().join(format!("origin-{i}")));
            let spec = s.dir().join("spec.star");
            let there = ["--file", "hosts/apps.star", "--for", "machine", "--host", "desk"];
            for args in [
                &["list"][..],
                &["install", "npm:cowsay"],
                &["uninstall", "pacman:btop"],
                &["update", "pacman:btop"],
                &["undo"],
                &["review", "aur:yay"],
                &["owner", "/usr/bin/true"],
                &["init"],
            ] {
                let of = match args[0] {
                    "owner" | "init" => &there[..2],
                    _ => &there,
                };
                let cmd = command(&[args, of].concat()).unwrap_or_else(|e| panic!("{args:?}: {e}"));
                let err = format!("{:#}", run(&paths, &spec, &cmd).expect_err(args[0]));
                assert!(err.contains("is a symlink"), "{args:?}: {err}");
            }
            // These two answer with the reason instead.
            let said = ask::refusal(&paths, &spec, "desk", &place(&there[..4]).unwrap());
            assert!(said.iter().all(|why| why.contains("is a symlink")), "{said:?}");
        }
    }

    #[test]
    fn a_list_the_host_does_not_load_or_reads_wrongly_keeps_its_entries() {
        let loose = LOADED.replacen("modules = [apps],", "modules = [],", 1);
        let s = Sample::new(&[("spec.star", &loose)]);
        s.list(APPS, &[("desk", &["pacman:btop"])]);
        for (id, edit) in
            [("pacman:btop", Edit::Uninstall), ("pacman:btop", Edit::Update), ("pacman:jq", Edit::Install)]
        {
            s.list(APPS, &[("desk", &["pacman:btop"])]);
            let err = s.refused(id, edit);
            assert!(err.contains("does not load modules/apps.star"), "{edit:?}: {err}");
        }
        // One module that gives every host the entries of one.
        let s = Sample::new(&[("spec.star", LOADED)]);
        s.write(
            "modules/apps.star",
            &module_text(APPS).replace(
                "key = host.name if host.user == None else host.name + \"/\" + host.user.name",
                "key = \"desk\"",
            ),
        );
        let err = s.refused("npm:cowsay", Edit::Install);
        assert!(err.contains("changes more of the spec"), "{err}");
    }

    #[test]
    fn a_module_that_knows_no_remote_does_not_get_one() {
        let s = Sample::new(&[("spec.star", LOADED)]);
        let p = s.edit("flatpak:lady:org.ladybird.Ladybird/x86_64/beta", Edit::Install).unwrap();
        let Source::Flatpak { id, remote, .. } = &p.source else { panic!("{p:?}") };
        assert_eq!((id.as_deref(), remote.as_str()), (Some("org.ladybird.Ladybird/x86_64/beta"), "lady"));

        let s = Sample::new(&[("spec.star", LOADED)]);
        let old = r#"flatpak(r, remote = a.get("remote", "flathub"), repo = a.get("repo"))"#;
        assert!(module_text(APPS).contains(old));
        s.write("modules/apps.star", &module_text(APPS).replace(old, "flatpak(r)"));
        assert_eq!(s.edit("flatpak:org.mozilla.firefox", Edit::Install).unwrap().name, "org.mozilla.firefox");
        s.list(APPS, &[]);
        let err = s.refused("flatpak:lady:org.ladybird.Ladybird", Edit::Install);
        assert!(err.contains("modules/apps.star declares") && err.contains("does not know this kind"), "{err}");
    }

    #[test]
    fn a_package_someone_else_declares_too_is_not_this_lists_to_take() {
        let s = Sample::new(&[("spec.star", LOADED)]);
        s.list(APPS, &[("desk/ana", &["pacman:btop"])]);
        let err = s.refused("pacman:btop", Edit::Install);
        assert!(err.contains("already declares btop"), "pacman installs ana's for the machine: {err}");
        assert!(s.refused("aur:btop", Edit::Install).contains("already declares btop"));

        s.list(APPS, &[("desk", &["pacman:btop"]), ("desk/ana", &["pacman:btop"])]);
        for edit in [Edit::Uninstall, Edit::Update] {
            s.list(APPS, &[("desk", &["pacman:btop"]), ("desk/ana", &["pacman:btop"])]);
            let err = s.refused("pacman:btop", edit);
            assert!(err.contains("also declared as btop"), "{err}");
        }
    }

    #[test]
    fn a_list_behind_a_link_is_refused_and_init_overwrites_nothing() {
        let s = Sample::new(&[("spec.star", LOADED)]);
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), s.0.path().join("hosts")).unwrap();
        let err = init(s.0.path(), "hosts/desk.star").unwrap_err().to_string();
        assert!(err.contains("is a symlink"), "{err}");
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        std::fs::rename(s.0.path().join(APPS), outside.path().join(APPS)).unwrap();
        std::os::unix::fs::symlink(outside.path().join(APPS), s.0.path().join(APPS)).unwrap();
        assert!(s.refused("pacman:btop", Edit::Install).contains("is a symlink"));
        std::fs::remove_file(s.0.path().join("modules/apps.star")).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", s.0.path().join("modules/apps.star")).unwrap();
        assert!(init(s.0.path(), APPS).is_err());
        s.write("mine.star", "x = 1\n");
        assert!(init(s.0.path(), "mine.star").unwrap_err().to_string().contains("is no list of apps"));
    }

    /// What each manager reads in a package's place besides one name.
    #[test]
    fn an_id_is_one_package_and_nothing_else_its_manager_reads() {
        for good in [
            "apt:g++",
            "apt:libstdc++6",
            "zypper:libboost_1.75-devel",
            "dnf:gtk4",
            "pacman:libc++",
            "aur:visual-studio-code-bin",
            "npm:@anthropic-ai/claude-code",
            "npm:cowsay",
            "cargo:cargo-nextest",
            "github:cli/cli",
            "aqua:BurntSushi/ripgrep",
            "brew:gcc@14",
            "brew:owner/tap/name",
            "cask:visual-studio-code",
        ] {
            assert_eq!(entry(good, "d").unwrap().id(), good);
        }
        for bad in [
            "apt:foo-",
            "apt:foo+all*",
            "apt:foo=1",
            "apt:foo/testing",
            "apt:foo:i386",
            "apt:~nfoo",
            "zypper:!foo",
            "zypper:-foo",
            "zypper:foo>=2",
            "zypper:lib*",
            "zypper:pattern:kde",
            "dnf:@kde-desktop",
            "dnf:foo,bar",
            "dnf:/usr/bin/foo",
            "dnf:foo(x86-64)",
            "pacman:core/foo",
            "pacman:foo>1",
            "pacman:^foo",
            "aur:../foo",
            "npm:foo@latest",
            "npm:@foo",
            "npm:a/b",
            "npm:git+https://x.org/a",
            "cargo:--git",
            "brew:a/b",
            "brew:./foo.rb",
            "cask:https://x.org/a.rb",
            "github:a/../b",
        ] {
            assert!(entry(bad, "d").is_err(), "{bad}");
        }
    }

    #[test]
    fn a_flatpak_id_names_its_remote_and_ref() {
        for (id, remote, reference, back) in [
            ("flatpak:org.mozilla.firefox", None, "org.mozilla.firefox", "flatpak:org.mozilla.firefox"),
            ("flatpak:flathub:org.a.B", None, "org.a.B", "flatpak:org.a.B"),
            ("flatpak:app/org.a.B/x86_64/stable", None, "org.a.B/x86_64/stable", "flatpak:org.a.B/x86_64/stable"),
            ("flatpak:gnome-nightly:org.a.B", Some("gnome-nightly"), "org.a.B", "flatpak:gnome-nightly:org.a.B"),
        ] {
            let e = e(id);
            assert_eq!((e.remote.as_deref(), e.reference.as_str(), e.id().as_str()), (remote, reference, back));
            assert!(e.name.starts_with("org.") && !e.name.contains('/'), "{}", e.name);
        }
        for bad in ["flatpak:org.a.B/x86_64", "flatpak:-x:org.a.B", "flatpak:org.a.B/../stable", "aur:-S", "aur:a/b"] {
            assert!(entry(bad, "d").is_err(), "{bad}");
        }
        let repo = Some("https://x.org/a.flatpakrepo");
        assert_eq!(wanted("flatpak:x:org.a.B", repo, "d").unwrap().repo.as_deref(), repo);
        assert!(wanted("flatpak:org.a.B", repo, "d").is_err(), "Flathub's is known");
        assert!(wanted("flatpak:x:org.a.B", Some("http://x.org/a"), "d").is_err());
        assert!(wanted("npm:x", repo, "d").is_err());
    }

    /// Whose list it is decides who can change it, not where it installs.
    #[test]
    fn a_users_list_is_of_one_host_and_its_system_packages_reach_every_account_there() {
        let s = Sample::new(&[("spec.star", LOADED)]);
        s.list(APPS, &[("desk/ana", &["pacman:btop", "flatpak:org.a.B"]), ("den/ana", &["pacman:jq"])]);
        let spec = s.tree().spec;
        let names = |host: &str, account: &str| {
            let desired = spec.host(host).unwrap().desired_for(account);
            let names = desired.into_iter().filter_map(|d| match d.resource {
                Resource::Pkg(p) if p.name != "fspec" => Some(p.name),
                _ => None,
            });
            names.collect::<Vec<_>>()
        };
        assert_eq!(names("desk", "ana"), ["btop", "org.a.B"]);
        assert_eq!(names("desk", "ben"), ["btop", "org.a.B"], "pacman and Flatpak install for the machine");
        assert_eq!(names("den", "ana"), ["jq"], "ana's list on another host is another list");
    }

    pub(super) fn e(id: &str) -> Entry {
        entry(id, "2026-10-30").unwrap()
    }

    #[test]
    fn a_child_that_ends_early_says_why() {
        use std::io::Write;
        use std::os::unix::process::ExitStatusExt;
        let failed = std::process::ExitStatus::from_raw(1 << 8);
        let mut said = tempfile::tempfile().unwrap();
        assert_eq!(why(&mut said, failed).unwrap(), "exit status: 1");
        said.write_all(b"Error: the branch has no upstream\n").unwrap();
        assert_eq!(why(&mut said, failed).unwrap(), "the branch has no upstream");
    }

    fn flatpak_pkg(name: &str, id: Option<&str>) -> Pkg {
        serde_json::from_value(serde_json::json!({
            "name": name, "source": {"kind": "flatpak", "id": id, "remote": "flathub"}
        }))
        .unwrap()
    }

    #[test]
    fn a_search_id_becomes_an_entry_named_as_the_spec_would_name_it() {
        assert_eq!(e("flatpak:org.mozilla.firefox").name, "org.mozilla.firefox");
        assert_eq!(e("npm:@scope/cowsay").name, "cowsay");
        assert_eq!(e("zypper:btop").name, "btop");
        assert_eq!(e("zypper:btop").id(), "zypper:btop");
        assert!(entry("btop", "d").unwrap_err().to_string().contains("not a search id"));
        assert!(entry("flatpak:firefox", "d").is_err());
        assert!(entry("nix:hello", "d").is_err());
        assert!(entry("zypper:a b", "d").is_err());
    }

    #[test]
    fn apps_star_reads_back_what_it_writes_and_is_valid_starlark() {
        let mut apps = Apps::new();
        apps.insert("e1504g".into(), vec![e("flatpak:org.mozilla.firefox"), e("zypper:btop")]);
        let text = render(&apps, APPS).unwrap();
        assert!(text.starts_with("# Written by `fspec app install`"));
        assert_eq!(parse(&text).unwrap(), apps);
        assert!(parse("APPS = {}\n").unwrap().is_empty());
        assert!(parse("x = 1").is_err());
    }

    #[test]
    fn the_module_turns_entries_into_packages_for_its_own_host_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut apps = Apps::new();
        apps.insert("a".into(), vec![e("flatpak:org.mozilla.firefox"), e("zypper:btop"), e("npm:cowsay")]);
        apps.insert("b".into(), vec![e("cargo:xh")]);
        std::fs::write(dir.path().join(APPS), render(&apps, APPS).unwrap()).unwrap();
        std::fs::create_dir(dir.path().join("modules")).unwrap();
        std::fs::write(dir.path().join(module(APPS)), module_text(APPS)).unwrap();
        std::fs::write(
            dir.path().join("spec.star"),
            "load(\"//modules/apps.star\", \"apps\")\n\
             hosts = [host(name = \"a\", platform = \"x86_64-linux\", system = tumbleweed(), modules = [apps]), \
             host(name = \"b\", platform = \"x86_64-linux\", system = tumbleweed(), modules = [apps]), \
             host(name = \"c\", platform = \"x86_64-linux\", system = tumbleweed())]\n",
        )
        .unwrap();
        let spec = fspec_eval::evaluate(&dir.path().join("spec.star")).unwrap();
        let names = |h: &str| {
            pkgs(spec.host(h).unwrap(), h)
                .map(|p| (p.name.clone(), p.source.to_string()))
                .filter(|(n, _)| n != "fspec")
                .collect::<Vec<_>>()
        };
        let a = names("a");
        assert_eq!(a.len(), 3, "{a:?}");
        assert!(a.iter().any(|(n, s)| n == "org.mozilla.firefox" && s.starts_with("flatpak")), "{a:?}");
        let a_pkgs: Vec<Pkg> = pkgs(spec.host("a").unwrap(), "a").cloned().collect();
        assert!(a_pkgs.iter().any(|p| same(p, "zypper", "btop")));
        assert!(a_pkgs.iter().any(|p| same(p, "npm", "cowsay")));
        assert!(a_pkgs.iter().any(|p| same(p, "flatpak", "org.mozilla.firefox")));
        assert_eq!(names("b").len(), 1);
        assert!(names("c").is_empty());
    }

    #[test]
    fn each_user_with_modules_keeps_a_list_of_their_own() {
        let dir = tempfile::tempdir().unwrap();
        let mut apps = Apps::new();
        apps.insert("mac".into(), vec![e("brew:git")]);
        apps.insert("mac/ana".into(), vec![e("cask:figma"), e("brew:lizardbyte/homebrew/sunshine")]);
        std::fs::write(dir.path().join(APPS), render(&apps, APPS).unwrap()).unwrap();
        std::fs::create_dir(dir.path().join("modules")).unwrap();
        std::fs::write(dir.path().join(module(APPS)), module_text(APPS)).unwrap();
        std::fs::write(
            dir.path().join("spec.star"),
            "load(\"//modules/apps.star\", \"apps\")\n\
             hosts = [host(name = \"mac\", platform = \"aarch64-darwin\", modules = [apps], users = [\
             user(\"ana\", modules = [apps]), user(\"ben\", modules = []), user(\"brew\")])]\n",
        )
        .unwrap();
        let spec = fspec_eval::evaluate(&dir.path().join("spec.star")).unwrap();
        let mac = spec.host("mac").unwrap();
        assert_eq!(list_key(mac, "ana"), "mac/ana");
        assert_eq!(list_key(mac, "ben"), "mac/ben", "modules that declare nothing yet still make a list");
        assert_eq!(list_key(mac, "brew"), "mac");
        assert_eq!(list_key(mac, "kyan"), "mac");
        let names = |key: &str| pkgs(mac, key).map(|p| p.name.clone()).filter(|n| n != "fspec").collect::<Vec<_>>();
        assert_eq!(names("mac"), ["git"]);
        assert_eq!(names("mac/ana"), ["git", "figma", "sunshine"], "a user's list is checked against the host's too");
        let sunshine = pkgs(mac, "mac/ana").find(|p| p.name == "sunshine").unwrap();
        assert!(same(sunshine, "brew", "lizardbyte/homebrew/sunshine") && !same(sunshine, "brew", "sunshine"));
        assert_eq!(names("mac/ben"), ["git"]);
        assert_eq!(subject("feat(apps): install figma on mac/ana"), Some((Edit::Install, "figma", "mac/ana")));
        // Capture from ben's account leaves out ana's figma, which the shared prefix also holds.
        let ben: Vec<&Pkg> = pkgs(mac, "mac/ben").collect();
        let captured = missing(vec![e("cask:figma"), e("cask:slack")], &host_pkgs(mac), &ben, &[]).0;
        assert_eq!(captured.iter().map(Entry::id).collect::<Vec<_>>(), ["cask:slack"]);
        // Ana's `sunshine` is a tapped formula; Ben's own hand-installed `sunshine` from core is not it.
        let captured = missing(vec![e("brew:sunshine")], &host_pkgs(mac), &ben, &[]).0;
        assert_eq!(captured.iter().map(Entry::id).collect::<Vec<_>>(), ["brew:sunshine"]);
    }

    #[test]
    fn capture_takes_what_homebrew_was_asked_for_and_the_spec_lacks() {
        let runner = RecordingRunner::default();
        let kegs = |asked: bool| serde_json::json!([{"installed_on_request": asked}]);
        let inventory = serde_json::json!({
            "formulae": [
                {"full_name": "git", "installed": kegs(true)},
                // Asked for by name though something else depends on it too.
                {"full_name": "ripgrep", "installed": kegs(true)},
                {"full_name": "pcre2", "installed": kegs(false)},
                {"full_name": "fspec", "installed": kegs(true)},
                {"full_name": "lizardbyte/homebrew/sunshine", "installed": kegs(true)},
            ],
            "casks": [{"full_token": "figma"}, {"full_token": "slack"}],
        });
        runner.respond("brew info", Output { stdout: inventory.to_string(), ..Output::default() });
        let installed = brew_installed(&runner, "2026-12-01").unwrap();
        assert_eq!(runner.lines(), ["brew info --json=v2 --installed"]);
        let ids: Vec<String> = installed.iter().map(Entry::id).collect();
        assert_eq!(
            ids,
            ["brew:git", "brew:ripgrep", "brew:fspec", "brew:lizardbyte/homebrew/sunshine", "cask:figma", "cask:slack"]
        );
        assert_eq!(installed[3].name, "sunshine");
        let brew = |name: &str| -> Pkg {
            serde_json::from_value(serde_json::json!({"name": name, "source": {"kind": "brew"}})).unwrap()
        };
        let (git, fspec) = (brew("git"), brew("fspec"));
        let listed = [e("cask:slack")];
        let new = missing(installed, &[&git, &fspec], &[&git, &fspec], &listed).0;
        assert_eq!(
            new.iter().map(Entry::id).collect::<Vec<_>>(),
            ["brew:ripgrep", "brew:lizardbyte/homebrew/sunshine", "cask:figma"]
        );
    }

    #[test]
    fn a_users_list_is_applied_over_ssh_only_as_that_user() {
        let runner = RecordingRunner::default();
        runner.respond("ssh", Output { stdout: "kyan\n".into(), ..Output::default() });
        let err = format!("{:#}", same_login(&runner, "studio", "studio/ana").unwrap_err());
        assert!(err.contains("ssh studio logs in as kyan"), "{err}");
        assert!(runner.lines()[0].ends_with("studio 'id -un'"), "{:?}", runner.lines());
        same_login(&runner, "studio", "studio/kyan").unwrap();
        same_login(&RecordingRunner::default(), "studio", "studio").unwrap();
    }

    #[test]
    fn with_a_brew_user_capture_skips_a_name_another_user_has_in_the_system_scope() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("spec.star"),
            r#"hosts = [host("mac", platform = "aarch64-darwin", brew_user = "brew", users = [
    user("brew", admin = True),
    user("ana", modules = [lambda host: [pkg("sunshine", source = brew("sunshine", tap = "lizardbyte/homebrew"))]]),
    user("ben", modules = []),
])]
"#,
        )
        .unwrap();
        let spec = fspec_eval::evaluate(&dir.path().join("spec.star")).unwrap();
        let mac = spec.host("mac").unwrap();
        let (new, clashes) =
            missing(vec![e("brew:sunshine"), e("cask:slack")], &host_pkgs(mac), &taken(mac, "mac/ben"), &[]);
        assert_eq!(new.iter().map(Entry::id).collect::<Vec<_>>(), ["cask:slack"]);
        assert_eq!(clashes.iter().map(Entry::id).collect::<Vec<_>>(), ["brew:sunshine"]);
    }

    #[test]
    fn a_standard_account_cannot_change_the_system_without_a_password_or_admin_rights() {
        let account = |sudo: i32, groups: &str| {
            let runner = RecordingRunner::default();
            runner.respond("id -u", Output { stdout: "503\n".into(), ..Output::default() });
            runner.respond("sudo -n true", Output { status: sudo, ..Output::default() });
            runner.respond("id -Gn", Output { stdout: groups.into(), ..Output::default() });
            runner
        };
        let standard = account(1, "staff everyone localaccounts\n");
        assert!(!can_change_system(&standard, true, false).unwrap());
        assert!(can_change_system(&standard, false, true).unwrap(), "polkit asks on Linux");
        let admin = account(1, "staff everyone admin\n");
        assert!(can_change_system(&admin, true, false).unwrap());
        assert!(!can_change_system(&admin, false, false).unwrap(), "no terminal to ask in");
        assert!(can_change_system(&account(0, "staff\n"), false, false).unwrap());
    }

    #[test]
    fn an_install_is_refused_where_the_spec_already_has_it_and_an_uninstall_outside_apps_star() {
        let parsec = flatpak_pkg("parsec", Some("com.parsecgaming.parsec"));
        let file = Some("modules/media.star");
        let declared = [Declaration { user: None, name: "parsec", pkg: Some(&parsec), manager: "", file, list: None }];
        let apps = Apps::new();
        let err =
            edited(&apps, APPS, "h", &e("flatpak:com.parsecgaming.parsec"), Edit::Install, &declared).unwrap_err();
        assert!(err.to_string().contains("already declares parsec"), "{err}");
        assert!(err.to_string().contains("in modules/media.star"), "{err}");
        let err =
            edited(&apps, APPS, "h", &e("flatpak:com.parsecgaming.parsec"), Edit::Uninstall, &declared).unwrap_err();
        assert!(err.to_string().contains("outside apps.star"), "{err}");
        let added = edited(&apps, APPS, "h", &e("zypper:btop"), Edit::Install, &declared).unwrap();
        assert_eq!(added["h"].len(), 1);
        let err = edited(&added, APPS, "h", &e("zypper:btop"), Edit::Install, &declared).unwrap_err();
        assert!(err.to_string().contains("already in h's apps.star"));
        let removed = edited(&added, APPS, "h", &e("zypper:btop"), Edit::Uninstall, &declared).unwrap();
        assert!(removed.is_empty(), "an emptied host leaves no key: {removed:?}");
        assert!(edited(&removed, APPS, "h", &e("zypper:btop"), Edit::Uninstall, &declared).is_err());
    }

    #[test]
    fn an_update_is_of_a_listed_package_and_leaves_the_list() {
        let btop: Pkg = serde_json::from_value(serde_json::json!({
            "name": "btop", "source": {"kind": "zypper"}
        }))
        .unwrap();
        let btop = Declaration { user: None, name: "btop", pkg: Some(&btop), manager: "", file: None, list: None };
        let btop = std::slice::from_ref(&btop);
        let mut apps = Apps::new();
        let refused = |apps: &Apps, declared: &[Declaration]| {
            edited(apps, "hosts/h.star", "h", &e("zypper:btop"), Edit::Update, declared).unwrap_err().to_string()
        };
        assert!(refused(&apps, &[]).contains("is not in h's hosts/h.star"));
        assert!(refused(&apps, btop).contains("outside hosts/h.star; `fspec update btop`"));
        apps.insert("h".into(), vec![e("zypper:btop")]);
        assert_eq!(edited(&apps, "hosts/h.star", "h", &e("zypper:btop"), Edit::Update, btop).unwrap(), apps);
    }

    #[derive(clap::Parser)]
    struct Line {
        #[command(subcommand)]
        cmd: AppCommand,
    }

    fn command(args: &[&str]) -> Result<AppCommand, clap::Error> {
        use clap::Parser;
        Ok(Line::try_parse_from([&["app"], args].concat())?.cmd)
    }

    pub(super) fn place(args: &[&str]) -> Result<Place, clap::Error> {
        match command(&[&["list"], args].concat())? {
            AppCommand::List { place, .. } => Ok(place),
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_list_can_be_kept_in_another_file_for_the_machine_or_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let file = "hosts/desk/apps.star";
        init(dir.path(), file).unwrap();
        assert_eq!(parse(&std::fs::read_to_string(dir.path().join(file)).unwrap()).unwrap(), Apps::new());
        let mut apps = Apps::new();
        apps.insert("desk".into(), vec![e("pacman:btop")]);
        apps.insert("desk/ana".into(), vec![e("flatpak:org.mozilla.firefox")]);
        std::fs::write(dir.path().join(file), render(&apps, file).unwrap()).unwrap();
        init(dir.path(), file).unwrap();
        assert_eq!(parse(&std::fs::read_to_string(dir.path().join(file)).unwrap()).unwrap(), apps, "init keeps it");
        assert!(!dir.path().join(APPS).exists());
        std::fs::write(
            dir.path().join("spec.star"),
            "load(\"//modules/hosts/desk/apps.star\", \"apps\")\n\
             hosts = [host(\"desk\", platform = \"x86_64-linux\", system = arch(), modules = [apps], users = [\
             user(\"ana\", admin = True, modules = [apps]), user(\"ben\")])]\n",
        )
        .unwrap();
        let spec = fspec_eval::evaluate(&dir.path().join("spec.star")).unwrap();
        let desk = spec.host("desk").unwrap();
        let has = |key: &str, name: &str| pkgs(desk, key).any(|p| p.name == name);
        assert!(has("desk", "btop") && !has("desk", "org.mozilla.firefox"));
        assert!(has("desk/ana", "org.mozilla.firefox"));

        let default = place(&[]).unwrap();
        assert_eq!((default.file.as_str(), default.key(desk, "ana").unwrap().as_str()), (APPS, "desk/ana"));
        assert_eq!(default.key(desk, "ben").unwrap(), "desk");
        let machine = place(&["--file", file, "--for", "machine"]).unwrap();
        assert_eq!(machine.key(desk, "ana").unwrap(), "desk");
        assert_eq!(machine.args(), ["--file", file, "--for", "machine"], "a detached run is given the same place");
        let user = place(&["--for", "user"]).unwrap();
        assert_eq!(user.key(desk, "ana").unwrap(), "desk/ana");
        assert!(user.key(desk, "ben").unwrap_err().to_string().contains("--for machine"));
    }

    #[test]
    fn a_list_stays_inside_the_spec() {
        for bad in
            ["../apps.star", "/etc/apps.star", "apps.txt", "a/../b.star", "a\"b.star", "", "a//b.star", "./a.star"]
        {
            assert!(place(&["--file", bad]).is_err(), "{bad}");
        }
        assert!(place(&["--file", "hosts/g815/apps.star"]).is_ok());
    }

    #[test]
    fn an_app_commit_subject_names_its_change() {
        assert_eq!(
            subject("feat(apps): install org.mozilla.firefox on e1504g"),
            Some((Edit::Install, "org.mozilla.firefox", "e1504g"))
        );
        assert_eq!(subject("feat(apps): uninstall figlet on g815"), Some((Edit::Uninstall, "figlet", "g815")));
        assert_eq!(subject("feat(apps): update btop on g815"), Some((Edit::Update, "btop", "g815")));
        assert_eq!(subject("feat(apps): the apps module installs from the shell write"), None);
        assert_eq!(subject("fix(hypr): on g815"), None);
    }

    #[test]
    fn a_file_reached_through_links_into_the_store_names_its_store_dir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("opt/fspec");
        let app = root.join("store/f28c64f0-thing-1.0/share/applications");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("thing.desktop"), "").unwrap();
        let link = dir.path().join("thing.desktop");
        std::os::unix::fs::symlink(app.join("thing.desktop"), &link).unwrap();
        assert_eq!(store_dir(&link, &root).as_deref(), Some("store/f28c64f0-thing-1.0"));
        assert_eq!(store_dir(&dir.path().join("missing"), &root), None);
        std::fs::write(dir.path().join("plain.desktop"), "").unwrap();
        assert_eq!(store_dir(&dir.path().join("plain.desktop"), &root), None);
    }

    #[test]
    fn an_atoll_desktop_file_belongs_to_the_mac_package_whose_record_names_it() {
        let rex: Pkg = serde_json::from_value(serde_json::json!({
            "name": "rex", "source": {"kind": "mac", "appcast": "https://example.com/appcast.xml"}
        }))
        .unwrap();
        let desktop = "/home/u/.local/share/applications/com.superlogical.rex.desktop";
        let mut state = State::default();
        state.entries.insert(
            Resource::Pkg(rex.clone()).key(),
            fspec_core::state::Entry {
                resource: Resource::Pkg(rex),
                owner: None,
                record: serde_json::json!({"bundle_id": "com.superlogical.rex", "desktop": desktop})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
        );
        assert_eq!(mac_owner(&state, Path::new(desktop)).map(|p| p.name.as_str()), Some("rex"));
        assert!(mac_owner(&state, Path::new("/home/u/.local/share/applications/other.desktop")).is_none());
    }

    #[test]
    fn days_are_civil_dates() {
        assert_eq!(day(0), "1970-01-01");
        assert_eq!(day(1_793_318_400), "2026-10-30");
        assert_eq!(day(951_782_400), "2000-02-29");
    }

    #[test]
    fn what_a_host_can_install_follows_its_platform_and_distro() {
        assert!(installable("flatpak", "x86_64-linux", "opensuse-tumbleweed"));
        assert!(installable("zypper", "x86_64-linux", "opensuse-tumbleweed"));
        assert!(!installable("pacman", "x86_64-linux", "opensuse-tumbleweed"));
        assert!(!installable("brew", "x86_64-linux", "opensuse-tumbleweed"));
        assert!(installable("cask", "aarch64-darwin", "macos"));
        assert!(!installable("flatpak", "aarch64-darwin", "macos"));
    }

    #[test]
    fn the_system_scope_asks_polkit_only_with_no_terminal_and_a_sudo_that_wants_a_password() {
        assert_eq!(escalation(true, false, true), Escalate::Sudo);
        assert_eq!(escalation(false, true, true), Escalate::Sudo);
        assert_eq!(escalation(false, false, true), Escalate::Pkexec);
        assert_eq!(escalation(false, false, false), Escalate::Sudo);
        assert!(pkexec_failure(126).unwrap().starts_with("authorisation cancelled"));
        assert!(pkexec_failure(1).is_none());
    }

    /// A real repository in a temp dir: the edit is committed without touching the checkout's
    /// index or its uncommitted files, and the branch is fast-forwarded once pushed.
    #[test]
    fn a_commit_is_made_on_the_upstream_tip_through_its_own_index() {
        let dir = tempfile::tempdir().unwrap();
        let sh = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(cwd).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let origin = dir.path().join("origin.git");
        let work = dir.path().join("work");
        sh(dir.path(), &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
        sh(dir.path(), &["clone", "-q", origin.to_str().unwrap(), work.to_str().unwrap()]);
        // Commits take the identity git already has; a machine with none skips the test.
        let who = std::process::Command::new("git").args(["config", "user.email"]).output().unwrap();
        if who.stdout.is_empty() {
            eprintln!("skipped: git has no user.email here");
            return;
        }
        sh(&work, &["config", "commit.gpgsign", "false"]);
        std::fs::create_dir(work.join("spec")).unwrap();
        std::fs::write(work.join("spec/apps.star"), render(&Apps::new(), APPS).unwrap()).unwrap();
        std::fs::write(work.join("spec/spec.star"), "hosts = []\n").unwrap();
        sh(&work, &["add", "."]);
        sh(&work, &["commit", "-q", "-m", "init"]);
        sh(&work, &["push", "-q", "-u", "origin", "main"]);
        std::fs::write(work.join("spec/spec.star"), "hosts = [] # someone's edit\n").unwrap();

        let repo = Repo::find(&work.join("spec")).unwrap();
        assert_eq!((repo.rel.as_str(), repo.remote.as_str(), repo.branch.as_str()), ("spec", "origin", "main"));
        let base = repo.base("h").unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let new = scratch.path().join("apps.star");
        let mut apps = Apps::new();
        apps.insert("h".into(), vec![e("zypper:btop")]);
        std::fs::write(&new, render(&apps, APPS).unwrap()).unwrap();
        let commit = repo.commit(&base, &[(APPS, &new)], "feat(apps): install btop on h", scratch.path()).unwrap();
        assert_eq!(sh(&work, &["rev-parse", "HEAD"]), base, "no ref moved");
        assert_eq!(parse(&repo.show(&commit, APPS).unwrap().unwrap()).unwrap(), apps);
        assert_eq!(sh(&work, &["diff", "--cached", "--name-only"]), "", "the checkout's index is untouched");
        assert!(matches!(repo.push(&commit).unwrap(), Pushed::Done));
        repo.catch_up(&commit);
        assert_eq!(sh(&work, &["rev-parse", "HEAD"]), commit);
        assert_eq!(sh(&work, &["status", "--porcelain"]), "M spec/spec.star", "the edit is still there");

        let stale = repo.commit(&base, &[(APPS, &new)], "again", scratch.path()).unwrap();
        assert!(matches!(repo.push(&stale).unwrap(), Pushed::Rejected));

        sh(&work, &["reset", "-q", "--keep", &base]);
        repo.sync(&commit).unwrap();
        assert_eq!(sh(&work, &["rev-parse", "HEAD"]), commit, "a checkout behind is fast-forwarded");
        sh(&work, &["commit", "-q", "-am", "local only"]);
        let err = repo.sync(&commit).unwrap_err().to_string();
        assert!(err.contains("has commits origin/main does not"), "{err}");
    }

    /// No HOME config, no system config, no identity anywhere: the commit is fspec's own, and
    /// nothing is written to any git config. A name given on the command line is kept.
    #[test]
    fn a_machine_with_no_identity_commits_as_fspec() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let bare = |c: Cmd| {
            c.env("HOME", home.path().display().to_string())
                .env("XDG_CONFIG_HOME", home.path().join(".config").display().to_string())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("EMAIL", "")
                // git otherwise makes one up from the login and the hostname where it can.
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "user.useConfigOnly")
                .env("GIT_CONFIG_VALUE_0", "true")
        };
        let top = repo.path().to_path_buf();
        let g = || bare(git(&top));
        LiveRunner.check(&g().args(["init", "-q"])).unwrap();
        if ["GIT_AUTHOR_NAME", "GIT_AUTHOR_EMAIL", "GIT_COMMITTER_NAME", "GIT_COMMITTER_EMAIL", "EMAIL"]
            .iter()
            .any(|k| std::env::var_os(k).is_some())
        {
            eprintln!("skipped: the test's own environment carries a GIT_* identity or EMAIL");
            return;
        }
        assert!(LiveRunner.check(&g().args(["var", "GIT_COMMITTER_IDENT"])).is_err(), "no identity to start with");
        let env = fallback_identity(&g, "h1");
        assert_eq!(env.len(), 4);
        let tree = LiveRunner.check(&g().arg("write-tree")).unwrap().stdout.trim().to_string();
        let mut cmd = g().args(["commit-tree", &tree, "-m", "x"]);
        for (k, v) in env {
            cmd = cmd.env(k, v);
        }
        let commit = LiveRunner.check(&cmd).unwrap().stdout.trim().to_string();
        let who = LiveRunner.check(&g().args(["log", "-1", "--format=%an <%ae>|%cn <%ce>", &commit])).unwrap().stdout;
        assert_eq!(who.trim(), "fspec <fspec@h1>|fspec <fspec@h1>");
        assert!(!home.path().join(".gitconfig").exists() && !home.path().join(".config/git").exists());
        assert!(!std::fs::read_to_string(top.join(".git/config")).unwrap().contains("[user]"));

        let named = || {
            g().env("GIT_CONFIG_COUNT", "2").env("GIT_CONFIG_KEY_1", "user.name").env("GIT_CONFIG_VALUE_1", "Someone")
        };
        let env = fallback_identity(&named, "h1");
        assert!(!env.iter().any(|(k, _)| k.ends_with("_NAME")), "a configured name is kept: {env:?}");
        assert!(env.contains(&("GIT_AUTHOR_EMAIL".into(), "fspec@h1".into())), "{env:?}");
        let author = || {
            named()
                .env("GIT_CONFIG_COUNT", "3")
                .env("GIT_CONFIG_KEY_2", "author.email")
                .env("GIT_CONFIG_VALUE_2", "a@x")
        };
        assert_eq!(fallback_identity(&author, "h1"), [("GIT_COMMITTER_EMAIL".to_string(), "fspec@h1".to_string())]);

        let both = || {
            named().env("GIT_CONFIG_COUNT", "3").env("GIT_CONFIG_KEY_2", "user.email").env("GIT_CONFIG_VALUE_2", "s@x")
        };
        assert!(fallback_identity(&both, "h1").is_empty(), "a configured identity is left alone");
    }
}
