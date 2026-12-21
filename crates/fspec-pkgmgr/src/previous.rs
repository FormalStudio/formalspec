//! The `previous` boot entry of a Mac on Aurora Silicon. Aurora's kernel package replaces the one
//! before it and Limine's menu lists installed kernels only, so nothing is left to start when a
//! new one does not work. fspec keeps the last system that did: a writable snapshot of the root,
//! and a copy of the kernel image that boots into it.
//!
//! The image's command line names its snapshot, and the snapshot holds the image's checksum, so
//! renaming a new image over the old one switches both at once. A failure before that leaves the
//! old pair whole.
//!
//! The two names a snapshot can have say nothing about who made it, so fspec keeps the UUID of each
//! one it did make, in its state and in the snapshot, and deletes nothing else.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use fspec_core::apply::Cx;
use fspec_core::aurora::{PREVIOUS_GUARD, on_previous};
use fspec_core::flock::write_synced;
use fspec_core::runner::Cmd;
use sha2::{Digest, Sha256};

use crate::{aurora, step, uki};

const ESP: &str = "/boot/efi";
/// Written by Aurora on an install it boots through Limine.
const STATE: &str = "/boot/efi/Aurora/limine/state";
/// Present when Omarchy writes Limine's menu instead of Aurora.
const OMARCHY: &str = "/var/lib/omarchy/limine.enabled";
const INSTALLED: &str = "/boot/efi/Aurora/limine/linux-aurora/linux.efi";
/// Outside `Aurora/limine`, which `aurora-limine-update` prunes.
const IMAGE: &str = "/boot/efi/fspec/previous.efi";
const STAGED: &str = "/boot/efi/fspec/previous.efi.new";
const MENU: &str = "/boot/efi/limine.conf";
const KERNEL: &str = "/boot/vmlinuz-linux-aurora";
const INITRAMFS: &str = "/boot/initramfs-linux-aurora.img";
/// Holds the Stage 2 with U-Boot, which its own hook stages beside the old one.
const STAGE2: &str = "/boot/efi/m1n1";

const SNAPSHOTS: &str = "/.snapshots";
/// The only names fspec makes and deletes. Not `fspec-<n>`: those are one per generation, and
/// pruned.
const SLOTS: [&str; 2] = ["aurora-previous-1", "aurora-previous-2"];
/// In a snapshot: the SHA-256 of the image that boots it, and its own UUID on the next line.
const RECORD: &str = "etc/fspec/aurora-previous";
/// In fspec's state: the subvolumes it made, by name, with their UUID.
const MADE: &str = "aurora-previous.json";

/// What `aurora-limine-update` keeps free beside the image it stages.
const MARGIN: u64 = 4 << 20;

const SCRIPT: &str = "/etc/fspec/aurora-previous.sh";
/// Adds the entry `aurora-limine-update` leaves out, as the last one, so `default_entry` stays.
const SCRIPT_BODY: &str = r#"#!/bin/sh
set -eu
[ ! -e /var/lib/omarchy/limine.enabled ] || exit 0
esp=${1:-/boot/efi}
menu=$esp/limine.conf
for file in "$menu" "$esp/fspec/previous.efi"; do
	[ -s "$file" ] || { echo "no previous boot entry: $file is missing; run fspec apply" >&2; exit 1; }
done
! grep -Fxq '  path: boot():/fspec/previous.efi' "$menu" || exit 0
{
	cat "$menu"
	printf '\n/previous\n  protocol: efi\n  path: boot():/fspec/previous.efi\n'
} >"$menu.fspec"
sync "$menu.fspec"
mv -f "$menu.fspec" "$menu"
sync -f "$menu"
"#;

/// pacman runs hooks by file name, and this one has to follow `99-aurora-limine.hook`.
const HOOK: &str = "/etc/pacman.d/hooks/99-fspec-previous.hook";
const HOOK_BODY: &str = "[Trigger]
Operation = Install
Operation = Upgrade
Operation = Remove
Type = Package
Target = *

[Action]
Description = Keeping the previous boot entry (fspec)...
When = PostTransaction
Exec = /bin/sh /etc/fspec/aurora-previous.sh
";

/// In the snapshot alone. `/boot` is shared, so a transaction there would write the snapshot's
/// modules and the normal system's kernel into the default entry.
const GUARD_BODY: &str = "[Trigger]
Operation = Install
Operation = Upgrade
Operation = Remove
Type = Package
Target = *

[Action]
Description = Checking which system this is (fspec)...
When = PreTransaction
Exec = /bin/sh -c 'echo \"This is the previous system, and a package change here would break the normal boot entry. Repair the normal system from here: mount subvol=root, point its pacman.conf at the old publication, and run pacman -Syyuu in a chroot. Commands: https://os.formalsnake.dev/docs/guides/system-layer (Go back to the previous kernel)\" >&2; exit 1'
AbortOnFail
";

/// How this Mac starts, as far as the previous entry goes.
#[derive(Debug, PartialEq)]
pub(crate) enum Boot {
    /// Aurora's Limine starts a unified image, and fspec keeps the previous one beside it.
    Kept,
    /// Aurora's Limine, on an install fspec can keep no entry for, and why.
    Limine(&'static str),
    /// Another boot loader, and which.
    Other(&'static str),
}

/// Only what is found says that a Mac gets no previous entry. A partition that is not mounted or a
/// file that cannot be read is an error, or the kernel would change with nothing to go back to.
pub(crate) fn boot(cx: &Cx) -> Result<Boot> {
    let at = |p: &str| cx.paths.system(p);
    let exists = |p: &str| at(p).try_exists().with_context(|| format!("reading {p}"));
    if exists(OMARCHY)? {
        return Ok(Boot::Other("Omarchy writes its boot menu"));
    }
    mounted(cx, ESP)?;
    let fstab = fs::read_to_string(at("/etc/fstab")).context("reading /etc/fstab")?;
    if fstab.lines().any(|l| !l.starts_with('#') && l.split_whitespace().nth(1) == Some("/boot")) {
        mounted(cx, "/boot")?;
    }
    let state = match fs::read_to_string(at(STATE)) {
        Ok(state) => state,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let grub = exists("/boot/grub/grub.cfg")? && exists("/boot/efi/EFI/BOOT/BOOTAA64.EFI")?;
            if grub && !exists("/boot/efi/Aurora/limine")? {
                return Ok(Boot::Other("GRUB starts it"));
            }
            bail!("{STATE} is missing, and no GRUB install is there either");
        }
        Err(e) => return Err(e).with_context(|| format!("reading {STATE}")),
    };
    match state.trim() {
        "pending" => return Ok(Boot::Other("GRUB starts it until its move to Limine is finished")),
        "switched" | "native" => {}
        other => bail!("{STATE} says `{other}`, which this fspec does not know"),
    }
    if mounted(cx, "/")? != "btrfs" {
        return Ok(Boot::Limine("its root is not btrfs"));
    }
    if !exists(INSTALLED)? {
        // An M1 or M2 starts the plain kernel, and then the menu names that one.
        let menu = fs::read_to_string(at(MENU)).with_context(|| format!("reading {MENU}"))?;
        let names =
            |file: &str| menu.lines().any(|l| l.trim() == format!("path: boot():/Aurora/limine/linux-aurora/{file}"));
        if names("Image") && !names("linux.efi") {
            return Ok(Boot::Limine("Limine starts its kernel without a unified image"));
        }
        bail!("{INSTALLED} is missing");
    }
    Ok(Boot::Kept)
}

/// The filesystem mounted at `dir`.
fn mounted(cx: &Cx, dir: &str) -> Result<String> {
    let path = cx.paths.system(dir).display().to_string();
    let out = cx.runner.run(&Cmd::new("findmnt").args(["-no", "FSTYPE", "--mountpoint"]).arg(path))?;
    match out.stdout.trim() {
        fs if out.status == 0 && !fs.is_empty() => Ok(fs.to_string()),
        _ => bail!("{dir} is not mounted, so fspec cannot tell what this Mac boots; mount it and try again"),
    }
}

/// The snapshot the image boots, `None` without an image. One that does not say is an error: its
/// snapshot is not known then, and must not be deleted as unused.
fn booted_slot(cx: &Cx) -> Result<Option<&'static str>> {
    let path = cx.paths.system(IMAGE);
    if fs::symlink_metadata(&path).is_err_and(|e| e.kind() == ErrorKind::NotFound) {
        return Ok(None);
    }
    let why = || format!("{IMAGE} does not say which snapshot it boots; delete it to have fspec make a new one");
    let line = uki::read_text(&path, ".cmdline").with_context(why)?;
    let slot = SLOTS.into_iter().find(|s| line.split([' ', ',', '=']).any(|w| w.rsplit('/').next() == Some(*s)));
    slot.with_context(why).map(Some)
}

/// `/.snapshots/<name>`, `None` when nothing has that name. Anything but a subvolume right there
/// is not fspec's: `btrfs subvolume delete` would follow a symlink out of the directory.
fn slot(cx: &Cx, name: &str) -> Result<Option<(PathBuf, Subvolume)>> {
    let dir = cx.paths.system(SNAPSHOTS);
    let path = dir.join(name);
    for (path, name) in [(&dir, SNAPSHOTS.to_string()), (&path, format!("{SNAPSHOTS}/{name}"))] {
        match fs::symlink_metadata(path) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => bail!("{name} is not a directory, so fspec leaves it alone; move it away"),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {name}")),
        }
    }
    let subvolume = subvolume(cx, name, &path)?;
    Ok(Some((path, subvolume)))
}

struct Subvolume {
    /// From the top of the filesystem, which the kernel mounts by.
    path: String,
    uuid: String,
}

fn subvolume(cx: &Cx, name: &str, path: &Path) -> Result<Subvolume> {
    let shown = cx.runner.run(&Cmd::new("btrfs").args(["subvolume", "show"]).arg(path.display().to_string()))?;
    let at = shown.stdout.lines().next().unwrap_or_default().trim();
    let uuid = shown.stdout.lines().find_map(|l| l.trim().strip_prefix("UUID:")).unwrap_or_default().trim();
    if shown.status != 0 || at.rsplit('/').next() != Some(name) || at.contains([' ', ',']) || uuid.len() < 32 {
        bail!("{SNAPSHOTS}/{name} is not a snapshot fspec made, so fspec leaves it alone; move it away");
    }
    Ok(Subvolume { path: at.to_string(), uuid: uuid.to_string() })
}

type Made = BTreeMap<String, String>;

fn made(cx: &Cx) -> Result<Made> {
    match fs::read(cx.state_dir().join(MADE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("parsing {MADE}")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Made::new()),
        Err(e) => Err(e).with_context(|| format!("reading {MADE}")),
    }
}

fn save(cx: &Cx, made: &Made) -> Result<()> {
    step()?;
    write_synced(&cx.state_dir().join(MADE), &serde_json::to_vec_pretty(made)?)?;
    step()
}

/// Deletes a slot's snapshot when its UUID is the one fspec recorded, in its state and in there.
fn delete(cx: &Cx, name: &str) -> Result<()> {
    let Some((path, subvolume)) = slot(cx, name)? else { return Ok(()) };
    let inside = fs::read_to_string(confined(&path, RECORD)?).unwrap_or_default();
    let uuid = Some(subvolume.uuid.as_str());
    if made(cx)?.get(name).map(String::as_str) != uuid || inside.lines().nth(1) != uuid {
        bail!("{SNAPSHOTS}/{name} is in the way: fspec has no record of making it, so move it away or delete it");
    }
    delete_subvolume(cx, &path)
}

fn delete_subvolume(cx: &Cx, path: &Path) -> Result<()> {
    // systemd-tmpfiles makes subvolumes of its own on a boot of the snapshot.
    let cmd = Cmd::new("btrfs").args(["subvolume", "delete", "--recursive"]).arg(path.display().to_string());
    cx.runner.check(&cmd).map(drop)
}

/// Deletes what an interrupted [`stage`] left under a name of its own. That name was recorded before
/// the snapshot was, and no two are the same, so without a UUID yet it is proof enough.
fn sweep(cx: &Cx) -> Result<()> {
    let mut made = made(cx)?;
    let unfinished: Vec<String> = made.keys().filter(|n| !SLOTS.contains(&n.as_str())).cloned().collect();
    for name in unfinished {
        if let Some((path, subvolume)) = slot(cx, &name)? {
            if !made[&name].is_empty() && made[&name] != subvolume.uuid {
                bail!("{SNAPSHOTS}/{name} is in the way: it is not the snapshot fspec made there");
            }
            delete_subvolume(cx, &path)?;
        }
        made.remove(&name);
        save(cx, &made)?;
    }
    Ok(())
}

/// What is wrong with the image and its snapshot.
fn pair_faults(cx: &Cx) -> Result<Vec<String>> {
    let Some(name) = booted_slot(cx)? else {
        return Ok(vec![format!("the previous boot entry has no {IMAGE}")]);
    };
    let Some((snapshot, _)) = slot(cx, name)? else {
        return Ok(vec![format!("the previous boot entry has no snapshot {SNAPSHOTS}/{name}")]);
    };
    let image = fs::read(cx.paths.system(IMAGE)).with_context(|| format!("reading {IMAGE}"))?;
    let written = fs::read_to_string(snapshot.join(RECORD)).unwrap_or_default();
    Ok(match written.lines().next() == Some(&checksum(&image)) {
        true => vec![],
        false => vec![format!("{IMAGE} is not the file fspec wrote for {SNAPSHOTS}/{name}")],
    })
}

fn checksum(image: &[u8]) -> String {
    Sha256::digest(image).iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether Limine's menu has the entry [`SCRIPT_BODY`] writes.
fn listed(menu: &str) -> bool {
    let mut lines = menu.lines().map(str::trim).skip_while(|l| *l != "/previous").skip(1);
    let entry: Vec<&str> = lines.by_ref().take_while(|l| !l.starts_with('/')).collect();
    ["protocol: efi", "path: boot():/fspec/previous.efi"].iter().all(|want| entry.contains(want))
}

fn faults(cx: &Cx) -> Result<Vec<String>> {
    let mut faults = pair_faults(cx)?;
    if !listed(&fs::read_to_string(cx.paths.system(MENU)).with_context(|| format!("reading {MENU}"))?) {
        faults.push(format!("{MENU} has no previous entry"));
    }
    Ok(faults)
}

/// Fails unless the previous entry would start: `aurora-limine-update` writes a menu without it,
/// and the hook that adds it can fail.
pub(crate) fn verify(cx: &Cx) -> Result<()> {
    if on_previous(&cx.paths.root) || boot(cx)? != Boot::Kept {
        return Ok(());
    }
    match faults(cx)? {
        none if none.is_empty() => Ok(()),
        faults => bail!("this Mac has no previous system to go back to: {}", faults.join("; ")),
    }
}

/// What is missing of the entry. A hand-run `aurora-limine-update` drops it from the menu, since
/// no pacman hook follows.
pub(crate) fn drift(cx: &Cx) -> Result<Vec<String>> {
    if on_previous(&cx.paths.root) || boot(cx)? != Boot::Kept {
        return Ok(vec![]);
    }
    let mut notes = faults(cx)?;
    for (path, body) in [(SCRIPT, SCRIPT_BODY), (HOOK, HOOK_BODY)] {
        if fs::read_to_string(cx.paths.system(path)).ok().as_deref() != Some(body) {
            notes.push(format!("{path} is not this fspec's"));
        }
    }
    Ok(notes)
}

/// Makes sure there is a system to go back to: the one that runs now when `kernel_moves`, else the
/// one already kept. Runs before anything changes, `pacman.conf` included, since a pin written
/// first would let a hand-run pacman take the kernel this failed to prepare for.
pub(crate) fn ensure(cx: &Cx, kernel_moves: bool) -> Result<()> {
    if let Boot::Limine(why) | Boot::Other(why) = boot(cx)? {
        if kernel_moves {
            eprintln!("fspec: the kernel changes, and this Mac gets no previous boot entry: {why}");
        }
        return Ok(());
    }
    let context = "keeping the running system as the previous boot entry; no package was changed";
    if kernel_moves || !pair_faults(cx).context(context)?.is_empty() {
        replace(cx).context(context)?;
    }
    for (path, body) in [(SCRIPT, SCRIPT_BODY), (HOOK, HOOK_BODY)] {
        step()?;
        write(&cx.paths.system(path), body)?;
    }
    let esp = cx.paths.system(ESP).display().to_string();
    cx.runner.check(&Cmd::new("sh").arg(cx.paths.system(SCRIPT).display().to_string()).arg(esp))?;
    verify(cx)
}

fn write(path: &Path, body: &str) -> Result<()> {
    let dir = path.parent().context("the path has a directory")?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    fs::write(path, body).with_context(|| format!("writing {}", path.display()))
}

fn replace(cx: &Cx) -> Result<()> {
    let kept = booted_slot(cx)?;
    let (image, release) = running_image(cx)?;
    // What an interrupted run left counts against the free space.
    remove_staged(cx)?;
    sweep(cx)?;
    check_room(cx, image.len() as u64)?;

    let (name, old) = if kept == Some(SLOTS[0]) { (SLOTS[1], SLOTS[0]) } else { (SLOTS[0], SLOTS[1]) };
    delete(cx, name)?;
    if let Err(e) = stage(cx, &image, &release, name) {
        let _ = remove_staged(cx);
        let _ = sweep(cx);
        return Err(e);
    }
    let esp = cx.paths.system(ESP).display().to_string();
    fs::rename(cx.paths.system(STAGED), cx.paths.system(IMAGE)).with_context(|| format!("renaming {STAGED}"))?;
    // fsync of a directory does not write a rename on FAT, so the whole filesystem goes to disk
    // while both snapshots are still there.
    cx.runner.check(&Cmd::new("sync").arg("-f").arg(esp))?;
    if let Err(e) = delete(cx, old) {
        eprintln!("fspec: the snapshot of the previous entry before this one is still there: {e:#}");
    }
    Ok(())
}

fn remove_staged(cx: &Cx) -> Result<()> {
    match fs::remove_file(cx.paths.system(STAGED)) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e).with_context(|| format!("removing {STAGED}")),
        _ => Ok(()),
    }
}

/// The installed image and its kernel's release, once it is sure that this Mac started from it.
fn running_image(cx: &Cx) -> Result<(Vec<u8>, String)> {
    let read = |p: &str| fs::read(cx.paths.system(p)).with_context(|| format!("reading {p}"));
    let image = read(INSTALLED)?;
    let part = |name: &str| uki::section(&image, name).with_context(|| format!("reading {INSTALLED}"));
    let release = uki::text_of(part(".uname")?);
    let running = cx.runner.check(&Cmd::new("uname").arg("-r"))?.stdout.trim().to_string();
    if running != release || !cx.paths.system(format!("/usr/lib/modules/{running}")).is_dir() {
        bail!(
            "this Mac runs kernel {running}, and {release} is installed; reboot first, so that one that has booted is \
             kept"
        );
    }
    // The same release says nothing about an initramfs or command line rebuilt since.
    let built = fs::metadata(cx.paths.system(INSTALLED))?.modified()?;
    if built >= UNIX_EPOCH + Duration::from_secs(boot_time(cx)?) {
        bail!("{INSTALLED} was rebuilt after this Mac started; reboot first, so that one that has booted is kept");
    }
    // The modules package brings its own copy of the kernel, which an install cut off halfway lacks,
    // and Aurora's check passes without it.
    let packaged = format!("/usr/lib/modules/{release}/vmlinuz");
    for (name, file) in [(".linux", packaged.as_str()), (".linux", KERNEL), (".initrd", INITRAMFS)] {
        let installed = read(file)?;
        if installed.is_empty() || part(name)? != installed {
            bail!("{INSTALLED} does not hold {file}; run `sudo /usr/lib/aurora/aurora-limine-update` and reboot");
        }
    }
    // The rest of what Aurora can tell: the modules package's own kernel and the command line.
    aurora::limine_check(cx)?;
    Ok((image, release))
}

fn boot_time(cx: &Cx) -> Result<u64> {
    let stat = fs::read_to_string(cx.paths.system("/proc/stat")).context("reading /proc/stat")?;
    let seconds = stat.lines().find_map(|l| l.strip_prefix("btime ")).and_then(|s| s.trim().parse().ok());
    seconds.context("/proc/stat does not say when this Mac started")
}

/// The ESP holds the new copy beside the old one. After that, one transaction stages a new Stage 2
/// beside the one it replaces and then the next kernel's image, whose size nobody knows yet: a
/// quarter more than today's is more than any one release has added.
fn check_room(cx: &Cx, image: u64) -> Result<()> {
    let esp = cx.paths.system(ESP).display().to_string();
    let out = cx.runner.check(&Cmd::new("df").args(["-B1", "--output=avail"]).arg(esp))?;
    let free: u64 =
        out.stdout.lines().last().unwrap_or_default().trim().parse().context("reading the ESP's free space")?;
    let old = fs::metadata(cx.paths.system(IMAGE)).map_or(0, |m| m.len());
    let mut stage2 = 0;
    for entry in fs::read_dir(cx.paths.system(STAGE2)).with_context(|| format!("reading {STAGE2}"))? {
        stage2 += entry?.metadata()?.len();
    }
    let transaction = image + image / 4 + stage2 + MARGIN;
    let need = image + transaction.saturating_sub(old);
    if free < need {
        bail!(
            "{ESP} has {} MiB free, and the previous entry beside a new kernel needs {}",
            free >> 20,
            need.div_ceil(1 << 20)
        );
    }
    Ok(())
}

/// Takes the snapshot `slot` and writes the image that boots it to [`STAGED`], both on disk and
/// read back before this returns. The snapshot is filled under a name of its own, so that `slot` is
/// never one without a record.
fn stage(cx: &Cx, image: &[u8], release: &str, slot: &str) -> Result<()> {
    let dir = cx.paths.system(SNAPSHOTS);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let root = cx.paths.system("/").display().to_string();
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let name = format!("aurora-previous-new-{now:x}-{}", std::process::id());
    let snap = dir.join(&name);
    let path = snap.display().to_string();
    let mut made = made(cx)?;
    made.insert(name.clone(), String::new());
    save(cx, &made)?;
    cx.runner.check(&Cmd::new("btrfs").args(["subvolume", "snapshot"]).arg(root).arg(&path))?;
    let subvolume = subvolume(cx, &name, &snap)?;
    made.insert(name.clone(), subvolume.uuid.clone());
    save(cx, &made)?;
    if !snap.join("usr/lib/modules").join(release).is_dir() {
        bail!("{path} does not hold the modules of {release}");
    }
    let subvol = format!("{}{slot}", subvolume.path.strip_suffix(name.as_str()).unwrap_or_default());
    let line = cmdline_with(&uki::text_of(uki::section(image, ".cmdline")?), &subvol);
    let copy = uki::with_cmdline(image, &line).with_context(|| format!("copying {INSTALLED}"))?;
    uki::verify(image, &copy, &line).with_context(|| format!("copying {INSTALLED}"))?;

    // aurora-limine-cmdline takes the subvolume from here, so the old row would describe another root.
    let fstab = confined(&snap, "etc/fstab")?;
    let text = fs::read_to_string(&fstab).with_context(|| format!("reading {}", fstab.display()))?;
    step()?;
    write(&fstab, &fstab_with(&text, &subvol)?)?;
    step()?;
    write(&confined(&snap, PREVIOUS_GUARD.trim_start_matches('/'))?, GUARD_BODY)?;
    step()?;
    write(&confined(&snap, RECORD)?, &format!("{}\n{}\n", checksum(&copy), subvolume.uuid))?;

    let staged = cx.paths.system(STAGED);
    let parent = staged.parent().context("the image has a directory")?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    step()?;
    let mut file = File::create_new(&staged).with_context(|| format!("creating {STAGED}"))?;
    file.write_all(&copy).and_then(|()| file.sync_all()).with_context(|| format!("writing {STAGED}"))?;
    step()?;
    if fs::read(&staged)? != copy {
        bail!("{STAGED} did not read back as written");
    }

    made.insert(slot.to_string(), subvolume.uuid);
    save(cx, &made)?;
    if fs::symlink_metadata(dir.join(slot)).is_ok() {
        bail!("{SNAPSHOTS}/{slot} is in the way: it was made during this apply; move it away");
    }
    fs::rename(&snap, dir.join(slot)).with_context(|| format!("renaming {path}"))?;
    step()?;
    // The snapshot's own files and its name are in one filesystem, and both have to be there before
    // the image that boots it is.
    cx.runner.check(&Cmd::new("sync").arg("-f").arg(dir.join(slot).display().to_string()))?;
    made.remove(&name);
    save(cx, &made)
}

/// `path` inside the snapshot, refused when a symlink on the way could lead out of it: an absolute
/// one resolves in the running system.
fn confined(snapshot: &Path, path: &str) -> Result<PathBuf> {
    let mut at = snapshot.to_path_buf();
    for part in path.split('/') {
        at.push(part);
        if fs::symlink_metadata(&at).is_ok_and(|m| m.is_symlink()) {
            let live = at.strip_prefix(snapshot).unwrap_or(&at);
            bail!("/{} is a symlink, which the snapshot cannot have a copy of its own of", live.display());
        }
    }
    Ok(at)
}

/// Mount options with `subvol` in place of the subvolume they name.
fn options_with(options: &str, subvol: &str) -> String {
    let others =
        options.split(',').filter(|o| !o.is_empty() && !o.starts_with("subvol=") && !o.starts_with("subvolid="));
    std::iter::once(format!("subvol={subvol}")).chain(others.map(str::to_string)).collect::<Vec<_>>().join(",")
}

fn cmdline_with(line: &str, subvol: &str) -> String {
    let flags = line.split_whitespace().filter_map(|w| w.strip_prefix("rootflags=")).collect::<Vec<_>>().join(",");
    let flags = format!("rootflags={}", options_with(&flags, subvol));
    let mut words: Vec<&str> = line.split_whitespace().filter(|w| !w.starts_with("rootflags=")).collect();
    // Behind root= and rw, where aurora-limine-cmdline puts it.
    words.insert(words.len().min(2), &flags);
    words.join(" ")
}

/// `fstab` with the options of its `/` row changed and every other byte as it was.
fn fstab_with(fstab: &str, subvol: &str) -> Result<String> {
    let mut out = String::new();
    let mut found = false;
    for line in fstab.split_inclusive('\n') {
        let fields: Vec<&str> = line.split_whitespace().collect();
        match fields[..] {
            [device, "/", _, options, ..] if !device.starts_with('#') => {
                found = true;
                // The options are the fourth field, and an earlier one can hold the same text.
                let mut at = 0;
                for field in &fields[..3] {
                    at += line[at..].find(field).unwrap_or_default() + field.len();
                }
                at += line[at..].find(options).unwrap_or_default();
                out.extend([&line[..at], &options_with(options, subvol), &line[at + options.len()..]]);
            }
            _ => out.push_str(line),
        }
    }
    if !found {
        bail!("/etc/fstab has no row for /");
    }
    Ok(out)
}
