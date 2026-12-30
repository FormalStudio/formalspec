+++
title = "Files and paths"
description = "Every directory fspec reads or writes on a host, what lives there and which scope owns it."
+++

FormalSpec writes to a small, fixed set of places. Everything else on the machine is either
declared in your spec or left alone.

## Your repository

| Path | Meaning |
| --- | --- |
| `spec.star` | The entry point. Sets `hosts` |
| `fspec.lock` | Every pinned version, written by `fspec update` |
| `secrets.star` | Recipients of each `.age` file |
| `dev.star` | A project environment, in any repository |
| `.fspec/loads/` | `gh:` load files shipped with a remote apply |

## Store and generations

| Path | Meaning |
| --- | --- |
| `/opt/fspec/store/<hash>-<name>-<version>/` | One unpacked package. Never rewritten; reused when present. On an SELinux host it is relabelled with `restorecon -R` as it lands, so its `bin/` is `bin_t` |
| `/opt/fspec/generations/<n>/bin/` | A generation: symlinks into the store |
| `/opt/fspec/current` | Symlink to the active generation |
| `/opt/fspec/current/bin` | Put this on `PATH` |
| `/opt/fspec/current/pkgs/<name>` | A package's whole tree, for absolute paths to libraries and data |
| `/usr/local/share/<dest>` | Links made by `pkg(share = ...)` (Linux) |
| `/etc/<dest>` | Links made by `pkg(etc = ...)` (Linux) |
| `/Applications/<App>.app` | Copies made by `pkg(apps = ...)` (macOS; a clone on APFS) |
| `/var/cache/fspec/pkgs/` | Cached distro package files the lock pins, and the packages built from the AUR (`aur-packed-*`), as fspec wrote them from what the build made, each with a `.passed` file once what it has outside [the places nothing acts on](../guides/packages.md#the-aur) was in what you read or agreed to, and an `.asked` file while that waits for your answer |
| `/var/cache/fspec/pacman/` | The package lists an upgrade is checked against and made from, until it has run |
| `/var/cache/fspec/aur/` | Where an AUR package builds, deleted when it is done |
| `/var/cache/fspec/keys/` | Repository signing keys for `repo(...)` |

The same `/opt/fspec` root is used on macOS.

## State

| Path | Scope |
| --- | --- |
| `/var/lib/fspec/state.json` | System: what FormalSpec owns machine-wide, and the last `fspec app` change of the system by any account (`app`). An apply of a spec without that commit is refused |
| `~/.local/state/fspec/state.json` | User: what it owns in your home |
| `<state dir>/generations/<n>.json` | A snapshot of state per generation, used by `rollback`, with the spec commit it was applied from (`rev`) |
| `<state dir>/journal.json` | The undo journal of an apply in progress, or of one whose undo did not finish |
| `<state dir>/apply.lock` | Held by the running apply, with its pid and start time; a second apply waits for it |
| `~/.local/state/fspec/queue/<host>.lock` | The queue of `fspec apply`s of one host on this machine |
| `~/.local/state/fspec/queue/<host>.json` | The last apply of the host that ran, for skipping applies it already covered |
| `~/.local/state/fspec/apps.json` | The commit of the last `fspec app` change this account made or applied here, and the one an apply is bringing. An apply of a spec without it is refused |
| `~/.local/state/fspec/apps.lock` | Held while an apply is checked against `apps.json` and runs |
| `~/.local/state/fspec/apps/results/` | How the last 100 operations of `fspec app` ended |
| `~/.cache/fspec/aur/reviews/` | The commits each `fspec app review` showed, for `--approve` |
| `<state dir>/secrets/<sha256>.age` | Kept ciphertext of each applied secret, for `fspec secret install` |

Deleting a state file makes FormalSpec forget what it owns. The next apply then treats every
resource as new, and removals stop working for anything it forgot.

## Trash

| Path | Holds |
| --- | --- |
| `/var/lib/fspec/trash/<generation>/` | App data the system scope removed |
| `~/.local/state/fspec/trash/<generation>/` | App data the user scope removed |
| `.../trash/<generation>/manifest.json` | Each item's package and original path |

`fspec gc --older-than` empties old trash.

## Caches

| Path | Holds |
| --- | --- |
| `~/.cache/fspec/loads/` | `gh:` load files, by owner, repo and commit |
| `~/.cache/fspec/spec/<commit>/` | On a remote host: the spec a remote apply shipped |
| `~/.cache/fspec/rev/<commit>/` | The spec dir as one commit has it, for `--rev` |
| `~/.cache/fspec/locks/<hash>.lock` | Held while `fspec update` writes an `fspec.lock` |
| `~/.cache/fspec/build/<name>-<platform>/` | Where a package builds: its checkout, build directory, `FSPEC_CACHE` and the `deps` package files (`pkgs/`), kept between revs. `last/` keeps the newest archive and its tag, which a second build of the same tag takes instead of building |
| `~/.cache/fspec/jobs/<name>-<rev>-<id>/` | On a builder: one build job, deleted when it finishes |
| `~/.cache/fspec/dev/farms/<hash>/bin` | A project environment's commands |
| `~/.cache/fspec/dev/run/<project>/logs` | Logs of a project's `exec` services |
| `~/.local/share/fspec/store/` | Packages a project environment unpacked for you |
| `~/.local/state/fspec/sync/<item>/` | Sync bases and previous versions |

## Services

| Init | System units | User units |
| --- | --- | --- |
| systemd | `/etc/systemd/system/fspec-<name>.service` (and `.timer`) | `~/.config/systemd/user/fspec-<name>.service` |
| launchd | `/Library/LaunchDaemons/fspec.<name>.plist` | `~/Library/LaunchAgents/fspec.<name>.plist` |
| runit | `/etc/sv/fspec-<name>/` | `~/.local/service/fspec-<name>/` |
| OpenRC | `/etc/init.d/fspec-<name>` | none |
| dinit | `/etc/dinit.d/fspec-<name>` | `~/.config/dinit.d/fspec-<name>` |
| s6 | `/etc/s6/sv/fspec-<name>/` | none |
| cron timers | `/etc/cron.d/fspec-<name>` | a marked block in your crontab |

## Keys

| Path | Meaning |
| --- | --- |
| `~/.config/fspec/age.key` | An age identity, tried after the ssh keys when decrypting secrets |
| `~/.config/direnv/lib/fspec.sh` | Where `fspec dev direnv` output goes |

## Logs

| Path | Meaning |
| --- | --- |
| `<root>/var/log/fspec-commands.log` | Commands a `--root` run would have executed |
| `/var/log/fspec-install.log` | The installer's output |
