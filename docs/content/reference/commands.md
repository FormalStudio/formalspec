+++
title = "Commands"
description = "Every fspec command and flag, grouped by what you use it for."
+++

`fspec <command> --help` prints the same information from the binary you have installed.

## Global options

These work with every command.

| Option | Default | Meaning |
| --- | --- | --- |
| `-s`, `--spec <path>` | see below | The spec entry point, or a directory holding `spec.star`. The lock and `secrets.star` sit next to it |
| `--root <dir>` | `/` | Treat this directory as `/`. Commands are logged to `<root>/var/log/fspec-commands.log` instead of run, so you can try an apply safely |
| `--home <dir>` | `$HOME` | The user's home (with `--root`, `<root>/home/<user>`) |
| `-v`, `--verbose` | off | Name the catalogs a package search could not read, in `fspec search` and in the suggestions under a name that does not resolve |

Without `--spec`, fspec picks the config in this order:

1. A `spec.star` in the current directory.
2. For `plan` and `update`: the `dev.star` project at or above the current directory.
3. `$FSPEC_SPEC`, a spec file or a directory holding one. Export it to run `fspec apply` for your
   machine's main config from any other directory.
4. `spec.star`, which fails if it is not there.

`--host <name>` appears on most commands. Without it, the command acts on the host whose name
matches this machine.

`plan`, `apply`, `update`, `rollback`, `run` and `app` show a status bar on the last row of the
terminal while they work: what they are doing, how far they are and the time so far. They leave
one line when done, such as `✓ Applying g815 · 12 changes · 4.2s`. The bar is only drawn when
stderr is a terminal, so pipes, logs and CI see the same output as before. `NO_COLOR` turns the
colour off.

## Everyday

### fspec update

```
fspec update [<pkg>...] [--cache] [--images] [--snapshots] [--registry <r>]
```

Resolves versions, URLs and hashes from upstream and rewrites `fspec.lock`. Prints one line per
change. With package names, re-resolves only those and keeps every other entry and every `gh:`
load at its locked commit. Entries no host declares are dropped. Hosts that declare one package
with their own `asset` glob each lock the asset their glob picks, at one shared `version`. The `fspec` package every Linux host carries is
locked like any other, at the newest commit of FormalSpec's `main` that changes its sources.

| Flag | Meaning |
| --- | --- |
| `--cache` | Only record the OCI digest of each CI-built `git(...)` package ([Building from source](../guides/source-builds.md)), resolving nothing. CI's `record` job runs it |
| `--images` | Pin each image host's pushed image digest instead of resolving packages ([The system layer](../guides/system-layer.md)) |
| `--snapshots` | Only move each Tumbleweed host's `[zypper.<host>]` pin and each Aurora Silicon host's `[aurora.<host>]` pin to the newest one its `release_age` allows. The only way to move an `[aurora.<host>]` pin: any other `fspec update` keeps it and prints a line when a newer publication is out. openSUSE drops snapshots after about a month, so a scheduled job running this keeps applies from failing on a pin that no longer exists |
| `--registry <r>` | Registry for `--images` (default `ghcr.io/<owner>`) or `--cache` (default `ghcr.io/<owner>/fspec-cache`) |

In a directory with a `dev.star` and no `spec.star`, it locks the project environment instead.

The lock is written as a change to the file as it is on disk when the update ends, under a lock
of its own: two updates of different packages at once both land, each moving only its own entries.

### fspec plan

```
fspec plan [--host <h> | --all] [--json] [--dirty | --rev <rev>]
```

Shows what `apply` would change. Never changes anything. On a macOS host whose other users have
`modules`, it also asks fspec, run as each of them, for their own changes, and prints them under
`user <name>`.

| Flag | Meaning |
| --- | --- |
| `--host <h>` | Plan this host |
| `--all` | Plan every host, asking each remote host over ssh. An unreachable one prints `unreachable, skipped` |
| `--json` | Print the plan as JSON |
| `--dirty` | Ship a spec with uncommitted changes to remote hosts anyway |
| `--rev <rev>` | Plan the spec as this commit has it (`HEAD`, a branch, a hash), uncommitted edits left out |

[How FormalSpec works](../concepts/how-it-works.md#plan) explains the output.

### fspec apply

```
fspec apply [--host <h> | --all] [--dirty | --rev <rev>] [--no-wait] [--scope system|user] [--skip-undecryptable-secrets]
```

Converges a host. A remote host is reached over ssh.

Two accounts applying the same machine at once take turns on the system scope: its lock is
`/var/lib/fspec/apply.lock` whoever runs it. Each account's user scope has its own lock and state
in its own `~/.local/state/fspec`.

Applies of one host queue: a second `fspec apply` waits for the running one, printing its pid and
how long it has run, then reads the spec and applies. Of several applies waiting at once, only
the first one runs; the others find it read the spec after they queued and stop with nothing
left to do.

| Flag | Meaning |
| --- | --- |
| `--host <h>` | Apply this host |
| `--all` | Apply every remote host in spec order, then this machine. Stops at the first failure |
| `--dirty` | Allow uncommitted changes when applying remote hosts |
| `--rev <rev>` | Apply the spec as this commit has it (`HEAD`, a branch, a hash), so nobody's uncommitted edits reach the host. Resolved when the apply reaches the front of the queue. `mode = "link"` files still point into the working tree |
| `--no-wait` | Fail at once when another apply of the host is running instead of queueing |
| `--scope <s>` | Apply only the `system` or the `user` scope. Without it, the system scope runs through `sudo`, then the user scope, then on macOS the user scope of every other user with `modules`, run as that user. `--scope user` applies the host's user-scope resources and, for a declared user, its own modules |
| `--skip-undecryptable-secrets` | Leave out each new secret no identity on this machine decrypts, with a warning, instead of failing, and name them at the end. A secret an earlier apply installed is never left out. This machine only. The installer's first apply uses it |

### fspec rollback

```
fspec rollback [<generation>] [--host <h>] [--scope system|user]
```

Re-applies an earlier generation as a new one, the previous one by default. Packages, files,
services and app data come back. `fspec.lock` is not changed.

### fspec gc

```
fspec gc --older-than <age> [--host <h>] [--scope system|user]
```

Deletes generations, their trash and the store paths no kept generation uses, when last touched
longer ago than `<age>` (`90s`, `30m`, `12h`, `14d`, `2w`). The current generation is always
kept. `--older-than 0s` keeps only what the current generation needs.

## Files and app data

| Command | Does |
| --- | --- |
| `fspec adopt <path> [--host <h>]` | Copies an app's edit of a managed file back into the spec repository. `<path>` is the path as the spec writes it (`~/.config/x`) or on disk |
| `fspec watch` | Reports drift on managed files as it happens |
| `fspec run <pkg> [--bin <b>] [--update] [--detach] [-- <args>]` | Runs a package once without adding it to the spec: `ripgrep` (aqua), `github:<owner>/<repo>`, `npm:<name>`, `cargo:<crate>`, `flatpak:<app id>` (installed into fspec's own flatpak installation, not yours), or a name aqua lacks that one runnable package clearly answers to (`firefox` runs `flatpak:org.mozilla.firefox`). A store package unpacks into the user store and is deleted by `fspec gc` once unused past the age. `--bin` picks a command, `--update` resolves the newest version again, `--detach` starts it with no terminal and returns |
| `fspec search <query> [--json] [--limit <n>] [--offline]` | Lists packages matching `<query>` from the aqua registry, Homebrew (macOS), Flathub and the distro's packages (Linux), crates.io and npm, best first, each with the `fspec run` that starts it or the `pkg(...)` that installs it. `--json` prints one object per package (`id`, `name`, `source`, `version`, `icon`, `description`, `installed`, `owner`, `installable`, `run`, `spec`, see [installing from the shell](https://github.com/FormalStudio/formalspec/blob/main/docs/shell-install.md)); `--offline` skips crates.io and npm, the two asked over the network per query. A name that does not resolve in `fspec update` or `fspec run` fails with this search's best matches |
| `fspec app init [--file <path>]` | Writes `apps.star` and `modules/apps.star` beside the spec. Commit both and add `apps` to the modules of each host that installs from the shell. `--file hosts/desk/apps.star` keeps the lists in that file instead, read by `modules/hosts/desk/apps.star`; the other `fspec app` commands then take the same `--file` |
| `fspec app install <id> [--repo <url>] [--approve <review>] [--approve-built <name>]... [--host <h>] [--file <path>] [--for machine\|user] [--detach]` | Fast-forwards the spec checkout to its upstream (refusing one with commits of its own), adds a search id (`flatpak:org.mozilla.firefox`, `zypper:btop`) to the caller's list in `apps.star` (the host's, or `<host>/<user>` for a user given modules), resolves it into `fspec.lock`, commits that on the upstream branch's tip, applies it for the host and pushes it. A machine-wide package the caller cannot apply (no root, password-free sudo, polkit or admin terminal) is committed and pushed, and lands on the next system apply. When the apply fails, what it installed is removed again. `--for` names the list instead: `machine` is the host's, `user` the caller's own, refused when the spec gives the caller no modules. `--repo` is the `.flatpakrepo` file of a Flatpak from another remote than Flathub (`flatpak:<remote>:<app id>`). An AUR package (`aur:<name>`) prints its files and asks, or takes `--approve` with the name of a review. What its build made that can act before anybody starts it is asked about after the build, or takes `--approve-built` with the name the review then has for it. `--detach` returns `{"op":"<id>","dir":"<dir>","socket":"<path>"}` once it is on the operation stream |
| `fspec app uninstall <id> [--host <h>] [--file <path>] [--for machine\|user] [--detach]` | Takes an entry out of `apps.star` the same way. A package declared anywhere else in the spec is refused |
| `fspec app update <id> [--approve <review>] [--approve-built <name>]... [--host <h>] [--file <path>] [--for machine\|user] [--detach]` | Resolves a listed package's newest version into `fspec.lock`, then commits, applies and pushes that the same way. Refused when the lock already has the newest, for a package of a pacman distro's repos, which `fspec app upgrade` moves with the rest, and for a package declared anywhere else, which `fspec update <name>` updates |
| `fspec app undo [<id>] [--commit <sha>] [--host <h>] [--file <path>] [--for machine\|user] [--detach]` | The inverse of the newest install or uninstall in the caller's list, or of `<id>`'s: an install is uninstalled, an uninstall installed again. `--commit` undoes that change instead of the newest. An update is not undone |
| `fspec app owner <path or desktop id> [--file <path>] [--json]` | Which package put a desktop file there (`spec` for a store, system or `mac(...)` package the spec installs, `flatpak` or `distro`) and whether `fspec app uninstall` takes it out |
| `fspec app list [--host <h>] [--file <path>] [--for machine\|user] [--json]` | The caller's `apps.star` entries on the host |
| `fspec app upgrade [--dry-run [--json]] [--detach]` | Upgrades this machine's distribution whole, on pacman distros and Tumbleweed: moves this host's pin and file-locked distro packages in `fspec.lock`, commits that, applies the system scope with the distro's full upgrade in it and pushes. `--dry-run` prints what is newer |
| `fspec app managed <id>... [--host <h>] [--file <path>] [--for machine\|user] [--json]` | Who manages each package: `here` (that list), `elsewhere` (another file of the spec, which it names), `unmanaged` or `unknown` with the reason. For another machine's `--host`, what the spec does not declare is `unknown` |
| `fspec app where [--host <h>] [--file <path>] [--for machine\|user] [--json]` | The list an install would go in, and whether the host loads it |
| `fspec app review aur:<name> [--host <h>] [--file <path>] [--for machine\|user] [--json]` | Every file an AUR package and the AUR packages it needs would be built from, beside what the lock has, the name `--approve` takes for them, and what this machine built from them that waits for `--approve-built` |
| `fspec app result <op> [--json]` | How an operation of `fspec app` ended (`applied`, `pending-push`, `recorded`, `failed` or `unknown`), or where it is. The last 100 are kept |
| `fspec capture [--dry-run]` | macOS: adds what Homebrew installed on request (`installed_on_request` in `brew info --json=v2 --installed`, every cask) and no package on the host installs to the caller's list in `apps.star`, commits and pushes it. Changes nothing on the machine. `--dry-run` only prints |
| `fspec activity [--json] [--once] [--dir]` | Follows running operations, including app installs, and any that start. A percentage during an app install measures the current download or package step. Flatpak counts the app and its dependencies, including any download needed to reach the locked commit. Pacman shows no percentage during its checks and starts counting again when it installs packages. `--json` passes the stream's lines through (the protocol is `docs/activity.md` in the repository); `--once` prints where each is and exits; `--dir` prints the directory of the sockets |
| `fspec orphans [--host <h>]` | Lists app data under `~/.config`, `~/.local/share`, `~/.local/state` and `~/.cache` that no package claims |
| `fspec orphans --claim <path> <pkg>` | Records `<path>` as `<pkg>`'s data, so removing the package trashes it |
| `fspec orphans --delete <path>` | Moves `<path>` to the trash |

## Secrets

| Command | Does |
| --- | --- |
| `fspec secret edit <file> [-i <identity>]...` | Decrypts a secret into `$EDITOR` and encrypts the result to the recipients in `secrets.star`. A file that does not exist yet starts empty |
| `fspec secret show <file> [-i <identity>]...` | Prints a secret's plaintext, agenix's `-d` |
| `fspec secret list` | Lists every file in `secrets.star` with its recipients, marking the ones not created yet |
| `fspec secret rekey [-i <identity>]...` | Re-encrypts every secret to its current recipients |
| `fspec secret install [--scope system\|user]` | Decrypts the last apply's secrets again from their kept ciphertext, for a boot that starts with an empty `/run` |

`<file>` is the `secrets.star` key, its file name, or the name without `.age`. `-i` is repeatable;
the default identities are `~/.ssh/id_ed25519`, `~/.ssh/id_rsa` and `~/.config/fspec/age.key`.
See [Secrets](../guides/secrets.md).

## Project environments

| Command | Does |
| --- | --- |
| `fspec dev` | Opens `$SHELL` in the environment of the nearest `dev.star` |
| `fspec dev -- <cmd>` | Runs one command in it |
| `fspec dev plan` | Shows what the environment holds and what the lock could not resolve |
| `fspec dev up` / `fspec dev down` | Starts the project's services and leaves them running, or stops them |
| `fspec dev export` | Prints the bash that turns the current environment into the project's |
| `fspec dev direnv` | Prints the direnv library that defines `use fspec` |

All take `--dir <dir>` to use another project directory. See
[Project environments](../guides/dev-environments.md).

## Sync

```
fspec sync [<item>...] [--peer <h>] [--from <h>] [--rollback] [--dry-run] [--watch [<seconds>]]
```

Syncs app data with the other hosts that list the same `sync(...)` item, every item this host
lists by default.

| Flag | Meaning |
| --- | --- |
| `--peer <h>` | Only with this peer |
| `--from <h>` | Copy each item from this host over the other's copy. The handoff of a `seed` item |
| `--rollback` | Put the items' previous version back on this host |
| `--dry-run` | Print what would move, change nothing |
| `--watch [<seconds>]` | Sync again every 60 seconds, or the given interval, until stopped |

See [Sync between hosts](../guides/sync.md).

## Builds and CI

| Command | Does |
| --- | --- |
| `fspec build --pkg <p> --platform <t> --out <dir> [--host <h>] [--tag]` | Builds a `git(...)` package at its locked commit into `<dir>/<p>-<t>.tar.zst` and writes its registry tag, `<rev>-<key>-<t>`, to `<dir>/tag`. `<t>` must be this machine's platform. With `--host`, tries that host's builders first. `--tag` prints the tag and builds nothing |
| `fspec ci packages` | Writes `.github/workflows/fspec-packages.yml`, which builds every `git(...)` package per platform, and fspec itself for each Mac, and pushes them to the OCI cache |
| `fspec ci init [--registry <r>]` | Writes `.github/workflows/fspec-images.yml`, which builds and pushes every image host's bootc image |
| `fspec image containerfile [--host <h>]` | Prints the Containerfile CI builds for an image host |

## Distros and disks

These change how the machine boots. Read [Switching distros](../guides/switching-distros.md)
before you run any of them. All need root.

| Command | Does |
| --- | --- |
| `fspec switch --distro <d> --host <h> [--release <r>]` | Bootstraps the distro the host declares into a new btrfs root beside this one. `<d>` is `fedora`, `arch`, `debian`, `ubuntu`, `void`, `aerynos` or `cachyos`. `--release` is the Fedora release or Debian/Ubuntu suite. `cachyos` installs into `@cachyos` the way `--beside` does, from any running root with podman, and applies the spec inside it; the running root keeps boot |
| `fspec switch --beside <name> [--inherit @<root>] [--device <part>]` | Installs the host's `tumbleweed()` into `@<name>`, beside the other roots |
| `fspec switch --to-image --yes` | Converts this classic system to the host's bootc image. Reinitialises `/boot` |
| `fspec switch --to-image --beside <name> [--inherit @<root>] [--pull-from <repo>]` | Installs the host's bootc image into `@<name>` beside this root |
| `fspec switch --adopt-boot` | Makes the running root own boot, so the old one can be forgotten |
| `fspec switch --reset-var` | Stages a reset of `/etc` and `/var` to the image's defaults for the next boot of a bootc host |
| `fspec forget <distro>` | Deletes a root made by `switch`, or the NixOS a migration kept, and its boot entries |
| `fspec disk plan [<device>] [--nixos-system <path>]` | Prints the steps that bring a disk onto a supported layout |
| `fspec disk migrate [<device>] [--backup <path> \| --no-backup] [--swap <GiB>] [--nixos-system <path>]` | Runs the in-place steps of `disk plan` |
| `fspec disk migrate --stage <iso> --nixos-system <path> [--overlay <tar>] [--backup <path> \| --no-backup]` | From the running NixOS root on ext4, stages the live ISO to boot once from the disk and migrate this root unattended |
| `fspec disk init <device> [--layout default\|zfs\|bios] [--luks] [--distro <d> --host <h>] [--release <r>] [--backup <path>] [--swap <GiB>]` | Partitions and formats a disk from scratch |
| `fspec disk unmask [--esp <dir>]` | After the first good boot of a migrated NixOS, drops the trial boot options |

## Trying distros

None of these change the host. See [Trying distros](../guides/trying-distros.md).

| Command | Does |
| --- | --- |
| `fspec try <distro\|url\|path> [--host <h>] [--keep <name>] [--cpus <n>] [--memory <GiB>] [--disk <GiB>] [--headless] [--print]` | Boots the ISO in a KVM VM with a fresh disk, deleted when the VM stops. `<distro>` is `tumbleweed`, `fedora`, `ubuntu`, `debian`, `arch`, `nixos`, `aerynos` or `void`. `--host` runs it on that host over ssh and opens its display here over VNC. `--keep` keeps the disk under `<name>`. `--cpus` defaults to half the host's threads (2 to 16), `--memory` to a third of its RAM (4 to 16 GiB). A run deletes cached ISOs no run booted for 7 days |
| `fspec try --keep <name>` | Boots a kept VM again from its disk |
| `fspec try --list [--host <h>]` | Lists the distros, and the kept VMs, running VMs and cached ISOs on the host |
| `fspec try --delete <name> [--host <h>]` | Deletes a kept VM |

## VM hosts

For hosts declared with `vm(...)`. See [VM hosts](../guides/vm-hosts.md).

| Command | Does |
| --- | --- |
| `fspec vm start <host>` | Boots the host's VM on the machine its `vm(on = ...)` names and waits until its sshd answers on the forwarded port. The first start creates the disk from the cloud image and waits for its first-boot setup. Does nothing for a running VM |
| `fspec vm stop <host>` | Powers the VM off through ACPI, and stops qemu if the guest has not after 120 seconds. The disk stays. A VM resumed from its save is stopped outright and its overlay deleted |
| `fspec vm save <host>` | Waits for the running VM's boot to settle, saves its whole machine to `ready.state` and stops it. A cold `start` drops the save |
| `fspec vm resume <host>` | Starts the VM from its save on a throwaway overlay of its disk and sets its clock; about 1.5 seconds |
| `fspec vm status [<host>...]` | Prints `running`, `resumed`, `saved`, `stopped` or `absent` for each VM host, or the ones named |
| `fspec vm ssh <host> [-- <command>]` | `ssh` to the host's alias, or runs the command there |
| `fspec vm record <host> [--boot] [--seconds N] [--every-ms N]` | Records the VM's display as PNG frames on its machine, in the background, one every `--every-ms` (100) for `--seconds` (120) or until the VM powers off; a reboot keeps it going. With `--boot` the VM must be off: it powers on paused and runs once the first frame is taken |
| `fspec vm frames <host> <dir>` | Waits for the recording to end and copies its frames into `<dir>/frames` |
| `fspec vm type <host> <text> [--enter]` | Types the text on the VM's keyboard through a US layout, then Return with `--enter` |
| `fspec vm key <host> <combo>...` | Presses each combination in turn, named as QEMU's qcodes: `ret`, `shift-tab`, `ctrl-alt-f2` |

## Diagnostics

| Command | Does |
| --- | --- |
| `fspec eval [--host <h> \| --all]` | Prints a host as the spec declares it, modules expanded, as JSON. Any host evaluates on any machine |
| `fspec facts [--json]` | Prints this machine's host name, platform and distro, as `apply` compares them with the declaration; `--json` adds the fspec engine, the number of what `fspec app` offers a store (`app`), the last `fspec app` commit (`apps`) and the spec commit each scope was last applied from (`applied`) |
| `fspec spotlight list` | Prints the folders Spotlight leaves out (System Settings, Spotlight, Search Privacy), one a line. macOS only |
| `fspec spotlight exclude <path>`, `include <path>` | Adds a folder that exists to that list, or takes one out. It takes effect at once |
| `fspec --version` | Prints the version |
