use std::fmt;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// An external command. Every package manager, init system, bootc and ssh call goes through a
/// [`Runner`] so tests can record them instead of touching the machine.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Cmd {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    /// A file streamed to stdin, for archives too large to hold as a `String`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin_file: Option<std::path::PathBuf>,
    /// Hand the terminal to the command (`ssh -t` for a sudo prompt); output is not captured.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interactive: bool,
    /// Start the command in a process group of its own, out of reach of a Ctrl-C or a hangup
    /// sent to fspec's group.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_group: bool,
}

impl Cmd {
    pub fn new(program: impl Into<String>) -> Cmd {
        Cmd {
            program: program.into(),
            args: vec![],
            env: vec![],
            stdin: None,
            stdin_file: None,
            interactive: false,
            own_group: false,
        }
    }

    pub fn arg(mut self, a: impl Into<String>) -> Cmd {
        self.args.push(a.into());
        self
    }

    pub fn args<I: IntoIterator<Item = S>, S: Into<String>>(mut self, args: I) -> Cmd {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(mut self, k: impl Into<String>, v: impl Into<String>) -> Cmd {
        self.env.push((k.into(), v.into()));
        self
    }

    pub fn stdin(mut self, input: impl Into<String>) -> Cmd {
        self.stdin = Some(input.into());
        self
    }

    pub fn stdin_file(mut self, path: impl Into<std::path::PathBuf>) -> Cmd {
        self.stdin_file = Some(path.into());
        self
    }

    pub fn interactive(mut self) -> Cmd {
        self.interactive = true;
        self
    }

    pub fn own_group(mut self) -> Cmd {
        self.own_group = true;
        self
    }

    fn command(&self) -> Command {
        let mut c = Command::new(&self.program);
        c.args(&self.args).envs(self.env.iter().map(|(k, v)| (k, v)));
        if self.own_group {
            std::os::unix::process::CommandExt::process_group(&mut c, 0);
        }
        c
    }
}

impl fmt::Display for Cmd {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.program)?;
        for a in &self.args {
            if a.contains(char::is_whitespace) { write!(f, " '{a}'")? } else { write!(f, " {a}")? }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Output {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Takes the output so far and the line left open, and returns what to type if that is a question.
pub type Confirm<'a> = dyn FnMut(&str, &str) -> Result<Option<&'static str>> + 'a;

pub trait Runner: Sync {
    fn run(&self, cmd: &Cmd) -> Result<Output>;

    /// Run and fail on a non-zero exit, with stderr in the error, or the end of stdout for tools
    /// like moss that report errors there.
    fn check(&self, cmd: &Cmd) -> Result<Output> {
        self.check_ok(cmd, &[0])
    }

    /// `check`, taking any of the `ok` exit codes as success.
    fn check_ok(&self, cmd: &Cmd, ok: &[i32]) -> Result<Output> {
        checked(cmd, self.run(cmd)?, ok)
    }

    /// `run`, handing `watch` each output line as it arrives (`Some`, split on `\n` and `\r`, so
    /// a progress bar redrawn in place is a line per redraw) and `None` about once a second while
    /// the command is quiet. A runner that cannot stream hands over the lines when it is done.
    fn run_watched(&self, cmd: &Cmd, watch: &mut dyn FnMut(Option<&str>)) -> Result<Output> {
        let out = self.run(cmd)?;
        for line in out.stdout.split(['\n', '\r']).chain(out.stderr.split(['\n', '\r'])) {
            watch(Some(line));
        }
        Ok(out)
    }

    /// Like `run_watched`, with a terminal for stdout when available. Stdin stays closed.
    fn run_terminal(&self, cmd: &Cmd, watch: &mut dyn FnMut(Option<&str>)) -> Result<Output> {
        self.run_watched(cmd, watch)
    }

    /// Before answering a terminal question, hand over the output so far and the prompt.
    fn check_confirmed(
        &self,
        cmd: &Cmd,
        _watch: &mut dyn FnMut(Option<&str>),
        _confirm: &mut Confirm<'_>,
    ) -> Result<()> {
        bail!("cannot answer terminal prompts for `{cmd}`")
    }

    /// The GitHub token a git command against github.com carries ([`crate::fetch::git`]). None
    /// unless the runner reaches the real machine.
    fn github_token(&self) -> Option<String> {
        None
    }

    /// Whether commands are only written down, so an empty answer says nothing about the machine.
    fn only_logs(&self) -> bool {
        false
    }

    /// `check` through [`Runner::run_watched`].
    fn check_watched(&self, cmd: &Cmd, watch: &mut dyn FnMut(Option<&str>)) -> Result<Output> {
        checked(cmd, self.run_watched(cmd, watch)?, &[0])
    }
}

fn checked(cmd: &Cmd, out: Output, ok: &[i32]) -> Result<Output> {
    // zypper exits 106 when the command did its work but left out a repo it could not load. A
    // package only that repo carries fails as not found instead.
    if cmd.program == "zypper" && out.status == crate::zypp::REPOS_SKIPPED {
        eprintln!("fspec: `{cmd}` left out a repo it could not load");
        return Ok(out);
    }
    if !ok.contains(&out.status) {
        let why = match out.stderr.trim() {
            "" => {
                let lines: Vec<&str> = out.stdout.trim().lines().collect();
                lines[lines.len().saturating_sub(5)..].join("\n")
            }
            e => e.to_string(),
        };
        let why = crate::activity::output::strip_ansi(&why);
        bail!("`{cmd}` exited {}: {why}", out.status);
    }
    Ok(out)
}

/// Whether `e` is [`LiveRunner`] failing to start `program` because no such file exists, as
/// opposed to `program` running and failing.
pub fn not_found(e: &anyhow::Error, program: &str) -> bool {
    let started = format!("running `{program}");
    e.chain().any(|c| c.to_string().starts_with(&started))
        && e.chain()
            .any(|c| c.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound))
}

pub struct LiveRunner;

impl Runner for LiveRunner {
    fn github_token(&self) -> Option<String> {
        crate::fetch::github_token().map(str::to_string)
    }

    fn run(&self, cmd: &Cmd) -> Result<Output> {
        let mut c = cmd.command();
        if cmd.interactive {
            let status = c.status().with_context(|| format!("running `{cmd}`"))?;
            return Ok(Output { status: status.code().unwrap_or(-1), ..Output::default() });
        }
        if let Some(path) = &cmd.stdin_file {
            let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
            c.stdin(file).stdout(Stdio::piped()).stderr(Stdio::piped());
            let out = c.output().with_context(|| format!("running `{cmd}`"))?;
            return Ok(Output {
                status: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&out.stdout).into(),
                stderr: String::from_utf8_lossy(&out.stderr).into(),
            });
        }
        c.stdin(if cmd.stdin.is_some() { Stdio::piped() } else { Stdio::null() });
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = c.spawn().with_context(|| format!("running `{cmd}`"))?;
        // Feed stdin from its own thread: a child that fills its stdout or stderr pipe before it
        // has read all of stdin (tar -T - warning about thousands of paths) would otherwise
        // block on that write while we block on ours.
        let writer = match (&cmd.stdin, child.stdin.take()) {
            (Some(input), Some(mut stdin)) => {
                let input = input.clone();
                Some(std::thread::spawn(move || stdin.write_all(input.as_bytes())))
            }
            _ => None,
        };
        let out = child.wait_with_output()?;
        if let Some(w) = writer {
            // A child that exits without reading everything closes the pipe; its exit status
            // already says what went wrong.
            let _ = w.join();
        }
        Ok(Output {
            status: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into(),
            stderr: String::from_utf8_lossy(&out.stderr).into(),
        })
    }

    fn run_watched(&self, cmd: &Cmd, watch: &mut dyn FnMut(Option<&str>)) -> Result<Output> {
        self.stream(cmd, watch, None, None)
    }

    #[cfg(target_os = "linux")]
    fn check_confirmed(&self, cmd: &Cmd, watch: &mut dyn FnMut(Option<&str>), confirm: &mut Confirm<'_>) -> Result<()> {
        if cmd.interactive || cmd.stdin.is_some() || cmd.stdin_file.is_some() {
            bail!("cannot confirm `{cmd}` with separate input");
        }
        let out = self.stream(cmd, watch, Some(terminal()?), Some(confirm))?;
        checked(cmd, out, &[0]).map(drop)
    }

    #[cfg(target_os = "linux")]
    fn run_terminal(&self, cmd: &Cmd, watch: &mut dyn FnMut(Option<&str>)) -> Result<Output> {
        use crate::activity::output::strip_ansi;

        let mut plain = |line: Option<&str>| watch(line.map(strip_ansi).as_deref());
        let mut out = self.stream(cmd, &mut plain, terminal().ok(), None)?;
        out.stdout = strip_ansi(&out.stdout);
        out.stderr = strip_ansi(&out.stderr);
        Ok(out)
    }
}

#[cfg(target_os = "linux")]
fn terminal() -> std::io::Result<(std::fs::File, std::fs::File)> {
    use std::fs::File;
    use std::io::Error;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::OpenOptionsExt;

    // openpty leaves both ends inheritable while another thread can spawn a child.
    let reader = File::options().read(true).write(true).custom_flags(libc::O_NOCTTY).open("/dev/ptmx")?;
    let fd = reader.as_raw_fd();
    let size = libc::winsize { ws_row: 24, ws_col: 120, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: reader owns the master throughout. TIOCGPTPEER returns a new descriptor.
    let writer = unsafe {
        if libc::grantpt(fd) != 0 || libc::unlockpt(fd) != 0 || libc::ioctl(fd, libc::TIOCSWINSZ, &size) < 0 {
            return Err(Error::last_os_error());
        }
        let slave = libc::ioctl(fd, libc::TIOCGPTPEER, libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
        if slave < 0 {
            return Err(Error::last_os_error());
        }
        File::from_raw_fd(slave)
    };
    Ok((reader, writer))
}

impl LiveRunner {
    fn stream(
        &self,
        cmd: &Cmd,
        watch: &mut dyn FnMut(Option<&str>),
        terminal: Option<(std::fs::File, std::fs::File)>,
        mut confirm: Option<&mut Confirm<'_>>,
    ) -> Result<Output> {
        if cmd.interactive || cmd.stdin.is_some() || cmd.stdin_file.is_some() {
            let out = self.run(cmd)?;
            for line in out.stdout.split(['\n', '\r']).chain(out.stderr.split(['\n', '\r'])) {
                watch(Some(line));
            }
            return Ok(out);
        }
        let mut stdin = Stdio::null();
        let mut replies = None;
        if let (Some((reader, writer)), Some(_)) = (&terminal, &confirm) {
            stdin = Stdio::from(writer.try_clone()?);
            replies = Some(reader.try_clone()?);
        }
        let (reader, stdout) = match terminal {
            Some((reader, writer)) => (Some(reader), Stdio::from(writer)),
            None => (None, Stdio::piped()),
        };
        let mut child = cmd
            .command()
            .stdin(stdin)
            .stdout(stdout)
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("running `{cmd}`"))?;
        let (tx, rx) = std::sync::mpsc::channel::<(usize, Vec<u8>)>();
        let stdout: Box<dyn Read + Send> = match reader {
            Some(reader) => Box::new(reader),
            None => Box::new(child.stdout.take().context("stdout")?),
        };
        let pipes: [Box<dyn Read + Send>; 2] = [stdout, Box::new(child.stderr.take().context("stderr")?)];
        let readers: Vec<_> = pipes
            .into_iter()
            .enumerate()
            .map(|(i, mut pipe)| {
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 8192];
                    while let Ok(n) = pipe.read(&mut buf) {
                        if n == 0 || tx.send((i, buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                })
            })
            .collect();
        drop(tx);
        let mut streams = [Lines::default(), Lines::default()];
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok((i, chunk)) => {
                    let stream = &mut streams[i];
                    stream.push(&chunk, watch);
                    // The question has no newline until the terminal echoes our answer.
                    if i == 0
                        && let (Some(confirm), Some(writer)) = (&mut confirm, &mut replies)
                        && stream.pending.ends_with(b": ")
                    {
                        let prompt = String::from_utf8_lossy(&stream.pending);
                        let answer = confirm(&String::from_utf8_lossy(&stream.kept), &prompt);
                        let typed = answer.and_then(|a| match a {
                            Some(a) => writeln!(writer, "{a}").map_err(Into::into),
                            None => Ok(()),
                        });
                        if let Err(e) = typed {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(e);
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => watch(None),
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        for r in readers {
            let _ = r.join();
        }
        let status = child.wait()?.code().unwrap_or(-1);
        let [stdout, stderr] = streams.map(|s| s.finish(watch));
        Ok(Output { status, stdout, stderr })
    }
}

/// One pipe's bytes cut into lines for a watch. What it keeps is what a terminal would end up
/// showing: a segment ended by a lone `\r` is redrawn over, so a progress bar redrawn ten
/// thousand times does not end up ten thousand times in an error message.
#[derive(Default)]
struct Lines {
    pending: Vec<u8>,
    kept: Vec<u8>,
    /// `pending` ends in a `\r` whose line the watch already saw.
    told: bool,
}

impl Lines {
    fn push(&mut self, chunk: &[u8], watch: &mut dyn FnMut(Option<&str>)) {
        self.pending.extend_from_slice(chunk);
        let mut start = 0;
        while let Some(at) = self.pending[start..].iter().position(|b| matches!(b, b'\n' | b'\r')) {
            let end = start + at;
            let crlf = match self.pending[end] {
                b'\r' => match self.pending.get(end + 1) {
                    // Whether this `\r` starts a `\r\n` is up to the next chunk, but a bar
                    // redrawn before a quiet stretch reaches the watch now.
                    None => {
                        if !self.told {
                            watch(Some(&String::from_utf8_lossy(&self.pending[start..end])));
                            self.told = true;
                        }
                        break;
                    }
                    Some(b'\n') => true,
                    Some(_) => false,
                },
                _ => true,
            };
            let line = &self.pending[start..end];
            if !std::mem::take(&mut self.told) {
                watch(Some(&String::from_utf8_lossy(line)));
            }
            if crlf {
                self.kept.extend_from_slice(line);
                self.kept.push(b'\n');
            }
            start = end + if crlf && self.pending[end] == b'\r' { 2 } else { 1 };
        }
        self.pending.drain(..start);
    }

    fn finish(mut self, watch: &mut dyn FnMut(Option<&str>)) -> String {
        if self.pending.last() == Some(&b'\r') {
            self.pending.pop();
            if !self.told {
                watch(Some(&String::from_utf8_lossy(&self.pending)));
            }
        } else if !self.pending.is_empty() {
            watch(Some(&String::from_utf8_lossy(&self.pending)));
            self.kept.extend_from_slice(&self.pending);
        }
        String::from_utf8_lossy(&self.kept).into()
    }
}

/// Appends each command to a log file instead of running it, answering `status 0`. The CLI uses
/// it whenever `--root` is not `/`, so a rooted apply never runs a package manager or init system.
pub struct LogRunner {
    pub log: std::path::PathBuf,
}

impl Runner for LogRunner {
    fn only_logs(&self) -> bool {
        true
    }

    fn run(&self, cmd: &Cmd) -> Result<Output> {
        if let Some(dir) = self.log.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&self.log)?;
        // One write per line: queries run from several threads, and an append of one buffer
        // does not interleave with another's.
        f.write_all(format!("{cmd}\n").as_bytes())?;
        Ok(Output::default())
    }
}

/// Records every command and answers from canned responses, `status 0` and empty output by default.
#[derive(Default)]
pub struct RecordingRunner {
    pub calls: Mutex<Vec<Cmd>>,
    /// Matched against the start of `Cmd`'s display form, first match wins.
    pub responses: Mutex<Vec<(String, Output)>>,
    pub once: Mutex<Vec<String>>,
    /// What [`Runner::github_token`] answers.
    pub github_token: Option<String>,
}

impl RecordingRunner {
    pub fn respond(&self, prefix: &str, out: Output) {
        self.responses.lock().unwrap().push((prefix.into(), out));
    }

    /// Return this error once for a matching command, then fall through to the normal responses.
    pub fn respond_once(&self, prefix: &str, out: Output) {
        self.responses.lock().unwrap().insert(0, (prefix.into(), out));
        self.once.lock().unwrap().push(prefix.into());
    }

    /// Every recorded command, display form.
    pub fn lines(&self) -> Vec<String> {
        self.calls.lock().unwrap().iter().map(ToString::to_string).collect()
    }
}

impl Runner for RecordingRunner {
    fn only_logs(&self) -> bool {
        true
    }

    fn github_token(&self) -> Option<String> {
        self.github_token.clone()
    }

    fn run(&self, cmd: &Cmd) -> Result<Output> {
        self.calls.lock().unwrap().push(cmd.clone());
        let line = cmd.to_string();
        let mut once = self.once.lock().unwrap();
        let responses = self.responses.lock().unwrap();
        if let Some(at) = once.iter().position(|p| line.starts_with(p)) {
            let prefix = once.remove(at);
            if let Some(at) = responses.iter().position(|(p, _)| p == &prefix) {
                let out = responses[at].1.clone();
                drop(responses);
                self.responses.lock().unwrap().remove(at);
                return Ok(out);
            }
        }
        Ok(responses.iter().find(|(p, _)| line.starts_with(p.as_str())).map(|(_, o)| o.clone()).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_is_not_installed_is_told_from_one_that_failed() {
        let missing = LiveRunner.run(&Cmd::new("fspec-no-such-tool").arg("x")).unwrap_err();
        assert!(not_found(&missing, "fspec-no-such-tool"));
        assert!(!not_found(&missing, "npm"));
        let failed = LiveRunner.check(&Cmd::new("sh").args(["-c", "exit 3"])).unwrap_err();
        assert!(!not_found(&failed, "sh"));
        let other = anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::NotFound)).context("patching tool");
        assert!(!not_found(&other, "npm"));
    }

    #[test]
    fn a_watched_run_streams_every_redraw_and_keeps_what_a_terminal_shows() {
        let cmd = Cmd::new("sh").args(["-c", r#"printf 'bar 1\rbar 2\rdone\r\nnext\n'; printf 'oops' >&2; exit 3"#]);
        let mut seen = Vec::new();
        let out = LiveRunner.run_watched(&cmd, &mut |l| seen.extend(l.map(str::to_string))).unwrap();
        assert_eq!(out.status, 3);
        assert_eq!(out.stdout, "done\nnext\n");
        assert_eq!(out.stderr, "oops");
        for want in ["bar 1", "bar 2", "done", "next", "oops"] {
            assert!(seen.iter().any(|l| l == want), "{want} in {seen:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn confirmation_waits_for_the_plan_and_can_stop_the_command() {
        let cmd = Cmd::new("sh")
            .args(["-c", r#"printf 'plan\nProceed? [Y/n]: '; read -r answer; test "$answer" = y && echo deployed"#]);
        for allow in [true, false] {
            let mut seen = Vec::new();
            let result =
                LiveRunner.check_confirmed(&cmd, &mut |line| seen.extend(line.map(str::to_string)), &mut |out, q| {
                    assert_eq!((out, q), ("plan\n", "Proceed? [Y/n]: "));
                    anyhow::ensure!(allow, "journal failed");
                    Ok(Some("y"))
                });
            assert_eq!(seen.iter().any(|line| line == "deployed"), allow);
            assert_eq!(result.err().map(|e| e.to_string()), (!allow).then(|| "journal failed".into()));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_line_cut_after_a_colon_is_not_answered() {
        let cmd = Cmd::new("sh").args([
            "-c",
            r#"printf 'file access [1]: '; sleep 0.3; printf 'home\nWhich [0-2]: '; read -r answer; echo "got $answer""#,
        ]);
        let mut seen = Vec::new();
        LiveRunner
            .check_confirmed(&cmd, &mut |line| seen.extend(line.map(str::to_string)), &mut |_, q| {
                Ok(q.starts_with("Which").then_some("1"))
            })
            .unwrap();
        assert_eq!(seen, ["file access [1]: home", "Which [0-2]: 1", "got 1"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_the_watched_output_has_a_terminal() {
        let cmd = Cmd::new("sh").args(["-c", r#"test -t 1 && ! test -t 0 && ! test -t 2 && printf 'bar\rdone\n'"#]);
        let mut seen = Vec::new();
        let out = LiveRunner.run_terminal(&cmd, &mut |l| seen.extend(l.map(str::to_string))).unwrap();
        assert_eq!(seen, ["bar", "done"]);
        assert_eq!(out.stdout, "done\n");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminal_output_and_errors_are_plain_text_even_on_failure() {
        let cmd = Cmd::new("sh").args([
            "-c",
            r#"printf '\033[32mstart\033[0m\n'
               yes 'some output' | head -n 12000
               printf '\033[1;31merror: \033[0mtarget not found\n' >&2
               exit 3"#,
        ]);
        let mut lines = 0;
        let out = LiveRunner
            .run_terminal(&cmd, &mut |line| {
                if let Some(line) = line {
                    assert!(!line.contains('\x1b'), "{line:?}");
                    lines += 1;
                }
            })
            .unwrap();
        assert_eq!(lines, 12002);
        assert_eq!(out.status, 3);
        assert_eq!(out.stdout, format!("start\n{}", "some output\n".repeat(12000)));
        assert_eq!(out.stderr, "error: target not found\n");
    }

    #[test]
    fn a_bar_ending_a_chunk_reaches_the_watch_once() {
        let mut seen = Vec::new();
        let mut watch = |l: Option<&str>| seen.extend(l.map(str::to_owned));
        let mut lines = Lines::default();
        lines.push(b"Building 1/3\r", &mut watch);
        lines.push(b"Building 2/3\r", &mut watch);
        lines.push(b"\nCompiling a\r", &mut watch);
        lines.push(b"\n", &mut watch);
        let kept = lines.finish(&mut watch);
        assert_eq!(seen, ["Building 1/3", "Building 2/3", "Compiling a"]);
        assert_eq!(kept, "Building 2/3\nCompiling a\n");
    }
}
