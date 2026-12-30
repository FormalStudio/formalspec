+++
title = "The system layer"
description = "Declare a host's kernel, bootloader and base packages as a bootc image or as a classic distro's packages, and how each one pins and rolls back."
+++

The system layer is the part of a Linux machine below your packages: the kernel, the bootloader,
the drivers and the distro's base packages. Every Linux host declares it in its `system` field,
in one of two shapes:

- `image(...)`: the whole system is a bootc container image. CI builds it, the lock pins it by
  digest, and apply switches the machine to it. For Fedora Atomic, Bazzite, Aurora and other
  bootc images.
- A distro builtin such as `fedora(...)` or `tumbleweed(...)`: fspec drives the distro's own
  package manager on the running system.

macOS hosts have no `system` field. Their system settings are `defaults`, `setting`, launchd and
Homebrew ([Users and macOS](users-and-macos.md)).

## Choose image or classic

Pick the shape your machine already runs, or the one you want to move to
([Switching distros](switching-distros.md)).

| `system =` | Package manager | Init | What the lock pins | Rollback | Secure Boot and anti-cheat |
| --- | --- | --- | --- | --- | --- |
| `image(...)` | bootc, with dnf inside the image | systemd | The image digest | `bootc rollback`, or the previous deployment in the boot menu | Vendor-signed shim. Fedora and Universal Blue are on EAC's trust list |
| `fedora()` | dnf | systemd | Nothing for base packages; `pkg(source = dnf())` pins the `.rpm` | fspec's undo, plus a btrfs snapshot | Vendor-signed. On the EAC list |
| `arch()` | pacman | systemd | Nothing for base packages; `pkg(source = pacman())` pins the `.pkg.tar.zst` | fspec's undo, plus a btrfs snapshot | Kernel not vendor-signed. Not on the EAC list |
| `arch(hardware = "aurora-silicon")` | pacman | systemd | Nothing; `pacman()` packages lock by name | fspec's undo, plus a btrfs snapshot of `/` without `/boot` | Not on the EAC list |
| `debian()` | apt | systemd | Nothing for base packages; `pkg(source = apt())` pins the `.deb` | fspec's undo, plus a btrfs snapshot | Vendor-signed. On the EAC list |
| `ubuntu()` | apt | systemd | Same as Debian | fspec's undo, plus a btrfs snapshot | Vendor-signed (Canonical). On the EAC list |
| `void()` | xbps | runit | Nothing for base packages; `pkg(source = xbps())` caches the `.xbps` | fspec's undo, plus a btrfs snapshot | Kernel not vendor-signed |
| `tumbleweed()` | zypper | systemd | The whole distro at one dated snapshot | Back to the snapshot the apply started from, plus a btrfs snapshot | Vendor-signed (openSUSE). On the EAC list |
| `aerynos()` | moss | systemd | Nothing; moss installs by name from its stream | The moss state from before the apply | Kernel not vendor-signed |

"fspec's undo" is the journal every apply keeps: a failed apply reverses the package removals and
upgrades it made. Packages it installed stay, and the next apply finds them already there instead
of installing them again. `fspec rollback` re-applies an earlier generation
([Removal and rollback](removal-and-rollback.md)). The btrfs snapshot is taken only when `/` is
btrfs ([btrfs snapshots before system changes](#btrfs-snapshots-before-system-changes)).

### Secure Boot and signed kernels

Some games' anti-cheat checks that the kernel was signed by a key it trusts. Epic's Easy
Anti-Cheat Linux v2 trust list (October 2026) includes Fedora, Universal Blue, Canonical, Debian,
openSUSE and Rocky. It does not include Arch, CachyOS or NixOS. If you play such games, pick a
distro from the list.

fspec does not change firmware settings. Secure Boot and the TPM stay in your firmware setup.
`image(kernel_args = [...])` sets the kernel arguments a game or driver needs.

## Image hosts

An image host's system is a bootc image that FormalSpec builds from a base image. bootc keeps the
running deployment and stages the new one, so an update is one switch and one reboot, and the
previous image stays bootable.

```starlark
host(
    name = "desktop",
    platform = "x86_64-linux",
    system = image(
        base = "ghcr.io/ublue-os/bazzite-nvidia:stable",
        packages = dnf(["asusctl", "tuned-ppd"]),
        kernel_args = ["iommu=force"],
    ),
    users = [user("alex", uid = 1000, shell = "fish")],
    modules = [...],
)
```

[`image`](../reference/builtins.md#image) also takes COPR projects, `.repo` URLs, extra
Containerfile stages and steps. `packages` must be `dnf(...)`, and the base must be a dnf distro.

The image is built in GitHub Actions and pushed to the GitHub container registry (ghcr.io). The
lock records its digest. Your machine never builds the image.

### Set up an image host

1. Declare the host with `system = image(...)` as above and commit it. The spec repository must
   be on GitHub.

2. Check the Containerfile fspec renders for it:

   ```console
   $ fspec image containerfile --host desktop
   FROM ghcr.io/ublue-os/bazzite-nvidia:stable
   RUN dnf install -y asusctl tuned-ppd && dnf clean all
   RUN mkdir -p /usr/lib/bootc/kargs.d && printf '%s\n' 'kargs = ["iommu=force"]' > /usr/lib/bootc/kargs.d/fspec.toml
   RUN bootc container lint
   ```

   The kernel arguments go into `/usr/lib/bootc/kargs.d/fspec.toml`, where bootc reads them.
   `bootc container lint` runs last and fails the build on an image bootc cannot boot.

3. Write the workflow that builds it:

   ```console
   $ fspec ci init
   wrote /home/alex/spec/.github/workflows/fspec-images.yml
   ```

   The registry is `ghcr.io/<owner>`, with the owner read from the `origin` remote. Pass
   `--registry ghcr.io/<owner>` to choose another one.

4. Commit and push the workflow:

   ```sh
   git add .github/workflows/fspec-images.yml
   git commit -m "ci: build image hosts"
   git push
   ```

5. Wait for the `fspec-images` workflow to finish. Its first job builds each image host with
   podman and pushes `ghcr.io/<owner>/fspec-<host>:latest`. Its second job runs
   `fspec update --images` and opens a pull request that pins the new digests in `fspec.lock`.

6. Make the image packages public in the package settings on GitHub. `fspec update --images`
   reads the digest without logging in, so it cannot see a private package.

7. Merge the pull request, and pull it on the machine:

   ```sh
   git pull
   ```

8. Apply:

   ```console
   $ fspec apply
   host desktop
     + image:system  ghcr.io/ublue-os/bazzite-nvidia:stable
     ...
   ghcr.io/alex/fspec-desktop@sha256:6f1c... is staged: reboot to activate it
   ```

9. Reboot. The machine boots the new image. The previous one is still in the boot menu.

The workflow runs on every push to `main` that touches a `.star` file, `files/` or `patches/`,
every Monday, and when you start it by hand. Each run opens or updates the same pull request,
on the branch `fspec/image-digests`. Run `fspec ci init` again after you add an image host, so
the workflow builds it too.

The pull request needs Actions to be allowed to create pull requests in the repository's
settings (Actions, General, Workflow permissions).

### Pin digests by hand

`fspec update --images` is what the workflow's second job runs. You can run it yourself after an
image is pushed:

```console
$ fspec update --images
+ image desktop ghcr.io/alex/fspec-desktop@sha256:6f1c...
```

It writes one table per image host:

```toml
[system.desktop]
image = "ghcr.io/alex/fspec-desktop@sha256:6f1c..."
```

Only ghcr.io registries are supported.

### What apply does

On an image host, apply reads `bootc status --json`. When the staged image, or the booted one if
none is staged, has a different digest than the lock, apply runs:

```sh
bootc switch ghcr.io/alex/fspec-desktop@sha256:6f1c...
```

It records `bootc rollback` as the undo, so a failed apply puts the old deployment back. Nothing
changes on the running system until you reboot. `fspec plan` reports drift as
`running <digest>, lock wants <digest>` when the machine is on another image.

To go back to the previous image, pick it in the boot menu, or run `bootc rollback` and reboot.

Packages from FormalSpec's store, Flatpaks, files and user services sit outside the image. They
are applied the same way on an image host as on any other host.

## Classic distros

On a classic distro, fspec runs the distro's package manager on the machine. The `packages` list
holds the base packages, named the way the distro names them:

```starlark
system = fedora(packages = ["NetworkManager", "sudo", "btrfs-progs", "gdm", "gnome-shell"]),
```

| Builtin | Installs with |
| --- | --- |
| `fedora()` | `dnf` |
| `arch()` | `pacman -S --needed` |
| `debian()`, `ubuntu()` | `apt-get` |
| `void()` | `xbps-install` |
| `tumbleweed()` | `zypper --non-interactive install --auto-agree-with-licenses` |
| `aerynos()` | `moss install` |

Remove a name from the list and the next apply removes the package. Remove the whole
`fedora(...)` block and its packages stay installed.

Base packages are not in the lock. They install at whatever version the distro's repositories
hold, and fspec does not cache them. To pin a package that matters, declare it as a `pkg` with the
distro's source as well:

```starlark
pkg("mesa-dri-drivers", source = dnf())
```

`fspec update` records that package's exact version, URL and hash. Apply downloads the file into
`/var/cache/fspec/pkgs` and installs it from there (`dnf install`, `pacman -U`, `apt-get install`,
or a local xbps repository). A rollback reinstalls the previous cached file. On Void, xbps has no
exact-version install, so it can still prefer a newer version from the Void repositories.

Base packages install before services, so a `service("sshd")` can enable a unit that the same
apply installed. [Packages](packages.md) covers `pkg` sources in full.

### btrfs snapshots before system changes

When the root filesystem is btrfs, every apply that changes the system block or a `repo` first
takes a read-only snapshot of `/`:

```text
/.snapshots/fspec-<generation>
```

The snapshot is taken before any package changes commit, so it holds the old kernel and the old
packages. A failed apply leaves it in place. Each apply that takes one deletes all but the three
newest. fspec's zypper runs skip snapper's own pre and post snapshots. Other filesystems get no
snapshot.

### Upgrade the distribution

```console
$ fspec app upgrade --dry-run
$ fspec app upgrade
```

On pacman distros and Tumbleweed this upgrades every package of the distribution together, as one
change of the spec: it moves this host's snapshot or publication and its file-locked distro packages in
`fspec.lock`, commits that, applies it with pacman's full upgrade or `zypper dup`, and pushes. It takes
the same btrfs snapshot as any apply. With pacman, the locked versions and the upgrade come from the same
package lists, so the lock says what the machine runs afterwards. Packages of the AUR, Flatpaks and the store stay at their locked version. If
the upgrade fails before the packages moved, nothing is committed to the spec. pacman does not downgrade: if
a later step of the apply fails after it ran, the new packages stay and so does the commit that locks
them, and the snapshot holds the old ones. Fix what failed and run `fspec apply`.

## openSUSE Tumbleweed

Tumbleweed is a rolling distro, so a package name alone pins nothing. FormalSpec pins the whole
distro instead: openSUSE publishes a dated snapshot of the repositories every few days and keeps
about a month of them, and the lock names one.

The snapshots are of x86_64 only. An `aarch64-linux` Tumbleweed host keeps the rolling ports
repositories: `fspec update` pins nothing for it, and an apply installs from whatever the ports
serve that day.

```starlark
host(
    name = "laptop",
    platform = "x86_64-linux",
    system = tumbleweed(packages = ["NetworkManager", "sudo", "tuned-ppd", "!power-profiles-daemon"]),
    ...
)
```

1. Pin a snapshot:

   ```console
   $ fspec update
   + snapshot laptop 20261020
   ```

   The lock gets:

   ```toml
   [zypper.laptop]
   snapshot = "20261020"
   ```

   `fspec update` picks the newest snapshot. With `release_age` on the host, it picks the newest
   one at least that old.

2. Apply. fspec points the distro at that snapshot:

   - writes the date to the zypp variable `/etc/zypp/vars.d/fspec_snapshot`;
   - writes `/etc/zypp/repos.d/fspec-oss.repo` and `fspec-non-oss.repo`, pointing at
     `https://download.opensuse.org/history/${fspec_snapshot}/tumbleweed/repo/oss/` (and `non-oss`);
   - disables the rolling repositories (`repo-oss`, `repo-non-oss`, `repo-update`, and the debug
     and source ones when enabled);
   - runs `zypper --non-interactive dist-upgrade --auto-agree-with-licenses`, then waits up to a
     minute for download.opensuse.org to resolve, since an upgrade that restarts NetworkManager or
     tailscale leaves DNS down for a few seconds.

Moving the pin with the next `fspec update` rewrites the variable and runs the upgrade again.
Moving it back to an older date downgrades. A failed apply restores the old variable and
repository files and upgrades against them, so the machine returns to the snapshot it started
from. Apply refreshes the repositories once and runs every other zypper command with
`--no-refresh`, so a vendor repository that is down keeps the metadata it had and does not fail
an install from another one. The upgrade itself refuses to start while a repository has no
metadata at all: fspec disables only the repository named in that error and retries, so an
unrelated vendor outage does not roll back file and service changes. An upgrade that finishes
with one failed rpm scriptlet is kept and reported. If the solver offers
to keep an obsolete installed package another package needs, fspec locks that package only for
the transaction and removes the lock afterward. If needed, zypper then resolves the complete
retained version set with `--force-resolution`, after a dry run rejects dependency breaks and
declared-package removal. Other repositories you added stay as they are.

A `"!name"` entry in `packages` removes that package in the same transaction, even when every
positive package is already installed, for one that
conflicts with a package you want (`"tuned-ppd", "!power-profiles-daemon"`). A rollback removes
only the packages that apply installed, never one that was there before, since zypper would also
remove everything that depends on it.

`tumbleweed(kernel_args = [...])` keeps kernel options in `/etc/kernel/cmdline` and the boot
entries. It works only on a root that `fspec switch --beside` installed
([Switching distros](switching-distros.md)), and on CachyOS on one `fspec switch --distro cachyos`
installed.

### Third-party zypper repositories

Add a vendor's repository with `repo(...)` in the host's modules:

```starlark
repo(
    "1password",
    url = "https://downloads.1password.com/linux/rpm/stable/x86_64",
    key = "https://downloads.1password.com/linux/keys/1password.asc",
    fingerprint = "3FEF9748469ADBE15DA7CA80AC2D62742012EA22",
),
pkg("1password", source = zypper(repo = "1password")),
```

`key` and `fingerprint` go together. Before anything changes, apply downloads the key to
`/var/cache/fspec/keys/<name>.asc` and checks its fingerprint with `gpg`. A different fingerprint
stops the apply. Then apply imports the key with `rpm --import`, unless rpm already has it, and
runs `zypper addrepo --no-refresh <url> <name>`, then refreshes it. Removing the `repo` runs `zypper removerepo` and
keeps the key.

Repositories are added before `pkg` packages install, so a package from the repository installs in
the same apply.

A repository the host cannot reach does not fail the apply. When the key cannot be downloaded, or
`zypper refresh` fails after the add (the vendor is down, or a filtering proxy intercepts its
TLS), apply prints a warning and leaves the repository disabled, so the distro upgrade still
works:

```text
fspec: repo:1password: fetching its key failed, deferring the repo: ...
fspec: deferred repo:1password: its key https://downloads.1password.com/linux/keys/1password.asc could not be fetched; the next apply tries it again
```

A `pkg` tied to it with `zypper(repo = "1password")` waits with it, and so do the services,
timers and files that package owns. The next apply tries again.

## CachyOS

`cachyos(...)` is Arch with CachyOS's repos in front, driven by pacman like `arch(...)`. `march`
picks the optimized repos: `"v3"` for x86-64-v3 CPUs (Intel 12th gen and newer report v4 but have
no AVX-512, so they take v3), `"v4"`, or `"znver4"` for Zen 4 and 5. Unset takes only the generic
`[cachyos]` repo.

```starlark
host(
    name = "desktop",
    platform = "x86_64-linux",
    system = cachyos(
        march = "v3",
        packages = ["linux-cachyos-eac", "linux-cachyos-eac-nvidia-open", "nvidia-utils", "!mkinitcpio"],
        kernel_args = ["lockdown=integrity", "module.sig_enforce=1"],
    ),
    modules = [pkg("steam", source = pacman())],
)
```

fspec owns `/etc/pacman.conf` on a CachyOS host. Apply writes it with `Architecture = auto` and
the repos in CachyOS's own order: `[cachyos-v3]`, `[cachyos-core-v3]`, `[cachyos-extra-v3]`,
`[cachyos]`, then `[core]`, `[extra]` and `[multilib]`. Every section includes the mirrorlist file
its package ships, so apply stops before it writes the file when one is missing. Apply also
trusts CachyOS's key with `pacman-key --recv-keys F3B607488DB35A47` and `--lsign-key`, and adds
`cachyos-keyring`, `cachyos-mirrorlist` and `cachyos-v3-mirrorlist` to the packages. Write other
pacman options with the distro's own drop-ins, not over `/etc/pacman.conf`: `fspec plan` reports
an edited one as drift, and the next apply puts it back.

Arch does not support partial upgrades, so every install by name runs `pacman -Syu --noconfirm
--needed <names>`: the databases refresh and the system upgrades in the same transaction. A
rewritten `pacman.conf`, a new `march` say, runs `pacman -Syu` even with nothing to install.

Files are written before the distro's packages, so a file the spec declares under `/etc` can be
there when the package that ships it installs. Every pacman install passes `--overwrite '/etc/*'`:
a config file the package marks for backup keeps the spec's content and gets the package's as
`.pacnew`, and any other is replaced until the next apply writes the spec's back.

A `"!name"` entry removes that package. pacman has no removal inside an install, so apply removes it
right before the install of what replaces it (`"dracut", "!mkinitcpio"`), and reinstalls it if the
install fails. Once the install succeeds the removal stands even if a later part of the apply fails,
as zypper's single transaction does, since the replacement stays and would conflict. The removal is
a `pacman -R` that counts what the new packages provide as installed. It fails, with pacman's
reason, when an installed package needs something they do not provide: `jack2-dbus` needs `jack2`
itself, so replacing that with `pipewire-jack` takes a `"!jack2-dbus"` too. With nothing to install,
a failed apply undoes the removal. A name that another installed package only provides (tuned-ppd
provides power-profiles-daemon) is not installed. A name you delete from the list goes the same way,
so `fspec rollback` can swap a replacement back. One that nothing replaces is reinstalled whenever
the apply fails.

`pkg(..., source = pacman())` on a CachyOS host locks the file from the first of those repos that
carries the package, also when `fspec update` runs on a machine that is not CachyOS: it reads the
repos' databases from `mirror.cachyos.org` and Arch's mirror.

`cachyos(kernel_args = [...])` works like Tumbleweed's on a root that
`fspec switch --distro cachyos` installed ([Switching distros](switching-distros.md)).

## Aurora Silicon

Aurora Silicon runs Linux on Apple's M-series Macs. Declare such a Mac as the distro it runs, with
the hardware it runs on:

```starlark
host(
    name = "macbook-linux",
    platform = "aarch64-linux",
    system = arch(
        hardware = "aurora-silicon",
        packages = ["base", "networkmanager", "mesa", "git"],
    ),
)
```

fspec supports Aurora on Arch Linux ARM. `host.distro` is `"arch"`, so modules written for Arch
work, and `host.hardware` is `"aurora-silicon"` for one that has to tell. Install Aurora with its own
installer first; `fspec switch`, `fspec forget`, `fspec disk` and the fspec installer refuse to run on a Mac.

- **Packages.** Every install runs `pacman -Syu --needed`, since Aurora's kernel, boot chain and
  Mesa only work at the versions its repository ships together. Aurora replaces some stock
  packages under another name. Keep writing the stock one: `mesa` counts as installed when
  `mesa-aurora` is, and a missing `upower` installs `upower-aurora`.
- **`pacman()` packages** come from `[aurora]`, `[asahi-alarm]`, `[core]`, `[extra]`, `[alarm]` and
  `[aur]`, the order in Aurora's `pacman.conf`. They lock by name, not by file.
  One with [`file`](packages.md#distro-packages) locks that file, and its install runs `pacman -Syu`
  before `pacman -U`.
- **`pacman.conf`** stays Aurora's, apart from the `Server` line of `[aurora]`. Plan and apply stop
  when `[aurora]` is not the first repository, no longer requires signatures, or reads from a server
  that is not Aurora's. Remove an `[aurora-edge]` overlay first: fspec cannot pin it.
  A `file` for `/etc/pacman.conf`, or for one it includes for `[aurora]`, fails the plan, and so does
  a `DBPath` or `RootDir` that moves pacman's databases out of `/var/lib/pacman`.
- **Aurora's packages stay.** fspec never removes a package that comes from Aurora's repository, nor
  the firmware, boot tools and keyrings from other ones. Dropping `mesa-aurora` from the spec only
  stops declaring it, and `"!mesa-aurora"` fails the plan. Remove one yourself with `pacman -Rs`.
  fspec also refuses to install another platform's kernel.
- **Kernel arguments.** `kernel_args` are refused, because Aurora's tools build the command line
  into a file on the ESP. Add the option to `GRUB_CMDLINE_LINUX_DEFAULT` in a file under
  `/etc/default/grub.d`, then run `sudo /usr/lib/aurora/aurora-limine-update` on Limine or
  `sudo grub-mkconfig -o /boot/grub/grub.cfg` on GRUB.
- **Rollback.** `fspec rollback` installs and removes packages by name and never downgrades one.
  The btrfs snapshot covers `/` alone. `/boot` and the ESP keep the newest kernel, so a root put
  back from before a kernel update has no modules for it. For a kernel that does not work, see
  [Go back to the previous kernel](#go-back-to-the-previous-kernel).

Reboot after an apply that changes the kernel, before you load a module the running one has not
loaded yet.

### Pin Aurora's packages

Aurora publishes new kernels several times a day. `fspec.lock` names the one publication this host
installs from, so an apply changes the kernel only after you move the pin:

```console
$ fspec update --snapshots
snapshot mbp testing-20261221.8 -> testing-20261221.10, linux-aurora 7.3.0.aurora1-85 -> 7.3.0.aurora1-86
```

```toml
[aurora.mbp]
snapshot = "testing-20261221.10"
sha256 = "41c07e…"
```

`sha256` is the hash of that publication's package list. A list with another hash is never used.

It takes the newest publication, or with `release_age` on the host the newest one at least that old,
and never an older one than the lock has. A plain `fspec update` gives a host its first pin and
does not move an existing one. It prints a line when a newer publication is out:

```console
$ fspec update
host mbp stays at testing-20261221.8: testing-20261221.10 is out (3h old, linux-aurora 7.3.0.aurora1-86), and `fspec update --snapshots` moves to it
```

`fspec plan` names the kernel, boot chain and Mesa versions the pin changes:

```text
  aurora linux-aurora 7.3.0.aurora1-85 -> 7.3.0.aurora1-86
```

Before it changes any package, apply points `[aurora]` in `/etc/pacman.conf` at that publication and
gives pacman its package list, which holds a `pacman -Syu` you run yourself as well. The other
repositories are not pinned.

To go back to an older publication, write its name as `snapshot`, delete the `sha256` line and run
`fspec update`, which fills in the hash and does not move the pin. Apply points pacman at it, but
leaves newer packages installed and says so in the plan. `sudo pacman -Syuu` downgrades them.

After each change, and after a failed apply is rolled back, apply runs `aurora-limine-check` and
checks the `previous` entry described below. If either fails, the error says `do not reboot` and
shows what is wrong. Fix it first: the Mac may not start. Every later apply checks again and
fails the same way until it passes, also when it has nothing to change.

### Go back to the previous kernel

On an Aurora install that boots through Limine from btrfs, fspec keeps the last system that worked
as a second boot entry named `previous`: a snapshot of `/` and a copy of its kernel. The first apply
makes it. Each apply that changes the kernel first replaces it with the system that is running.
That apply stops before it changes a package when the EFI partition has no room for the copy, or
when what is installed has not started yet: another kernel, or one whose image was rebuilt since the
last boot. Reboot first in that case. An M1 or M2 gets no such entry, since Limine starts its kernel
without a unified image, and neither does an install that GRUB or Omarchy starts.

The snapshot is `/.snapshots/aurora-previous-1` or `-2`. fspec replaces only a snapshot it made
itself. When something else has the name, apply stops and gives its path: move it away or delete it.

Aurora's own tool writes the menu without this entry, and a pacman hook puts it back right after. A
power cut between the two leaves only the new kernel in the menu until the next apply.

When a new kernel does not work, start the Mac again and pick `previous` in Limine's menu, which
shows for 5 seconds. From a system that still runs, choose it for the next boot only:

```console
$ sudo aurora-limine-oneshot set previous
$ sudo reboot
```

`/home` is the same in both systems. `/etc`, `/var` and everything else under `/` is as it was
before the kernel changed, and what you change there is lost when the entry is replaced.
`fspec plan` works, while `fspec apply`, `fspec rollback` and pacman refuse to change this system.
If the boot was also Aurora's trial of a new Stage 2, the Mac restarts once after 12 minutes, and
the boot after that stays up.

To repair the normal system, downgrade it from here. Set `tag` to the publication that worked, the
one `fspec.lock` had before:

```console
$ tag=testing-20261221.8
$ sudo umount /boot/efi
$ sudo mount -o subvol=root "$(findmnt -nvo SOURCE /)" /mnt
$ sudo mount --bind /boot /mnt/boot
$ for d in proc sys dev run; do sudo mount --rbind /$d /mnt/$d; done
$ sudo chroot /mnt mount /boot/efi
$ sudo sed -i "s|\(alarm-aurora/releases/download/\).*|\1$tag|" /mnt/etc/pacman.conf
$ sudo chroot /mnt pacman -Syyuu
$ sudo chroot /mnt aurora-limine-check
```

`-yy` matters: pacman otherwise keeps the newer package list it already has. When the check reports
no `FAIL`, put the host's old `snapshot` and `sha256` lines back in `fspec.lock` and reboot into the
normal entry. The next `fspec update --snapshots` moves the pin forward again.

The previous entry does not undo a bad U-Boot or Aura update. Those start before Limine, and Aurora
has its own trial for them.

### Programs without an ARM build

A package whose upstream has no ARM build runs its x86_64 one under FEX, Aurora's x86 emulator.
You declare nothing for it: `fspec update` looks for an ARM build first, and names each package that
has none:

```console
$ fspec update
+ nixfmt 1.5.0, x86_64 under FEX: nixfmt is x86_64, and github:NixOS/nixfmt has no ARM build of it
```

`fspec plan` and `fspec apply` repeat the reason. When a later release has an ARM build, the next
`fspec update` moves the package to it. This works for `aqua`, `github`, `url`, `cargo` and `flatpak`
packages. A package with x86_64 `parts` counts as ARM only when each of them has an ARM build too.

Some download servers answer 403 instead of 404 for a file that does not exist. fspec cannot tell
that from a refused request, so the update of that package fails. Set `fex = True` on it to take the
x86_64 build without looking for an ARM one.

fspec adds FEX and the packages it needs to the host's distro packages, and leaves them installed
when no package needs them any more.

- **Start these programs from `/opt/fspec/current/bin`.** FEX needs 4 KiB memory pages, and the
  command there is a launcher that provides them. A path under `/opt/fspec/current/pkgs/<name>/`
  skips the launcher, and the program fails. Copying the command copies the launcher, not the
  program.
- **AppImages** unpack themselves into a temporary directory at each start, because an AppImage
  cannot mount itself with 4 KiB pages. One that updates itself cannot replace its copy in the store.
- **Not under FEX:** system services and timers, `etc` links, setuid programs, kernel modules and npm
  packages without arm64 support. User services work.
- **The AUR.** [`aur(...)`](packages.md#the-aur) builds for ARM, so its PKGBUILD has to list `aarch64`
  or `any`. For one that does not, declare the program's own release with `github(...)` or `url(...)`.

## AerynOS

On AerynOS, `aerynos(packages = [...])` and `pkg(..., source = moss())` run `moss install` and
`moss remove`. moss builds each transaction as a new `/usr` and swaps it in at once, and numbers
each result as a state.

Before each moss change, fspec records `moss state activate <the current state>` as the undo. A
failed apply returns the system to the exact state it started from, including any upgrades that
came with it. moss packages lock by name only: they install from AerynOS's repository stream.

The boot menu lists the newest five moss states, so you can also boot an earlier state from
there.

## Troubleshooting

**`fspec.lock has no image for host desktop; run `fspec ci init`, let the workflow push the image, then `fspec update --images``**

The host has no digest in the lock yet. Follow [Set up an image host](#set-up-an-image-host).

**`resolving ghcr.io/alex/fspec-desktop:latest (the ghcr package must be public for anonymous pulls)`**

The workflow has not pushed the image yet, or the package is private. Make it public on GitHub.

**`cannot read the git remote `origin` in <dir>; pass --registry ghcr.io/<owner>`**

`fspec ci init` and `fspec update --images` read the owner from `origin`. Add the remote, or pass
`--registry`.

**`no host declares an image(...), so there is nothing to build`**

`fspec ci init` only writes a workflow when at least one host has `system = image(...)`.

**`image packages use dnf(...) but the base `<base>` is a debian image, which has no dnf`**

`image(packages = ...)` layers packages with dnf. Use a dnf-based base image, or install the
packages in `steps`.

**`fspec.lock pins no Tumbleweed snapshot for host laptop; run `fspec update``**

Run `fspec update` and commit the lock.

**`repo:nvidia: <url> has fingerprint <found>, the spec pins <expected>`**

The vendor's key is not the one you pinned. Check the vendor's published fingerprint before you
change `fingerprint`.

**`repo:1password: key and fingerprint go together`**

Set both, or neither.

**`repo:<name>: repo(...) is for zypper distros, fedora is not one`**

`repo(...)` works on Tumbleweed only. On other distros, add repositories with `file(...)` or, on
image hosts, `image(repos = [...])`.

**`kernel_args need a root that `fspec switch --beside` or `fspec switch --distro cachyos` installed; this one has no /etc/systemd/system/fspec-esp-sync.service`**

`tumbleweed(kernel_args = ...)` and `cachyos(kernel_args = ...)` write boot entries through the
sync service that `fspec switch --beside` and `fspec switch --distro cachyos` install. On another
install, set kernel options with the distro's own tools.

**`[cachyos-v3] reads its servers from /etc/pacman.d/cachyos-v3-mirrorlist, which is missing; `pacman -S cachyos-v3-mirrorlist` installs it`**

The `march` of `cachyos(...)` names repos whose mirrorlist package is not installed. Install it
with the current `pacman.conf`, then apply.
