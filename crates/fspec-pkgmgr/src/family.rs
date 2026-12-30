use std::path::{Path, PathBuf};

use fspec_core::journal::Adds;
use fspec_core::resource::Source;
use fspec_core::runner::{Cmd, Output};

use crate::removal::Taken;

/// The distro package managers FormalSpec drives. Everything that differs between them is
/// a command line, so the install, cache and journal logic is shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Family {
    Dnf,
    Pacman,
    Apt,
    Xbps,
    Moss,
    Zypper,
}

impl Family {
    pub fn of_distro(distro: &str) -> Option<Family> {
        match distro {
            "fedora" => Some(Family::Dnf),
            "arch" | "cachyos" => Some(Family::Pacman),
            "debian" | "ubuntu" => Some(Family::Apt),
            "void" => Some(Family::Xbps),
            "aerynos" => Some(Family::Moss),
            "opensuse-tumbleweed" => Some(Family::Zypper),
            _ => None,
        }
    }

    pub fn of_source(source: &Source) -> Option<Family> {
        match source {
            Source::Dnf(_) => Some(Family::Dnf),
            Source::Pacman(_) => Some(Family::Pacman),
            Source::Apt(_) => Some(Family::Apt),
            Source::Xbps(_) => Some(Family::Xbps),
            Source::Moss(_) => Some(Family::Moss),
            Source::Zypper(_) => Some(Family::Zypper),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Family::Dnf => "dnf",
            Family::Pacman => "pacman",
            Family::Apt => "apt",
            Family::Xbps => "xbps",
            Family::Moss => "moss",
            Family::Zypper => "zypper",
        }
    }

    pub fn install_names(self, names: &[String]) -> Vec<Cmd> {
        vec![match self {
            Family::Dnf => dnf_install().args(names),
            Family::Pacman => pacman(&["-S"]).args(names),
            Family::Apt => apt("install").args(names),
            Family::Xbps => Cmd::new("xbps-install").arg("-y").args(names),
            Family::Moss => moss(["-y", "install"].into_iter().map(String::from).chain(names.iter().cloned())),
            Family::Zypper => zypper_install().args(names),
        }]
    }

    /// pacman with its sync databases refreshed first. Arch-based distros support no partial
    /// upgrade, so the refresh upgrades the system in the same transaction.
    pub fn sync_install(names: &[String]) -> Cmd {
        pacman(&["-Syu"]).args(names)
    }

    /// pacman's full upgrade from the sync databases as they are.
    pub fn upgrade() -> Cmd {
        pacman(&["-Su"])
    }

    /// zypper installs `names` from `repo`, or updates the ones that are from there.
    pub fn install_from(repo: &str, names: &[String]) -> Cmd {
        zypper_install().args(["--from", repo]).args(names)
    }

    /// zypper keeps an installed package's vendor unless the install names the repo, so
    /// `--from` is what moves a package the distro already installed (its ffmpeg, say) over to
    /// the third-party build, and `--oldpackage` what does so when that one is not newer. It would also
    /// take a package that is from there back to an older build.
    pub fn move_to(repo: &str, names: &[String]) -> Cmd {
        zypper_install().args(["--oldpackage", "--from", repo]).args(names)
    }

    /// Installs a package file with pacman also over another build of the same version.
    pub fn replace_file(file: &Path) -> Cmd {
        Cmd::new("pacman").args(["-U", "--noconfirm", "--overwrite", "/etc/*"]).arg(file.display().to_string())
    }

    /// Install a cached package file. A local xbps repository needs its index built first, and
    /// installs by name from it. moss packages lock by name only, so they never have a file.
    pub fn install_file(self, file: &Path, names: &[String]) -> Vec<Cmd> {
        let file = file.display().to_string();
        match self {
            Family::Dnf => vec![dnf_install().arg(file)],
            Family::Pacman => vec![pacman(&["-U"]).arg(file)],
            Family::Apt => vec![apt("install").arg(file)],
            Family::Xbps => {
                let dir = Path::new(&file).parent().map(|d| d.display().to_string()).unwrap_or_default();
                vec![
                    Cmd::new("xbps-rindex").arg("-a").arg(&file),
                    Cmd::new("xbps-install").args(["-y", "-R"]).arg(dir).args(names),
                ]
            }
            Family::Moss => self.install_names(names),
            Family::Zypper => vec![zypper_install().arg(file)],
        }
    }

    pub fn remove(self, names: &[String]) -> Cmd {
        match self {
            Family::Dnf => Cmd::new("dnf").args(["remove", "-y"]).args(names),
            Family::Pacman => Cmd::new("pacman").args(["-R", "--noconfirm"]).args(names),
            Family::Apt => apt("remove").args(names),
            Family::Xbps => Cmd::new("xbps-remove").arg("-y").args(names),
            Family::Moss => moss(["-y", "remove"].into_iter().map(String::from).chain(names.iter().cloned())),
            // A dropped name takes the packages only it pulled in, as rust-src does the distro
            // toolchain, which would otherwise stay and conflict with what replaces it.
            Family::Zypper => zypper(["remove", "--clean-deps"]).args(names),
        }
    }

    /// [`Family::remove`] without the packages that nothing needs any more, for the managers that
    /// take those along by default.
    pub fn remove_only(self, names: &[String]) -> Option<Cmd> {
        match self {
            Family::Dnf => {
                Some(Cmd::new("dnf").args(["remove", "-y", "--setopt=clean_requirements_on_remove=False"]).args(names))
            }
            Family::Zypper => Some(zypper(["remove"]).args(names)),
            // Only where the machine's configuration asks for it.
            Family::Apt => Some(apt("remove").args(["-o", "APT::Get::AutomaticRemove=false"]).args(names)),
            _ => None,
        }
    }

    /// `remove`, one of this family's removals, as a run that only says what it would take out.
    pub fn preview_removal(self, remove: &Cmd) -> Cmd {
        let mut cmd = remove.clone().env("LC_ALL", "C");
        match self {
            Family::Dnf => cmd.args.iter_mut().filter(|a| *a == "-y").for_each(|a| *a = "--assumeno".into()),
            Family::Pacman => {
                cmd.args[0].push('p');
                cmd.args.splice(1..1, ["--print-format".to_string(), "%n".into()]);
            }
            Family::Apt => cmd.args.insert(1, "-s".into()),
            Family::Xbps => cmd.args.insert(0, "-n".into()),
            // Past the shell that keeps the boot default, which this does not touch.
            Family::Moss => {
                let at = cmd.args.iter().position(|a| a == LOADER_CONF).map_or(0, |i| i + 1);
                cmd = Cmd::new("moss").args(cmd.args.split_off(at)).arg("--dry-run").env("LC_ALL", "C");
            }
            Family::Zypper => {
                let at = cmd.args.iter().position(|a| a == "remove").map_or(0, |i| i + 1);
                cmd.args.insert(at, "--dry-run".into());
            }
        }
        cmd
    }

    /// What a [`Family::preview_removal`] says.
    pub fn previewed_removal(self, out: &Output) -> Taken {
        let first = |line: &str| line.split_whitespace().next().map(str::to_string);
        let name = |pkgver: &str| pkgver.rsplit_once('-').map_or(pkgver, |(name, _)| name).to_string();
        let mut taken = Taken::default();
        match self {
            // A table with a heading per reason, and the packages indented by one space. The summary
            // counts them, so a table cut short is no answer.
            Family::Dnf => {
                let rows = out.stdout.lines().skip_while(|l| !l.starts_with("Removing")).take_while(|l| !l.is_empty());
                let rows = rows.filter_map(|l| l.strip_prefix(' ')).filter(|row| !row.starts_with(' '));
                taken.gone = rows.filter_map(first).collect();
                let summary = out.stdout.lines().skip_while(|l| !l.starts_with("Transaction Summary"));
                let count = summary.filter(|l| l.trim_start().starts_with("Remov"));
                let count: Option<usize> = count.flat_map(str::split_whitespace).find_map(|w| w.parse().ok());
                if count != Some(taken.gone.len()) {
                    taken.gone.clear();
                }
            }
            // `:: removing libjq1 breaks dependency 'libjq.so=1-64' required by jq`
            Family::Pacman => {
                let broken = |line: &str| {
                    let (what, rest) = line.strip_prefix(":: removing ")?.split_once(" breaks dependency ")?;
                    Some((rest.rsplit_once(" required by ")?.1.trim().to_string(), what.to_string()))
                };
                taken.needed = out.stdout.lines().chain(out.stderr.lines()).filter_map(broken).collect();
                if out.status == 0 {
                    let names = out.stdout.lines().filter(|l| l.split_whitespace().count() == 1);
                    taken.gone = names.filter_map(first).collect();
                }
            }
            // `0 upgraded, 0 newly installed, 2 to remove and 0 not upgraded.`, then a line for each.
            Family::Apt => {
                taken.gone = out.stdout.lines().filter_map(|l| first(l.strip_prefix("Remv ")?)).collect();
                let count = out.stdout.lines().find_map(|l| l.split_once(" to remove and ")?.0.rsplit(' ').next());
                if count.is_some_and(|n| n.parse() != Ok(taken.gone.len())) {
                    taken.gone.clear();
                }
            }
            // ``libjq1-1.8_1 in transaction breaks installed pkg `jq-1.8_1'``
            Family::Xbps => {
                let broken = |line: &str| {
                    let (what, by) = line.split_once(" in transaction breaks installed pkg ")?;
                    Some((name(by.trim_matches(['`', '\''])), name(what)))
                };
                taken.needed = out.stderr.lines().chain(out.stdout.lines()).filter_map(broken).collect();
                let gone = out.stdout.lines().filter(|l| l.split_whitespace().nth(1) == Some("remove"));
                taken.gone = gone.filter_map(|l| Some(first(l)?.rsplit_once('-')?.0.to_string())).collect();
            }
            // Columns of a name and its version.
            Family::Moss => {
                let list = out.stdout.lines().skip_while(|l| !l.contains("will be removed:")).skip(1);
                let list = list.skip_while(|l| l.trim().is_empty()).take_while(|l| !l.trim().is_empty());
                taken.gone = list.flat_map(|l| l.split_whitespace().step_by(2)).map(str::to_string).collect();
            }
            Family::Zypper => taken.gone = crate::zypper::removed_by(&out.stdout),
        }
        // One package can need another for several reasons.
        taken.needed.sort();
        taken.needed.dedup();
        taken
    }

    pub fn version(self, name: &str) -> Cmd {
        match self {
            // A package provides its own name, so this also answers a capability (`pkgconfig(pam)`,
            // a file path), which plain `rpm -q` reports as not installed.
            Family::Dnf | Family::Zypper => {
                Cmd::new("rpm").args(["-q", "--whatprovides", "--qf", r"%{VERSION}-%{RELEASE}\n"]).arg(name)
            }
            Family::Pacman => Cmd::new("pacman").arg("-Q").arg(name),
            Family::Apt => Cmd::new("dpkg-query").args(["-W", "-f=${Version}"]).arg(name),
            Family::Xbps => Cmd::new("xbps-query").args(["-p", "pkgver"]).arg(name),
            // `moss list installed` prints `name  version-release - summary`, and has no query for
            // one package. Plain sh, since AerynOS's base has no awk or grep. It exits 1 for a
            // package that is not in the list, and 2 without a list.
            Family::Moss => Cmd::new("sh").args([
                "-c",
                r#"all=$(moss list installed) && [ -n "$all" ] || exit 2; printf '%s\n' "$all" | { while read -r n v _; do if [ "$n" = "$1" ]; then echo "$v"; exit 0; fi; done; exit 1; }"#,
                "sh",
                name,
            ]),
        }
    }

    /// [`Family::version`] as [`Family::looked_up`] reads it. dpkg still has a version for a removed
    /// package that left its configuration behind.
    pub fn lookup(self, name: &str) -> Cmd {
        let query = match self {
            Family::Apt => Cmd::new("dpkg-query").args(["-W", r"-f=${Version}\t${db:Status-Status}\n"]).arg(name),
            _ => self.version(name),
        };
        query.env("LC_ALL", "C")
    }

    /// Whether `name` is installed, by the answer to [`Family::lookup`], or `None` when that says
    /// neither. rpm says that no package provides a name also when it cannot open its database, and
    /// `pacman -Q` answers for the package that provides one, which `pacman -R` then does not find.
    pub fn looked_up(self, name: &str, out: &Output) -> Option<bool> {
        let said = |what: &str| out.stdout.lines().chain(out.stderr.lines()).any(|l| l.contains(what));
        let no_file = format!("error: file {name}: No such file");
        let failed = || out.stderr.lines().any(|l| l.starts_with("error:") && !l.starts_with(&no_file));
        match (self, out.status) {
            (_, 0) if out.stdout.trim().is_empty() => None,
            (Family::Pacman, 0) => Some(out.stdout.split_whitespace().next() == Some(name)),
            (Family::Apt, 0) => {
                Some(out.stdout.lines().any(|l| !l.ends_with("\tconfig-files") && !l.ends_with("\tnot-installed")))
            }
            (_, 0) => Some(true),
            (Family::Dnf | Family::Zypper, 1) if !failed() => {
                (said("no package provides") || said(&no_file)).then_some(false)
            }
            (Family::Pacman, 1) => said(&format!("package '{name}' was not found")).then_some(false),
            (Family::Apt, 1) => said("no packages found matching").then_some(false),
            (Family::Xbps, 2) | (Family::Moss, 1) => out.stderr.trim().is_empty().then_some(false),
            _ => None,
        }
    }

    /// One query for the installed versions of many names, printing `name<TAB>version` per
    /// installed package, for the managers that have one. Names it misses (a capability, a
    /// `name:arch`) go through [`Family::version`] one at a time.
    pub fn versions(self, names: &[String]) -> Option<Cmd> {
        match self {
            Family::Dnf | Family::Zypper => {
                Some(Cmd::new("rpm").args(["-q", "--qf", r"%{NAME}\t%{VERSION}-%{RELEASE}\n"]).args(names))
            }
            Family::Pacman => Some(Cmd::new("pacman").arg("-Q").args(names)),
            Family::Apt => Some(Cmd::new("dpkg-query").args(["-W", r"-f=${Package}\t${Version}\n"]).args(names)),
            Family::Xbps | Family::Moss => None,
        }
    }

    /// `(name, version)` per installed package out of a [`Family::versions`] query. Lines that
    /// are not a package, such as rpm's `package x is not installed`, are skipped.
    pub fn parse_versions(self, stdout: &str) -> Vec<(String, String)> {
        stdout
            .lines()
            .filter_map(|l| match self {
                Family::Pacman => l.split_once(' '),
                _ => l.split_once('\t'),
            })
            .map(|(n, v)| (n.trim().to_string(), v.trim().to_string()))
            .filter(|(n, v)| !n.is_empty() && !v.is_empty())
            .collect()
    }

    /// The installed version out of a successful [`Family::version`] query.
    pub fn parse_version(self, name: &str, stdout: &str) -> String {
        let out = stdout.trim();
        match self {
            Family::Pacman => out.split_whitespace().nth(1).unwrap_or_default().to_string(),
            Family::Xbps => out.strip_prefix(&format!("{name}-")).unwrap_or(out).to_string(),
            // Several packages can provide one capability; the first answers.
            Family::Dnf | Family::Zypper => out.lines().next().unwrap_or_default().to_string(),
            Family::Apt | Family::Moss => out.to_string(),
        }
    }
}

impl Family {
    /// What installing with this family adds and what takes it away again, by the names
    /// [`Family::previewed`] reads. No removal takes more than it is told to: it fails, or with pacman
    /// leaves the package, where something else needs it.
    pub fn adds(self) -> Adds {
        let (present, cmd) = match self {
            Family::Dnf | Family::Zypper => {
                (Cmd::new("rpm").args(["-qa", "--qf", r"%{NAME}.%{ARCH}\n"]), Cmd::new("rpm").arg("-e"))
            }
            Family::Pacman => {
                (Cmd::new("pacman").arg("-Qq"), Cmd::new("pacman").args(["-R", "--unneeded", "--noconfirm"]))
            }
            // A removed package that left its configuration behind is listed too, with another status.
            // apt names one of this architecture without it, dpkg some of them with it.
            Family::Apt => (
                Cmd::new("sh").args([
                    "-c",
                    r#"arch=$(dpkg --print-architecture)
dpkg-query -W -f='${binary:Package} ${db:Status-Status}\n' | sed -n "s/ installed$//;T;s/:$arch$//;p""#,
                ]),
                Cmd::new("dpkg").arg("--remove"),
            ),
            Family::Xbps => (
                Cmd::new("sh")
                    .args(["-c", r#"xbps-query -l | while read -r _ pkgver _; do echo "${pkgver%-*}"; done"#]),
                Cmd::new("xbps-remove").arg("-y"),
            ),
            Family::Moss => (
                Cmd::new("sh").args(["-c", r#"moss list installed | while read -r name _; do echo "$name"; done"#]),
                self.remove(&[]),
            ),
        };
        Adds { cmd, present, users: None }
    }

    /// `install`, one of the commands this family installs with, as a run that only says what it would
    /// do. `None` for one that installs nothing, and for moss, which goes back to a whole state.
    pub fn preview(self, install: &Cmd) -> Option<Cmd> {
        let mut cmd = install.clone().env("LC_ALL", "C");
        let at = |args: &[String], word: &str| args.iter().position(|a| a == word);
        match self {
            Family::Dnf => {
                let yes = at(&cmd.args, "-y")?;
                cmd.args[yes] = "--assumeno".into();
            }
            Family::Pacman => {
                cmd.args[0].push('p');
                cmd.args.splice(1..1, ["--print-format".to_string(), "%n".into()]);
            }
            Family::Apt => cmd.args.insert(at(&cmd.args, "install")? + 1, "-s".into()),
            Family::Xbps if install.program == "xbps-install" => cmd.args.insert(0, "-n".into()),
            Family::Zypper => {
                cmd.args.insert(at(&cmd.args, "install")? + 1, "--dry-run".into());
                cmd.args.insert(0, "--xmlout".into());
            }
            Family::Xbps | Family::Moss => return None,
        }
        Some(cmd)
    }

    /// The names a [`Family::preview`] says would come in.
    pub fn previewed(self, stdout: &str) -> Vec<String> {
        let words = |line: &str, n: usize| line.split_whitespace().nth(n).map(str::to_string);
        match self {
            Family::Pacman => stdout.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect(),
            Family::Apt => stdout.lines().filter_map(|l| l.strip_prefix("Inst ")).filter_map(|l| words(l, 0)).collect(),
            Family::Xbps => stdout
                .lines()
                .filter(|l| words(l, 1).as_deref() == Some("install"))
                .filter_map(|l| Some(words(l, 0)?.rsplit_once('-')?.0.to_string()))
                .collect(),
            // A table with a heading per kind of change, and the packages indented by one space.
            Family::Dnf => {
                let mut incoming = false;
                let mut names = vec![];
                for line in stdout.lines() {
                    match line.strip_prefix(' ') {
                        None => incoming = line.starts_with("Installing"),
                        Some(row) if incoming && !row.starts_with(' ') => {
                            names.extend(words(row, 0).zip(words(row, 1)).map(|(name, arch)| format!("{name}.{arch}")));
                        }
                        Some(_) => {}
                    }
                }
                names
            }
            Family::Zypper => {
                let section = stdout.split_once("<to-install>").and_then(|(_, rest)| rest.split_once("</to-install>"));
                solvables(section.map(|(s, _)| s).unwrap_or_default())
                    .filter_map(|tag| Some(format!("{}.{}", attribute(tag, "name")?, attribute(tag, "arch")?)))
                    .collect()
            }
            Family::Moss => vec![],
        }
    }
}

/// The attributes of each package in what zypper prints with `--xmlout`.
pub(crate) fn solvables(xml: &str) -> impl Iterator<Item = &str> {
    let tags = xml.split("<solvable").skip(1).filter_map(|s| s.split_once('>')).map(|(tag, _)| tag);
    tags.filter(|tag| attribute(tag, "type") == Some("package"))
}

pub(crate) fn attribute<'a>(tag: &'a str, key: &str) -> Option<&'a str> {
    let (_, rest) = tag.split_once(&format!(" {key}=\""))?;
    Some(rest.split_once('"')?.0)
}

/// Where moss's boot sync rewrites the default entry on the shared layout.
pub(crate) const LOADER_CONF: &str = "/efi/loader/loader.conf";

pub(crate) struct RestorePoint {
    pub cmd: Cmd,
    pub current: PathBuf,
    pub id: String,
}

fn moss(args: impl IntoIterator<Item = String>) -> Cmd {
    fspec_core::moss::moss(LOADER_CONF, args)
}

impl Family {
    /// Where the manager keeps whole-system states, what goes back to the present one: moss records
    /// one per transaction in `/usr/.stateID`.
    pub fn restore_point(self, root: &Path) -> Option<RestorePoint> {
        if self != Family::Moss {
            return None;
        }
        let current = root.join("usr/.stateID");
        let id: u64 = std::fs::read_to_string(&current).ok()?.trim().parse().ok()?;
        let cmd = moss(["-y".into(), "state".into(), "activate".into(), id.to_string()]);
        Some(RestorePoint { cmd, current, id: id.to_string() })
    }
}

/// zypper with its global options, which have to come before the command. `--no-refresh` reads
/// the metadata [`zypper_refresh`] left: without it every command downloads every repo's
/// metadata again, and one vendor repo that is down fails an install from another. snapper's
/// zypp plugin would add a pre and post snapshot of `/` to every run, beside the one the apply
/// already took.
pub(crate) fn zypper<'a>(args: impl IntoIterator<Item = &'a str>) -> Cmd {
    locked(Cmd::new("zypper").args(["--non-interactive", "--no-refresh"]).args(args))
}

/// `zypper refresh`, the one command that downloads repo metadata.
pub(crate) fn zypper_refresh<'a>(args: impl IntoIterator<Item = &'a str>) -> Cmd {
    locked(Cmd::new("zypper").args(["--non-interactive", "refresh"]).args(args))
}

/// zypper exits 7 at once when PackageKit or another zypper holds the zypp lock, unless it is
/// told how long to wait for it.
fn locked(cmd: Cmd) -> Cmd {
    cmd.env("DISABLE_SNAPPER_ZYPP_PLUGIN", "1").env("ZYPP_LOCK_TIMEOUT", "600")
}

fn zypper_install() -> Cmd {
    zypper(["install", "--auto-agree-with-licenses"])
}

/// dnf fetches three packages at a time by default, which leaves a desktop's first install
/// waiting on one round trip per package.
fn dnf_install() -> Cmd {
    Cmd::new("dnf").args(["install", "-y", "--setopt=max_parallel_downloads=10"])
}

fn apt(verb: &str) -> Cmd {
    Cmd::new("apt-get").args([verb, "-y"]).env("DEBIAN_FRONTEND", "noninteractive")
}

/// The files phase runs before the distro's, so a file the spec declares under /etc can already
/// be there when a package that ships it installs, which pacman refuses unless told to overwrite.
/// A config file the package marks for backup is kept, its copy saved as `.pacnew`; any other is
/// replaced, and the next apply puts the spec's back.
fn pacman(op: &[&str]) -> Cmd {
    Cmd::new("pacman").args(op.iter().copied()).args(["--noconfirm", "--needed", "--overwrite", "/etc/*"])
}
