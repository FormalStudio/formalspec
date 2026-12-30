//! The status bar of a running operation: one line pinned to the bottom of the terminal, drawn
//! from the same operation a shell reads off `fspec activity`, and one line of result with the
//! time it took once it ends.
//!
//! The bar sits outside the terminal's scroll region, so what the operation prints, a sudo
//! prompt and the output of a command handed the terminal all scroll above it untouched.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::time::{Duration, Instant};

use fspec_core::activity::{Kind, Observer, Operation, Phase, Progress, State, Unit};

/// The row the bar is on while the scroll region is cut short, else 0. Read from the signal
/// handler, which is why it is not behind a lock.
static ROW: AtomicU16 = AtomicU16::new(0);
/// Set once another fspec was handed this terminal: it draws its own bar there.
static YIELDED: AtomicBool = AtomicBool::new(false);

const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const BAR_CELLS: usize = 16;
/// Below this the bar would be all ellipsis, or take a line off a terminal with none to spare.
const MIN_SIZE: (u16, u16) = (5, 30);

/// Draw every operation of this process on stderr, when that is a terminal that can take it.
pub fn install() {
    fspec_core::activity::observe(|| {
        let dumb = std::env::var_os("TERM").is_none_or(|t| t == "dumb");
        if dumb || !std::io::stderr().is_terminal() {
            return None;
        }
        let color = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
        let (mut bar, started) = (Bar { color, hooked: false }, Instant::now());
        let observer: Observer = Box::new(move |op| bar.show(op, started.elapsed()));
        Some(observer)
    });
}

/// Give the terminal to another fspec about to run in it, for good.
pub fn yield_terminal() {
    YIELDED.store(true, Ordering::SeqCst);
    release();
}

struct Bar {
    color: bool,
    /// The exit and signal hooks that give the scroll region back are in place.
    hooked: bool,
}

impl Bar {
    fn show(&mut self, op: &Operation, elapsed: Duration) {
        if YIELDED.load(Ordering::SeqCst) {
            return;
        }
        // A remote apply runs fspec in this terminal over `ssh -t`, and that one draws.
        let remote = op.step.phase == Phase::Remote;
        if op.state != State::Running || remote {
            release();
            if let Some(line) = ended(op, elapsed, self.color).filter(|_| !remote) {
                eprintln!("{line}");
            }
            return;
        }
        let Some((rows, cols)) = size(libc::STDERR_FILENO).filter(|(r, c)| *r >= MIN_SIZE.0 && *c >= MIN_SIZE.1) else {
            return release();
        };
        if !self.hooked {
            self.hooked = true;
            hook();
        }
        let mut frame = String::new();
        if ROW.load(Ordering::SeqCst) != rows {
            release();
            // The newline makes room when the cursor is on the last row, which the region then
            // leaves out; the cursor goes back up to where it was.
            frame += &format!("\n\x1b7\x1b[1;{}r\x1b8\x1b[1A", rows - 1);
            ROW.store(rows, Ordering::SeqCst);
        }
        let tick = (elapsed.as_millis() / 80) as usize;
        frame += &format!("\x1b7\x1b[{rows};1H\x1b[2K{}\x1b8", line(op, elapsed, cols as usize, tick, self.color));
        write(frame.as_bytes());
    }
}

/// One write, so a line the operation prints at the same moment cannot land inside the frame.
fn write(bytes: &[u8]) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(bytes);
    let _ = err.flush();
}

/// The rows and columns of the terminal behind `fd`.
pub fn size(fd: libc::c_int) -> Option<(u16, u16)> {
    // SAFETY: TIOCGWINSZ fills the winsize it is handed.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0;
    ok.then_some((ws.ws_row, ws.ws_col))
}

/// Give the whole screen back to scrolling and clear the bar's row. Only what a signal handler
/// may call: it runs in one.
extern "C" fn release() {
    let row = ROW.swap(0, Ordering::SeqCst);
    if row == 0 {
        return;
    }
    // `ESC [ r` also homes the cursor, so it is saved around the reset.
    let (mut buf, mut n) = ([0u8; 32], 0);
    let mut put = |bytes: &[u8]| {
        buf[n..n + bytes.len()].copy_from_slice(bytes);
        n += bytes.len();
    };
    put(b"\x1b7\x1b[r\x1b[");
    let digits = [b'0' + (row / 10000 % 10) as u8, b'0' + (row / 1000 % 10) as u8, b'0' + (row / 100 % 10) as u8];
    put(&digits);
    put(&[b'0' + (row / 10 % 10) as u8, b'0' + (row % 10) as u8]);
    put(b";1H\x1b[2K\x1b8");
    // SAFETY: `buf` holds `n` initialized bytes.
    unsafe { libc::write(libc::STDERR_FILENO, buf.as_ptr().cast(), n) };
}

extern "C" fn on_signal(signal: libc::c_int) {
    release();
    // SAFETY: both are async-signal-safe; the default action then ends the process as the
    // signal would have without this handler.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

/// A terminal left with a short scroll region stays broken after fspec is gone, so every way out
/// gives it back: `process::exit`, a panic and the signals a terminal sends.
fn hook() {
    // SAFETY: the handlers only touch an atomic and write to stderr.
    unsafe {
        libc::atexit(release);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // An ignored signal stays ignored: a parent that set it so means it.
            if libc::signal(signal, on_signal as *const () as libc::sighandler_t) == libc::SIG_IGN {
                libc::signal(signal, libc::SIG_IGN);
            }
        }
    }
}

/// The bar: `⠹ Applying g815  committing system  ━━━━──── 3/12  pacman: firefox and git   4.2s`.
fn line(op: &Operation, elapsed: Duration, cols: usize, tick: usize, color: bool) -> String {
    let paint = |code: &str, text: &str| match color {
        true => format!("\x1b[{code}m{text}\x1b[0m"),
        false => text.to_string(),
    };
    let time = clock(elapsed);
    // One column stays free: a full last column makes some terminals wrap.
    let room = cols.saturating_sub(time.chars().count() + 3);
    let mut used = 0;
    let mut out = String::new();
    let mut put = |text: &str, code: &str| {
        let text = clip(text, room.saturating_sub(used));
        used += text.chars().count();
        out += &paint(code, &text);
    };
    put(&format!("{} ", SPINNER[tick % SPINNER.len()]), "36");
    put(&op.title, "1");
    let mut phase = wire(&op.step.phase);
    if let Some(scope) = &op.step.scope {
        phase += &format!(" {}", wire(scope));
    }
    put(&format!("  {phase}"), "2");
    if let Some(p) = op.step.progress {
        let filled = (p.done.min(p.total) as usize * BAR_CELLS).checked_div(p.total as usize).unwrap_or(0);
        put("  ", "");
        put(&"━".repeat(filled), "32");
        put(&"━".repeat(BAR_CELLS - filled), "2");
        put(&format!(" {}", count(p)), "");
    }
    if let Some(item) = &op.step.item {
        put(&format!("  {item}"), "");
    }
    if let Some(inner) = &op.step.inner {
        let mut text = format!(" · {}", inner.name);
        if let Some(p) = inner.progress {
            text += &format!(" {}", count(p));
        }
        if inner.stalled {
            text += " (quiet for a minute)";
        }
        put(&text, "2");
    }
    format!("{out}{}{}", " ".repeat(room.saturating_sub(used) + 2), paint("2", &time))
}

/// The line an operation leaves behind: `✓ Applying g815 · 12 changes · 4.2s`. A failure names no
/// reason, because the error itself is printed right after. A launch leaves none: the program
/// it started is the result.
fn ended(op: &Operation, elapsed: Duration, color: bool) -> Option<String> {
    let paint = |code: &str, text: &str| match color {
        true => format!("\x1b[{code}m{text}\x1b[0m"),
        false => text.to_string(),
    };
    let time = paint("2", &format!("· {}", clock(elapsed)));
    match op.state {
        State::Running => None,
        State::Succeeded if op.kind == Kind::Run => None,
        State::Succeeded => {
            let summary = op.result.as_ref().map_or("finished", |r| r.summary.as_str());
            Some(format!(
                "{} {} {} {time}",
                paint("32", "✓"),
                paint("1", &op.title),
                paint("2", &format!("· {summary}"))
            ))
        }
        State::Failed => {
            Some(format!("{} {} {} {time}", paint("31", "✗"), paint("1", &op.title), paint("2", "· failed")))
        }
    }
}

fn count(p: Progress) -> String {
    match p.unit {
        Unit::Percent => format!("{}%", p.done),
        Unit::Resources | Unit::Packages | Unit::Units => format!("{}/{}", p.done, p.total),
    }
}

/// `4.2s`, then `2m 05s` from a minute on.
fn clock(elapsed: Duration) -> String {
    match elapsed.as_secs() {
        s if s < 60 => format!("{:.1}s", elapsed.as_secs_f64()),
        s => format!("{}m {:02}s", s / 60, s % 60),
    }
}

/// `text` in at most `max` columns, the cut marked.
fn clip(text: &str, max: usize) -> String {
    match text.chars().count() <= max {
        true => text.to_string(),
        false if max == 0 => String::new(),
        false => text.chars().take(max - 1).chain(['…']).collect(),
    }
}

/// The wire name of an enum value, as serde writes it.
fn wire(v: &impl serde::Serialize) -> String {
    serde_json::to_value(v).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use fspec_core::activity::{InnerStep, Outcome, Step};
    use fspec_core::resource::Scope;

    use super::*;

    fn apply() -> Operation {
        let mut op = Operation::new(Kind::Apply, "g815", "Applying g815", Some("g815"));
        op.step = Step {
            phase: Phase::Committing,
            scope: Some(Scope::System),
            progress: Some(Progress { done: 3, total: 12, unit: Unit::Resources }),
            item: Some("pacman: firefox and git".into()),
            keys: vec![],
            inner: None,
        };
        op
    }

    #[test]
    fn the_bar_names_the_step_and_ends_on_the_time() {
        let line = line(&apply(), Duration::from_millis(4200), 100, 0, false);
        assert_eq!(
            line.trim_end_matches("4.2s").trim_end(),
            "⠋ Applying g815  committing system  ━━━━━━━━━━━━━━━━ 3/12  pacman: firefox and git"
        );
        assert_eq!(line.chars().count(), 99);
    }

    #[test]
    fn a_narrow_terminal_cuts_the_bar_and_keeps_the_time() {
        let mut op = apply();
        op.step.inner = Some(InnerStep {
            name: "compiling".into(),
            progress: Some(Progress { done: 120, total: 450, unit: Unit::Units }),
            stalled: false,
        });
        for cols in [30, 41, 60, 200] {
            let line = line(&op, Duration::from_secs(125), cols, 3, false);
            assert!(line.ends_with("2m 05s"), "{line}");
            assert_eq!(line.chars().count(), cols - 1, "{line}");
        }
        assert!(line(&op, Duration::ZERO, 200, 0, false).contains("git · compiling 120/450"));
    }

    #[test]
    fn a_download_counts_in_percent_and_an_empty_total_draws_no_progress() {
        let mut op = apply();
        op.step.progress = Some(Progress { done: 42, total: 100, unit: Unit::Percent });
        assert!(line(&op, Duration::ZERO, 100, 0, false).contains(" 42%  "));
        op.step.progress = Some(Progress { done: 0, total: 0, unit: Unit::Packages });
        assert!(line(&op, Duration::ZERO, 100, 0, false).contains(" 0/0  "));
    }

    #[test]
    fn the_end_is_one_line_with_the_time() {
        let mut op = apply();
        let took = Duration::from_millis(4200);
        assert_eq!(ended(&op, took, false), None);
        op.state = State::Failed;
        assert_eq!(ended(&op, took, false).unwrap(), "✗ Applying g815 · failed · 4.2s");
        op.state = State::Succeeded;
        op.result = Some(Outcome { changes: 12, summary: "12 changes".into() });
        assert_eq!(ended(&op, took, false).unwrap(), "✓ Applying g815 · 12 changes · 4.2s");
        assert!(ended(&op, took, true).unwrap().starts_with("\x1b[32m✓\x1b[0m \x1b[1mApplying g815\x1b[0m"));
        op.kind = Kind::Run;
        assert_eq!(ended(&op, took, false), None);
    }
}
