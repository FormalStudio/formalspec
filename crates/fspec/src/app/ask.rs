//! `fspec app where` and `managed`: what an app store asks before it offers to change anything.
//! Neither guesses. What the spec and this machine do not settle is `unknown`, with the reason.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fspec_core::apps::{self, Entry, parse};
use fspec_core::facts::local_hostname;
use fspec_core::resource::Pkg;
use fspec_core::runner::{LiveRunner, Runner};
use fspec_core::{Paths, Resource, Scope, State};
use fspec_eval::Spec;
use serde::Serialize;

use super::{
    Declaration, Edit, Place, Repo, Tree, Whose, account, declarations, distro_manager, entry, git, init_command,
    list_paths, module, render, same,
};
use crate::state_dir;

#[derive(Serialize, Debug, PartialEq)]
struct Where {
    host: String,
    account: String,
    file: String,
    module: String,
    exists: bool,
    #[serde(rename = "for")]
    whose: &'static str,
    list: String,
    can_user: bool,
    loaded: Option<bool>,
    reason: Option<String>,
}

/// The spec that the next change on `host` builds on, without asking the upstream for more.
fn known(spec_path: &Path, host: &str, scratch: &Path) -> Result<(Repo, Tree)> {
    let repo = Repo::find(spec_path.parent().context("spec has no parent directory")?)?;
    let base = repo.known(host)?;
    let tree = Tree::unpack(&repo, spec_path, &base, scratch)?;
    Ok((repo, tree))
}

pub fn place(paths: &Paths, spec_path: &Path, host: Option<&str>, place: &Place, json: bool) -> Result<()> {
    let host = host.map_or_else(local_hostname, Into::into);
    let scratch = tempfile::tempdir()?;
    let (_, tree) = known(spec_path, &host, scratch.path())?;
    let w = locate(&tree, &host, &account(paths)?, place)?;
    if json {
        println!("{}", serde_json::to_string(&w)?);
        return Ok(());
    }
    println!("{} in {}{}", w.list, w.file, if w.exists { "" } else { ", which is not there" });
    match (&w.reason, w.loaded) {
        (Some(reason), _) => println!("{reason}"),
        (None, _) => println!("{host} loads it"),
    }
    Ok(())
}

fn locate(tree: &Tree, host: &str, account: &str, place: &Place) -> Result<Where> {
    let can_user = tree.spec.host(host)?.user(account).is_some_and(|u| u.modules);
    let (whose, list) = match place.whose.unwrap_or(if can_user { Whose::User } else { Whose::Machine }) {
        Whose::User => ("user", format!("{host}/{account}")),
        Whose::Machine => ("machine", host.to_string()),
    };
    let mut w = Where {
        host: host.into(),
        account: account.into(),
        file: place.file.clone(),
        module: module(&place.file),
        exists: false,
        whose,
        list,
        can_user,
        loaded: None,
        reason: None,
    };
    let there = list_paths(&tree.dir, &place.file).and_then(|(path, _)| match std::fs::read_to_string(&path) {
        Ok(text) if apps::is_list(&text) => Ok(()),
        Ok(_) => anyhow::bail!("{} is no list of apps", place.file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            anyhow::bail!("the spec has no {}; `{}` writes it", place.file, init_command(&place.file))
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", place.file)),
    });
    if let Err(e) = there {
        w.reason = Some(format!("{e:#}"));
        return Ok(w);
    }
    w.exists = true;
    // Of the source that the account's own list can hold without an administrator.
    let source = if tree.spec.host(host)?.platform.ends_with("-darwin") { "brew" } else { "npm" };
    let probe = entry(&format!("{source}:fspec-app-probe"), "")?;
    let tried = tree.list(host, account, place).and_then(|list| {
        let tried = list.edit(&probe, Edit::Install);
        list.restore()?;
        tried
    });
    w.loaded = Some(tried.is_ok());
    w.reason = tried.err().map(|e| format!("{e:#}"));
    Ok(w)
}

const LEFT: &str =
    "the last apply of this machine installed it and the spec no longer has it, so the next one removes it";

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Managed {
    Here,
    Elsewhere,
    Unmanaged,
    Unknown,
}

#[derive(Serialize, Debug, PartialEq)]
struct Answer {
    id: String,
    state: Managed,
    name: Option<String>,
    /// The id of what the spec declares.
    declared: Option<String>,
    file: Option<String>,
    list: Option<String>,
    reason: Option<String>,
}

impl Answer {
    fn of(id: &str, state: Managed) -> Answer {
        Answer { id: id.into(), state, name: None, declared: None, file: None, list: None, reason: None }
    }

    fn unknown(id: &str, reason: String) -> Answer {
        Answer { reason: Some(reason), ..Answer::of(id, Managed::Unknown) }
    }
}

pub fn managed(
    paths: &Paths,
    spec_path: &Path,
    ids: &[String],
    host: Option<&str>,
    place: &Place,
    json: bool,
) -> Result<()> {
    let host = host.map_or_else(local_hostname, Into::into);
    let scratch = tempfile::tempdir()?;
    let view = View::read(paths, spec_path, &host, place, scratch.path());
    for id in ids {
        let a = match &view {
            Ok(view) => view.answer(id),
            Err(e) => Answer::unknown(id, format!("{e:#}")),
        };
        match (json, a.state) {
            (true, _) => println!("{}", serde_json::to_string(&a)?),
            (false, Managed::Here) => println!("{id}: in {}", a.file.unwrap_or_default()),
            (false, Managed::Elsewhere) => println!(
                "{id}: declared as {}{}",
                a.declared.unwrap_or_default(),
                a.file.map(|f| format!(" in {f}")).unwrap_or_default()
            ),
            (false, Managed::Unmanaged) => println!("{id}: nothing in the spec declares it"),
            (false, Managed::Unknown) => println!("{id}: unknown, {}", a.reason.unwrap_or_default()),
        }
    }
    Ok(())
}

struct View {
    host: String,
    key: String,
    file: String,
    dir: PathBuf,
    spec: Spec,
    /// The entries of the list the options name.
    own: Vec<Entry>,
    /// The spec with that list empty, when it has entries.
    without: Option<Result<Spec, String>>,
    /// The spec in the checkout, when that says something else than `spec` may.
    checkout: Option<Result<Spec, String>>,
    /// What the last applies of the host left on it, which only the host itself knows.
    applied: Option<Vec<Applied>>,
}

enum Applied {
    Pkg(Box<Pkg>),
    /// A name in the distribution's own `packages`, and its manager.
    Name(String, &'static str),
    /// A package that came in for one of the AUR, and that one's name.
    Dep(String, String),
}

impl View {
    fn read(paths: &Paths, spec_path: &Path, host: &str, place: &Place, scratch: &Path) -> Result<View> {
        let (repo, tree) = known(spec_path, host, scratch)?;
        let checkout = differs(&LiveRunner, &repo, &tree.base)?
            .then(|| crate::bootstrap::evaluate(spec_path).map_err(|e| format!("{e:#}")));
        let applied = (host == local_hostname()).then(|| applied(paths)).transpose()?;
        View::of(tree, host, &account(paths)?, place, checkout, applied)
    }

    fn of(
        tree: Tree,
        host: &str,
        account: &str,
        place: &Place,
        checkout: Option<Result<Spec, String>>,
        applied: Option<Vec<Applied>>,
    ) -> Result<View> {
        // An account without a list of its own has nothing `here`, which is an answer.
        let key = place.key(tree.spec.host(host)?, account).unwrap_or_else(|_| format!("{host}/{account}"));
        let (list, _) = list_paths(&tree.dir, &place.file)?;
        let mut lists = match std::fs::read_to_string(&list) {
            Ok(text) if apps::is_list(&text) => parse(&text)?,
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("reading {}", place.file));
            }
            _ => Default::default(),
        };
        let own = lists.remove(&key).unwrap_or_default();
        let without = match own.is_empty() {
            true => None,
            false => {
                let text = std::fs::read(&list)?;
                std::fs::write(&list, render(&lists, &place.file)?)?;
                let spec = crate::bootstrap::evaluate(&tree.spec_file).map_err(|e| format!("{e:#}"));
                std::fs::write(&list, text)?;
                Some(spec)
            }
        };
        let (dir, spec) = (tree.dir, tree.spec);
        Ok(View { host: host.into(), key, file: place.file.clone(), dir, spec, own, without, checkout, applied })
    }

    fn answer(&self, id: &str) -> Answer {
        self.settle(id).unwrap_or_else(|e| Answer::unknown(id, format!("{e:#}")))
    }

    fn settle(&self, id: &str) -> Result<Answer> {
        let e = &entry(id, "")?;
        let of = |spec: &Spec| -> Result<bool> { Ok(declarations(spec, &self.host)?.iter().any(|d| d.is(e))) };
        let declared = declarations(&self.spec, &self.host)?;
        let declared: Vec<&Declaration> = declared.iter().filter(|d| d.is(e)).collect();
        match &self.checkout {
            Some(Ok(spec)) if of(spec)? != !declared.is_empty() => {
                let does = if declared.is_empty() { "declare it" } else { "take it out" };
                return Ok(Answer::unknown(
                    id,
                    format!("the spec checkout has changes that are not pushed, and they {does}"),
                ));
            }
            Some(Err(why)) if declared.is_empty() => {
                return Ok(Answer::unknown(
                    id,
                    format!("the spec checkout has changes that are not pushed, and it does not evaluate: {why}"),
                ));
            }
            _ => {}
        }
        if declared.is_empty() {
            let Some(applied) = &self.applied else {
                return Ok(Answer::unknown(
                    id,
                    format!(
                        "the spec does not declare it, and only {} knows whether an apply put it there; ask there",
                        self.host
                    ),
                ));
            };
            let named = |name: &str, manager| {
                Declaration { user: None, name, pkg: None, manager, file: None, list: None }.is(e)
            };
            let left = applied.iter().find_map(|a| match a {
                Applied::Pkg(p) if same(p, &e.source, &e.reference) => Some(LEFT.to_string()),
                Applied::Name(name, manager) if named(name, manager) => Some(LEFT.to_string()),
                Applied::Dep(name, of) if named(name, "pacman") => Some(format!(
                    "fspec installed it for {of} from the AUR, and removes it once nothing needs it any more"
                )),
                _ => None,
            });
            return Ok(match left {
                Some(why) => Answer::unknown(id, why),
                None => Answer::of(id, Managed::Unmanaged),
            });
        }
        let mine = self.own.iter().find(|a| declared.iter().any(|d| d.is(a)));
        let rest = match (&self.without, mine) {
            (Some(Ok(spec)), Some(_)) => declarations(spec, &self.host)?,
            (Some(Err(why)), Some(_)) => {
                return Ok(Answer::unknown(id, format!("without the entries of {} the spec fails: {why}", self.key)));
            }
            _ => vec![],
        };
        let rest: Vec<&Declaration> = rest.iter().filter(|d| d.is(e)).collect();
        if let Some(a) = mine
            && rest.len() < declared.len()
            && !rest.iter().any(|d| d.reaches(&self.key))
        {
            return Ok(Answer {
                name: Some(a.name.clone()),
                declared: Some(a.id()),
                file: Some(self.file.clone()),
                list: Some(self.key.clone()),
                ..Answer::of(id, Managed::Here)
            });
        }
        let d = if mine.is_some() && !rest.is_empty() { rest[0] } else { declared[0] };
        let listed = listed(&self.dir, &self.host, d)?;
        let (declared, list) = match &listed {
            Some((_, key, a)) => (a.id(), Some(key.clone())),
            None => (d.id(e), None),
        };
        Ok(Answer {
            name: Some(d.name.into()),
            declared: Some(declared),
            file: listed.map(|(file, _, _)| file).or_else(|| d.file.map(Into::into)),
            list,
            ..Answer::of(id, Managed::Elsewhere)
        })
    }
}

/// The list that `d` comes from, by its file and key, when the module it is written in reads one.
pub(super) fn listed(dir: &Path, host: &str, d: &Declaration) -> Result<Option<(String, String, Entry)>> {
    let Some(file) = d.file.and_then(|f| f.strip_prefix("modules/")) else { return Ok(None) };
    let text = match apps::inside(dir, file).map(std::fs::read_to_string) {
        Ok(Ok(text)) if apps::is_list(&text) => text,
        _ => return Ok(None),
    };
    let key = match d.user {
        Some(user) => format!("{host}/{user}"),
        None => host.to_string(),
    };
    let found = parse(&text)?.remove(&key).unwrap_or_default().into_iter().find(|a| d.is(a));
    Ok(found.map(|a| (file.to_string(), key, a)))
}

/// Where the spec has a package this machine installed.
pub(super) struct Holder {
    pub file: Option<String>,
    pub list: Option<String>,
    pub entry: Option<Entry>,
    /// `fspec app uninstall` takes it out of `list`.
    pub removable: bool,
}

/// What the spec says of `p`, which is installed here, asked as [`managed`] is for the machine's list
/// in `file` and for the account's own.
pub(super) fn holder(paths: &Paths, spec_path: &Path, file: &str, p: &Pkg) -> Result<Holder> {
    let host = local_hostname();
    let mut held = Holder { file: None, list: None, entry: None, removable: false };
    for whose in [Whose::Machine, Whose::User] {
        let scratch = tempfile::tempdir()?;
        let place = Place { file: file.into(), whose: Some(whose) };
        let view = View::read(paths, spec_path, &host, &place, scratch.path())?;
        if let Some(found) = view.holder(p)? {
            held = found;
        }
        if held.removable {
            break;
        }
    }
    Ok(held)
}

impl View {
    fn holder(&self, p: &Pkg) -> Result<Option<Holder>> {
        let is = |d: &Declaration| d.pkg.is_some_and(|d| d.name == p.name && d.source == p.source);
        let declared = declarations(&self.spec, &self.host)?;
        let Some(d) = declared.iter().find(|d| is(d)) else { return Ok(None) };
        if let Some(e) = self.own.iter().find(|e| e.name == p.name && d.is(e))
            && self.settle(&e.id())?.state == Managed::Here
        {
            let (file, list, entry) = (Some(self.file.clone()), Some(self.key.clone()), Some(e.clone()));
            return Ok(Some(Holder { file, list, entry, removable: true }));
        }
        Ok(Some(match listed(&self.dir, &self.host, d)? {
            Some((file, list, e)) => Holder { file: Some(file), list: Some(list), entry: Some(e), removable: false },
            None => Holder { file: d.file.map(Into::into), list: None, entry: None, removable: false },
        }))
    }
}

/// Whether the checkout holds anything that `base` does not.
fn differs(runner: &dyn Runner, repo: &Repo, base: &str) -> Result<bool> {
    if !repo.contains("HEAD", base) {
        return Ok(true);
    }
    let of = if repo.rel.is_empty() { "." } else { repo.rel.as_str() };
    let status = runner.check(&git(&repo.top).args(["status", "--porcelain", "--untracked-files=all", "--", of]))?;
    Ok(!status.stdout.trim().is_empty())
}

fn applied(paths: &Paths) -> Result<Vec<Applied>> {
    let mut all = Vec::new();
    for scope in [Scope::System, Scope::User] {
        for e in State::load(&state_dir(paths, scope).join("state.json"))?.entries.into_values() {
            match e.resource {
                Resource::Pkg(p) => {
                    let deps = fspec_pkgmgr::aur_deps(&e.record);
                    all.extend(deps.into_iter().map(|dep| Applied::Dep(dep, p.name.clone())));
                    all.push(Applied::Pkg(Box::new(p)));
                }
                Resource::Distro(d) => {
                    let Some(manager) = distro_manager(&d.distro) else { continue };
                    let names = d.packages.into_iter().filter(|n| !n.starts_with('!'));
                    all.extend(names.map(|n| Applied::Name(n, manager)));
                }
                _ => {}
            }
        }
    }
    Ok(all)
}

/// What `where` and `managed` say of a place that cannot be read.
#[cfg(test)]
pub(super) fn refusal(paths: &Paths, spec_path: &Path, host: &str, place: &Place) -> [String; 2] {
    let scratch = tempfile::tempdir().unwrap();
    let (_, tree) = known(spec_path, host, scratch.path()).unwrap();
    let place_says = locate(&tree, host, "ana", place).unwrap().reason.unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let managed_says = View::read(paths, spec_path, host, place, scratch.path()).err().unwrap();
    [place_says, format!("{managed_says:#}")]
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Sample, place};
    use super::*;

    const SPEC: &str = r#"load("//modules/apps.star", "apps")
load("//modules/media.star", "media")
hosts = [
    host("desk", platform = "x86_64-linux", system = arch(packages = ["htop", "!nano"]), modules = [apps, media],
         users = [user("ana", admin = True, modules = [apps]), user("ben", admin = True, modules = [apps])]),
    host("den", platform = "x86_64-linux", system = arch(), modules = [media]),
]
"#;
    const MEDIA: &str = r#"def media(host):
    return [
        pkg("parsec", source = flatpak("com.parsecgaming.parsec")),
        pkg("yay", source = aur("yay")),
    ]
"#;

    fn sample() -> Sample {
        let s = Sample::new(&[("spec.star", SPEC), ("modules/media.star", MEDIA)]);
        s.list(
            "apps.star",
            &[("desk", &["pacman:btop", "flatpak:lady:org.ladybird.Ladybird"]), ("desk/ben", &["npm:cowsay"])],
        );
        s
    }

    fn view(s: &Sample, args: &[&str], checkout: Option<Result<Spec, String>>, applied: Vec<Applied>) -> View {
        View::of(s.tree(), "desk", "ana", &place(args).unwrap(), checkout, Some(applied)).unwrap()
    }

    #[test]
    fn an_answer_names_the_file_and_list_that_declare_a_package() {
        let s = sample();
        let v = view(&s, &["--for", "machine"], None, vec![]);
        let at = |id: &str| {
            let a = v.answer(id);
            (a.state, a.declared.unwrap_or_default(), a.file.unwrap_or_default(), a.list.unwrap_or_default())
        };
        let is = |state, declared: &str, file: &str, list: &str| (state, declared.into(), file.into(), list.into());
        assert_eq!(at("pacman:btop"), is(Managed::Here, "pacman:btop", "apps.star", "desk"));
        assert_eq!(
            at("flatpak:org.ladybird.Ladybird"),
            is(Managed::Here, "flatpak:lady:org.ladybird.Ladybird", "apps.star", "desk"),
            "the id that uninstall takes, whichever remote was asked about"
        );
        assert_eq!(at("npm:cowsay"), is(Managed::Elsewhere, "npm:cowsay", "apps.star", "desk/ben"));
        assert_eq!(
            at("flatpak:com.parsecgaming.parsec"),
            is(Managed::Elsewhere, "flatpak:com.parsecgaming.parsec", "modules/media.star", "")
        );
        assert_eq!(at("pacman:yay"), is(Managed::Elsewhere, "aur:yay", "modules/media.star", ""), "one name to pacman");
        assert_eq!(at("pacman:htop"), is(Managed::Elsewhere, "pacman:htop", "spec.star", ""));
        for free in ["pacman:vlc", "pacman:nano", "npm:btop"] {
            assert_eq!(at(free), is(Managed::Unmanaged, "", "", ""), "{free}");
        }
        assert_eq!(v.answer("vlc").state, Managed::Unknown);

        let mine = view(&s, &[], None, vec![]);
        assert_eq!((mine.key.as_str(), mine.answer("pacman:btop").state), ("desk/ana", Managed::Elsewhere));
    }

    #[test]
    fn a_package_the_list_and_another_file_both_declare_is_not_here() {
        let s = sample();
        s.write("modules/media.star", "def media(host):\n    return [pkg(\"btop\", source = pacman(\"btop\"))]\n");
        let a = view(&s, &["--for", "machine"], None, vec![]).answer("pacman:btop");
        assert_eq!((a.state, a.file.as_deref()), (Managed::Elsewhere, Some("modules/media.star")));
    }

    /// `owner`, `managed` and the refusal to uninstall say the same of one package, in another file
    /// than apps.star and with several accounts on the machine.
    #[test]
    fn who_owns_a_package_is_the_same_whoever_is_asked() {
        const FILE: &str = "hosts/desk.star";
        let s = Sample::new(&[(
            "spec.star",
            r#"load("//modules/hosts/desk.star", "apps")
load("//modules/media.star", "media")
hosts = [host("desk", platform = "x86_64-linux", system = arch(), modules = [apps, media],
              users = [user("ana", admin = True, modules = [apps]), user("ben", admin = True, modules = [apps])])]
"#,
        )]);
        s.write("modules/hosts/desk.star", &super::super::module_text(FILE));
        s.write("modules/media.star", "def media(host):\n    return [pkg(\"vlc\", source = pacman(\"vlc\"))]\n");
        s.list(
            FILE,
            &[
                ("desk", &["pacman:btop", "pacman:both"]),
                ("desk/ana", &["npm:cowsay"]),
                ("desk/ben", &["npm:serve", "pacman:gimp", "pacman:both"]),
            ],
        );
        let spec = s.tree().spec;
        let pkg = |id: &str| {
            let e = entry(id, "").unwrap();
            declarations(&spec, "desk").unwrap().iter().find(|d| d.is(&e)).unwrap().pkg.unwrap().clone()
        };
        let list = |key: &'static str| (Some(FILE), Some(key));
        for (id, whose, removable, at) in [
            ("pacman:btop", "machine", true, list("desk")),
            ("npm:cowsay", "user", true, list("desk/ana")),
            ("npm:cowsay", "machine", false, list("desk/ana")),
            ("npm:serve", "user", false, list("desk/ben")),
            ("pacman:gimp", "user", false, list("desk/ben")),
            ("pacman:gimp", "machine", false, list("desk/ben")),
            ("pacman:vlc", "machine", false, (Some("modules/media.star"), None)),
        ] {
            let args = ["--file", FILE, "--for", whose];
            let v = view(&s, &args, None, vec![]);
            let held = v.holder(&pkg(id)).unwrap().unwrap();
            assert_eq!((held.removable, held.file.as_deref(), held.list.as_deref()), (removable, at.0, at.1), "{id}");
            let a = v.answer(id);
            assert_eq!((a.state == Managed::Here, a.file.as_deref(), a.list.as_deref()), (removable, at.0, at.1));
            let tree = s.tree();
            let list = tree.list("desk", "ana", &place(&args).unwrap()).unwrap();
            let taken = list.edit(&entry(id, "").unwrap(), Edit::Uninstall);
            list.restore().unwrap();
            assert_eq!(taken.is_ok(), removable, "{id} of the {whose}: {taken:?}");
            if let Err(e) = taken {
                let there = at.1.map_or(format!(" in {}", at.0.unwrap()), |key| format!(" in {key}'s {FILE}"));
                assert!(e.to_string().contains(&there), "{id}: {e}");
            }
        }
        // In two lists: taking it out of one leaves it on the machine, so neither is asked to.
        for whose in ["machine", "user"] {
            let v = view(&s, &["--file", FILE, "--for", whose], None, vec![]);
            let held = v.holder(&pkg("pacman:both")).unwrap().unwrap();
            assert_eq!((held.removable, v.answer("pacman:both").state), (false, Managed::Elsewhere));
        }
    }

    #[test]
    fn what_the_spec_and_the_machine_do_not_settle_is_unknown() {
        let s = sample();
        let edited = |media: &str| {
            let other = sample();
            other.write("modules/media.star", media);
            Some(Ok(other.tree().spec))
        };
        let reason = |v: &View, id: &str| {
            let a = v.answer(id);
            assert_eq!(a.state, Managed::Unknown, "{id}: {a:?}");
            a.reason.unwrap()
        };
        let none = "def media(host):\n    return []\n";
        let v = view(&s, &[], edited(none), vec![]);
        assert!(reason(&v, "aur:yay").contains("take it out"));
        assert_eq!(v.answer("npm:cowsay").state, Managed::Elsewhere, "what both say stands");
        let v =
            view(&s, &[], edited("def media(host):\n    return [pkg(\"vlc\", source = pacman(\"vlc\"))]\n"), vec![]);
        assert!(reason(&v, "pacman:vlc").contains("declare it"));
        let v = view(&s, &[], Some(Err("a typo".into())), vec![]);
        assert!(reason(&v, "pacman:vlc").contains("a typo"));

        let vlc: Pkg =
            serde_json::from_value(serde_json::json!({"name": "vlc", "source": {"kind": "pacman"}})).unwrap();
        let applied = vec![Applied::Pkg(Box::new(vlc)), Applied::Name("mpv".into(), "pacman")];
        let v = view(&s, &[], None, applied);
        for id in ["pacman:vlc", "aur:vlc", "pacman:mpv"] {
            assert!(reason(&v, id).contains("the next one removes it"));
        }
        assert_eq!(v.answer("pacman:gimp").state, Managed::Unmanaged);
    }

    #[test]
    fn what_only_another_machine_knows_is_unknown_here() {
        let s = sample();
        let v = View::of(s.tree(), "den", "ana", &place(&[]).unwrap(), None, None).unwrap();
        let a = v.answer("pacman:vlc");
        assert_eq!(a.state, Managed::Unknown, "an apply of den may have installed it");
        assert!(a.reason.unwrap().contains("only den knows"));
        assert_eq!(v.answer("aur:yay").state, Managed::Elsewhere, "what the spec says needs no machine");
    }

    #[test]
    fn what_came_in_for_an_aur_package_is_not_unmanaged() {
        let s = sample();
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().to_path_buf(), dir.path().join("home/ana"));
        let state = state_dir(&paths, Scope::System);
        std::fs::create_dir_all(&state).unwrap();
        let yay = serde_json::json!({
            "resource": {"kind": "pkg", "name": "yay", "source": {"kind": "aur", "name": "yay"}},
            "record": {"names": ["yay"], "deps": {"libalpm-git": "aur-1-libalpm-git-1-1-any.pkg.tar.zst", "go": null}},
        });
        let text = serde_json::json!({"version": 1, "generation": 1, "entries": {"pkg:yay": yay}}).to_string();
        std::fs::write(state.join("state.json"), text).unwrap();
        let v = view(&s, &[], None, applied(&paths).unwrap());
        for id in ["aur:libalpm-git", "pacman:libalpm-git", "pacman:go"] {
            let a = v.answer(id);
            assert_eq!(a.state, Managed::Unknown, "{id}");
            assert!(a.reason.unwrap().contains("installed it for yay"), "{id}");
        }
        assert_eq!(v.answer("pacman:gimp").state, Managed::Unmanaged);
    }

    #[test]
    fn where_says_which_list_it_is_and_whether_the_host_loads_it() {
        let s = sample();
        let at =
            |host: &str, account: &str, args: &[&str]| locate(&s.tree(), host, account, &place(args).unwrap()).unwrap();
        let w = at("desk", "ana", &[]);
        assert_eq!((w.whose, w.list.as_str(), w.can_user), ("user", "desk/ana", true));
        assert_eq!((w.exists, w.loaded, w.reason), (true, Some(true), None));
        let w = at("desk", "cat", &[]);
        assert_eq!((w.whose, w.list.as_str(), w.can_user, w.loaded), ("machine", "desk", false, Some(true)));
        let w = at("desk", "cat", &["--for", "user"]);
        assert_eq!(w.loaded, Some(false));
        assert!(w.reason.unwrap().contains("--for machine"));
        let w = at("den", "ana", &[]);
        assert_eq!(w.loaded, Some(false));
        assert!(w.reason.unwrap().contains("does not load modules/apps.star"));
        let w = at("desk", "ana", &["--file", "hosts/desk.star"]);
        assert_eq!((w.exists, w.loaded), (false, None));
        assert!(w.reason.unwrap().contains("fspec app init --file hosts/desk.star"));
        let json = serde_json::to_value(at("desk", "ana", &[])).unwrap();
        assert_eq!((&json["for"], &json["module"]), (&"user".into(), &"modules/apps.star".into()));
        assert!(locate(&s.tree(), "nohost", "ana", &place(&[]).unwrap()).is_err());
    }
}
