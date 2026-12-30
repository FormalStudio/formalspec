# Which files of an AUR package are asked about

fspec asks about every file of a built AUR package that was not among the files you read, unless its place is on the
list below. A place is on it when nothing on the system acts on a file there until somebody starts or reads it. A place
fspec does not know is asked about, so a list that misses one costs a question and not root.

The list is `WAITS`, `KINDS` and the rules of `Own` in [places.rs](../crates/fspec-pkgmgr/src/places.rs), and
[unseen.rs](../crates/fspec-pkgmgr/src/unseen.rs) applies it. What systemd, pacman, D-Bus, polkit, NetworkManager, the
login screens, the shells and Python look for was taken from their man pages, `systemd-path`, `systemd-analyze unit-paths`
and the paths in their programs on Arch Linux, with systemd 263, glibc 2.43, pacman 7.1.0, dbus 1.16.6, polkit 128,
NetworkManager 1.58.1, Python 3.14, fish 4.10 and zsh 5.9.3. A change to the list needs a source here.

## Installed without a question

| Place under `/usr` | What reads it, and when | Source |
| --- | --- | --- |
| `bin/` | Whoever starts the program by its name | file-hierarchy(7), "/usr/bin/" |
| `include/`, `lib/cmake/`, `lib/pkgconfig/`, `share/pkgconfig/`, `share/cmake/`, `share/aclocal/`, `share/gir-1.0/`, `share/vala/` | A compiler or build tool, for whoever builds | file-hierarchy(7), "/usr/include/"; pkg-config(1); CMake's `find_package`, "Config Mode Search Procedure"; aclocal(1); g-ir-compiler(1); valac(1) |
| `share/doc/`, `share/gtk-doc/`, `share/help/`, `share/info/`, `share/licenses/`, `share/man/` | A person, with a viewer. man-db indexes `man/` as the account `man` | file-hierarchy(7), "/usr/share/doc/"; info(1); PKGBUILD(5), `license`; manpath(5) |
| `share/locale/` | gettext, for the messages of a program that runs | bindtextdomain(3) |
| `share/fonts/`, `share/icons/`, `share/pixmaps/`, `share/themes/`, `share/backgrounds/`, `share/wallpapers/` | What draws a window, as data | fonts.conf(5); freedesktop.org Icon Theme Specification, "Directory Layout" |
| `share/metainfo/`, `share/appdata/` | Software centres, as a description | AppStream specification, "Metainfo files" |
| `share/applications/*.desktop` | The menu, and it runs the program when somebody picks it. `mimeapps.list` and `defaults.list` there are asked about | freedesktop.org Desktop Entry and MIME Applications specifications |
| `share/mime/packages/*.xml` | `update-mime-database`, as a table of file types | freedesktop.org Shared MIME-info specification |
| `share/glib-2.0/schemas/*.gschema.xml` | `glib-compile-schemas`, as defaults of the program's own settings. A `.gschema.override` changes those of others and is asked about | glib-compile-schemas(1) |
| `share/bash-completion/completions/`, `share/fish/vendor_completions.d/*.fish`, `share/zsh/site-functions/_*` | The shell, when somebody presses Tab behind the command of that name | bash-completion's README; fish-completions(1), "Where to put completions"; zshcompsys(1), "Autoloaded files" |
| `lib/python3.N/site-packages/` | A program that imports the module. Asked about are `.pth` and every other kind of file beside the modules, `sitecustomize` and `usercustomize`, which Python reads at every start, and a module that would come before one of another package | Python's `site` module; the order of `importlib.machinery.FileFinder` |
| `lib/node_modules/<module>/` | A program that loads the module, unless another package has that directory | Node.js documentation, "Loading from node_modules folders" |
| `lib/<name>/`, `share/<name>/` | The package's own programs | file-hierarchy(7), "/usr/lib/" and "Vendor packages" |

`<name>` is the name of the package or of its package base in any case, without `-bin`, `-git`, `-svn`, `-hg`, `-bzr`,
`-cvs`, `-darcs` and `-fossil` (Arch's VCS package guidelines and AUR submission guidelines). The directory is not its
own when a package of another name has it on the machine, alone or with this one (`pacman -Qqo`), nor when `<name>` is one that something else reads: every
name that ends in `.d` or starts with `python`, and those in `READERS`, from the table below.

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
| `/etc/profile.d`, `bash.bashrc`, `fish/vendor_conf.d`, `fish/vendor_functions.d`, `zsh/`, other names in `zsh/site-functions/` | Every shell that starts. zsh and fish take a function there over their own of the same name | bash(1), fish-language(1), zsh(1), `$fpath` and `$fish_function_path` in a shell |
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

A file outside these places comes with its text, up to 1 MiB, or with its size and sha256. When a directory such as
`/opt/<name>/` or `/usr/lib/<other name>/` has more than eight of them they are one item: how many, how large, a list,
and one sha256 over the list and every file in it. Text is shown up to 64 KiB for a file in such a directory. A package
that needs more than 32 MiB of this is refused.

## What this does not cover

- **What the package's programs do** once somebody, or something that was agreed to, starts them.
- **Names that something already tries to start.** A program in `/usr/bin` that a script, a unit or another package looks
  for and does not find today is found once it is there. The same goes for a module some program imports when it exists.
- **Completions**, which run in the shell of whoever presses Tab, root included.
- **Data with a fault in what reads it**, such as a font or an icon made to break the program that draws it.
