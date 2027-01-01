use anyhow::Result;
use fspec_core::Cx;
use fspec_core::activity::{self, Phase, Progress, Unit, output::strip_ansi};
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

pub(super) fn flatpak(cx: &Cx, mut cmd: Cmd) -> Result<()> {
    // --noninteractive selects a different transaction which never prints progress. -y
    // answers the questions and the runner leaves stdin closed.
    cmd.args.retain(|a| a != "--noninteractive");
    let cmd = cmd.env("LC_ALL", "C.UTF-8").env("LANGUAGE", "C");
    let mut last = None;
    show(Phase::Preparing, None);
    let result = cx.runner.check_watched(&cmd, &mut |line| {
        let Some(line) = line else { return };
        let pct = flatpak_percent(line);
        // OSTree revises the size as it discovers objects.
        if pct.is_some() && pct < last {
            return;
        }
        if pct != last && !line.trim().is_empty() {
            show(Phase::Preparing, pct);
            last = pct;
        }
    });
    show(Phase::Committing, None);
    result.map(drop)
}

#[derive(Default)]
struct Pacman {
    total_bar: bool,
}

impl Pacman {
    fn line(&mut self, line: &str) -> Option<(Phase, Option<u64>)> {
        let text = strip_ansi(line);
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        if text.starts_with(":: Retrieving packages") {
            self.total_bar = false;
            return Some((Phase::Preparing, None));
        }
        let Some((label, pct)) =
            text.rsplit_once(']').and_then(|(bar, pct)| Some((bar.split_once('[')?.0, percent(pct.trim())?)))
        else {
            return Some((Phase::Committing, None));
        };
        if let Some((count, action)) = label.strip_prefix('(').and_then(|s| s.split_once(')')) {
            let action = action.split_whitespace().next()?;
            let done = match action {
                "installing" | "upgrading" | "downgrading" | "reinstalling" | "removing" => fraction(count, pct),
                // Checks already cover the whole transaction, some weighted by bytes.
                _ => Some(pct),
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
        Some((Phase::Preparing, Some(pct)))
    }
}

pub(super) fn pacman(cx: &Cx, cmd: &Cmd) -> Result<Output> {
    let mut bars = Pacman::default();
    let cmd = cmd.clone().env("LC_ALL", "C");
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
            "\x1b[1E Total (1/2) 210.8 KiB 81.0 KiB/s 01:25 [Co  o  o  o  o  o  o  o  o  o  o  o  o  ]   2%",
            "\x1b[1F dolphin-26.12.0-1.1-x86_64_v3 76.2 KiB 65.3 KiB/s 01:45 [co  o  o  o  o  o  o  o  o  o  o  o  o  ]   1%",
            "\x1b[1E Total (1/2) 2.3 MiB 797 KiB/s 00:05 [-------------c  o  o  o  o  o  o  o  o  ]  33%",
            "\x1b[1E Total (1/2) 3.8 MiB 2.06 MiB/s 00:01 [----------------------c  o  o  o  o  o  ]  55%",
            "\x1b[1E Total (2/2) 6.9 MiB 592 KiB/s 00:12 [----------------------------------------] 100%",
        ];
        let seen: Vec<_> = lines.into_iter().filter_map(|line| bars.line(line)).collect();
        assert_eq!(seen, [None, Some(2), Some(33), Some(55), Some(100)].map(|p| (Phase::Preparing, p)));
        assert_eq!(bars.line("(1/2) checking package integrity [###-] 97%"), Some((Phase::Committing, Some(97))));
        assert_eq!(bars.line("(2/2) installing dolphin [#---] 24%"), Some((Phase::Committing, Some(62))));
        assert_eq!(bars.line(":: Running post-transaction hooks..."), Some((Phase::Committing, None)));
        assert_eq!(bars.line("(1/2) Updating icon theme caches..."), Some((Phase::Committing, None)));
    }

    #[test]
    fn a_single_file_has_no_total_bar() {
        let line = " dolphin 2.2 MiB 797 KiB/s 00:05 [---\x1b[1;33mC\x1b[m] 32%";
        assert_eq!(Pacman::default().line(line), Some((Phase::Preparing, Some(32))));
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
