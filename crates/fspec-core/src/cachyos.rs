//! The pacman setup of a `cachyos()` host, written both by `apply` and by the bootstrap that
//! installs CachyOS, so a fresh root starts without drift, and read by `fspec update` to resolve
//! the CachyOS repos from another machine.

/// CachyOS's signing key, which `cachyos-keyring` also carries; the first apply needs it trusted
/// before that package can come from the repo it signs.
pub const KEY: &str = "F3B607488DB35A47";
pub const KEYSERVER: &str = "hkps://keyserver.ubuntu.com";

/// The `march` values `cachyos(...)` takes, each a set of optimized repos.
pub const MARCHES: [&str; 3] = ["v3", "v4", "znver4"];

pub const MIRROR: &str = "https://mirror.cachyos.org/repo";

pub const PACMAN_CONF: &str = "/etc/pacman.conf";

/// A repo of the pacman configuration, in the order pacman searches them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repo {
    pub name: String,
    /// The mirrorlist file its servers come from.
    pub mirrorlist: &'static str,
    /// The directory under [`MIRROR`] its packages and database are in, for CachyOS's own repos.
    pub dir: Option<String>,
}

fn mirrorlist(march: Option<&str>) -> Option<&'static str> {
    match march? {
        "v3" => Some("/etc/pacman.d/cachyos-v3-mirrorlist"),
        // CachyOS serves its Zen 4 builds from the v4 mirrors.
        _ => Some("/etc/pacman.d/cachyos-v4-mirrorlist"),
    }
}

fn arch_dir(march: Option<&str>) -> &'static str {
    match march {
        None => "x86_64",
        Some("v3") => "x86_64_v3",
        Some(_) => "x86_64_v4",
    }
}

/// The optimized repos first, then the generic `[cachyos]`, then Arch's, as CachyOS's own
/// installer orders them.
pub fn repos(march: Option<&str>) -> Vec<Repo> {
    let mut out = Vec::new();
    if let (Some(m), Some(list)) = (march, mirrorlist(march)) {
        for name in [format!("cachyos-{m}"), format!("cachyos-core-{m}"), format!("cachyos-extra-{m}")] {
            let dir = Some(format!("{}/{name}", arch_dir(march)));
            out.push(Repo { name, mirrorlist: list, dir });
        }
    }
    out.push(Repo {
        name: "cachyos".into(),
        mirrorlist: "/etc/pacman.d/cachyos-mirrorlist",
        dir: Some("x86_64/cachyos".into()),
    });
    for name in ["core", "extra", "multilib"] {
        out.push(Repo { name: name.into(), mirrorlist: "/etc/pacman.d/mirrorlist", dir: None });
    }
    out
}

/// What the repos need installed: the key and the mirrorlists their `Include` lines name.
pub fn packages(march: Option<&str>) -> Vec<String> {
    let mut out = vec!["cachyos-keyring".to_string(), "cachyos-mirrorlist".to_string()];
    if let Some(list) = mirrorlist(march) {
        out.push(list.rsplit('/').next().unwrap_or(list).to_string());
    }
    out
}

/// `/etc/pacman.conf`. `Architecture = auto` lets CachyOS's pacman take the `x86_64_v3` and
/// `x86_64_v4` packages of the optimized repos.
pub fn pacman_conf(march: Option<&str>) -> String {
    let mut text = String::from(
        "# Written by fspec from cachyos(...); an apply replaces edits.\n\
         [options]\n\
         HoldPkg = pacman glibc\n\
         Architecture = auto\n\
         Color\n\
         ILoveCandy\n\
         VerbosePkgLists\n\
         CheckSpace\n\
         ParallelDownloads = 10\n\
         DownloadUser = alpm\n\
         SigLevel = Required DatabaseOptional\n\
         LocalFileSigLevel = Optional\n",
    );
    for r in repos(march) {
        text.push_str(&format!("\n[{}]\nInclude = {}\n", r.name, r.mirrorlist));
    }
    text
}
