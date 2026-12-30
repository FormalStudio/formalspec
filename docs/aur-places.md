# Which files of an AUR package are asked about

fspec asks about every file of a built AUR package, unless its place is on the list below. A place is on it when nothing
on the system acts on a file there until somebody starts or reads it. A place fspec does not know is asked about, so a
list that misses one costs a question and not root. That you read the same bytes in a file of the AUR changes nothing:
where a file goes decides what it does, and an empty one in `/var/lib/systemd/linger` is a user whose units start at
every boot. The question says so when you read what is in it.

The list is `WAITS`, `KINDS` and the rules of `Own` in [places.rs](../crates/fspec-gate/src/places.rs), and
[unseen.rs](../crates/fspec-gate/src/unseen.rs) applies it. What systemd, pacman, D-Bus, polkit, NetworkManager, the
login screens, the shells and Python look for was taken from their man pages, `systemd-path`, `systemd-analyze unit-paths`
and the paths in their programs on Arch Linux, with systemd 263, glibc 2.43, pacman 7.1.0, dbus 1.16.6, polkit 128,
NetworkManager 1.58.1, util-linux 2.42.4, keyutils 1.6.3, bash-completion 2.19.0, Python 3.14, fish 4.10 and zsh 5.9.3. A change to the list needs a source here.

## Installed without a question

| Place under `/usr` | What reads it, and when | Source |
| --- | --- | --- |
| `bin/<program>`, and the same in `core_perl`, `site_perl` and `vendor_perl` there | Whoever starts the program by its name. [Below](#names-in-usrbin) is which names pass | file-hierarchy(7), "/usr/bin/"; `/etc/profile.d/perlbin.sh` |
| `include/`, `lib/cmake/`, `lib/pkgconfig/`, `share/pkgconfig/`, `share/cmake/`, `share/aclocal/`, `share/gir-1.0/`, `share/vala/` | A compiler or build tool, for whoever builds | file-hierarchy(7), "/usr/include/"; pkg-config(1); CMake's `find_package`, "Config Mode Search Procedure"; aclocal(1); g-ir-compiler(1); valac(1) |
| `share/doc/`, `share/gtk-doc/`, `share/help/`, `share/info/`, `share/licenses/`, `share/man/` | A person, with a viewer. man-db indexes `man/` as the account `man` | file-hierarchy(7), "/usr/share/doc/"; info(1); PKGBUILD(5), `license`; manpath(5) |
| `share/locale/` | gettext, for the messages of a program that runs | bindtextdomain(3) |
| `share/fonts/`, `share/icons/`, `share/pixmaps/`, `share/themes/`, `share/backgrounds/`, `share/wallpapers/` | What draws a window, as data | fonts.conf(5); freedesktop.org Icon Theme Specification, "Directory Layout" |
| `share/metainfo/`, `share/appdata/` | Software centres, as a description | AppStream specification, "Metainfo files" |
| `share/applications/*.desktop` | The menu, and it runs the program when somebody picks it. `mimeapps.list` and `defaults.list` there are asked about | freedesktop.org Desktop Entry and MIME Applications specifications |
| `share/mime/packages/*.xml` | `update-mime-database`, as a table of file types | freedesktop.org Shared MIME-info specification |
| `share/glib-2.0/schemas/*.gschema.xml` | `glib-compile-schemas`, as defaults of the program's own settings. A `.gschema.override` changes those of others and is asked about | glib-compile-schemas(1) |
| `share/bash-completion/completions/<program>` and `<program>.bash`, `share/fish/vendor_completions.d/<program>.fish`, `share/zsh/site-functions/_<program>` | The shell, when somebody presses Tab behind the command of that name. [Below](#completions) is when one passes | `_comp_load` in bash-completion; fish-completions(1), "Where to put completions"; zshcompsys(1), "Autoloaded files" |
| `lib/python3.N/site-packages/` | A program that imports the module. Asked about are `.pth` and every other kind of file beside the modules, `sitecustomize` and `usercustomize`, which Python reads at every start, and a module that would come before one of another package | Python's `site` module; the order of `importlib.machinery.FileFinder` |
| `lib/node_modules/<module>/` | A program that loads the module, unless another package has that directory | Node.js documentation, "Loading from node_modules folders" |
| `lib/<name>/`, `share/<name>/` | The package's own programs | file-hierarchy(7), "/usr/lib/" and "Vendor packages" |
| `/opt/<name>/` | The package's own programs. [Below](#opt) is when it passes | Filesystem Hierarchy Standard 3.0, 3.13 "/opt" |

`<name>` is the name of the package or of its package base in any case, without `-bin`, `-git`, `-svn`, `-hg`, `-bzr`,
`-cvs`, `-darcs` and `-fossil` (Arch's VCS package guidelines and AUR submission guidelines). The directory is not its
own when a package of another name has it on the machine, alone or with this one (`pacman -Qqo`), nor when `<name>` is one that something else reads: every
name that ends in `.d` or starts with `python`, and those in `READERS`, from the table below.

### Names in /usr/bin

Programs that run as root look for others by name and do without them when they are not there. A package that brings one
has it started from then on. Two rules keep that from happening unasked.

A program passes only when its name is that of the package, or that with `-`, `_` or `.` and more behind it, in any case,
or when a file you read has its path. Any other name was not told to anybody, and is asked about. `git foo`
starts `git-foo`, so a package `foo` with an unnamed `git-foo` asks, and one called `git-foo` does not.

It is the whole path that counts: `/usr/bin/<program>` for one there, and `/usr/bin/vendor_perl/<program>` for one in that
directory. A variable may stand in front, as in `$pkgdir/usr/bin/foo`. `/usr/sbin/foo`, `/opt/x/bin/foo` and
`$srcdir/x/usr/bin/foo` are other files and say nothing of it, and neither does `/usr/bin/foo$x`, where the name goes on.

A program is asked about under any name, that of the package included, when another package or somebody by hand has one of
that name in another of the four directories. `/etc/profile.d/perlbin.sh` puts those of perl behind `/usr/bin` in `PATH`,
so a `/usr/bin/shasum` is started in place of perl's own in `core_perl`, and a `vendor_perl/sudo` waits until `sudo` is
removed. `core_perl`, `site_perl` and `vendor_perl` are no names for a program: a link in the place of one puts all that is
behind it in `PATH`.

These are asked about in any package and also when they were named, since nobody has to choose them (`HELPERS`):

| Name | What starts it | Source |
| --- | --- | --- |
| `mount.<type>`, `umount.<type>` | mount and umount, for a file system of that type | mount(8), "External helpers"; umount(8), `--internal-only` |
| `fsck.<type>`, `mkfs.<type>` | fsck, mkfs, and systemd at boot | fsck(8), mkfs(8), systemd-fsck@.service(8), systemd-makefs@.service(8) |
| `request-key` | The kernel, for a key that is not there | request-key(8) |
| `key.<type>`, `cifs.<type>`, `nfsidmap` | `request-key`, by its settings | request-key.conf(5) and `/etc/request-key.conf`; cifs.upcall(8), cifs.idmap(8), nfsidmap(8) |
| `bridge-stp`, `critical_overtemp`, `drbdadm`, `hotplug`, `init`, `modprobe`, `nfs_cache_getent`, `nfsdcltrack`, `ocfs2_hb_ctl`, `poweroff`, `reboot`, `tomoyo-init` | The kernel | Linux 6.18: `net/bridge/br_private.h`, `drivers/macintosh/windfarm_core.c`, `drivers/block/drbd/drbd_main.c`, `drivers/base/Kconfig`, `init/main.c`, `kernel/module/Kconfig`, `fs/nfs/cache_lib.c`, `fs/nfsd/nfs4recover.c`, `fs/ocfs2/stackglue.c`, `kernel/reboot.c`, `security/tomoyo/Kconfig` |
| `sendmail` | cron, anacron and at, with what a job said | crond(8), and the path in anacron and atd |
| `nscd`, `sss_cache`, `pam_tally2` | useradd and the programs like it | the paths in them |
| `resolvconf`, `netconfig` | NetworkManager, openvpn | NetworkManager.conf(5), `rc-manager`; the path in `dns-updown` |
| `service`, `rc-service`, `invoke-rc.d`, `sv` | dhcpcd's hooks | `dhcpcd-run-hooks` |
| `multipathd`, `vdo` | `blkdeactivate`, at the end of a session of the machine | the script |
| `weak-modules`, `restorecon` | dkms; `augenrules` | the scripts |

The paths come from all programs and scripts of 59 packages that have services, helpers and hooks, compared with what is
installed. More than eight unnamed programs are one question; a helper is always one of its own.

### Completions

Root's shell loads a completion too, and by the name of the command alone. So one passes only for a command that is this
package's when somebody types its name:

- The package has it in `/usr/bin` itself. One in a directory of perl stands behind `/usr/bin` in `PATH`, so the command can
  be another package's by then.
- Nobody else has one of that name in the directories of perl, `/usr/local/bin` or `/usr/local/sbin`.
- The shell has no command of its own of that name, which it takes before any program: a builtin, a reserved word or, in
  fish, a function. Those that it has only once a module is loaded count too. [Below](#the-lists-of-the-shells) is where
  the lists are from.
- It does not start with `-` or `_`. Those are contexts, such as `-default-` in zsh, or `_EmptycmD_`, which bash-completion
  loads when there is no command yet.

For bash and fish the name of the file decides. bash loads `foo.bash` for `foo` and for a command `foo.bash`, so the first
has to be the package's and the second nobody else's. zsh goes by the first line instead: `compinit` reads `#compdef` and
the commands behind it, or an option or a context that stands for much more. So the first line has to be `#compdef` with at
least one command, and each word there has to be such a command as well. `_foo` among them passes for `foo` when nobody else
has a program `_foo`. A link, or a first line that is not text or longer than 4 KiB, is asked about.

A file with `#autoload` completes nothing. It is a function for other completions to call by name, as `_systemctl` calls
`_sd_unit_files`, so whoever brings one of a name that another package calls is run by that. It is asked about also when the
package has a program of its name, and so is a file with any other first line, which `compinit` leaves alone and `autoload`
in a completion still finds. bash and fish have nothing like it in these directories: they load a file for a command of its
name only. bash-completion's `_comp_xfunc` also goes by the name of a command, such as `ssh` or `dpkg`, and a function for
fish is in `vendor_functions.d`, which is always asked about.

### The lists of the shells

All names were taken on Arch Linux, in a container with nothing in it but `base-devel`, the shell and what its modules need
(gdbm and pcre2 for zsh, bash-completion for bash):

| List | Command | Version |
| --- | --- | --- |
| [bash-own.txt](../crates/fspec-gate/src/bash-own.txt) | `compgen -b; compgen -k` after `enable -f <file> <name>` for everything in `/usr/lib/bash`. The names in a file are its symbols that end in `_struct`: `nm -D --defined-only <file>` | bash 5.3.20 |
| [fish-own.txt](../crates/fspec-gate/src/fish-own.txt) | `fish -c 'builtin -n; functions -an'`, without names that start with `_`, which the rule above asks about, and without what kmod has in `vendor_functions.d` | fish 4.10.0 |
| [zsh-own.txt](../crates/fspec-gate/src/zsh-own.txt), commands | `print -l ${(k)builtins} ${(k)dis_builtins} ${(k)reswords} ${(k)dis_reswords}` in `zsh -f`, after `for m in $module_path[1]/**/*.so; do zmodload ${${m#$module_path[1]/}%.so}; done` | zsh 5.9.3 |

zsh looks in `site-functions` before its own directories, so its list has names of its completion system too, without the
`_` in front: all of `Completion/Base` and `Completion/Zsh`, the `Type` and `Utility` directories of its source, every
function that starts with a bare `#autoload`, those of systemd included, and those that another completion calls and that
have another name than their commands: `_imagemagick`, `_mysql_utils`, `_systemd` and `_webbrowser`.

### /opt

`/opt/<name>/` is for the package `<name>` by the standard, and nothing looks in there by itself. It passes when all of
this holds:

- `<name>` is the name of the package, as it is written or without the ending of its variant. The case counts.
- The build makes that one package. Another one of the same build could have what starts something in there.
- `/opt` and `/opt/<name>` are not there yet or are directories. Behind a link it would be another place.
- No package of another name has anything in it (`pacman -Ql`), and neither does somebody who made it by hand.
- Nothing else in the package acts: each of its other files passes by this page, and it has no install script. A unit, a
  hook, a line in `ld.so.conf.d` or `profile.d` or a link from a place that is searched can start what is in
  `/opt/<name>`, and says so in too many ways to read it. So with one of these both are asked about, also when you read
  the unit.
- `<name>` is not in `READERS` or `OPT_READERS`, where something looks:

| Name in `/opt` | What looks there | Source |
| --- | --- | --- |
| `bin`, `doc`, `include`, `info`, `lib`, `man` | Kept for the administrator | Filesystem Hierarchy Standard 3.0, 3.13.2 |
| `sbin`, `share`, `var` | man-db; cupsd, for drivers; the package manager opkg | `/etc/man_db.conf`; the path in `cups-driverd`; zsh's `_opkg` |
| `cni`, `containerd`, `nri` | Container runtimes run plugins as root | `containerd config default`: `bin_dirs`, `bin_dir`, `path` and `plugin_path` |
| `local`, `pkg` | bash, for builtins that are loaded | `BASH_LOADABLES_PATH` in bash |
| `virtualbox` | libvirt loads its library | the path in `libvirt_driver_vbox.so` |
| `openssl` | Qt, for certificates it trusts | the path in `libQt6Network.so` |
| `cups`, `gnome`, `gnu`, `homebrew`, `rh`, `freeware`, `sfw` | foomatic-rip; xdg-utils; info; sqlite3_rsync; dkms; configure scripts | the paths in them |

A setuid program, one with capabilities, a device and what others than root can change are asked about in there one by one.

### Empty directories and rights

An empty directory passes in all of these places, and as `/var/lib/<name>/` and `/var/cache/<name>/`. Any other empty one
is asked about. Files with setuid, setgid or capabilities, devices, and whatever others than root can change are asked
about in every place.

## Asked about, and by whom it is read

Everything else is. This table is why some places are not on the list above, and what the question says about them.

| Place | What acts on it | Source |
| --- | --- | --- |
| `systemd/system`, `systemd/user` and their `.wants`, `.requires`, `.upholds` and `.d` directories | systemd | systemd.unit(5), "Unit File Load Path"; `systemd-analyze unit-paths` with `--system`, `--user` and `--global`. Units of users are read from `/usr/share` and `/usr/local/share` too |
| `systemd/system-generators` and the three like it, `system-sleep`, `system-shutdown` | systemd runs what is there | systemd.generator(7), systemd.environment-generator(7), systemd-sleep(8), systemd-shutdown(8), `systemd-path` |
| `credstore/`, `credstore.encrypted/` | Services with `ImportCredential=`. `tmpfiles.*`, `sysusers.*`, `sysctl.*`, `udev.rules.*`, `network.*` and `passwd.*` are taken by systemd's own | systemd.exec(5), "Credentials"; systemd-creds(1); `ImportCredential=` in systemd's units |
| `/var/lib/systemd/linger/` | logind starts the user manager of each name at boot | loginctl(1), `enable-linger` |
| `tmpfiles.d`, `sysusers.d`, `sysctl.d`, `binfmt.d`, `modules-load.d`, `modprobe.d`, `depmod.d`, `environment.d`, `udev/rules.d`, `udev/hwdb.d` | systemd, udev and kmod, at boot and from pacman's hooks | the man page of each; udev(7); hwdb(7) |
| `extensions`, `confexts`, `extension-release.d`, `portables`, `machines`, `userdb`, `repart.d`, `sysupdate.d`, `pcrlock.d`, `verity.d`, `dnssec-trust-anchors.d` | systemd | systemd-sysext(8), portablectl(1), systemd.nspawn(5), userdbctl(1), repart.d(5), sysupdate.d(5), systemd-pcrlock(8), dnssec-trust-anchors.d(5) |
| `/etc/fstab`, `crypttab`, `veritytab`, `integritytab` | systemd's generators, at boot | systemd-fstab-generator(8), crypttab(5), veritytab(5), integritytab(5) |
| `/boot`, `/efi`, `kernel/`, `initcpio/`, `dracut/`, `/etc/mkinitcpio*`, `/etc/grub.d` | The boot loader, `kernel-install` and what builds the initramfs, from pacman's hooks | kernel-install(8), mkinitcpio(8), dracut.modules(7), grub-mkconfig |
| `modules/`, `firmware/`, `/usr/src/*/dkms.conf` | The kernel; `dkms` runs what its file says as root | depmod.d(5), dkms(8) |
| `security/`, `pam.d`, `/etc/passwd`, `group`, `shadow`, `sudoers*`, `ssh/` | PAM, sudo and sshd, at every login | pam(8), pam.d(5), sudoers(5), sshd_config(5) |
| `dbus-1/` | The bus starts system services as root, and its policy says who may talk to them | dbus-daemon(1) |
| `polkit-1/` | polkit runs its rules and reads its actions | polkit(8) |
| `NetworkManager/` | Its dispatcher runs scripts as root, and it loads plugins and connections | NetworkManager.conf(5), NetworkManager-dispatcher(8) |
| `/etc/profile.d`, `bash.bashrc`, `fish/vendor_conf.d`, `fish/vendor_functions.d`, `zsh/`, other names in `zsh/site-functions/` and in the directories of completions | Every shell that starts. zsh and fish take a function there over their own of the same name | bash(1), fish-language(1), zsh(1), `$fpath` and `$fish_function_path` in a shell |
| `/etc/xdg/autostart`, `xsessions/`, `wayland-sessions/`, `gdm/`, `sddm/`, `lightdm/`, `gnome-session/`, `X11/` | The login screen and the start of a session | freedesktop.org Desktop Application Autostart Specification, sddm.conf(5), xorg.conf.d(5), systemd-xdg-autostart-generator(8) |
| `/etc/cron*`, `/var/spool/cron` | cron | cron(8), crontab(5) |
| `/usr/lib/*.so*`, `/etc/ld.so.*`, `glibc-hwcaps/` | Every program that needs that library. `ldconfig`, which pacman runs, gives the name of an existing library to a new file with the same soname | ld.so(8), ldconfig(8), and a run: `libz.so.9.9` with the soname `libz.so.1` took the link `libz.so.1` over |
| `pkcs11/`, `p11-kit/`, `ca-certificates/`, `gconv/`, `gio/`, `gvfs/` | Programs that load or trust whatever is there | pkcs11.conf(5), update-ca-trust(8), iconv(3), gio-querymodules(1) |
| `libalpm/hooks`, `*.hook` anywhere, `/etc/pacman.conf`, `/etc/pacman.d`, `makepkg/` | pacman and makepkg | alpm-hooks(5), pacman.conf(5), makepkg.conf(5) |
| `bluetooth/`, `cups/`, `avahi/`, `udisks2/`, `plymouth/`, `accountsservice/` | Services that run as root and look there | the paths in their programs |
| `/usr/local` | It stands before `/usr` in `PATH` and in systemd's search paths | file-hierarchy(7), `systemd-path` |
| The rest of `/etc`, `/var`, `/run`, `/opt`, `/srv`, `/root`, `/home` | Unknown to fspec | |

What pacman or systemd is known to go by has to be text of at most 1 MiB, in a plain file that only root can change. The
package is refused otherwise, and so is one with a file in `credstore.encrypted`, whose text nobody can be shown.

## What the question looks like

A file outside these places comes with its text, up to 1 MiB, or with its size and sha256, and says whether that text was
in a file you read. When a directory such as
`/opt/<name>/` or `/usr/lib/<other name>/` has more than eight of them they are one item: how many, how large, a list,
and one sha256 over the list and every file in it. Text is shown up to 64 KiB for a file in such a directory. A package
that needs more than 32 MiB of this is refused.

## What this does not cover

- **What the package's programs do** once somebody, or something that was agreed to, starts them.
- **A name that was told to you.** A program in `/usr/bin` that carries the name of the package or stands in its files, and
  that a service you have looks for and is not in the table above, is found once it is there. The same goes for a module
  some program imports when it exists.
- **Completions of the package's own commands**, which run in the shell of whoever presses Tab behind them, root included.
  Completions of other commands can call one too, as that of `quilt` does with `_grep`, since they go by the command.
- **What comes later or from elsewhere under the same name**: a package installed after this one, or in the same run, with a
  program of that name in another directory of `PATH`, and a directory that something else adds to `PATH`, such as
  `/usr/lib/jvm/default/bin`.
- **What was in `/opt/<name>` or refers to it from elsewhere**: a unit you wrote yourself, or one of another package, that
  starts something there.
- **Data with a fault in what reads it**, such as a font or an icon made to break the program that draws it.
