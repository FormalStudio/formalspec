//! The `previous` boot entry of a Mac on Aurora Silicon. Aurora's kernel package replaces the one
//! before it and Limine's menu lists installed kernels only, so nothing is left to start when a
//! new one does not work. fspec keeps the last system that did: a writable snapshot of the root,
//! and a copy of the kernel image that boots into it.
//!
//! The image's command line names its snapshot, so renaming a new image over the old one switches
//! both at once, and a failure before that leaves the old pair whole.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use fspec_core::apply::Cx;
use fspec_core::aurora::{PREVIOUS_GUARD, on_previous};
use fspec_core::runner::Cmd;

use crate::{query, uki};

const ESP: &str = "/boot/efi";
/// Written by Aurora on an install it boots through Limine.
const STATE: &str = "/boot/efi/Aurora/limine/state";
/// Present when Omarchy writes Limine's menu instead of Aurora.
const OMARCHY: &str = "/var/lib/omarchy/limine.enabled";
const INSTALLED: &str = "/boot/efi/Aurora/limine/linux-aurora/linux.efi";
/// Outside `Aurora/limine`, which `aurora-limine-update` prunes.
const IMAGE: &str = "/boot/efi/fspec/previous.efi";
const MENU: &str = "/boot/efi/limine.conf";
const MENU_PATH: &str = "  path: boot():/fspec/previous.efi";
const KERNEL: &str = "/boot/vmlinuz-linux-aurora";

const SNAPSHOTS: &str = "/.snapshots";
/// Not `fspec-<n>`: those are one per generation, and pruned.
const NAME: &str = "aurora-previous-";

/// `aurora-limine-update` writes the next image beside the one it replaces and keeps 4 MiB free;
/// as much again covers a larger kernel.
const SPARE: u64 = 8 << 20;

const SCRIPT: &str = "/etc/fspec/aurora-previous.sh";
/// Adds the entry `aurora-limine-update` leaves out, as the last one, so `default_entry` stays.
const SCRIPT_BODY: &str = r#"#!/bin/sh
set -eu
esp=${1:-/boot/efi}
menu=$esp/limine.conf
[ -s "$esp/fspec/previous.efi" ] && [ -f "$menu" ] || exit 0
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

/// Why this machine gets no previous entry.
pub(crate) fn unsupported(cx: &Cx) -> Result<Option<&'static str>> {
    let at = |p: &str| cx.paths.system(p);
    if at(OMARCHY).exists() {
        return Ok(Some("Omarchy writes its boot menu"));
    }
    let Ok(state) = fs::read_to_string(at(STATE)) else {
        return Ok(Some("it does not boot through Aurora's Limine"));
    };
    if !matches!(state.trim(), "switched" | "native") {
        return Ok(Some("its move to Limine is not finished"));
    }
    if !at(INSTALLED).exists() {
        return Ok(Some("Limine starts its kernel without a unified image"));
    }
    let root = at("/").display().to_string();
    let fs = query(cx, &Cmd::new("findmnt").args(["-no", "FSTYPE"]).arg(root))?;
    Ok((fs.as_deref() != Some("btrfs")).then_some("its root is not btrfs"))
}

/// The name of the snapshot the image boots.
fn booted_snapshot(cx: &Cx) -> Option<String> {
    let line = uki::read_text(&cx.paths.system(IMAGE), ".cmdline").ok()?;
    let subvol = line.split([' ', ',', '=']).find(|w| w.contains(NAME))?;
    Some(subvol.rsplit('/').next()?.to_string())
}

fn snapshot(cx: &Cx, name: &str) -> PathBuf {
    cx.paths.system(SNAPSHOTS).join(name)
}

fn whole(cx: &Cx) -> bool {
    booted_snapshot(cx).is_some_and(|name| snapshot(cx, &name).is_dir())
}

fn listed(cx: &Cx) -> bool {
    fs::read_to_string(cx.paths.system(MENU)).is_ok_and(|m| m.lines().any(|l| l == MENU_PATH))
}

/// What is missing of the entry. A hand-run `aurora-limine-update` drops it from the menu, since
/// no pacman hook follows.
pub(crate) fn drift(cx: &Cx) -> Result<Vec<String>> {
    if on_previous(&cx.paths.root) || unsupported(cx)?.is_some() {
        return Ok(vec![]);
    }
    let mut notes = Vec::new();
    match booted_snapshot(cx) {
        None => notes.push(format!("the previous boot entry has no {IMAGE}")),
        Some(name) if !snapshot(cx, &name).is_dir() => {
            notes.push(format!("the previous boot entry has no snapshot {SNAPSHOTS}/{name}"))
        }
        Some(_) => {}
    }
    if !listed(cx) {
        notes.push(format!("{MENU} has no previous entry"));
    }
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
    if let Some(why) = unsupported(cx)? {
        if kernel_moves {
            eprintln!("fspec: the kernel changes, and this Mac gets no previous boot entry: {why}");
        }
        return Ok(());
    }
    if kernel_moves || !whole(cx) {
        replace(cx).context("keeping the running system as the previous boot entry; nothing was changed")?;
    }
    for (path, body) in [(SCRIPT, SCRIPT_BODY), (HOOK, HOOK_BODY)] {
        write(&cx.paths.system(path), body)?;
    }
    let esp = cx.paths.system(ESP).display().to_string();
    cx.runner.check(&Cmd::new("sh").arg(cx.paths.system(SCRIPT).display().to_string()).arg(esp))?;
    Ok(())
}

fn write(path: &Path, body: &str) -> Result<()> {
    let dir = path.parent().context("the path has a directory")?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    fs::write(path, body).with_context(|| format!("writing {}", path.display()))
}

fn replace(cx: &Cx) -> Result<()> {
    let installed = cx.paths.system(INSTALLED);
    let image = fs::read(&installed).with_context(|| format!("reading {}", installed.display()))?;
    let release = uki::text_of(uki::section(&image, ".uname").with_context(|| format!("reading {INSTALLED}"))?);
    let running = cx.runner.check(&Cmd::new("uname").arg("-r"))?.stdout.trim().to_string();
    if running != release || !cx.paths.system(format!("/usr/lib/modules/{running}")).is_dir() {
        bail!(
            "this Mac runs kernel {running}, and {release} is installed; reboot first, so that one that has booted is kept"
        );
    }
    if uki::section(&image, ".linux")?
        != fs::read(cx.paths.system(KERNEL)).with_context(|| format!("reading {KERNEL}"))?
    {
        bail!("{INSTALLED} does not hold {KERNEL}; run `sudo /usr/lib/aurora/aurora-limine-update` first");
    }
    check_room(cx, image.len() as u64)?;

    let kept = booted_snapshot(cx);
    sweep(cx, kept.as_deref())?;
    let name = [1, 2].map(|n| format!("{NAME}{n}")).into_iter().find(|n| Some(n) != kept.as_ref());
    let name = name.context("two names, one taken")?;
    let staged = cx.paths.system(format!("{IMAGE}.new"));
    if let Err(e) = stage(cx, &image, &running, &name, &staged) {
        let _ = fs::remove_file(&staged);
        let _ = sweep(cx, kept.as_deref());
        return Err(e);
    }
    let target = cx.paths.system(IMAGE);
    fs::rename(&staged, &target).with_context(|| format!("renaming {} into place", staged.display()))?;
    if let Some(dir) = target.parent() {
        File::open(dir)?.sync_all().with_context(|| format!("syncing {}", dir.display()))?;
    }
    if let Err(e) = sweep(cx, Some(&name)) {
        eprintln!("fspec: the snapshot of the previous entry before this one is still there: {e:#}");
    }
    Ok(())
}

/// The ESP holds the new image beside the old one, and after that the next kernel's beside the one
/// it replaces.
fn check_room(cx: &Cx, image: u64) -> Result<()> {
    let esp = cx.paths.system(ESP).display().to_string();
    let out = cx.runner.check(&Cmd::new("df").args(["-B1", "--output=avail"]).arg(esp))?;
    let free: u64 =
        out.stdout.lines().last().unwrap_or_default().trim().parse().context("reading the ESP's free space")?;
    let old = fs::metadata(cx.paths.system(IMAGE)).map_or(0, |m| m.len());
    let need = image + SPARE + image.saturating_sub(old);
    if free < need {
        bail!(
            "{ESP} has {} MiB free, and the previous entry beside a new kernel needs {}",
            free >> 20,
            need.div_ceil(1 << 20)
        );
    }
    Ok(())
}

/// Deletes every snapshot of this module but `keep`, the ones an interrupted run left too.
fn sweep(cx: &Cx, keep: Option<&str>) -> Result<()> {
    let Ok(dir) = fs::read_dir(cx.paths.system(SNAPSHOTS)) else { return Ok(()) };
    for name in dir.flatten().filter_map(|e| e.file_name().into_string().ok()) {
        if name.starts_with(NAME) && Some(name.as_str()) != keep {
            let path = snapshot(cx, &name).display().to_string();
            // systemd-tmpfiles makes subvolumes of its own on a boot of the snapshot.
            cx.runner.check(&Cmd::new("btrfs").args(["subvolume", "delete", "--recursive"]).arg(path))?;
        }
    }
    Ok(())
}

/// Takes the snapshot `name` and writes the image that boots it to `staged`, read back and checked.
fn stage(cx: &Cx, image: &[u8], release: &str, name: &str, staged: &Path) -> Result<()> {
    let dir = cx.paths.system(SNAPSHOTS);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let root = cx.paths.system("/").display().to_string();
    let snap = snapshot(cx, name);
    let path = snap.display().to_string();
    cx.runner.check(&Cmd::new("btrfs").args(["subvolume", "snapshot"]).arg(root).arg(&path))?;
    if !snap.join("usr/lib/modules").join(release).is_dir() {
        bail!("{path} does not hold the modules of {release}");
    }
    // The first line is the path from the top of the filesystem, which the kernel mounts by.
    let shown = cx.runner.check(&Cmd::new("btrfs").args(["subvolume", "show"]).arg(&path))?.stdout;
    let subvol = shown.lines().next().unwrap_or_default().trim();
    if subvol.rsplit('/').next() != Some(name) || subvol.contains([' ', ',']) {
        bail!("`btrfs subvolume show {path}` names it `{subvol}`");
    }

    // aurora-limine-cmdline takes the subvolume from here, so the old row would describe another root.
    let fstab = snap.join("etc/fstab");
    let text = fs::read_to_string(&fstab).with_context(|| format!("reading {}", fstab.display()))?;
    write(&fstab, &fstab_with(&text, subvol)?)?;
    write(&snap.join(PREVIOUS_GUARD.trim_start_matches('/')), GUARD_BODY)?;

    let line = cmdline_with(&uki::text_of(uki::section(image, ".cmdline")?), subvol);
    let copy = uki::with_cmdline(image, &line).with_context(|| format!("copying {INSTALLED}"))?;
    let parent = staged.parent().context("the image has a directory")?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let mut file = File::create(staged).with_context(|| format!("creating {}", staged.display()))?;
    file.write_all(&copy).and_then(|()| file.sync_all()).with_context(|| format!("writing {}", staged.display()))?;
    uki::verify(image, &fs::read(staged)?, &line).with_context(|| format!("checking {}", staged.display()))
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
