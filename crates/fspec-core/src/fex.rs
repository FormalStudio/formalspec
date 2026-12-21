//! x86_64 programs on Aurora Silicon, run by its fork of FEX. `fspec update` decides which package
//! has no ARM build and records the x86_64 one in the lock under [`KEY`] with the reason; plan and
//! apply read that and never decide.

use crate::lock::{Artifact, Lock};
use crate::resource::{Desired, Pkg, Resource, Scope, Source};

/// The lock key of an artifact that runs under FEX. Apart from `aarch64-linux`, so a host that is
/// not on Aurora never installs it, and from `x86_64-linux`, which other hosts share.
pub const KEY: &str = "aarch64-linux-fex";

/// Starts a program in a process tree with 4 KiB pages. The session has 16 KiB ones, with which
/// FEX starts and the x86 program then fails.
pub const USERPAGES: &str = "/usr/bin/userpages";
/// Registered by fex-emu: the kernel hands an x86_64 ELF file to FEX.
pub const BINFMT: &str = "/proc/sys/fs/binfmt_misc/FEX-x86_64";

const BIN: &str = "/opt/fspec/current/bin/";

const RUNTIME: [&str; 3] = ["aurora-userpages", "fex-emu", "mesa-aurora-fex-guest"];
const FLATPAK_GL: &str = "aurora-flatpak-gl-x86_64";

/// Whether fspec installed `name` for FEX. It stays when no package needs it any more: Aurora's
/// own packages and Steam use it too.
pub fn is_runtime(name: &str) -> bool {
    RUNTIME.contains(&name) || name == FLATPAK_GL
}

/// Whether a package from `source` can take its upstream's x86_64 build.
pub fn applies(source: &Source) -> bool {
    matches!(
        source,
        Source::Aqua { .. }
            | Source::Github { .. }
            | Source::Cargo { .. }
            | Source::Url { .. }
            | Source::Flatpak { .. }
    )
}

/// The declared packages the lock runs under FEX, with their artifact.
fn packages<'a>(desired: &'a [Desired], lock: &'a Lock) -> Vec<(&'a Pkg, &'a Artifact)> {
    desired
        .iter()
        .filter_map(|d| match &d.resource {
            Resource::Pkg(p) => Some((p, lock.pkg(&p.name, &p.source.to_string())?.artifacts.get(KEY)?)),
            _ => None,
        })
        .collect()
}

/// The distro packages that run `under`.
fn runtime(under: &[(&Pkg, &Artifact)]) -> Vec<&'static str> {
    if under.is_empty() {
        return vec![];
    }
    let flatpak = under.iter().any(|(p, _)| matches!(p.source, Source::Flatpak { .. }));
    RUNTIME.into_iter().chain(flatpak.then_some(FLATPAK_GL)).collect()
}

/// `desired` with what FEX needs among the distro's packages, when the lock runs anything under it.
pub fn with_runtime(mut desired: Vec<Desired>, lock: &Lock) -> Vec<Desired> {
    let needs = runtime(&packages(&desired, lock));
    for d in &mut desired {
        let Resource::Distro(distro) = &mut d.resource else { continue };
        for &name in &needs {
            distro.packages.retain(|n| n.strip_prefix('!') != Some(name));
            if !distro.packages.iter().any(|n| n == name) {
                distro.packages.push(name.into());
            }
        }
    }
    desired
}

/// What plan and apply of `scope` say about FEX: a line per package under it, one with the distro
/// packages that takes, and one per file that names such a package's tree.
pub fn lines(desired: &[Desired], lock: &Lock, scope: Scope) -> Vec<String> {
    let mut out = Vec::new();
    let under = packages(desired, lock);
    if scope == Scope::System && !under.is_empty() {
        out.push(format!("needs {} from the distro, which fspec adds to its packages", runtime(&under).join(", ")));
    }
    for (p, a) in under {
        if scope == Scope::System {
            out.push(format!("pkg:{} runs its x86_64 build: {}", p.name, a.fex.as_deref().unwrap_or("no ARM build")));
        }
        let tree = tree(p);
        for d in desired {
            if let Resource::File(f) = &d.resource
                && d.resource.scope() == scope
                && f.content.as_ref().is_some_and(|c| c.to_string().contains(&tree))
            {
                out.push(format!(
                    "{} names {tree}: a program started from there misses the 4 KiB pages FEX needs, start it as \
                     /opt/fspec/current/bin/<command>",
                    d.resource.key()
                ));
            }
        }
    }
    out
}

fn tree(p: &Pkg) -> String {
    format!("/opt/fspec/current/pkgs/{}/", p.name)
}

/// The command names `p` is known to link before it is unpacked.
fn commands<'a>(p: &'a Pkg, a: &'a Artifact) -> Vec<&'a str> {
    let locked = a.bins.iter().map(|b| b.split_once('=').map_or(b.as_str(), |(name, _)| name));
    let locked = locked.map(|b| b.rsplit('/').next().unwrap_or(b));
    p.bins.iter().chain(p.links.keys()).map(String::as_str).chain(locked).chain([p.name.as_str()]).collect()
}

/// Why `scope` cannot be applied with this lock: a `fex` argument it was not resolved with, or a use of an
/// x86_64 package FEX does not serve.
pub fn refused(desired: &[Desired], lock: &Lock, scope: Scope) -> Vec<String> {
    let mut out = Vec::new();
    for d in desired.iter().filter(|_| scope == Scope::System) {
        let Resource::Pkg(p) = &d.resource else { continue };
        let Some(locked) = lock.pkg(&p.name, &p.source.to_string()) else { continue };
        if p.fex.is_some_and(|want| want != locked.artifacts.contains_key(KEY)) {
            let want = if p.fex == Some(true) { "True" } else { "False" };
            out.push(format!(
                "pkg:{} has fex = {want}, which fspec.lock does not follow yet, run fspec update",
                p.name
            ));
        }
    }
    for (p, a) in packages(desired, lock) {
        if scope == Scope::System && !p.etc.is_empty() {
            out.push(format!(
                "pkg:{} has only an x86_64 build, and etc sets up a system service, which does not run under FEX",
                p.name
            ));
        }
        let (tree, commands) = (tree(p), commands(p, a));
        for d in desired.iter().filter(|d| d.resource.scope() == scope) {
            let (exec, user) = match &d.resource {
                Resource::Service(s) => (s.exec(), s.user),
                Resource::Timer(t) => (t.exec.as_str(), t.user),
                _ => continue,
            };
            let key = d.resource.key();
            let direct = exec.contains(&tree);
            let mut words = exec.split(|c: char| c.is_whitespace() || "'\"=;".contains(c));
            let runs = commands.contains(&words.next().unwrap_or_default())
                || exec
                    .split(|c: char| c.is_whitespace() || "'\"=;".contains(c))
                    .any(|w| w.strip_prefix(BIN).is_some_and(|c| commands.contains(&c)));
            if !user && (direct || runs || d.owner.as_deref() == Some(p.name.as_str())) {
                out.push(format!(
                    "{key} is a system service, which does not run the x86_64 build of {} under FEX; make it a user \
                     one or leave it out here",
                    p.name
                ));
            } else if direct {
                out.push(format!(
                    "{key} starts {} from {tree}, without the 4 KiB pages FEX needs; use \
                     /opt/fspec/current/bin/<command>",
                    p.name
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn want(resources: serde_json::Value) -> Vec<Desired> {
        let host: crate::Host = serde_json::from_value(json!({
            "name": "mac", "platform": "aarch64-linux", "resources": resources,
            "system": {"kind": "distro", "distro": "arch", "init": "systemd", "hardware": "aurora-silicon",
                       "packages": ["base", "fex-emu"]},
        }))
        .unwrap();
        host.desired()
    }

    fn tool(extra: serde_json::Value) -> serde_json::Value {
        let mut p = json!({"kind": "pkg", "name": "tool", "source": {"kind": "github", "repo": "o/tool"}});
        p.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        p
    }

    fn lock(key: &str) -> Lock {
        toml::from_str(&format!(
            "[[pkg]]\nname = \"tool\"\nsource = \"github:o/tool\"\n{key} = {{ fex = \"no ARM asset\", bins = [\"d/run\"] }}\n"
        ))
        .unwrap()
    }

    fn packages_of(d: &[Desired]) -> Vec<String> {
        d.iter()
            .find_map(|d| if let Resource::Distro(d) = &d.resource { Some(d.packages.clone()) } else { None })
            .unwrap()
    }

    #[test]
    fn the_runtime_joins_the_distros_packages_only_when_the_lock_needs_it() {
        let d = want(json!([tool(json!({}))]));
        assert_eq!(with_runtime(d.clone(), &lock("aarch64-linux")), d);
        let with = with_runtime(d, &lock(KEY));
        assert_eq!(packages_of(&with), ["base", "fex-emu", "aurora-userpages", "mesa-aurora-fex-guest"]);

        let flatpak = json!([{"kind": "pkg", "name": "spotify",
                              "source": {"kind": "flatpak", "id": "com.spotify.Client", "remote": "flathub"}}]);
        let d = want(flatpak);
        let Resource::Pkg(p) = &d.last().unwrap().resource else { panic!() };
        let mut l = lock(KEY);
        l.pkg[0].name = "spotify".into();
        l.pkg[0].source = p.source.to_string();
        assert!(packages_of(&with_runtime(d, &l)).contains(&FLATPAK_GL.to_string()));
    }

    #[test]
    fn each_package_under_fex_is_named_with_its_reason() {
        let launcher =
            json!({"kind": "file", "path": "~/.local/bin/go", "content": "exec /opt/fspec/current/pkgs/tool/run"});
        let d = want(json!([tool(json!({})), launcher]));
        let lines: Vec<_> =
            [Scope::System, Scope::User].into_iter().flat_map(|s| super::lines(&d, &lock(KEY), s)).collect();
        assert!(lines[0].starts_with("needs aurora-userpages, fex-emu, mesa-aurora-fex-guest from"), "{lines:?}");
        assert_eq!(lines[1], "pkg:tool runs its x86_64 build: no ARM asset");
        assert!(lines[2].starts_with("file:~/.local/bin/go names /opt/fspec/current/pkgs/tool/"), "{lines:?}");
        assert!(super::lines(&d, &lock("aarch64-linux"), Scope::System).is_empty());
    }

    #[test]
    fn system_services_and_paths_past_the_launcher_are_refused() {
        let service = |exec: &str, user: bool| json!({"kind": "service", "name": "s", "exec": exec, "user": user});
        let refused = |r: serde_json::Value| -> Vec<String> {
            let d = want(r);
            [Scope::System, Scope::User].into_iter().flat_map(|s| super::refused(&d, &lock(KEY), s)).collect()
        };
        for exec in [
            "tool --serve",
            "/opt/fspec/current/bin/run",
            "sh -c '/opt/fspec/current/bin/run'",
            "/opt/fspec/current/pkgs/tool/run",
        ] {
            let out = refused(json!([tool(json!({})), service(exec, false)]));
            assert!(out.len() == 1 && out[0].contains("is a system service"), "{exec}: {out:?}");
        }
        assert!(refused(json!([tool(json!({})), service("/opt/fspec/current/bin/tool", true)])).is_empty());
        assert!(refused(json!([tool(json!({})), service("/usr/bin/other", false)])).is_empty());
        let out = refused(json!([tool(json!({})), service("/opt/fspec/current/pkgs/tool/run", true)]));
        assert!(out[0].contains("4 KiB pages"), "{out:?}");
        let out = refused(json!([tool(json!({"etc": {"systemd/system/x.service": "x.service"}}))]));
        assert!(out[0].contains("etc sets up a system service"), "{out:?}");
    }

    #[test]
    fn a_lock_from_before_the_fex_argument_changed_is_refused() {
        let out = |fex: bool, key: &str| refused(&want(json!([tool(json!({"fex": fex}))])), &lock(key), Scope::System);
        assert!(out(false, KEY)[0].contains("run fspec update"));
        assert!(out(true, "aarch64-linux")[0].contains("run fspec update"));
        assert!(out(true, KEY).is_empty() && out(false, "aarch64-linux").is_empty());
    }
}
