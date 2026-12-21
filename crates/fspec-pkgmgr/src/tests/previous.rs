//! The `previous` boot entry, on a Mac whose root and ESP are a temp directory.

use std::path::{Path, PathBuf};

use fspec_core::runner::{Cmd, Runner};

use super::*;
use crate::uki;

const RELEASE: &str = "7.3.0-1-85-ARCH";
const CMDLINE: &str = "root=UUID=4cae rw rootflags=subvol=root,compress=zstd:1 quiet";
const FSTAB: &str =
    "# / is not this row\nUUID=4cae / btrfs subvol=root,compress=zstd:1 0 0\nUUID=4cae\t/home btrfs subvol=home 0 0\n";
const MENU: &str = "timeout: 5\ndefault_entry: 1\n\n/Arch Linux ARM (linux-aurora, UKI)\n  protocol: efi\n  path: \
                    boot():/Aurora/limine/linux-aurora/linux.efi\n";
const ENTRY: &str = "\n/previous\n  protocol: efi\n  path: boot():/fspec/previous.efi\n";
const PREVIOUS: &str = "/boot/efi/fspec/previous.efi";

/// Runs what the entry needs for real: snapshots are copies, and the menu script runs.
struct Mac<'w> {
    w: &'w World,
    fails: &'static str,
}

fn copy(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap().flatten().filter(|e| e.file_name() != ".snapshots") {
        let to = to.join(entry.file_name());
        if entry.path().is_dir() {
            fs::create_dir_all(&to).unwrap();
            copy(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), to).unwrap();
        }
    }
}

impl Runner for Mac<'_> {
    fn run(&self, cmd: &Cmd) -> anyhow::Result<Output> {
        let line = cmd.to_string();
        if !self.fails.is_empty() && line.starts_with(self.fails) {
            return Ok(Output { status: 1, stderr: "it failed".into(), ..Output::default() });
        }
        let out = self.w.runner.run(cmd)?;
        let last = PathBuf::from(cmd.args.last().cloned().unwrap_or_default());
        if line.starts_with("btrfs subvolume snapshot ") {
            for dir in ["etc", "usr"] {
                fs::create_dir_all(last.join(dir))?;
                copy(&self.w.paths.root.join(dir), &last.join(dir));
            }
        } else if line.starts_with("btrfs subvolume delete ") {
            fs::remove_dir_all(&last)?;
        } else if line.starts_with("btrfs subvolume show ") {
            let name = last.file_name().unwrap().to_string_lossy().into_owned();
            return Ok(Output { stdout: format!("root/.snapshots/{name}\n\tName: \t{name}\n"), ..out });
        } else if cmd.program == "sh" {
            let ran = std::process::Command::new("sh").args(&cmd.args).output()?;
            return Ok(Output { status: ran.status.code().unwrap_or(1), ..Output::default() });
        }
        Ok(out)
    }
}

impl World {
    fn put(&self, path: &str, body: impl AsRef<[u8]>) {
        let path = self.paths.system(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn text(&self, path: &str) -> String {
        fs::read_to_string(self.paths.system(path)).unwrap()
    }

    fn has(&self, path: &str) -> bool {
        self.paths.system(path).exists()
    }

    fn mac_apply(&self, fails: &'static str) -> anyhow::Result<Plan> {
        let cx = Cx { runner: &Mac { w: self, fails }, ..self.cx(Scope::System) };
        apply_scope(&cx, &ALL, &[aurora_res(&[])])
    }

    fn drift(&self) -> String {
        self.plan(Scope::System, &[aurora_res(&[])]).unwrap().to_string()
    }

    /// The snapshot the previous entry boots.
    fn booted(&self) -> String {
        let line = uki::read_text(&self.paths.system(PREVIOUS), ".cmdline").unwrap();
        line.split("subvol=root").nth(1).unwrap().split(',').next().unwrap().to_string()
    }
}

/// The unified image of `release`, whose kernel is `linux`.
fn image(release: &str, linux: &[u8]) -> Vec<u8> {
    let cmdline = format!("{CMDLINE}\n\0");
    uki::tests::pe(&[
        (".osrel", b"ID=archarm\n"),
        (".uname", release.as_bytes()),
        (".cmdline", cmdline.as_bytes()),
        (".linux", linux),
        (".initrd", b"cpio"),
    ])
}

/// Boots `release` through Aurora's Limine, with it installed.
fn boot(w: &World, release: &str, linux: &[u8]) {
    w.put("/boot/efi/Aurora/limine/linux-aurora/linux.efi", image(release, linux));
    w.put("/boot/vmlinuz-linux-aurora", linux);
    w.put(&format!("/usr/lib/modules/{release}/modules.dep"), "");
    w.answer("uname -r", 0, &format!("{release}\n"));
}

fn mac() -> World {
    let w = aurora();
    w.put("/etc/fstab", FSTAB);
    w.put("/boot/efi/Aurora/limine/state", "native\n");
    w.put("/boot/efi/limine.conf", MENU);
    boot(&w, RELEASE, b"MZ 85");
    w.answer("findmnt -no FSTYPE", 0, "btrfs\n");
    w.answer("df -B1 --output=avail", 0, "    Avail\n210763776\n");
    w
}

fn move_kernel(w: &mut World) {
    move_pin(w, &["linux-aurora-7.3-86"], "linux-aurora 7.3-85\n");
    w.answer("vercmp", 0, "1\n");
}

#[test]
fn the_first_apply_keeps_the_running_system_without_a_kernel_change() {
    let w = mac();
    w.mac_apply("").unwrap();
    assert_eq!(pacman_changes(&w), Vec::<String>::new());
    let snap = "/.snapshots/aurora-previous-1";
    let subvol = "subvol=root/.snapshots/aurora-previous-1,compress=zstd:1";
    let copy = fs::read(w.paths.system(PREVIOUS)).unwrap();
    let line = format!("root=UUID=4cae rw rootflags={subvol} quiet");
    uki::verify(&image(RELEASE, b"MZ 85"), &copy, &line).unwrap();
    assert_eq!(uki::section(&copy, ".cmdline").unwrap(), format!("{line}\n\0").as_bytes());
    assert_eq!(w.text(&format!("{snap}/etc/fstab")), FSTAB.replacen("subvol=root,compress=zstd:1", subvol, 1));
    assert_eq!(w.text("/etc/fstab"), FSTAB);
    // The hook that stops pacman is the snapshot's alone, so a chroot into the normal root works.
    let guard = fspec_core::aurora::PREVIOUS_GUARD;
    assert!(w.text(&format!("{snap}{guard}")).contains("AbortOnFail") && !w.has(guard));
    assert_eq!(w.text("/boot/efi/limine.conf"), format!("{MENU}{ENTRY}"));
    assert!(w.plan(Scope::System, &[aurora_res(&[])]).unwrap().changes.is_empty(), "{}", w.drift());
}

#[test]
fn a_kernel_change_replaces_the_kept_system_and_swaps_it_whole() {
    let mut w = mac();
    w.mac_apply("").unwrap();
    move_kernel(&mut w);
    w.mac_apply("").unwrap();
    assert_eq!(w.booted(), "/.snapshots/aurora-previous-2");
    assert!(w.has("/.snapshots/aurora-previous-2") && !w.has("/.snapshots/aurora-previous-1"));
    let calls = w.take();
    let at = |part: &str| calls.iter().rposition(|c| c.contains(part)).unwrap();
    assert!(at("aurora-previous-2") < at("pacman -Syu"), "{calls:?}");
}

#[test]
fn a_failure_halfway_leaves_the_kept_system_and_pacman_conf_alone() {
    for fails in ["btrfs subvolume snapshot", "btrfs subvolume show"] {
        let mut w = mac();
        w.mac_apply("").unwrap();
        let kept = fs::read(w.paths.system(PREVIOUS)).unwrap();
        move_kernel(&mut w);
        let err = format!("{:#}", w.mac_apply(fails).unwrap_err());
        assert!(err.contains("nothing was changed"), "{err}");
        assert_eq!(fs::read(w.paths.system(PREVIOUS)).unwrap(), kept);
        assert!(w.has("/.snapshots/aurora-previous-1") && !w.has("/.snapshots/aurora-previous-2"), "{fails}");
        assert!(!w.has("/boot/efi/fspec/previous.efi.new"));
        assert_eq!(w.text("/etc/pacman.conf"), AURORA_CONF);
        assert_eq!(pacman_changes(&w), Vec::<String>::new());
        w.mac_apply("").unwrap();
        assert_eq!(w.booted(), "/.snapshots/aurora-previous-2");
    }
}

#[test]
fn a_full_esp_stops_the_apply_before_pacman_conf_and_pacman() {
    let mut w = mac();
    move_kernel(&mut w);
    w.answer("df -B1 --output=avail", 0, "    Avail\n8000000\n");
    let err = format!("{:#}", w.mac_apply("").unwrap_err());
    assert!(err.contains("/boot/efi has 7 MiB free"), "{err}");
    assert_eq!(w.text("/etc/pacman.conf"), AURORA_CONF);
    assert_eq!(pacman_changes(&w), Vec::<String>::new());
    assert!(!w.has(PREVIOUS) && !w.has("/.snapshots"));
}

#[test]
fn a_kernel_that_has_not_booted_is_never_kept() {
    let mut w = mac();
    move_kernel(&mut w);
    boot(&w, "7.3.0-1-86-ARCH", b"MZ 86");
    w.answer("uname -r", 0, &format!("{RELEASE}\n"));
    let err = format!("{:#}", w.mac_apply("").unwrap_err());
    assert!(err.contains(&format!("runs kernel {RELEASE}, and 7.3.0-1-86-ARCH is installed; reboot first")), "{err}");
    assert_eq!(w.text("/etc/pacman.conf"), AURORA_CONF);

    // An image that does not hold the installed kernel.
    boot(&w, RELEASE, b"MZ 85");
    w.put("/boot/vmlinuz-linux-aurora", "MZ other");
    let err = format!("{:#}", w.mac_apply("").unwrap_err());
    assert!(err.contains("does not hold /boot/vmlinuz-linux-aurora"), "{err}");
}

#[test]
fn a_missing_part_of_the_entry_is_drift_and_comes_back() {
    let w = mac();
    w.mac_apply("").unwrap();
    // A hand-run aurora-limine-update writes the menu without it, and no pacman hook follows.
    w.put("/boot/efi/limine.conf", MENU);
    assert!(w.drift().contains("limine.conf has no previous entry"), "{}", w.drift());
    w.mac_apply("").unwrap();
    assert_eq!(w.text("/boot/efi/limine.conf"), format!("{MENU}{ENTRY}"));
    assert_eq!(w.booted(), "/.snapshots/aurora-previous-1");

    fs::remove_dir_all(w.paths.system("/.snapshots/aurora-previous-1")).unwrap();
    assert!(w.drift().contains("has no snapshot /.snapshots/aurora-previous-1"), "{}", w.drift());
    w.mac_apply("").unwrap();
    assert!(w.has(&w.booted()));

    fs::remove_file(w.paths.system(PREVIOUS)).unwrap();
    assert!(w.drift().contains("has no /boot/efi/fspec/previous.efi"), "{}", w.drift());
    w.mac_apply("").unwrap();
    assert!(w.has(&w.booted()) && w.drift().contains("no changes"), "{}", w.drift());
    assert_eq!(
        fs::read_dir(w.paths.system("/.snapshots"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("aurora"))
            .count(),
        1
    );
}

#[test]
fn the_menu_hook_adds_one_entry_however_often_it_runs() {
    let w = mac();
    w.mac_apply("").unwrap();
    let run = || {
        let script = w.paths.system("/etc/fspec/aurora-previous.sh");
        let done = std::process::Command::new("sh").arg(script).arg(w.paths.system("/boot/efi")).status();
        assert!(done.unwrap().success());
        w.text("/boot/efi/limine.conf")
    };
    assert_eq!([run(), run()], [format!("{MENU}{ENTRY}"), format!("{MENU}{ENTRY}")]);
    w.put("/boot/efi/limine.conf", MENU);
    assert_eq!([run(), run()], [format!("{MENU}{ENTRY}"), format!("{MENU}{ENTRY}")]);
    // Without its image the entry would start nothing.
    fs::remove_file(w.paths.system(PREVIOUS)).unwrap();
    w.put("/boot/efi/limine.conf", MENU);
    assert_eq!(run(), MENU);
    let hook = "/etc/pacman.d/hooks/99-fspec-previous.hook";
    assert!(w.has(hook) && Path::new(hook).file_name().unwrap() > Path::new("99-aurora-limine.hook").as_os_str());
}

#[test]
fn an_install_limine_does_not_start_gets_no_entry_and_the_plan_says_so() {
    let mut w = mac();
    fs::remove_file(w.paths.system("/boot/efi/Aurora/limine/state")).unwrap();
    move_kernel(&mut w);
    let lines = crate::aurora_lines(&w.cx(Scope::System));
    assert!(lines[1].contains("not kept as a previous boot entry: it does not boot through"), "{lines:?}");
    w.mac_apply("").unwrap();
    assert!(!w.has(PREVIOUS) && !w.has("/etc/fspec/aurora-previous.sh"));
    assert_eq!(pacman_changes(&w), [UPGRADE]);
}

#[test]
fn the_previous_system_can_plan_and_nothing_else() {
    let w = mac();
    w.mac_apply("").unwrap();
    w.put(fspec_core::aurora::PREVIOUS_GUARD, "");
    fs::remove_file(w.paths.system(PREVIOUS)).unwrap();
    assert!(!w.drift().contains("previous boot entry"), "{}", w.drift());
    assert_eq!(crate::aurora_lines(&w.cx(Scope::System)), ["this is the previous system; apply is refused here"]);
    let err = fspec_core::aurora::refuse_previous(&w.paths.root).unwrap_err().to_string();
    assert!(err.contains("runs its previous system"), "{err}");
}

#[test]
fn a_package_install_never_moves_the_kernel_unannounced() {
    let mut w = mac();
    let htop = pkg("htop", json!({"kind": "pacman"}), "pinned");
    w.mac_apply("").unwrap();
    // pacman.conf edited to the new pin by hand, with the old publication's database still there.
    move_kernel(&mut w);
    w.put("/etc/pacman.conf", AURORA_CONF.replace("testing-20261221.8", NEXT));
    w.answer("pacman -Sl aurora", 0, "aurora linux-aurora 7.3-85 [installed]\n");
    let cx = Cx { runner: &Mac { w: &w, fails: "" }, ..w.cx(Scope::System) };
    let err = format!("{:#}", apply_scope(&cx, &ALL, &[aurora_res(&[]), htop]).unwrap_err());
    assert!(err.contains("sudo pacman -Syy"), "{err}");
    assert_eq!(pacman_changes(&w), Vec::<String>::new());
}
