use anyhow::{Result, bail};
use fspec_core::Paths;
use fspec_core::cachyos::{MARCHES, packages, pacman_conf};
use fspec_core::runner::Cmd;

use crate::Plan;
use crate::classic::{Sources, Target, apply_cmd, bind, copy_resolv, in_root};
use crate::machine::Machine;
use crate::tumbleweed::{Distro, Root, beside_root};

/// The official CachyOS container pacman runs from. Its own repos carry the mirrorlists the new
/// root's `pacman.conf` includes, so the image follows `march`; the Zen 4 repos use the v4 mirrors.
fn image(march: Option<&str>) -> &'static str {
    match march {
        None => "docker.io/cachyos/cachyos:latest",
        Some("v3") => "docker.io/cachyos/cachyos-v3:latest",
        Some(_) => "docker.io/cachyos/cachyos-v4:latest",
    }
}

pub(crate) const OS_RELEASE: &str = r#"NAME="CachyOS Linux"
PRETTY_NAME="CachyOS"
ID=cachyos
ID_LIKE=arch
BUILD_ID=rolling
ANSI_COLOR="38;2;23;147;209"
HOME_URL="https://cachyos.org/"
DOCUMENTATION_URL="https://wiki.cachyos.org/"
SUPPORT_URL="https://discuss.cachyos.org/"
BUG_REPORT_URL="https://github.com/cachyos"
LOGO=cachyos
"#;

/// Where the first apply finds the running system's tools the store runs, under `/run`, which the
/// booted root mounts over.
const TOOLS_DIR: &str = "/run/fspec-switch/bin";

/// The store pulls cached builds with oras, which on CachyOS is itself a store package, so the
/// first apply borrows the running system's copy. Go links it against libc alone.
const TOOLS: &str = r#"mkdir -p "$1"; if p=$(command -v oras); then cp "$p" "$1/oras"; fi"#;

/// The base of the root beyond the keyring and mirrorlists. No kernel: the spec's apply installs
/// the one it declares, so a CachyOS-signed kernel is never joined by an unsigned one.
const PACKAGES: [&str; 14] = [
    "base",
    "linux-firmware",
    "dracut",
    "btrfs-progs",
    "networkmanager",
    "openssh",
    "sudo",
    "iproute2",
    "zram-generator",
    "tailscale",
    "power-profiles-daemon",
    // `git(...)` sources, built here or for another host, are checked out with it.
    "git",
    "ca-certificates",
    // The apply's container builds go through the running system's daemon; see [`DOCKER`].
    "docker",
];

/// Hands the running system's Docker socket to the new root, when it has one. The container builds
/// the apply runs there name their volumes by path, which the daemon resolves outside the root, so
/// the build cache is mounted at the same path on both sides.
const DOCKER: &str = r#"if [ -S "$1" ]; then : >"$2"; mount --bind "$1" "$2"; fi"#;

/// Runs in the CachyOS container with the new root at `/mnt`: `$1` is the `pacman.conf` to install
/// with, the rest the packages. The packages' install scripts and hooks run chrooted in the root,
/// so it gets the API filesystems. The container's own keyring checks the packages.
pub(crate) const BOOTSTRAP: &str = r#"set -eu
printf '%s' "$1" >/etc/fspec-pacman.conf
shift
for d in dev proc sys run; do mkdir -p "/mnt/$d"; done
mount --rbind /dev /mnt/dev
mount -t proc proc /mnt/proc
mount -t sysfs sysfs /mnt/sys
mount -t tmpfs tmpfs /mnt/run
mkdir -p /mnt/var/lib/pacman /mnt/var/cache/pacman/pkg
pacman-key --init
pacman-key --populate
# Idle priority, so the machine stays usable while it downloads and unpacks.
nice -n 19 ionice -c3 pacman -r /mnt --config /etc/fspec-pacman.conf --cachedir /mnt/var/cache/pacman/pkg \
	-Sy --noconfirm --needed "$@"
# pacman-mirrorlist ships every Arch server commented out; CachyOS's installer enables them, as
# this image did.
cp /etc/pacman.d/mirrorlist /mnt/etc/pacman.d/mirrorlist
"#;

/// Runs chrooted in the new root, from the CachyOS container, once fspec's files are in.
pub(crate) const CONFIGURE: &str = r#"set -eu
pacman-key --init
pacman-key --populate archlinux cachyos
systemctl enable NetworkManager.service sshd.service tailscaled.service fspec-esp-sync.service \
	fspec-esp-sync.path fspec-boot-guard.service fspec-boot-deadline.timer fspec-power-saver.service
systemctl set-default multi-user.target
# The snapshots apply takes live in a subvolume nested in the root, so they go wherever the root
# goes and the other roots never see them at the top level.
[ -d /.snapshots ] || btrfs subvolume create /.snapshots
"#;

/// Builds `/boot/initrd-<kernel>` with dracut for every kernel in `/usr/lib/modules`, the name the
/// ESP sync copies, and drops the initrds of kernels that are gone. CachyOS's kernels leave the
/// initrd to mkinitcpio's hook, which a dracut root does not have, so every kernel's is rebuilt
/// after any change to the kernels, their modules, dracut or firmware. With arguments, the ESP
/// sync runs after it with them.
pub const INITRD_SYNC: &str = r#"#!/bin/sh
set -eu
for m in /usr/lib/modules/*/; do
	k=${m%/}
	k=${k##*/}
	[ -f "$m/vmlinuz" ] || continue
	dracut --force --kver "$k" "/boot/initrd-$k"
done
for f in /boot/initrd-*; do
	[ -e "$f" ] || continue
	[ -f "/usr/lib/modules/${f#/boot/initrd-}/vmlinuz" ] || rm -f "$f"
done
[ $# -eq 0 ] || exec /bin/sh /etc/fspec/esp-sync.sh "$@"
"#;

/// The pacman hook that keeps the initrds and the ESP current, as the zypp plugin does on
/// Tumbleweed. PostTransaction runs once per transaction, after the packages' own hooks.
fn alpm_hook(name: &str) -> String {
    format!(
        "[Trigger]
Type = Path
Operation = Install
Operation = Upgrade
Operation = Remove
Target = usr/lib/modules/*
Target = usr/lib/dracut/*
Target = usr/lib/firmware/*
Target = usr/bin/dracut

[Action]
Description = Building the initrds and copying the kernels to the ESP (fspec)
When = PostTransaction
Exec = /bin/sh /etc/fspec/initrd-sync.sh / /boot/efi {name}
"
    )
}

/// What `switch --distro cachyos` installs for a `cachyos()` host.
pub struct Cachyos<'a> {
    /// Names the subvolume `@<name>`, the ESP directory and the entries.
    pub name: &'a str,
    /// The host's `cachyos(march = ...)`.
    pub march: Option<&'a str>,
    /// The subvolume whose identity the root keeps.
    pub inherit: &'a str,
    pub users: Vec<String>,
    /// The host's `cachyos(kernel_args = ...)`, after the options the root needs to boot.
    pub kernel_args: &'a [String],
    /// The spec applied inside the new root.
    pub target: &'a Target<'a>,
}

/// Bootstrap CachyOS into a new subvolume `@<name>` beside the other roots, as [`crate::tumbleweed`]
/// does Tumbleweed: pacman runs from the official container against the mounted subvolume, the
/// root keeps the identity of `c.inherit`, and its kernels go onto the ESP byte for byte with
/// dracut initrds and entries that count three tries. The spec is then applied inside the root,
/// which installs its kernel. `loader.conf`, the other roots' entries and the EFI variables stay
/// as they are, so the running root keeps boot.
pub fn cachyos(paths: &Paths, m: &Machine, c: &Cachyos) -> Result<Plan> {
    if let Some(march) = c.march
        && !MARCHES.contains(&march)
    {
        bail!("march takes one of {}, not `{march}`", MARCHES.join(", "));
    }
    let conf = pacman_conf(c.march);
    let mut args = vec![conf.clone()];
    args.extend(PACKAGES.map(String::from));
    args.extend(packages(c.march));
    let distro = Distro {
        image: image(c.march),
        before: vec![],
        dirs: vec![],
        bootstrap: BOOTSTRAP,
        args,
        files: vec![
            // Over the one the pacman package installed.
            ("etc/pacman.conf".into(), conf, false),
            // CachyOS's installer writes this; no package does, so without it the root is Arch's.
            ("etc/os-release".into(), OS_RELEASE.to_string(), false),
            ("etc/fspec/initrd-sync.sh".into(), INITRD_SYNC.to_string(), false),
            ("etc/pacman.d/hooks/95-fspec-esp-sync.hook".into(), alpm_hook(c.name), false),
        ],
        configure: CONFIGURE,
    };
    let root = Root { name: c.name, inherit: c.inherit, users: &c.users, kernel_args: c.kernel_args };
    let src = Sources::running(paths);
    beside_root(paths, m, &root, distro, |plan, root, esp| {
        copy_resolv(plan, &src, root);
        // The apply decrypts with the identity in the shared home and fills the shared store.
        let shared = [(src.home.as_str(), "home"), (src.fspec.as_str(), "opt/fspec")];
        for (from, to) in shared.into_iter().chain([("/dev", "dev"), ("/sys", "sys"), (esp, "boot/efi")]) {
            bind(plan, from, &format!("{root}/{to}"));
        }
        plan.run(Cmd::new("mount").args(["-t", "proc", "proc"]).arg(format!("{root}/proc")));
        plan.run(Cmd::new("mkdir").arg("-p").arg(format!("{root}/usr/local/bin")));
        plan.run(Cmd::new("cp").arg(c.target.exe.display().to_string()).arg(format!("{root}/usr/local/bin/fspec")));
        let spec = format!("{root}/var/lib/fspec/spec");
        plan.run(Cmd::new("mkdir").arg("-p").arg(&spec));
        plan.run(Cmd::new("cp").arg("-a").arg(format!("{}/.", c.target.spec_dir.display())).arg(&spec));
        let cache = paths.system("/root/.cache/fspec").display().to_string();
        plan.run(Cmd::new("mkdir").arg("-p").arg(&cache));
        bind(plan, &cache, &format!("{root}/root/.cache/fspec"));
        let sock = paths.system("/run/docker.sock").display().to_string();
        plan.run(Cmd::new("sh").args(["-c", DOCKER, "sh", &sock]).arg(format!("{root}/run/docker.sock")));
        plan.run(Cmd::new("sh").args(["-c", TOOLS, "sh"]).arg(format!("{root}{TOOLS_DIR}")));
        c.target.before_apply.iter().for_each(|cmd| plan.run(cmd.clone()));
        let path = format!("{TOOLS_DIR}:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
        plan.run(in_root(root, apply_cmd(c.target)).env("PATH", path));
    })
}
