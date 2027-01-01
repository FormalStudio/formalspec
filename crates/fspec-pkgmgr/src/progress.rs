use anyhow::Result;
use fspec_core::Cx;
use fspec_core::activity::{self, Phase, Progress, Unit};
use fspec_core::runner::{Cmd, Output};

fn show(phase: Phase, percent: Option<u64>) {
    activity::step(|s| {
        s.phase = phase;
        s.progress = percent.map(|done| Progress { done, total: 100, unit: Unit::Percent });
    });
}

fn downloaded(done: u64, total: Option<u64>) -> Option<u64> {
    let total = total.filter(|&n| n > 0 && done <= n)?;
    Some((u128::from(done) * 100 / u128::from(total)) as u64)
}

pub(super) fn package(cx: &Cx, url: &str) -> Result<Vec<u8>> {
    let mut last = None;
    let result = cx.fetch.get_watched(url, &mut |done, total| {
        let pct = downloaded(done, total);
        if last != pct {
            show(Phase::Preparing, pct);
            last = pct;
        }
    });
    show(Phase::Preparing, None);
    result
}

fn percent(word: &str) -> Option<u64> {
    word.strip_suffix('%')?.parse().ok().filter(|n| *n <= 100)
}

/// A package manager's bar covers one of several installs, numbered from one.
fn fraction(count: &str, pct: u64) -> Option<u64> {
    let (current, total) = count.split_once('/')?;
    let (current, total) = (current.trim().parse::<u32>().ok()?, total.trim().parse::<u32>().ok()?);
    (current > 0 && current <= total).then(|| (u64::from(current - 1) * 100 + pct) / u64::from(total))
}

/// Flatpak prints one bar per ref, including the runtimes it installs first.
pub fn flatpak_percent(line: &str) -> Option<u64> {
    let rest = line.strip_prefix("Installing").or_else(|| line.strip_prefix("Updating"))?;
    let (count, bar) = rest.split_once('…').or_else(|| rest.split_once("..."))?;
    let pct = bar.split_whitespace().find_map(percent)?;
    if count.is_empty() { Some(pct) } else { fraction(count, pct) }
}

fn advancing_share(last: &mut Option<u64>, line: &str) -> Option<u64> {
    let pct = flatpak_percent(line)?;
    // OSTree revises the size as it discovers objects.
    if last.is_some_and(|previous| pct <= previous) {
        return None;
    }
    *last = Some(pct);
    Some(pct)
}

#[derive(Clone, Copy)]
pub(super) struct Flatpak {
    pass: u64,
    total: u64,
}

impl Flatpak {
    pub fn steps(count: usize) -> impl Iterator<Item = Self> {
        (0..count as u64).map(move |pass| Self { pass, total: count as u64 })
    }

    pub fn split(self) -> [Self; 2] {
        [0, 1].map(|i| Self { pass: 2 * self.pass + i, total: 2 * self.total })
    }

    fn share(self, pct: u64) -> u64 {
        (100 * self.pass + pct) / self.total
    }

    pub fn run(self, cx: &Cx, mut cmd: Cmd, confirm: &mut fspec_core::runner::Confirm<'_>) -> Result<()> {
        cmd.args.retain(|a| a != "--noninteractive" && a != "-y");
        let cmd = cmd.env("LC_ALL", "C.UTF-8").env("LANGUAGE", "C").env("FLATPAK_FANCY_OUTPUT", "0");
        let mut last = None;
        if self.pass == 0 {
            show(Phase::Preparing, None);
        }
        cx.runner.check_confirmed(
            &cmd,
            &mut |line| {
                if let Some(pct) = line.and_then(|l| advancing_share(&mut last, l)) {
                    show(Phase::Preparing, Some(self.share(pct)));
                }
            },
            confirm,
        )
    }

    pub fn finish() {
        show(Phase::Committing, None);
    }
}

#[derive(Default)]
struct Pacman {
    downloading: bool,
    total_bar: bool,
}

impl Pacman {
    fn line(&mut self, line: &str) -> Option<(Phase, Option<u64>)> {
        let text = line.trim();
        if text.is_empty() {
            return None;
        }
        if text.starts_with(":: Retrieving packages") {
            self.downloading = true;
            self.total_bar = false;
            return Some((Phase::Preparing, None));
        }
        let Some((label, pct)) =
            text.rsplit_once(']').and_then(|(bar, pct)| Some((bar.split_once('[')?.0, percent(pct.trim())?)))
        else {
            if text.starts_with("checking keyring")
                || text.starts_with("checking package integrity")
                || text.starts_with("loading package files")
                || text.starts_with(":: Processing package changes")
            {
                self.downloading = false;
            }
            return (!self.downloading).then_some((Phase::Committing, None));
        };
        if let Some((count, action)) = label.strip_prefix('(').and_then(|s| s.split_once(')')) {
            self.downloading = false;
            let action = action.split_whitespace().next()?;
            let done = match action {
                "installing" | "upgrading" | "downgrading" | "reinstalling" | "removing" => fraction(count, pct),
                // Keyring, integrity, loading and conflict checks each restart at zero.
                _ => None,
            };
            return Some((Phase::Committing, done));
        }
        // With parallel downloads the bars for individual files are interleaved with
        // a byte-weighted Total bar. With one file there is only its own bar.
        if label.starts_with("Total (") {
            self.total_bar = true;
        } else if self.total_bar || !label.contains("/s") {
            return None;
        }
        self.downloading = true;
        Some((Phase::Preparing, Some(pct)))
    }
}

pub(super) fn pacman(cx: &Cx, cmd: &Cmd) -> Result<Output> {
    let mut bars = Pacman::default();
    let cmd = cmd.clone().env("LC_ALL", "C.UTF-8").env("LANGUAGE", "C");
    let result = cx.runner.run_terminal(&cmd, &mut |line| {
        if let Some((phase, pct)) = line.and_then(|l| bars.line(l)) {
            show(phase, pct);
        }
    });
    show(Phase::Committing, None);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_known_length_gives_a_download_share() {
        let sizes = [210800, 2300000, 3800000, 6900000];
        assert_eq!(sizes.map(|n| downloaded(n, Some(6900000))), [Some(3), Some(33), Some(55), Some(100)]);
        assert_eq!(downloaded(123, None), None);
        assert_eq!(downloaded(123, Some(0)), None);
        assert_eq!(downloaded(123, Some(100)), None);
    }

    #[test]
    fn pacman_follows_bytes_across_parallel_downloads_then_the_install() {
        let mut bars = Pacman::default();
        let lines = [
            ":: Retrieving packages...",
            " Total (1/2) 210.8 KiB 81.0 KiB/s 01:25 [Co  o  o  o  o  o  o  o  o  o  o  o  o  ]   2%",
            " dolphin-26.12.0-1.1-x86_64_v3 76.2 KiB 65.3 KiB/s 01:45 [co  o  o  o  o  o  o  o  o  o  o  o  o  ]   1%",
            " Total (1/2) 2.3 MiB 797 KiB/s 00:05 [-------------c  o  o  o  o  o  o  o  o  ]  33%",
            " Total (1/2) 3.8 MiB 2.06 MiB/s 00:01 [----------------------c  o  o  o  o  o  ]  55%",
            " Total (2/2) 6.9 MiB 592 KiB/s 00:12 [----------------------------------------] 100%",
        ];
        let seen: Vec<_> = lines.into_iter().filter_map(|line| bars.line(line)).collect();
        assert_eq!(seen, [None, Some(2), Some(33), Some(55), Some(100)].map(|p| (Phase::Preparing, p)));
        assert_eq!(bars.line("(1/2) checking package integrity [###-] 97%"), Some((Phase::Committing, None)));
        assert_eq!(bars.line("(2/2) installing dolphin [#---] 24%"), Some((Phase::Committing, Some(62))));
        assert_eq!(bars.line(":: Running post-transaction hooks..."), Some((Phase::Committing, None)));
        assert_eq!(bars.line("(1/2) Updating icon theme caches..."), Some((Phase::Committing, None)));
    }

    #[test]
    fn pacman_stays_in_the_download_across_file_names_and_a_failed_mirror() {
        let mut bars = Pacman::default();
        assert_eq!(bars.line(":: Retrieving packages..."), Some((Phase::Preparing, None)));
        assert_eq!(bars.line(" nodejs-26.15.1-1-x86_64"), None);
        assert_eq!(bars.line("error: failed retrieving file 'nodejs' from mirror : 404"), None);
        let total = " Total ( 0/15) 8.6 MiB 2.19 MiB/s 00:19 [######----] 16%";
        assert_eq!(bars.line(total), Some((Phase::Preparing, Some(16))));
        assert_eq!(bars.line(" cmake-4.5.2-1-x86_64"), None);
        assert_eq!(bars.line("checking keyring..."), Some((Phase::Committing, None)));
    }

    #[test]
    fn only_package_changes_count_towards_pacmans_install_share() {
        // pacman 7.1, gdb cmake nodejs. Repeated redraws and padding omitted.
        let lines = [
            "( 0/15) checking keys in keyring [----------------------------------------]   0%",
            "(12/15) checking keys in keyring [################################--------]  80%",
            "(15/15) checking keys in keyring [########################################] 100%",
            "( 0/15) checking package integrity [----------------------------------------]   0%",
            "(13/15) checking package integrity [#########################---------------]  64%",
            "(15/15) checking package integrity [########################################] 100%",
            "( 0/15) loading package files [----------------------------------------]   0%",
            "(14/15) loading package files [##########################--------------]  66%",
            "(15/15) loading package files [########################################] 100%",
            "( 0/15) checking for file conflicts [----------------------------------------]   0%",
            "(15/15) checking for file conflicts [########################################] 100%",
            ":: Processing package changes...",
            "( 1/15) installing boost-libs [----------------------------------------]   0%",
            "( 1/15) installing boost-libs [########################################] 100%",
            "Optional dependencies for boost-libs",
            "( 4/15) installing gdb [########################################] 100%",
            "(10/15) installing cmake [########################################] 100%",
            "(15/15) installing nodejs [########################################] 100%",
            ":: Running post-transaction hooks...",
        ];
        let mut bars = Pacman::default();
        let shares: Vec<_> = lines.into_iter().filter_map(|line| bars.line(line)?.1).collect();
        assert_eq!(shares, [0, 6, 26, 66, 100]);
    }

    #[test]
    fn a_single_file_has_no_total_bar() {
        let line = " dolphin 2.2 MiB 797 KiB/s 00:05 [---C] 32%";
        assert_eq!(Pacman::default().line(line), Some((Phase::Preparing, Some(32))));
    }

    #[test]
    fn a_flatpak_pin_continues_the_share_after_the_driver_and_app() {
        let mut steps = Flatpak::steps(2);
        let driver = steps.next().unwrap();
        let [app, pin] = steps.next().unwrap().split();
        assert_eq!([driver, app, pin].map(|s| s.share(0)), [0, 50, 75]);
        assert_eq!([driver, app, pin].map(|s| s.share(100)), [50, 75, 100]);
    }

    #[test]
    fn a_flatpak_message_between_redraws_does_not_reset_the_share() {
        let lines = ["Installing… 42%", "Installing…", "Installing… 30%", "Installing… 44%"];
        let mut last = None;
        let seen: Vec<_> = lines.into_iter().filter_map(|line| advancing_share(&mut last, line)).collect();
        assert_eq!(seen, [42, 44]);
    }

    #[test]
    fn curtail_download_and_a_second_ref() {
        let lines = [
            "Installing…",
            "Installing… ▍                      2%  161 bytes/s",
            "Installing… █████████▌            48%  115.1 kB/s  00:05",
            "Installing… ███████████           55%  134.7 kB/s  00:04",
            "Installing… ████████████████████ 100%  187.6 kB/s  00:00",
            "Installation complete.",
        ];
        assert_eq!(lines.map(flatpak_percent), [None, Some(2), Some(48), Some(55), Some(100), None]);
        assert_eq!(flatpak_percent("Installing 2/2…"), None);
        assert_eq!(flatpak_percent("Installing 2/2… ███ 30%"), Some(65));
        assert_eq!(flatpak_percent("Updating 1/0… 42%"), None);
        assert_eq!(flatpak_percent("Installing… 101%"), None);
    }
}
