//! A Mac on Aurora Silicon whose root and ESP are a temp directory: what pacman installs, the
//! previous boot entry, and what a stop at any point leaves of either.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, UNIX_EPOCH};

use fspec_core::apply::Routed;
use fspec_core::runner::{Cmd, Runner};

use super::*;
use crate::uki;

type Hook = Box<dyn FnMut() -> anyhow::Result<()>>;

thread_local! {
    static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

/// Runs the hook a test set for its thread, between two steps of the code under test.
pub(crate) fn step() -> anyhow::Result<()> {
    HOOK.with_borrow_mut(|h| h.as_mut().map_or(Ok(()), |h| h()))
}

/// `f` with `hook` called at each step.
fn hooked<T>(hook: impl FnMut() -> anyhow::Result<()> + 'static, f: impl FnOnce() -> T) -> T {
    HOOK.set(Some(Box::new(hook)));
    let out = f();
    HOOK.set(None);
    out
}

const PIN: &str = "testing-20261221.8";
const FEED: &str = "https://aurorasilicon.org/alarm-aurora/testing/aarch64";
const FSTAB: &str = "# / is not this row\nUUID=4cae / btrfs subvol=root,compress=zstd:1 0 0\n\
                     UUID=4cae\t/home btrfs subvol=home 0 0\nUUID=24bf /boot ext4 defaults 0 2\n";
const CMDLINE: &str = "root=UUID=4cae rw rootflags=subvol=root,compress=zstd:1 quiet";
const MENU: &str = "timeout: 5\ndefault_entry: 1\n\n/Arch Linux ARM (linux-aurora, UKI)\n  protocol: efi\n  path: \
                    boot():/Aurora/limine/linux-aurora/linux.efi\n";
const ENTRY: &str = "\n/previous\n  protocol: efi\n  path: boot():/fspec/previous.efi\n";
const MENU_FILE: &str = "/boot/efi/limine.conf";
const IMAGE: &str = "/boot/efi/fspec/previous.efi";
const UKI: &str = "/boot/efi/Aurora/limine/linux-aurora/linux.efi";
const STATE: &str = "/boot/efi/Aurora/limine/state";
const DB: &str = "/var/lib/pacman/sync/aurora.db";
const SIG: &str = "/var/lib/pacman/sync/aurora.db.sig";
const CONF: &str = "/etc/pacman.conf";
const HOOK_FILE: &str = "/etc/pacman.d/hooks/99-fspec-previous.hook";
const ONE: &str = "/.snapshots/aurora-previous-1";
const TWO: &str = "/.snapshots/aurora-previous-2";
/// When the Mac started; what boots it was built before.
const BOOTED: u64 = 1_700_000_000;

struct Mac {
    w: World,
    installed: Mutex<BTreeMap<String, String>>,
    publications: BTreeMap<String, BTreeMap<String, String>>,
    /// The UUID of each subvolume, by the inode a rename keeps.
    subvolumes: Mutex<BTreeMap<u64, String>>,
    /// Whether this process has checked a signature.
    verified: AtomicBool,
    /// Whether packages changed since Aurora's check ran, in this process and at all.
    unchecked: [AtomicBool; 2],
    /// What pacman was allowed to do and should not have been.
    broken: Mutex<Vec<String>>,
    unmounted: &'static str,
    db_path: &'static str,
    /// Bytes the ESP holds.
    capacity: u64,
    /// The power goes with the first command after one that starts so.
    cut: Option<(&'static str, std::sync::Arc<AtomicBool>)>,
    /// Commands that start so exit 1 without doing anything.
    fails: &'static str,
    /// The runs of Aurora's check that fail whatever is installed, counted from 1.
    unbootable: Range<usize>,
    /// Every command, with the publication pacman ran on: its server, and whose database.
    log: Mutex<Vec<(String, String)>>,
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().flatten() {
        let (from, to) = (entry.path(), to.join(entry.file_name()));
        match entry.file_type().unwrap() {
            t if t.is_symlink() => std::os::unix::fs::symlink(fs::read_link(from).unwrap(), to).unwrap(),
            t if t.is_dir() => copy(&from, &to),
            _ => drop(fs::copy(from, to).unwrap()),
        }
    }
}

fn size(dir: &Path) -> u64 {
    let entries = fs::read_dir(dir).unwrap().flatten();
    entries.map(|e| if e.path().is_dir() { size(&e.path()) } else { e.metadata().unwrap().len() }).sum()
}

/// Versions like `7.3-86`, by number.
fn newer(a: &str, b: &str) -> bool {
    let parts = |v: &str| v.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect::<Vec<u64>>();
    parts(a) > parts(b)
}

fn release(version: &str) -> String {
    format!("{version}-ARCH")
}

/// The unified image of the kernel at `version`, as Aurora builds it.
fn image(version: &str) -> Vec<u8> {
    uki::tests::pe(&[
        (".osrel", b"ID=archarm\n"),
        (".uname", release(version).as_bytes()),
        (".cmdline", format!("{CMDLINE}\n\0").as_bytes()),
        (".linux", format!("MZ {version}").as_bytes()),
        (".initrd", format!("cpio {version}").as_bytes()),
    ])
}

/// Whether the command `line` changes packages.
fn changes(line: &str) -> bool {
    ["pacman -S", "pacman -R", "pacman -U"].iter().any(|c| line.starts_with(c))
        && !["pacman -Sp ", "pacman -Rp "].iter().any(|c| line.starts_with(c))
}

impl Drop for Mac {
    fn drop(&mut self) {
        let broken = std::mem::take(&mut *self.broken.lock().unwrap());
        assert!(std::thread::panicking() || broken.is_empty(), "{broken:#?}");
    }
}

impl Runner for Mac {
    fn run(&self, cmd: &Cmd) -> anyhow::Result<Output> {
        let failed = |why: &str| Ok(Output { status: 1, stderr: why.into(), ..Output::default() });
        if step().is_err() {
            return failed("stopped before it ran");
        }
        let line = cmd.to_string();
        if let Some((at, ran)) = &self.cut
            && (ran.load(SeqCst) || (line.starts_with(at) && ran.swap(true, SeqCst)))
        {
            power_cut();
        }
        self.log.lock().unwrap().push((line.clone(), self.on()));
        if !self.fails.is_empty() && line.starts_with(self.fails) {
            return failed("it failed");
        }
        if changes(&line) {
            self.allow(&line);
        }
        let out = self.answer(cmd, &line)?;
        match step() {
            Ok(()) => Ok(out),
            Err(_) => failed("stopped after it ran"),
        }
    }
}

impl Mac {
    /// Started from the publication [`PIN`], with its kernel, Mesa and Aura.
    fn new() -> Mac {
        let Resource::Distro(d) = aurora_res(&[]).resource else { unreachable!() };
        let w = World::new("aarch64-linux", Some(System::Distro(d)));
        let mut mac = Mac {
            w,
            installed: Mutex::default(),
            publications: BTreeMap::new(),
            subvolumes: Mutex::default(),
            verified: AtomicBool::new(false),
            unchecked: Default::default(),
            broken: Mutex::default(),
            unmounted: "-",
            db_path: "/var/lib/pacman/",
            capacity: 1 << 28,
            cut: None,
            fails: "",
            unbootable: 0..0,
            log: Mutex::default(),
        };
        mac.publish(PIN, &["linux-aurora-7.3-85", "aura-1.0-1", "mesa-aurora-27.0-1", "upower-aurora-1.91-1"]);
        mac.pin(PIN);
        for (name, version) in [("linux-aurora", "7.3-85"), ("aura", "1.0-1"), ("mesa-aurora", "27.0-1")] {
            mac.has(name, version);
        }
        mac.put(CONF, AURORA_CONF);
        mac.put("/etc/fstab", FSTAB);
        mac.put("/proc/stat", format!("cpu 1 2\nbtime {BOOTED}\n"));
        mac.put(STATE, "native\n");
        mac.put(MENU_FILE, MENU);
        mac.put("/boot/efi/m1n1/boot.bin", vec![0; 4096]);
        mac.build("7.3-85");
        mac.start();
        mac
    }

    /// Adds a publication of packages like `linux-aurora-7.3-86`.
    fn publish(&mut self, tag: &str, packages: &[&str]) {
        let split = |p: &&str| {
            let mut parts = p.rsplitn(3, '-');
            let (rel, version, name) = (parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap());
            (name.to_string(), format!("{version}-{rel}"))
        };
        self.publications.insert(tag.into(), packages.iter().map(split).collect());
        let url = format!("{}/aurora.db", fspec_core::aurora::snapshot_url(tag));
        self.w.fetch = std::mem::take(&mut self.w.fetch)
            .with(&url, aurora_db(packages))
            .with(&format!("{url}.sig"), format!("signed {tag}"));
    }

    fn pin(&mut self, tag: &str) {
        let db = &self.w.fetch.bodies[&format!("{}/aurora.db", fspec_core::aurora::snapshot_url(tag))];
        let sha256 = fspec_store::aurora::digest(db);
        self.w.lock.aurora.insert("h".into(), LockedAurora { snapshot: tag.into(), sha256 });
    }

    /// Publishes [`NEXT`] with a newer kernel and pins it.
    fn next(mut self) -> Mac {
        self.publish(NEXT, &["linux-aurora-7.3-86", "aura-1.0-1", "mesa-aurora-27.0-1", "upower-aurora-1.91-1"]);
        self.pin(NEXT);
        self
    }

    fn has(&self, name: &str, version: &str) {
        self.installed.lock().unwrap().insert(name.into(), version.into());
    }

    fn version(&self, name: &str) -> Option<String> {
        self.installed.lock().unwrap().get(name).cloned()
    }

    /// Installs the kernel's files as its package and Aurora's hooks do.
    fn build(&self, version: &str) {
        let modules = self.w.paths.system("/usr/lib/modules");
        let unified = !modules.exists() || self.exists(UKI);
        let _ = fs::remove_dir_all(&modules);
        self.put(&format!("/usr/lib/modules/{}/pkgbase", release(version)), "linux-aurora\n");
        self.put(&format!("/usr/lib/modules/{}/vmlinuz", release(version)), format!("MZ {version}"));
        self.put("/boot/vmlinuz-linux-aurora", format!("MZ {version}"));
        self.put("/boot/initramfs-linux-aurora.img", format!("cpio {version}"));
        if unified {
            self.put(UKI, image(version));
        }
    }

    /// Reboots, into what the kernel image holds.
    fn start(&self) {
        let uki = self.read(UKI).unwrap();
        let file = fs::File::options().write(true).open(self.w.paths.system(UKI)).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(BOOTED - 60)).unwrap();
        self.w.answer("uname -r", 0, &format!("{}\n", uki::text_of(uki::section(&uki, ".uname").unwrap())));
        self.exit();
    }

    /// Ends the process: what fspec knows is what is on disk.
    fn exit(&self) {
        crate::publication::forget(&self.w.cx(Scope::System));
        self.verified.store(false, SeqCst);
        self.unchecked[0].store(false, SeqCst);
    }

    fn limine(&self) -> bool {
        ["native\n", "switched\n"].contains(&self.text(STATE).as_str())
            && !self.exists("/var/lib/omarchy/limine.enabled")
    }

    /// What has to hold whenever pacman changes something, in every test here.
    fn allow(&self, line: &str) {
        // What the apply prepared, which the lock may have left since.
        let prepared = Journal::aurora(&state_dir(&self.w.paths, Scope::System)).unwrap();
        let pin = &prepared.as_ref().unwrap_or(&self.w.lock.aurora["h"]).snapshot;
        let mut broken = Vec::new();
        if self.on() != format!("{pin}+{pin}") {
            broken.push(format!("on {}", self.on()));
        }
        if !self.verified.load(SeqCst) {
            broken.push("before the publication was verified".to_string());
        }
        if self.limine() && self.exists(UKI) {
            if catch_unwind(AssertUnwindSafe(|| self.previous())).is_err() {
                broken.push("without a system to go back to".to_string());
            }
            if !self.text(MENU_FILE).ends_with(ENTRY) {
                broken.push("without the previous entry in the menu".to_string());
            }
        }
        if self.limine() && self.unchecked[0].load(SeqCst) {
            broken.push("before the change ahead of it was checked".to_string());
        }
        self.unchecked.iter().for_each(|u| u.store(true, SeqCst));
        self.broken.lock().unwrap().extend(broken.into_iter().map(|b| format!("`{line}` ran {b}")));
    }

    /// Whether what the menu starts by default is what is installed.
    fn bootable(&self) -> bool {
        let version = self.version("linux-aurora").unwrap();
        self.read(UKI).is_none_or(|uki| uki == image(&version))
            && self.exists(&format!("/usr/lib/modules/{}/vmlinuz", release(&version)))
    }

    fn uuid(&self, path: &Path) -> Option<String> {
        let ino = std::os::unix::fs::MetadataExt::ino(&fs::symlink_metadata(path).ok()?);
        self.subvolumes.lock().unwrap().get(&ino).cloned()
    }

    fn subvolume(&self, path: &Path) {
        let ino = std::os::unix::fs::MetadataExt::ino(&fs::symlink_metadata(path).unwrap());
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let uuid = format!("e7a036b7-7ad7-1d4f-971b-{:012x}", NEXT.fetch_add(1, SeqCst));
        self.subvolumes.lock().unwrap().insert(ino, uuid);
    }

    fn put(&self, path: &str, body: impl AsRef<[u8]>) {
        let path = self.w.paths.system(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn read(&self, path: &str) -> Option<Vec<u8>> {
        fs::read(self.w.paths.system(path)).ok()
    }

    fn text(&self, path: &str) -> String {
        String::from_utf8(self.read(path).unwrap_or_default()).unwrap()
    }

    fn exists(&self, path: &str) -> bool {
        fs::symlink_metadata(self.w.paths.system(path)).is_ok()
    }

    fn delete(&self, path: &str) {
        fs::remove_file(self.w.paths.system(path)).unwrap();
    }

    /// The tag of the server pacman reads, and of the database it has.
    fn on(&self) -> String {
        let server = fspec_core::aurora::server(&self.text(CONF)).unwrap_or_default();
        let server = server.rsplit('/').next().unwrap_or_default();
        let sig = self.text(SIG).replace("signed ", "");
        let db = self.publications.iter().find(|(tag, _)| {
            let url = format!("{}/aurora.db", fspec_core::aurora::snapshot_url(tag));
            self.w.fetch.bodies.get(&url) == self.read(DB).as_ref() && **tag == sig
        });
        format!("{server}+{}", db.map_or("none", |(tag, _)| tag))
    }

    fn answer(&self, cmd: &Cmd, line: &str) -> anyhow::Result<Output> {
        let ok = |stdout: String| Ok(Output { stdout, ..Output::default() });
        let args: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        let last = PathBuf::from(args.last().unwrap_or(&""));
        match (cmd.program.as_str(), &args[..]) {
            ("pacman", ["-Q", "--color", "never"]) => {
                ok(self.installed.lock().unwrap().iter().map(|(n, v)| format!("{n} {v}\n")).collect())
            }
            ("pacman-conf", ["DBPath"]) => ok(format!("{}\n", self.db_path)),
            ("pacman", ["-Sp", "-u", "-d", _, _, _, _, names @ ..] | ["-Rp", "-dd", _, _, names @ ..]) => {
                let provides = |n: &str| match n {
                    "jack2" | "pipewire-jack" => "jack libjack.so=0-64",
                    _ => "",
                };
                let installed = self.installed.lock().unwrap();
                let listed = names.iter().filter(|n| args[0] == "-Rp" || !installed.contains_key(**n));
                ok(listed.map(|n| format!("{n}|1|{}\n", provides(n))).collect())
            }
            ("pacman", ["-Sy"]) => ok(String::new()),
            ("pacman", ["-Qq", names @ ..]) => {
                let installed = self.installed.lock().unwrap();
                // Like -Q, it answers with the package that provides a name.
                let by = |n: &&str| match *n {
                    "rust" if !installed.contains_key("rust") => "rustup".to_string(),
                    n => n.to_string(),
                };
                let asked: Vec<String> = names.iter().map(by).filter(|n| installed.contains_key(n)).collect();
                let names = if names.is_empty() { installed.keys().cloned().collect() } else { asked };
                ok(names.iter().map(|n| format!("{n}\n")).collect())
            }
            ("pacman", ["-Q", names @ ..]) => {
                let installed = self.installed.lock().unwrap();
                let provider =
                    |n: &str| installed.get_key_value(n).or_else(|| installed.get_key_value(&format!("{n}-aurora")));
                let found: Vec<_> = names.iter().filter_map(|n| provider(n)).collect();
                let status = i32::from(found.len() < names.len());
                let stdout = found.iter().map(|(n, v)| format!("{n} {v}\n")).collect();
                let missing = names.iter().filter(|n| provider(n).is_none());
                let stderr = missing.map(|n| format!("error: package '{n}' was not found\n")).collect();
                Ok(Output { status, stdout, stderr })
            }
            ("pacman", ["-R", _, rest @ ..] | ["-Rp", "--print-format", "%n", _, rest @ ..]) => {
                let assumed =
                    rest.iter().take(rest.iter().rposition(|a| *a == "--assume-installed").map_or(0, |i| i + 2));
                let assumed: Vec<&str> = assumed.map(|a| a.split('=').next().unwrap()).collect();
                let names = &rest[assumed.len()..];
                let mut installed = self.installed.lock().unwrap();
                let needs = [("jack2-dbus", "jack2"), ("ffmpeg", "jack")];
                for (by, what) in needs.iter().filter(|(by, _)| installed.contains_key(*by)) {
                    if names.contains(&"jack2") && !assumed.contains(what) {
                        let stdout = format!(":: removing jack2 breaks dependency '{what}' required by {by}\n");
                        return Ok(Output { status: 1, stdout, ..Output::default() });
                    }
                }
                if args[0] == "-Rp" {
                    return ok(names.iter().map(|n| format!("{n}\n")).collect());
                }
                names.iter().for_each(|n| drop(installed.remove(*n)));
                ok(String::new())
            }
            ("pacman", ["-Syu", _, _, _, _, names @ ..]) => match self.transaction(names) {
                Ok(()) => ok(String::new()),
                Err(_) => Ok(Output { status: 1, stderr: "stopped halfway".into(), ..Output::default() }),
            },
            ("vercmp", [a, b]) => ok(if a == b {
                "0"
            } else if newer(a, b) {
                "1"
            } else {
                "-1"
            }
            .into()),
            ("findmnt", [.., path]) => {
                let at = |p: &str| self.w.paths.system(p) == Path::new(path) && p != self.unmounted;
                let mounted =
                    [("/", "btrfs"), ("/boot", "ext4"), ("/boot/efi", "vfat")].into_iter().find(|(p, _)| at(p));
                Ok(Output {
                    status: i32::from(mounted.is_none()),
                    stdout: mounted.map(|(_, fs)| format!("{fs}\n")).unwrap_or_default(),
                    ..Output::default()
                })
            }
            ("df", _) => ok(format!("    Avail\n{}\n", self.capacity - size(&last))),
            ("btrfs", ["subvolume", "snapshot", rest @ ..]) => {
                fs::create_dir(&last)?;
                if rest.first() != Some(&"-r") {
                    for dir in ["etc", "usr"] {
                        copy(&self.w.paths.root.join(dir), &last.join(dir));
                    }
                }
                self.subvolume(&last);
                ok(String::new())
            }
            ("btrfs", ["subvolume", "show", _]) => match self.uuid(&last) {
                Some(uuid) => {
                    let name = last.file_name().unwrap().display();
                    ok(format!(
                        "root/.snapshots/{name}\n\tName: \t\t\t{name}\n\tUUID: \t\t\t{uuid}\n\tParent UUID: \t\t-\n"
                    ))
                }
                None => Ok(Output { status: 1, ..Output::default() }),
            },
            ("btrfs", ["subvolume", "delete", ..]) => {
                // The real one follows a symlink.
                let real = fs::canonicalize(&last)?;
                let ino = std::os::unix::fs::MetadataExt::ino(&fs::metadata(&real)?);
                fs::remove_dir_all(&real)?;
                self.subvolumes.lock().unwrap().remove(&ino);
                ok(String::new())
            }
            ("/usr/bin/aurora-limine-check", _) => {
                let ran = self.log.lock().unwrap().iter().filter(|(l, _)| l == line).count();
                self.unchecked.iter().for_each(|u| u.store(false, SeqCst));
                match self.unbootable.contains(&ran) || !self.bootable() {
                    true => Ok(Output {
                        status: 1,
                        stdout: "ok: state native\nFAIL: .linux differs: stale UKI\n".into(),
                        ..Output::default()
                    }),
                    false => ok(String::new()),
                }
            }
            ("pacman-key", ["--verify", sig, db]) => {
                let (sig, db) = (fs::read_to_string(sig)?, fs::read(db)?);
                let signed = |tag: &String| {
                    let url = format!("{}/aurora.db", fspec_core::aurora::snapshot_url(tag));
                    self.w.fetch.bodies.get(&url) == Some(&db)
                };
                let good = self.publications.keys().any(|tag| signed(tag) && sig == format!("signed {tag}"));
                self.verified.store(good, SeqCst);
                Ok(Output { status: i32::from(!good), stderr: "BAD signature".into(), ..Output::default() })
            }
            ("sh", _) => self.shell(&args),
            _ => self.w.runner.run(cmd),
        }
    }

    fn shell(&self, args: &[&str]) -> anyhow::Result<Output> {
        let ran = std::process::Command::new("sh").args(args).output()?;
        let stderr = String::from_utf8_lossy(&ran.stderr).into_owned();
        Ok(Output { status: ran.status.code().unwrap_or(1), stderr, ..Output::default() })
    }

    /// `pacman -Syu names`: upgrades what is older, and sets a named package to the version of the
    /// repo even when that is a downgrade.
    fn transaction(&self, names: &[&str]) -> anyhow::Result<()> {
        let kernel = self.version("linux-aurora");
        let on = self.on();
        let (server, db) = on.split_once('+').unwrap();
        // A database that is not there, or not the server's, is downloaded.
        let ours = self.publications.get(db).or_else(|| self.publications.get(server)).unwrap();
        {
            let mut installed = self.installed.lock().unwrap();
            for (name, version) in ours {
                if installed.get(name).is_some_and(|live| newer(version, live)) || names.contains(&name.as_str()) {
                    installed.insert(name.clone(), version.clone());
                }
            }
            for name in names.iter().filter(|n| !ours.contains_key(**n)) {
                installed.insert(name.to_string(), "1".into());
            }
        }
        step()?;
        let now = self.version("linux-aurora");
        if now != kernel {
            self.build(&now.unwrap());
        }
        step()?;
        // Aurora's hook writes the menu anew, and fspec's follows by name.
        let file = if self.exists(UKI) { "linux.efi" } else { "Image" };
        self.put(MENU_FILE, MENU.replace("linux.efi", file));
        step()?;
        if let Some(exec) = self.text(HOOK_FILE).lines().find_map(|l| l.strip_prefix("Exec = /bin/sh ")) {
            let at = |p: &str| self.w.paths.system(p).display().to_string();
            self.shell(&[&at(exec), &at("/boot/efi")]).unwrap();
        }
        step()
    }

    fn cx(&self) -> Cx<'_> {
        Cx { runner: self, ..self.w.cx(Scope::System) }
    }

    fn apply_all(&self, want: &[Desired]) -> anyhow::Result<Plan> {
        let plan = apply_scope(&self.cx(), &ALL, want)?;
        assert!(!self.limine() || !self.unchecked[1].load(SeqCst), "done with nothing said about what boots next");
        Ok(plan)
    }

    fn apply(&self, packages: &[&str]) -> anyhow::Result<Plan> {
        self.apply_all(&[aurora_res(packages)])
    }

    fn error(&self, packages: &[&str]) -> String {
        format!("{:#}", self.apply(packages).unwrap_err())
    }

    fn plan(&self, packages: &[&str]) -> Plan {
        let state = self.w.state(Scope::System);
        plan_scope(&self.cx(), &ALL, &[aurora_res(packages)], &state).unwrap()
    }

    /// The commands since the last call.
    fn take(&self) -> Vec<(String, String)> {
        std::mem::take(&mut self.log.lock().unwrap())
    }

    /// The transactions since the last call, and what pacman ran on for each.
    fn transactions(&self) -> Vec<(String, String)> {
        self.take().into_iter().filter(|(l, _)| changes(l)).collect()
    }

    /// The snapshot the previous entry boots, after a check that it would.
    fn previous(&self) -> String {
        let bytes = self.read(IMAGE).expect("an image");
        let line = uki::text_of(uki::section(&bytes, ".cmdline").unwrap());
        let snapshot = line.split("subvol=root").nth(1).unwrap().split(',').next().unwrap().to_string();
        let subvolume = self.w.paths.system(&snapshot);
        assert!(self.uuid(&subvolume).is_some() && subvolume.is_dir(), "{snapshot} is gone");
        let version = uki::text_of(uki::section(&bytes, ".uname").unwrap()).replace("-ARCH", "");
        uki::verify(&image(&version), &bytes, &line).unwrap();
        assert!(subvolume.join("usr/lib/modules").join(release(&version)).is_dir());
        assert!(self.text(&format!("{snapshot}/etc/fstab")).contains(&format!("subvol=root{snapshot},")));
        assert!(self.exists(&format!("{snapshot}{}", fspec_core::aurora::PREVIOUS_GUARD)));
        snapshot
    }

    fn conf_of(tag: &str) -> String {
        AURORA_CONF.replace(PIN, tag)
    }
}

/// A Mac with the previous entry fspec keeps.
fn kept() -> Mac {
    let mac = Mac::new();
    mac.apply(&[]).unwrap();
    mac.take();
    mac
}

#[test]
fn the_first_apply_keeps_the_running_system_and_changes_no_package() {
    let mac = Mac::new();
    mac.put(CONF, AURORA_CONF.replace(&fspec_core::aurora::snapshot_url(PIN), FEED));
    mac.apply(&[]).unwrap();
    assert_eq!(mac.transactions(), []);
    assert_eq!((mac.previous().as_str(), mac.on()), (ONE, format!("{PIN}+{PIN}")));
    assert_eq!(mac.text(CONF), AURORA_CONF);
    assert_eq!(mac.text("/etc/fstab"), FSTAB);
    assert!(!mac.exists(fspec_core::aurora::PREVIOUS_GUARD));
    assert_eq!(mac.text(MENU_FILE), format!("{MENU}{ENTRY}"));
    let plan = mac.plan(&[]);
    assert!(plan.changes.is_empty() && plan.unsupported.is_empty(), "{plan}");
}

#[test]
fn a_kernel_change_swaps_the_kept_system_only_once_it_is_on_disk() {
    let mac = kept().next();
    mac.apply(&[]).unwrap();
    assert_eq!((mac.previous().as_str(), mac.exists(ONE)), (TWO, false));
    assert_eq!(mac.version("linux-aurora").as_deref(), Some("7.3-86"));
    assert_eq!(mac.text(MENU_FILE), format!("{MENU}{ENTRY}"));
    let log = mac.take();
    let at = |part: &str| {
        let part = part.replace("ROOT", &mac.w.paths.root.display().to_string());
        log.iter().position(|(l, _)| l.starts_with(&part)).unwrap_or_else(|| panic!("{part} in {log:#?}"))
    };
    let order = [
        at("btrfs subvolume snapshot ROOT/ ROOT/.snapshots/aurora-previous-new-"),
        at(&format!("sync -f ROOT{TWO}")),
        at("sync -f ROOT/boot/efi"),
        at(&format!("btrfs subvolume delete --recursive ROOT{ONE}")),
        at("pacman -Syu"),
    ];
    assert!(order.is_sorted(), "{order:?} {log:#?}");
    // Rebooted, the next change keeps this one.
    mac.start();
    let mut mac = mac;
    mac.publish("testing-20261222.1", &["linux-aurora-7.3-87"]);
    mac.pin("testing-20261222.1");
    mac.apply(&[]).unwrap();
    assert_eq!((mac.previous().as_str(), mac.exists(TWO)), (ONE, false));
}

/// Runs `act` on a Mac from `set` with a stop at each step in turn, and hands each to `check` with
/// what `act` still returned.
fn stopped_at_each_step(
    set: impl Fn() -> Mac + Sync,
    act: impl Fn(&Mac) -> bool + Sync,
    stop: fn(),
    check: impl Fn(Mac, bool) + Sync,
) {
    let (next, steps) = (AtomicUsize::new(0), AtomicUsize::new(usize::MAX));
    let one = |n: usize| {
        let mac = set();
        let taken = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = taken.clone();
        let hook = move || {
            count.set(count.get() + 1);
            if count.get() == n + 1 {
                stop();
                anyhow::bail!("stopped");
            }
            Ok(())
        };
        let done = catch_unwind(AssertUnwindSafe(|| hooked(hook, || act(&mac))));
        HOOK.set(None);
        if taken.get() > n {
            return check(mac, done.unwrap_or(false));
        }
        assert!(done.is_ok(), "it fails without a stop");
        steps.fetch_min(n, SeqCst);
    };
    std::thread::scope(|threads| {
        for _ in 0..8 {
            threads.spawn(|| {
                while let n = next.fetch_add(1, SeqCst)
                    && n < steps.load(SeqCst)
                {
                    one(n);
                }
            });
        }
    });
    assert!(steps.load(SeqCst) > 15, "only {steps:?} steps");
}

fn kernel_of(mac: &Mac) -> String {
    let uki = mac.read(IMAGE).unwrap();
    uki::text_of(uki::section(&uki, ".uname").unwrap())
}

/// Applies until it works, as the errors say to.
fn recovered(mac: &Mac, want: &[Desired]) {
    if !mac.bootable() {
        let err = format!("{:#}", mac.apply_all(want).unwrap_err());
        assert!(err.contains("do not reboot") || err.contains("reboot first"), "{err}");
        // aurora-limine-update, by hand.
        mac.build(&mac.version("linux-aurora").unwrap());
        mac.start();
    }
    mac.apply_all(want).unwrap();
    mac.previous();
    let pin = &mac.w.lock.aurora["h"].snapshot;
    assert!(mac.bootable() && mac.on() == format!("{pin}+{pin}"));
    assert!(mac.text(MENU_FILE).ends_with(ENTRY));
    assert!(!mac.w.paths.system("/var/lib/fspec/boot-unconfirmed").exists());
}

#[test]
fn a_failure_at_any_step_leaves_a_previous_system_and_the_old_pacman() {
    stopped_at_each_step(
        || kept().next(),
        |mac| mac.apply(&[]).is_ok(),
        || {},
        |mac, done| {
            mac.previous();
            if !done {
                assert_eq!(kernel_of(&mac), release("7.3-85"));
                assert_eq!((mac.text(CONF).as_str(), mac.on()), (AURORA_CONF, format!("{PIN}+{PIN}")));
            }
            recovered(&mac, &[aurora_res(&[])]);
        },
    );
}

fn power_cut() {
    // Without the message a panic prints.
    std::panic::resume_unwind(Box::new("power cut"))
}

/// After a cut the Mac starts what is installed or the previous system, and the next apply gets
/// it to `want`.
fn survives(mac: Mac, want: &[Desired]) {
    mac.previous();
    assert!(mac.bootable() || mac.text(MENU_FILE).ends_with(ENTRY), "nothing in the menu starts");
    let conf = mac.text(CONF);
    assert!(fspec_core::aurora::check_conf(&conf).is_ok(), "{conf}");
    assert!(mac.read(DB).is_none_or(|db| crate::publication::is_whole(&db)));
    mac.start();
    recovered(&mac, want);
}

#[test]
fn a_power_cut_at_any_step_of_a_kernel_change_is_recovered() {
    let act = |mac: &Mac| mac.apply(&[]).is_ok();
    stopped_at_each_step(|| kept().next(), act, power_cut, |mac, _| survives(mac, &[aurora_res(&[])]));
}

fn named(name: &str) -> Desired {
    pkg(name, json!({"kind": "pacman"}), "pinned")
}

const BTOP: &str = "pacman -Syu --noconfirm --needed --overwrite /etc/* btop";

/// Two packages to remove and one that does not install, on the first apply that pins.
fn failing() -> Mac {
    let mac = kept();
    mac.apply_all(&[aurora_res(&[]), named("htop"), named("jq")]).unwrap();
    mac.put(CONF, AURORA_CONF.replace(&fspec_core::aurora::snapshot_url(PIN), FEED));
    mac.delete(DB);
    mac.delete(SIG);
    let mut mac = mac.next();
    mac.fails = BTOP;
    mac.take();
    mac
}

#[test]
fn a_power_cut_at_any_step_of_an_apply_that_rolls_back_is_recovered() {
    let want = [aurora_res(&[]), named("btop")];
    let act = |mac: &Mac| mac.apply_all(&want).is_ok();
    stopped_at_each_step(failing, act, power_cut, |mut mac, _| {
        mac.fails = "";
        survives(mac, &want);
    });
}

#[test]
fn a_power_cut_at_any_step_of_a_recovery_is_recovered() {
    let want = [aurora_res(&[]), named("htop"), named("jq")];
    let cut = || {
        let mac = failing();
        let journal = mac.w.paths.system("/var/lib/fspec/journal.json");
        // With both removals done and their undo on record.
        let hook = move || {
            let steps = fs::read_to_string(&journal).unwrap_or_default();
            assert!(steps.matches("-Syu").count() < 2 || !HALT.get());
            Ok(())
        };
        HALT.set(true);
        assert!(catch_unwind(AssertUnwindSafe(|| hooked(hook, || mac.apply_all(&want[..1])))).is_err());
        HALT.set(false);
        HOOK.set(None);
        mac.start();
        mac
    };
    let act = |mac: &Mac| mac.apply_all(&want).is_ok();
    stopped_at_each_step(cut, act, power_cut, |mac, _| survives(mac, &want));
}

thread_local! {
    static HALT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[test]
fn a_rollback_to_generation_zero_changes_packages_on_the_pin_with_a_system_to_go_back_to() {
    let installed = || {
        let mac = kept();
        mac.apply_all(&[aurora_res(&[]), named("htop"), named("jq")]).unwrap();
        mac.take();
        mac.next()
    };
    let mac = installed();
    mac.apply_all(&[]).unwrap();
    let on = format!("{NEXT}+{NEXT}");
    let removed = ["htop", "jq"].map(|n| (format!("pacman -R --noconfirm {n}"), on.clone()));
    let ran = mac.transactions();
    assert!(removed.iter().all(|r| ran.contains(r)), "{ran:#?}");

    let mut mac = installed();
    mac.fails = "pacman -R --noconfirm jq";
    let err = format!("{:#}", mac.apply_all(&[]).unwrap_err());
    assert!(err.contains("rolled back"), "{err}");
    // The undo took the pinned kernel, and the one that ran before it is kept.
    assert!(mac.transactions().contains(&(format!("{UPGRADE} htop"), format!("{NEXT}+{NEXT}"))));
    assert_eq!((mac.version("linux-aurora").as_deref(), mac.previous().as_str()), (Some("7.3-86"), TWO));

    let act = |mac: &Mac| mac.apply_all(&[]).is_ok();
    stopped_at_each_step(installed, act, power_cut, |mac, _| survives(mac, &[aurora_res(&[]), named("jq")]));
}

#[test]
fn a_second_removal_is_undone_only_after_the_first_was_checked() {
    let mut mac = failing();
    // Both removals pass, the install of btop fails without a change, then the undos.
    mac.unbootable = 4..6;
    let err = format!("{:#}", mac.apply_all(&[aurora_res(&[]), named("btop")]).unwrap_err());
    assert_eq!(err.matches("do not reboot").count(), 2, "{err}");
    let log: Vec<String> = mac.take().into_iter().map(|(l, _)| l).collect();
    let undo = |n: &str| log.iter().rposition(|l| *l == format!("{UPGRADE} {n}")).unwrap();
    let (first, second) = (undo("htop").min(undo("jq")), undo("htop").max(undo("jq")));
    assert!(log[first..second].iter().any(|l| l.contains("limine-check")), "{log:#?}");
}

#[test]
fn a_mac_that_failed_its_boot_check_is_not_done_until_it_passes() {
    let mut mac = kept().next();
    // The check ahead of the kernel's own replacement passes.
    mac.unbootable = 2..99;
    assert!(mac.error(&[]).contains("do not reboot"));
    assert_eq!(mac.transactions().len(), 1);
    // The packages are in, so pacman has nothing to do, and the default entry is as broken.
    mac.unbootable = 1..99;
    assert!(mac.error(&[]).contains("do not reboot"));
    assert_eq!(mac.transactions(), []);
    // The same with nothing to apply at all.
    mac.pin(PIN);
    assert!(mac.plan(&[]).changes.is_empty());
    assert!(mac.error(&[]).contains("do not reboot"));
    mac.pin(NEXT);
    mac.unbootable = 0..0;
    recovered(&mac, &[aurora_res(&[])]);
}

#[test]
fn a_damaged_cache_is_downloaded_again_and_never_used() {
    let cached = |f: &str| format!("/var/cache/fspec/aurora/{NEXT}/{f}");
    let other = || aurora_db(&["linux-aurora-7.3-99", "htop-1-1"]);
    let damage: [(&str, Vec<u8>); 3] =
        [("aurora.db.sig", vec![]), ("aurora.db.sig", b"signed testing-20261221.8".to_vec()), ("aurora.db", other())];
    for (file, bytes) in damage {
        let mut mac = kept().next();
        let good = [cached("aurora.db"), cached("aurora.db.sig")];
        crate::aurora_lines(&mac.cx());
        let before = good.each_ref().map(|f| mac.read(f).unwrap());
        mac.exit();
        mac.put(&cached(file), &bytes);
        let fetch = std::mem::take(&mut mac.w.fetch);
        assert!(mac.error(&[]).contains(NEXT), "offline, there is nothing to run on");
        assert_eq!((mac.transactions(), mac.text(CONF).as_str()), (vec![], AURORA_CONF));
        mac.w.fetch = fetch;
        mac.apply(&[]).unwrap();
        assert_eq!(good.each_ref().map(|f| mac.read(f).unwrap()), before);
    }
}

#[test]
fn a_snapshot_fspec_has_no_record_of_is_never_deleted() {
    let foreign = |mac: &Mac| {
        fs::create_dir(mac.w.paths.system(TWO)).unwrap();
        mac.subvolume(&mac.w.paths.system(TWO));
    };
    // Someone's snapshot of the one fspec made, which has its record inside.
    let copied = |mac: &Mac| {
        copy(&mac.w.paths.system(ONE), &mac.w.paths.system(TWO));
        mac.subvolume(&mac.w.paths.system(TWO));
    };
    for set in [&foreign as &dyn Fn(&Mac), &copied] {
        let mac = kept().next();
        set(&mac);
        let err = mac.error(&[]);
        assert!(err.contains(&format!("{TWO} is in the way")), "{err}");
        assert!(mac.exists(TWO) && mac.previous() == ONE && mac.text(CONF) == AURORA_CONF);
    }
    // One fspec made, with either record gone.
    for record in ["/var/lib/fspec/aurora-previous.json", &format!("{ONE}/etc/fspec/aurora-previous")] {
        let mac = kept();
        mac.delete(IMAGE);
        mac.delete(record);
        assert!(mac.error(&[]).contains(&format!("{ONE} is in the way")), "{record}");
        assert!(mac.exists(ONE));
    }
}

#[test]
fn nothing_else_may_write_the_repo_the_pin_holds() {
    let mac = kept();
    fs::create_dir_all(mac.w.paths.system("/etc/pacman.d")).unwrap();
    let backends: Vec<&dyn Backend> = ALL.into_iter().chain([&fspec_files::FileBackend as &dyn Backend]).collect();
    let refused = |path: &str| {
        let file = json!({"kind": "file", "path": path, "content": "x"});
        let file = Desired { resource: serde_json::from_value(file).unwrap(), owner: None };
        let state = mac.w.state(Scope::System);
        let plan = plan_scope(&mac.cx(), &backends, &[aurora_res(&[]), file], &state).unwrap();
        plan.unsupported.iter().any(|u| u.contains("is distro's alone on this host"))
    };
    std::os::unix::fs::symlink(mac.w.paths.system("/etc"), mac.w.paths.system("/srv")).unwrap();
    for path in ["/etc/pacman.conf", "/etc/pacman.d/../pacman.conf", "/srv/pacman.conf"] {
        assert!(refused(path), "{path}");
    }
    assert!(!refused("/etc/pacman.d/mirrorlist") && !refused("/etc/pacman.d/extra.conf"));
    mac.put(CONF, AURORA_CONF.replacen("[options]", "[options]\nInclude = /etc/pacman.d/*.conf", 1));
    assert!(refused("/etc/pacman.d/extra.conf") && !refused("/etc/makepkg.conf"));

    // A name for it that the plan does not see through is caught when the apply commits, also
    // when no package changes.
    let mac = kept();
    fs::create_dir_all(mac.w.paths.system("/run")).unwrap();
    fs::create_dir_all(mac.w.paths.system("/var")).unwrap();
    std::os::unix::fs::symlink(mac.w.paths.system("/run"), mac.w.paths.system("/var/run")).unwrap();
    let rolling = AURORA_CONF.replace(&fspec_core::aurora::snapshot_url(PIN), FEED);
    let file = json!({"kind": "file", "path": "/var/run/../etc/pacman.conf", "content": rolling});
    let file = Desired { resource: serde_json::from_value(file).unwrap(), owner: None };
    let err = format!("{:#}", apply_scope(&mac.cx(), &backends, &[aurora_res(&[]), file]).unwrap_err());
    assert!(err.contains(&format!("took pacman off {PIN}")), "{err}");
    assert_eq!((mac.text(CONF).as_str(), mac.transactions()), (AURORA_CONF, vec![]));

    // Anything else that moves it, with no install to notice.
    let mac = kept().next();
    let (conf, db) = (mac.w.paths.system(CONF), mac.w.paths.system(DB));
    let new = mac.w.fetch.bodies[&format!("{}/aurora.db", fspec_core::aurora::snapshot_url(NEXT))].clone();
    mac.has("linux-aurora", "7.3-86");
    mac.build("7.3-86");
    mac.start();
    let hook = move || {
        if fs::read(&db).is_ok_and(|b| b == new) {
            fs::write(&conf, AURORA_CONF.replace(&fspec_core::aurora::snapshot_url(PIN), FEED)).unwrap();
        }
        Ok(())
    };
    let err = format!("{:#}", hooked(hook, || mac.apply(&[])).unwrap_err());
    assert!(err.contains(&format!("took pacman off {NEXT}")), "{err}");
    assert_eq!(mac.transactions(), []);
}

#[test]
fn a_command_alone_gets_no_package_change_past_the_gate() {
    // Whatever gave it, and with nothing prepared ahead of it.
    let remove = Cmd::new("pacman").args(["-R", "--noconfirm", "htop"]);
    let run = |mac: &Mac, undoing: bool| {
        let direct = mac.cx();
        Routed { cx: &direct, backends: &ALL, undoing }.run(&remove).map(drop)
    };
    let installed = || {
        let mac = kept();
        mac.apply(&["htop"]).unwrap();
        mac.take();
        mac
    };
    let mac = installed();
    mac.delete(IMAGE);
    let err = format!("{:#}", run(&mac, false).unwrap_err());
    assert!(err.contains("`pacman -R --noconfirm htop` did not run"), "{err}");
    let mac = installed().next();
    let err = format!("{:#}", run(&mac, false).unwrap_err());
    assert!(err.contains(&format!("pacman is not on {NEXT}")), "{err}");
    assert_eq!(mac.transactions(), []);

    // An undo puts back what it needs first.
    mac.delete(IMAGE);
    run(&mac, true).unwrap();
    mac.previous();
    assert_eq!(mac.transactions(), [("pacman -R --noconfirm htop".to_string(), format!("{NEXT}+{NEXT}"))]);
}

#[test]
fn a_mac_the_spec_does_not_name_as_one_changes_no_package() {
    let mut w = World::on("arch", &[]);
    for (path, body) in [("/proc/device-tree/compatible", "apple,j604\0apple,arm-platform\0"), (CONF, AURORA_CONF)] {
        let path = w.paths.system(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    w.lock = Lock::default();
    w.answer("pacman -Q", 1, "");
    let err = format!("{:#}", w.apply(Scope::System, &[named("htop")]).unwrap_err());
    assert!(err.contains("declare arch(hardware = \"aurora-silicon\")"), "{err}");
    assert_eq!(pacman_changes(&w), Vec::<String>::new());
}

#[test]
fn only_the_two_snapshots_of_the_entry_are_ever_deleted() {
    let mac = kept().next();
    let outside = mac.w.paths.system("/home/kyan/keep");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(mac.w.paths.system("/.snapshots/aurora-previous-mine")).unwrap();
    let slot = mac.w.paths.system(TWO);
    std::os::unix::fs::symlink(&outside, &slot).unwrap();
    // btrfs itself would answer for the subvolume behind the link.
    mac.subvolume(&slot);
    assert!(mac.error(&[]).contains(&format!("{TWO} is not a directory, so fspec leaves it alone")));
    assert!(outside.is_dir());
    fs::remove_file(&slot).unwrap();
    let one = mac.uuid(&mac.w.paths.system(ONE));
    mac.subvolumes.lock().unwrap().retain(|_, uuid| one.as_ref() == Some(uuid));

    fs::create_dir(&slot).unwrap();
    assert!(mac.error(&[]).contains(&format!("{TWO} is not a snapshot fspec made")));
    assert!(slot.is_dir());
    fs::remove_dir(&slot).unwrap();
    assert_eq!((mac.previous().as_str(), mac.text(CONF).as_str()), (ONE, AURORA_CONF));

    mac.apply(&[]).unwrap();
    assert!(mac.exists("/.snapshots/aurora-previous-mine") && !mac.exists(ONE));
}

#[test]
fn an_image_that_cannot_be_read_keeps_its_snapshot() {
    let mac = kept().next();
    let whole = mac.read(IMAGE).unwrap();
    for broken in [&b"not a PE file"[..], &whole[..700]] {
        mac.put(IMAGE, broken);
        assert!(mac.error(&[]).contains("previous.efi does not say which snapshot it boots"));
        assert!(mac.exists(ONE) && mac.text(CONF) == AURORA_CONF);
    }
    mac.put(IMAGE, whole);
    assert_eq!(mac.previous(), ONE);
}

#[test]
fn a_limine_mac_that_cannot_be_read_changes_nothing() {
    let refused = |mac: &Mac, why: &str| {
        let plan = mac.plan(&[]);
        assert!(plan.unsupported.iter().any(|u| u.contains(why)), "{why}: {plan}");
        mac.apply(&[]).unwrap_err();
        assert_eq!((mac.transactions(), mac.text(CONF).as_str()), (vec![], AURORA_CONF));
    };
    for dir in ["/", "/boot", "/boot/efi"] {
        let mut mac = kept().next();
        mac.unmounted = dir;
        refused(&mac, &format!("{dir} is not mounted"));
    }
    let mac = kept().next();
    mac.put(STATE, "later\n");
    refused(&mac, "says `later`");
    mac.delete(STATE);
    refused(&mac, "no GRUB install is there either");
    fs::create_dir(mac.w.paths.system(STATE)).unwrap();
    refused(&mac, &format!("reading {STATE}"));
    let mac = kept().next();
    mac.delete(UKI);
    refused(&mac, "linux.efi is missing");
}

/// Why there is no entry, what makes it so, and whether Aurora's check still runs.
type Case<'a> = (&'a str, &'a dyn Fn(&Mac), bool);

#[test]
fn only_an_install_that_starts_another_way_gets_no_entry() {
    let grub = |mac: &Mac| {
        fs::remove_dir_all(mac.w.paths.system("/boot/efi/Aurora/limine")).unwrap();
        mac.put("/boot/grub/grub.cfg", "");
        mac.put("/boot/efi/EFI/BOOT/BOOTAA64.EFI", "");
    };
    let plain = |mac: &Mac| {
        mac.delete(UKI);
        mac.put(MENU_FILE, MENU.replace("linux.efi", "Image"));
    };
    let cases: [Case; 4] = [
        ("GRUB starts it", &grub, false),
        ("GRUB starts it until its move", &|m| m.put(STATE, "pending\n"), false),
        ("Omarchy writes its boot menu", &|m| m.put("/var/lib/omarchy/limine.enabled", ""), false),
        ("without a unified image", &plain, true),
    ];
    for (why, set, checked) in cases {
        let mac = Mac::new().next();
        set(&mac);
        let lines = crate::aurora_lines(&mac.cx());
        assert!(lines[1].contains("not kept as a previous boot entry") && lines[1].contains(why), "{lines:?}");
        mac.apply(&[]).unwrap();
        assert!(!mac.exists(IMAGE) && !mac.exists(HOOK_FILE), "{why}");
        assert_eq!(mac.version("linux-aurora").as_deref(), Some("7.3-86"));
        let log = mac.take();
        assert_eq!(log.iter().any(|(l, _)| l == "/usr/bin/aurora-limine-check --require"), checked, "{why}");
    }
}

#[test]
fn an_entry_that_would_not_start_fails_the_apply() {
    // The hook that adds it does nothing.
    let mac = kept().next();
    let root = mac.w.paths.root.clone();
    let script = root.join("etc/fspec/aurora-previous.sh");
    let hook = move || {
        // Only once the entry was made and checked, as pacman starts.
        if fs::read_to_string(root.join("etc/pacman.conf")).unwrap().contains(NEXT) {
            fs::write(&script, "exit 0").unwrap();
        }
        Ok(())
    };
    let err = format!("{:#}", hooked(hook, || mac.apply(&[])).unwrap_err());
    assert!(err.contains("do not reboot") && err.contains("limine.conf has no previous entry"), "{err}");

    // Without its image or a menu the hook says so instead of passing.
    let mac = kept();
    let run = || {
        let at = |p: &str| mac.w.paths.system(p).display().to_string();
        mac.shell(&[&at("/etc/fspec/aurora-previous.sh"), &at("/boot/efi")]).unwrap()
    };
    mac.put(MENU_FILE, MENU);
    assert_eq!([run().status, run().status], [0, 0]);
    assert_eq!(mac.text(MENU_FILE), format!("{MENU}{ENTRY}"));
    mac.delete(MENU_FILE);
    assert!(run().status == 1 && run().stderr.contains("limine.conf is missing"));
    mac.put(MENU_FILE, MENU);
    mac.delete(IMAGE);
    assert!(run().status == 1 && mac.text(MENU_FILE) == MENU);
}

#[test]
fn a_missing_or_changed_part_of_the_entry_is_drift_and_comes_back() {
    let mac = kept();
    let repaired = |note: &str, slot: &str| {
        let plan = mac.plan(&[]).to_string();
        assert!(plan.contains(note), "{note}: {plan}");
        mac.apply(&[]).unwrap();
        assert_eq!((mac.previous().as_str(), mac.transactions()), (slot, vec![]));
        assert!(mac.plan(&[]).changes.is_empty());
        assert_eq!(mac.text(MENU_FILE), format!("{MENU}{ENTRY}"));
    };
    // A hand-run aurora-limine-update writes the menu without it, and no pacman hook follows.
    mac.put(MENU_FILE, MENU);
    repaired("limine.conf has no previous entry", ONE);
    let mut changed = mac.read(IMAGE).unwrap();
    changed[600] ^= 1;
    mac.put(IMAGE, changed);
    repaired("is not the file fspec wrote", TWO);
    fs::remove_dir_all(mac.w.paths.system(TWO)).unwrap();
    repaired("has no snapshot /.snapshots/aurora-previous-2", ONE);
    mac.delete(IMAGE);
    repaired("has no /boot/efi/fspec/previous.efi", ONE);
    assert!(!mac.exists(TWO));
}

#[test]
fn a_kernel_that_has_not_booted_is_never_kept() {
    let refused = |mac: &Mac, why: &str| {
        let err = mac.error(&[]);
        assert!(err.contains(why), "{why}: {err}");
        assert_eq!((mac.previous().as_str(), mac.text(CONF).as_str(), mac.transactions()), (ONE, AURORA_CONF, vec![]));
    };
    let mac = kept().next();
    mac.w.answer("uname -r", 0, "7.3-84-ARCH\n");
    refused(&mac, "runs kernel 7.3-84-ARCH, and 7.3-85-ARCH is installed; reboot first");
    mac.start();

    // The same release, with an initramfs or command line rebuilt since the Mac started.
    mac.build("7.3-85");
    refused(&mac, "rebuilt after this Mac started; reboot first");
    mac.start();
    mac.put("/boot/initramfs-linux-aurora.img", "cpio other");
    refused(&mac, "does not hold /boot/initramfs-linux-aurora.img");
    mac.put("/boot/initramfs-linux-aurora.img", "");
    refused(&mac, "does not hold /boot/initramfs-linux-aurora.img");
    mac.build("7.3-85");
    mac.start();
    mac.put("/boot/vmlinuz-linux-aurora", "MZ other");
    refused(&mac, "does not hold /boot/vmlinuz-linux-aurora");
    mac.put("/boot/vmlinuz-linux-aurora", "MZ 7.3-85");
    // An install cut off before the modules package brought its kernel.
    let packaged = format!("/usr/lib/modules/{}/vmlinuz", release("7.3-85"));
    mac.put(&packaged, "MZ other");
    refused(&mac, &format!("does not hold {packaged}"));
    mac.delete(&packaged);
    refused(&mac, &format!("reading {packaged}"));

    // A rebuilt image is no matter while the kernel stays and one that worked is kept.
    let mac = kept();
    mac.build("7.3-85");
    mac.apply(&["htop"]).unwrap();
    assert_eq!(mac.previous(), ONE);
}

#[test]
fn a_symlink_in_the_snapshot_never_reaches_the_running_system() {
    for (link, target) in
        [("/etc/fstab", "/etc/fstab.real"), ("/etc/fspec", "/srv/fspec"), ("/etc/pacman.d", "/srv/pacman.d")]
    {
        let mac = Mac::new();
        let (at, real) = (mac.w.paths.system(link), mac.w.paths.system(target));
        fs::create_dir_all(real.parent().unwrap()).unwrap();
        match fs::rename(&at, &real) {
            Ok(()) => {}
            Err(_) => fs::create_dir(&real).unwrap(),
        }
        std::os::unix::fs::symlink(&real, &at).unwrap();
        let err = mac.error(&[]);
        assert!(err.contains(&format!("{link} is a symlink")), "{err}");
        assert_eq!(mac.text("/etc/fstab"), FSTAB);
        assert!(!mac.exists(fspec_core::aurora::PREVIOUS_GUARD) && !mac.exists(ONE));
    }
}

#[test]
fn a_full_esp_stops_the_apply_before_pacman_conf_and_pacman() {
    let mut mac = kept().next();
    let image = image("7.3-85").len() as u64;
    // Room for the copy, a larger kernel and Aurora's own margin, and none for the new Stage 2.
    mac.capacity = size(&mac.w.paths.system("/boot/efi")) + image * 5 / 4 + (4 << 20) + 2048;
    let err = mac.error(&[]);
    assert!(err.contains("/boot/efi has 4 MiB free, and the previous entry beside a new kernel needs 5"), "{err}");
    assert_eq!((mac.previous().as_str(), mac.text(CONF).as_str(), mac.transactions()), (ONE, AURORA_CONF, vec![]));

    // An interrupted run's file is gone before the space is counted.
    mac.capacity += 4096;
    mac.put(&format!("{IMAGE}.new"), vec![0; 1 << 20]);
    mac.apply(&[]).unwrap();
    assert_eq!((mac.previous().as_str(), mac.exists(&format!("{IMAGE}.new"))), (TWO, false));
}

#[test]
fn a_copy_that_reads_back_differently_anywhere_is_refused() {
    let mac = kept().next();
    let staged = mac.w.paths.system(format!("{IMAGE}.new"));
    // The DOS stub, which no section covers.
    let corrupt = move || {
        if let Ok(mut bytes) = fs::read(&staged) {
            bytes[0x50] ^= 1;
            fs::write(&staged, bytes).unwrap();
        }
        Ok(())
    };
    let err = format!("{:#}", hooked(corrupt, || mac.apply(&[])).unwrap_err());
    assert!(err.contains("did not read back as written"), "{err}");
    assert_eq!((mac.previous().as_str(), mac.text(CONF).as_str()), (ONE, AURORA_CONF));
}

#[test]
fn a_pin_change_protects_and_picks_auroras_packages_by_the_new_publication() {
    let mac = kept();
    let named = |n: &str| pkg(n, json!({"kind": "pacman"}), "pinned");
    mac.apply_all(&[aurora_res(&["mesa-aurora", "htop"]), named("btop"), named("upower-aurora")]).unwrap();
    mac.take();
    let mac = mac.next();
    // pacman's own list is no help: the pin just moved, and an empty one is not an error to it.
    mac.w.answer("pacman -Slq", 0, "");
    mac.apply(&["upower"]).unwrap();
    let on = format!("{NEXT}+{NEXT}");
    let ran = mac.transactions();
    assert!(ran.iter().all(|(_, ran_on)| *ran_on == on), "{ran:?}");
    let ran: Vec<&str> = ran.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(ran, ["pacman -R --noconfirm btop", "pacman -R --noconfirm htop", UPGRADE]);
    assert!(mac.version("mesa-aurora").is_some() && mac.version("upower-aurora").is_some());

    // One without the kernel is refused before anything changes.
    let mut mac = kept();
    mac.publish(NEXT, &["aura-1.0-1"]);
    mac.pin(NEXT);
    assert!(mac.error(&["htop"]).contains("lists no linux-aurora"));
    assert_eq!((mac.transactions(), mac.text(CONF).as_str()), (vec![], AURORA_CONF));
    // So is one pacman's keyring does not know.
    let mut mac = kept().next();
    mac.fails = "pacman-key --verify";
    assert!(mac.error(&["htop"]).contains("verifying https://github.com/aurora-silicon"));
    assert_eq!((mac.transactions(), mac.text(CONF).as_str()), (vec![], AURORA_CONF));
}

#[test]
fn another_publications_database_never_reaches_an_install() {
    let mut mac = kept().next();
    let later = "testing-20261222.1";
    mac.publish(later, &["linux-aurora-7.3-90"]);
    // pacman.conf at the pin by hand, over the database of a later publication.
    mac.put(CONF, Mac::conf_of(NEXT));
    mac.put(DB, aurora_db(&["linux-aurora-7.3-90"]));
    mac.put(SIG, format!("signed {later}"));
    assert_eq!(mac.on(), format!("{NEXT}+{later}"));
    let plan = mac.plan(&[]).to_string();
    assert!(plan.contains(&format!("list of Aurora's packages is not the one of {NEXT}")), "{plan}");
    assert_eq!(crate::aurora_lines(&mac.cx()), ["linux-aurora 7.3-85 -> 7.3-86"]);
    mac.apply_all(&[aurora_res(&[]), pkg("htop", json!({"kind": "pacman"}), "pinned")]).unwrap();
    assert_eq!(mac.version("linux-aurora").as_deref(), Some("7.3-86"));
    assert!(mac.transactions().iter().all(|(_, on)| *on == format!("{NEXT}+{NEXT}")));
    assert_eq!(mac.previous(), TWO);

    // Changed after the plan: nothing installs on it.
    let mac = kept();
    let want = [aurora_res(&[]), pkg("btop", json!({"kind": "pacman"}), "pinned")];
    let db = mac.w.paths.system(DB);
    let state = state_dir(&mac.w.paths, Scope::System).join("journal.json");
    let swap = move || {
        if state.exists() {
            fs::write(&db, "another").unwrap();
        }
        Ok(())
    };
    let err = format!("{:#}", hooked(swap, || mac.apply_all(&want)).unwrap_err());
    assert!(err.contains(&format!("pacman is not on {PIN}, which fspec.lock pins")), "{err}");
    assert_eq!(mac.transactions(), []);
}

#[test]
fn an_aurora_package_newer_than_the_pin_is_never_named_to_pacman() {
    let mac = kept();
    mac.has("linux-aurora", "7.3-90");
    mac.has("mesa-aurora", "27.0-9");
    mac.build("7.3-90");
    let stays = format!("linux-aurora 7.3-90 is newer than 7.3-85 in {PIN} and stays");
    assert!(crate::aurora_lines(&mac.cx()).contains(&stays));
    let kernel = pkg("kernel", json!({"kind": "pacman", "names": ["linux-aurora", "htop"]}), "pinned");
    let qualified = pkg("mesa", json!({"kind": "pacman", "names": ["aurora/mesa-aurora"]}), "pinned");
    mac.apply_all(&[aurora_res(&["linux-aurora", "aura"]), kernel, qualified]).unwrap();
    assert_eq!(mac.version("linux-aurora").as_deref(), Some("7.3-90"));
    assert_eq!(mac.version("mesa-aurora").as_deref(), Some("27.0-9"));
    let named: Vec<String> = mac.transactions().into_iter().map(|(l, _)| l).collect();
    assert_eq!(named, [format!("{UPGRADE} aura"), format!("{UPGRADE} htop")]);
}

#[test]
fn a_group_leaves_out_its_members_newer_than_the_pin() {
    let mut mac = kept();
    mac.has("linux-aurora", "7.3-90");
    let url = format!("{}/aurora.db", fspec_core::aurora::snapshot_url(NEXT));
    mac.publish(NEXT, &["linux-aurora-7.3-86", "aura-1.0-2"]);
    let grouped =
        [("linux-aurora-7.3-86", "%GROUPS%\nplatform\n\n"), ("aura-1.0-2", "%NAME%\naura\n\n%GROUPS%\nplatform\n")];
    mac.w.fetch.bodies.insert(url, aurora_db_with(&grouped));
    mac.pin(NEXT);
    let targets = |names: &[&str]| {
        crate::aurora::targets(&mac.cx(), &names.iter().map(ToString::to_string).collect::<Vec<_>>()).unwrap()
    };
    assert_eq!(targets(&["platform", "htop"]), ["aura", "htop"]);
    mac.has("linux-aurora", "7.3-85");
    assert_eq!(targets(&["platform"]), ["platform"]);
}

#[test]
fn what_was_installed_by_hand_stays() {
    let mac = kept();
    mac.apply(&["htop"]).unwrap();
    // `pacman -U desk.pkg.tar.zst`, between two applies.
    mac.installed.lock().unwrap().insert("desk".into(), "1-1".into());
    let mac = mac.next();
    let plan = mac.apply(&["btop"]).unwrap();
    assert!(!plan.to_string().contains("desk"), "{plan}");
    assert_eq!((mac.version("htop"), mac.version("btop")), (None, Some("1".into())));
    assert_eq!(mac.version("desk").as_deref(), Some("1-1"));
    assert!(!mac.take().iter().any(|(line, _)| changes(line) && line.contains("desk")));
}

#[test]
fn undoing_a_removal_installs_from_the_pin_and_is_checked() {
    let mut mac = kept();
    mac.apply(&["htop"]).unwrap();
    // As before the first pin: pacman on the feed, and none of its files synced yet.
    mac.put(CONF, AURORA_CONF.replace(&fspec_core::aurora::snapshot_url(PIN), FEED));
    mac.delete(DB);
    mac.delete(SIG);
    mac = mac.next();
    mac.fails = "pacman -Syu --noconfirm --needed --overwrite /etc/* btop";
    mac.take();
    let err = mac.error(&["btop"]);
    assert!(err.contains("apply failed and was rolled back"), "{err}");
    let log = mac.take();
    let on = format!("{NEXT}+{NEXT}");
    let ran: Vec<_> = log.iter().filter(|(l, _)| l.starts_with("pacman -S") || l.starts_with("pacman -R")).collect();
    assert!(ran.iter().all(|(_, ran_on)| *ran_on == on), "{ran:#?}");
    let undo = log.iter().rposition(|(l, _)| *l == format!("{UPGRADE} htop")).unwrap();
    assert!(log[undo..].iter().any(|(l, _)| l.starts_with("/usr/bin/aurora-limine-check")), "{log:#?}");
    // The feed is back, without the files that were not there.
    assert!(mac.text(CONF).contains(FEED) && !mac.exists(DB) && !mac.exists(SIG));
    assert!(mac.version("htop").is_some());
    assert_eq!(mac.previous(), TWO);

    // An undo the Mac would not boot from is not passed off as one that worked.
    let mut mac = kept();
    mac.apply(&["htop"]).unwrap();
    mac.fails = "pacman -Syu --noconfirm --needed --overwrite /etc/* btop";
    mac.take();
    // The removal's own check passes, and the one after the rollback does not.
    mac.unbootable = 2..9;
    let err = mac.error(&["btop"]);
    assert!(err.contains("rollback was incomplete: do not reboot"), "{err}");
}

#[test]
fn a_failed_boot_check_is_neither_retried_nor_swallowed() {
    let mut mac = kept();
    mac.unbootable = 1..9;
    let two = ["btop", "htop"].map(|n| pkg(n, json!({"kind": "pacman"}), "pinned"));
    let err = format!("{:#}", mac.apply_all(&[&[aurora_res(&[])][..], &two].concat()).unwrap_err());
    assert!(err.contains("do not reboot") && err.contains("\n  FAIL: .linux differs") && !err.contains("ok:"), "{err}");
    assert_eq!(mac.transactions().into_iter().map(|(l, _)| l).collect::<Vec<_>>(), [format!("{UPGRADE} btop htop")]);
    // A package pacman cannot install still leaves the others to go in one at a time.
    let mut mac = kept();
    mac.fails = "pacman -Syu --noconfirm --needed --overwrite /etc/* btop";
    let err = format!("{:#}", mac.apply_all(&[&[aurora_res(&[])][..], &two].concat()).unwrap_err());
    assert!(!err.contains("do not reboot"), "{err}");
    assert_eq!(mac.transactions().len(), 2);
}

#[test]
fn a_removal_ahead_of_an_install_is_checked_like_any_transaction() {
    let run = |mac: &Mac, adds: &[&str]| {
        mac.has("jack2", "1");
        let dir = state_dir(&mac.w.paths, Scope::System);
        let mut journal = Journal::begin(&dir, 9).unwrap();
        let direct = mac.cx();
        let runner = Routed { cx: &direct, backends: &ALL, undoing: false };
        let adds: Vec<String> = adds.iter().map(ToString::to_string).collect();
        let cx = Cx { runner: &runner, ..mac.cx() };
        let done = crate::pacman::replace(&cx, &mut journal, &[], &["jack2".to_string()], &adds, &Default::default());
        (done, fs::read_to_string(dir.join("journal.json")).unwrap().matches("jack2").count())
    };
    let changes = |mac: &Mac| {
        let relevant = |l: &String| super::mac::changes(l) || l.contains("limine-check");
        mac.take().into_iter().map(|(l, _)| l).filter(relevant).collect::<Vec<_>>()
    };
    let check = "/usr/bin/aurora-limine-check --require".to_string();
    let sync = "pacman -Sy".to_string();
    let replaced = "pacman -R --noconfirm --assume-installed jack --assume-installed libjack.so=0-64 jack2".to_string();
    let mac = kept();
    run(&mac, &["pipewire-jack"]).0.unwrap();
    let install = format!("{UPGRADE} pipewire-jack");
    let c = || check.clone();
    assert_eq!(changes(&mac), [sync.clone(), c(), replaced.clone(), c(), install, c()]);

    // mesa-aurora provides the only name to install, so nothing replaces jack2: pacman checks what
    // depends on it, and a rollback puts it back.
    let mac = kept();
    let (done, journaled) = run(&mac, &["mesa"]);
    done.unwrap();
    assert_eq!((changes(&mac), journaled), (vec!["pacman -R --noconfirm jack2".to_string(), check.clone()], 1));

    // Nor does an installed package beside it, or a new one that does not provide what it did.
    for htop in [true, false] {
        let mac = kept();
        if htop {
            mac.has("htop", "1");
        }
        run(&mac, &["htop"]).0.unwrap();
        assert!(changes(&mac).contains(&"pacman -R --noconfirm jack2".to_string()));
        // What was there before the removal says nothing about whether to undo it.
        let journal: String = mac.text("/var/lib/fspec/journal.json").split_whitespace().collect();
        assert_eq!(journal.contains("\"unless\":[\"htop\"]"), !htop, "{journal}");
    }

    // Put back, and checked again, when the Mac would not start without it.
    let mut mac = kept();
    mac.has("jack2", "1");
    mac.unbootable = 2..3;
    let err = mac.error(&["pipewire-jack", "!jack2"]);
    assert!(err.contains("rolled back: ") && err.contains("do not reboot"), "{err}");
    assert_eq!(changes(&mac)[..6], [sync, c(), replaced, c(), format!("{UPGRADE} jack2"), c()]);
}

#[test]
fn a_replaced_package_comes_back_after_a_cut_until_its_replacement_is_in() {
    let want = [aurora_res(&["pipewire-jack", "!jack2"])];
    let cut = |at: &'static str| {
        let mac = kept();
        mac.has("jack2", "1");
        let mut mac = mac;
        mac.cut = Some((at, Default::default()));
        assert!(catch_unwind(AssertUnwindSafe(|| mac.apply_all(&want))).is_err());
        mac.cut = None;
        mac.start();
        mac.take();
        mac
    };
    // The declaration is gone by the next apply, so nothing but the journal knows of jack2.
    let mac = cut("pacman -R ");
    assert_eq!(mac.version("jack2"), None);
    mac.apply(&[]).unwrap();
    assert!(mac.version("jack2").is_some());

    let mac = cut("pacman -Syu");
    mac.apply(&[]).unwrap();
    assert!(mac.version("jack2").is_none() && mac.version("pipewire-jack").is_some());
}

#[test]
fn a_package_another_one_provides_is_not_the_replacement_being_in() {
    let mut mac = kept();
    mac.has("htop", "1");
    mac.has("rustup", "1");
    mac.cut = Some(("pacman -R ", Default::default()));
    assert!(catch_unwind(AssertUnwindSafe(|| mac.apply(&["rust", "!htop"]))).is_err());
    mac.cut = None;
    mac.start();
    assert!(mac.version("htop").is_none() && mac.version("rust").is_none());
    mac.apply(&[]).unwrap();
    assert!(mac.version("htop").is_some());
}

#[test]
fn what_needs_a_replaced_package_has_to_find_it_in_the_replacement() {
    let want = ["pipewire-jack", "!jack2"];
    // ffmpeg needs jack, which both provide. Declared until now, jack2 still goes only once.
    let mac = kept();
    mac.apply(&["jack2"]).unwrap();
    mac.has("ffmpeg", "1");
    mac.take();
    mac.apply(&want).unwrap();
    assert_eq!(mac.take().iter().filter(|(l, _)| l.starts_with("pacman -R ")).count(), 1);
    assert!(mac.version("jack2").is_none() && mac.version("pipewire-jack").is_some());

    // `fspec rollback` declares it again, and pipewire-jack is only dropped.
    mac.apply(&["jack2"]).unwrap();
    assert!(mac.version("jack2").is_some() && mac.version("pipewire-jack").is_none());

    // jack2-dbus needs jack2 itself, and htop provides no jack.
    for (by, want) in [("jack2-dbus", want), ("ffmpeg", ["htop", "!jack2"])] {
        let mac = kept();
        mac.has("jack2", "1");
        mac.has(by, "1");
        mac.take();
        let err = mac.error(&want);
        assert!(err.contains(&format!("{by} needs jack2; ")), "{err}");
        assert!(mac.version("jack2").is_some() && mac.version(want[0]).is_none());
        // Nothing went, so the rollback has nothing to put back or upgrade.
        assert!(!mac.take().iter().any(|(l, _)| l.starts_with(UPGRADE)));
    }

    // A dropped package that nothing replaces comes back when the install next to it fails.
    let mut mac = kept();
    mac.apply(&["jack2", "htop"]).unwrap();
    mac.take();
    mac.unbootable = 3..4;
    let err = mac.error(&["pipewire-jack"]);
    assert!(err.contains("do not reboot") && mac.version("pipewire-jack").is_some(), "{err}");
    assert!(mac.version("htop").is_some() && mac.version("jack2").is_none());
}

#[test]
fn a_recovery_runs_on_the_publication_the_apply_prepared() {
    let mut mac = kept();
    mac.apply_all(&[aurora_res(&[]), named("htop")]).unwrap();
    mac.cut = Some(("pacman -R ", Default::default()));
    assert!(catch_unwind(AssertUnwindSafe(|| mac.apply(&[]))).is_err());
    mac.cut = None;
    let mut mac = mac.next();
    mac.start();
    mac.take();
    // A small ESP has no room to prepare for the next kernel.
    let roomy = std::mem::replace(&mut mac.capacity, size(&mac.w.paths.system("/boot/efi")) + 4096);
    let want = [aurora_res(&[]), named("htop")];
    assert!(format!("{:#}", mac.apply_all(&want).unwrap_err()).contains("/boot/efi"));
    assert_eq!(mac.transactions(), [(format!("{UPGRADE} htop"), format!("{PIN}+{PIN}"))]);
    assert_eq!((mac.version("linux-aurora").as_deref(), mac.previous().as_str()), (Some("7.3-85"), ONE));
    mac.capacity = roomy;
    recovered(&mac, &want);
    assert_eq!((mac.version("linux-aurora").as_deref(), mac.previous().as_str()), (Some("7.3-86"), TWO));
}

#[test]
fn an_undo_that_failed_is_tried_again_until_it_works_or_is_given_up_on() {
    let want = [aurora_res(&[]), named("btop")];
    let offline = || {
        let mut mac = failing();
        mac.fails = "pacman -Syu";
        let err = format!("{:#}", mac.apply_all(&want).unwrap_err());
        assert!(err.contains("rollback left 2 step(s) undone, and the next run tries them again"), "{err}");
        mac.start();
        let journal = mac.w.paths.system("/var/lib/fspec/journal.json");
        let err = format!("{:#}", mac.apply_all(&want).unwrap_err());
        for part in [format!("{UPGRADE} htop"), "it failed".into(), format!("rm {}`", journal.display())] {
            assert!(err.contains(&part), "{part} in {err}");
        }
        assert!(mac.version("htop").is_none());
        // The tries put the pin in place, and what was there before is back all the same.
        assert!(mac.text(CONF).contains(FEED) && !mac.exists(DB) && !mac.exists(SIG));
        (mac, journal)
    };
    let (mut mac, journal) = offline();
    mac.fails = BTOP;
    mac.apply_all(&want).unwrap_err();
    assert!(mac.version("htop").is_some() && mac.version("jq").is_some() && !journal.exists());

    let (mut mac, journal) = offline();
    fs::remove_file(&journal).unwrap();
    mac.fails = "";
    recovered(&mac, &want);
    assert!(mac.version("htop").is_none());
}

#[test]
fn a_database_that_is_not_the_one_the_lock_names_is_never_used() {
    // PIN's own database and signature, both good, where NEXT's are kept.
    let mut mac = kept().next();
    let file = |tag: &str, f: &str| format!("/var/cache/fspec/aurora/{tag}/{f}");
    for f in ["aurora.db", "aurora.db.sig"] {
        mac.put(&file(NEXT, f), mac.read(&file(PIN, f)).unwrap());
    }
    mac.exit();
    mac.apply(&[]).unwrap();
    assert_eq!((mac.version("linux-aurora").as_deref(), mac.on()), (Some("7.3-86"), format!("{NEXT}+{NEXT}")));

    // Served under NEXT's name as well.
    let mut mac2 = kept().next();
    let url = |tag: &str| format!("{}/aurora.db", fspec_core::aurora::snapshot_url(tag));
    for end in ["", ".sig"] {
        let old = mac2.w.fetch.bodies[&format!("{}{end}", url(PIN))].clone();
        mac2.w.fetch.bodies.insert(format!("{}{end}", url(NEXT)), old);
    }
    assert!(mac2.error(&[]).contains("it is not the database fspec.lock pins"));
    assert_eq!((mac2.transactions(), mac2.text(CONF).as_str()), (vec![], AURORA_CONF));

    mac.w.lock.aurora.get_mut("h").unwrap().sha256.clear();
    let err = plan_scope(&mac.cx(), &ALL, &[aurora_res(&[])], &mac.w.state(Scope::System)).unwrap_err();
    let want = format!("no sha256 for {NEXT} under [aurora.h]; run `fspec update`");
    assert!(format!("{err:#}").contains(&want), "{err:#}");
}

#[test]
fn a_database_directory_of_its_own_fails_the_plan() {
    let mut mac = kept().next();
    mac.db_path = "/srv/pacman/";
    let plan = mac.plan(&[]);
    assert!(plan.unsupported.iter().any(|u| u.contains("reads its databases from /srv/pacman/")), "{plan}");
    let direct = mac.cx();
    let remove = Cmd::new("pacman").args(["-R", "--noconfirm", "htop"]);
    let err = Routed { cx: &direct, backends: &ALL, undoing: true }.run(&remove).unwrap_err();
    assert!(format!("{err:#}").contains("remove DBPath and RootDir"), "{err:#}");
    assert_eq!(mac.transactions(), []);
}

#[test]
fn a_symlinked_pacman_conf_is_not_replaced() {
    let mac = kept().next();
    let (at, real) = (mac.w.paths.system(CONF), mac.w.paths.system("/etc/pacman.real"));
    fs::rename(&at, &real).unwrap();
    std::os::unix::fs::symlink(&real, &at).unwrap();
    assert!(mac.error(&[]).contains("/etc/pacman.conf is a symlink"));
    assert_eq!((fs::read_to_string(&real).unwrap().as_str(), mac.transactions()), (AURORA_CONF, vec![]));
}

#[test]
fn the_previous_system_can_plan_and_nothing_else() {
    let mac = kept();
    mac.put(fspec_core::aurora::PREVIOUS_GUARD, "");
    mac.delete(IMAGE);
    let plan = mac.plan(&[]);
    assert!(plan.unsupported.is_empty() && !plan.to_string().contains("previous boot entry"), "{plan}");
    assert_eq!(crate::aurora_lines(&mac.cx()), ["this is the previous system; apply is refused here"]);
    let err = fspec_core::aurora::refuse_previous(&mac.w.paths.root).unwrap_err().to_string();
    assert!(err.contains("runs its previous system"), "{err}");
}

#[test]
fn the_hook_that_adds_the_entry_runs_after_auroras() {
    assert!(Path::new(HOOK_FILE).file_name().unwrap() > Path::new("99-aurora-limine.hook").as_os_str());
}
