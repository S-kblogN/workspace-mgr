use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.code == 0
    }
}

#[derive(Debug, Clone)]
pub struct ByteOutput {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

#[derive(Debug, Clone)]
pub struct StreamOutput {
    pub code: i32,
    pub stderr: String,
}

pub fn run<I, S>(program: &str, args: I, cwd: &Path) -> Result<CommandOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    run_with(program, args, cwd, &BTreeMap::new(), None, true)
}

#[cfg(test)]
pub fn run_unchecked<I, S>(program: &str, args: I, cwd: &Path) -> Result<CommandOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    run_with(program, args, cwd, &BTreeMap::new(), None, false)
}

pub fn run_with<I, S>(
    program: &str,
    args: I,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    input: Option<&str>,
    check: bool,
) -> Result<CommandOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let output = run_bytes(program, args, cwd, env, input.map(str::as_bytes), false)?;
    let result = CommandOutput {
        code: output.code,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: output.stderr,
    };
    if check && !result.success() {
        let detail = if result.stderr.trim().is_empty() {
            result.stdout.trim()
        } else {
            result.stderr.trim()
        };
        return Err(failure(program, result.code, detail));
    }
    Ok(result)
}

/// The oldest Git the program runs: for the remote, and for its version,
/// which `doctor` reports and `setup` requires. It was chosen when local
/// commands still ran `worktree list --porcelain -z` and `checkout-index
/// --ignore-skip-worktree-bits`, which arrived in 2.36.0; the fetches,
/// listings and pushes use no option of a later release, and no earlier one
/// is tested.
pub const MINIMUM_GIT: (u32, u32, u32) = (2, 36, 0);

pub fn git_version_text((major, minor, patch): (u32, u32, u32)) -> String {
    format!("{major}.{minor}.{patch}")
}

/// Reads the leading `major.minor[.patch]` of what `git version` prints. What
/// follows the numbers (a vendor suffix, `.windows.1`, `.GIT`, `-rc1`) is not
/// part of the comparison.
pub fn parse_git_version(output: &str) -> Option<(u32, u32, u32)> {
    let rest = output.trim().strip_prefix("git version ")?;
    let mut numbers = rest.split('.').map(|part| {
        let digits = part.bytes().take_while(u8::is_ascii_digit).count();
        (part[..digits].parse::<u32>().ok(), digits == part.len())
    });
    let (Some(major), true) = numbers.next()? else {
        return None;
    };
    let (Some(minor), whole) = numbers.next()? else {
        return None;
    };
    let patch = match numbers.next() {
        Some((Some(patch), _)) if whole => patch,
        _ => 0,
    };
    Some((major, minor, patch))
}

/// The version of the `git` on `PATH`, asked once per process.
pub fn git_version(cwd: &Path) -> Result<(u32, u32, u32)> {
    static VERSION: OnceLock<std::result::Result<(u32, u32, u32), String>> = OnceLock::new();
    if let Some(known) = VERSION.get() {
        return known.clone().map_err(Error::message);
    }
    let output = command("git")
        .arg("version")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .map_err(|source| match source.kind() {
            std::io::ErrorKind::NotFound => Error::MissingCommand("git".to_owned()),
            _ => Error::Io {
                path: cwd.to_path_buf(),
                source,
            },
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let answer = match parse_git_version(&stdout) {
        Some(version) if output.status.success() => Ok(version),
        _ => Err(format!(
            "could not read the Git version: `git version` ended with {} and printed {:?}",
            output.status,
            stdout.trim()
        )),
    };
    VERSION
        .get_or_init(|| answer)
        .clone()
        .map_err(Error::message)
}

/// Fails unless the `git` on `PATH` is at least [`MINIMUM_GIT`].
pub fn require_git(cwd: &Path) -> Result<()> {
    let found = git_version(cwd)?;
    require_minimum_git(found, which::which("git").ok().as_deref())
}

fn require_minimum_git(found: (u32, u32, u32), path: Option<&Path>) -> Result<()> {
    if found >= MINIMUM_GIT {
        return Ok(());
    }
    let at = path.map_or_else(String::new, |path| format!(" at {}", path.display()));
    Err(Error::message(format!(
        "workspace-mgr requires Git {} or newer; found Git {}{at}. Upgrade Git and retry.",
        git_version_text(MINIMUM_GIT),
        git_version_text(found),
    )))
}

fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    if program == "git" {
        with_git_environment(&mut command);
    }
    command
}

/// Gives `command` the environment this program gives the `git` it runs,
/// which is the one a program that `git` starts, a filter of the
/// configuration, inherits from it.
pub fn with_git_environment(command: &mut Command) {
    pin_git_locale(command, std::env::var_os("LC_ALL"));
    // Every pathspec this program passes says how it is to be read; a
    // mode inherited from the caller (Git exports these to the hooks and
    // aliases of `git --literal-pathspecs`) would make `:(literal)path`
    // match nothing or be refused.
    for mode in GIT_PATHSPEC_MODES {
        command.env_remove(mode);
    }
}

const GIT_PATHSPEC_MODES: [&str; 4] = [
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
];

/// Makes Git print its messages in English whatever the user's language is:
/// `Error::is_local_ref_lock` recognizes a locked ref by Git's wording. The
/// character type the user had in effect is kept, so file names and prompts
/// are still read and shown in their encoding.
fn pin_git_locale(command: &mut Command, lc_all: Option<OsString>) {
    if let Some(lc_all) = lc_all.filter(|value| !value.is_empty()) {
        command.env("LC_CTYPE", lc_all);
    }
    command
        .env_remove("LC_ALL")
        .env_remove("LANGUAGE")
        .env("LC_MESSAGES", "C");
}

/// The locale a `git` started by this program reads its character type
/// from, as [`pin_git_locale`] leaves it: `LC_ALL`, else `LC_CTYPE`, else
/// `LANG`, the first that is set to something. `None` is the C locale. The
/// ignore rules read in the process depend on it where case is folded.
pub fn git_character_type() -> Option<OsString> {
    character_type(|name| std::env::var_os(name))
}

fn character_type(variable: impl Fn(&str) -> Option<OsString>) -> Option<OsString> {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .find_map(|name| variable(name).filter(|value| !value.is_empty()))
}

/// Runs a command and returns its standard output without text decoding.
pub fn run_bytes<I, S>(
    program: &str,
    args: I,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    input: Option<&[u8]>,
    check: bool,
) -> Result<ByteOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut stdout = Vec::new();
    let finished = stream(program, args, cwd, env, input, check, |chunk| {
        stdout.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(ByteOutput {
        code: finished.code,
        stdout,
        stderr: finished.stderr,
    })
}

/// Runs a command, handing standard output to `on_stdout` as it arrives.
///
/// Standard input is written and standard error is drained on separate
/// threads so a child that produces output before consuming all of its input
/// cannot deadlock against this process.
pub fn stream<I, S, F>(
    program: &str,
    args: I,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    input: Option<&[u8]>,
    check: bool,
    mut on_stdout: F,
) -> Result<StreamOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
    F: FnMut(&[u8]) -> Result<()>,
{
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_owned())
        .collect();
    if program == "git" {
        require_git(cwd)?;
    }
    let mut command = command(program);
    command
        .args(&args)
        .current_dir(cwd)
        .envs(env)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().map_err(|source| match source.kind() {
        std::io::ErrorKind::NotFound => Error::MissingCommand(program.to_owned()),
        _ => Error::Io {
            path: cwd.to_path_buf(),
            source,
        },
    })?;
    let stdin = child.stdin.take();
    let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Error::message("child output was not available"));
    };
    let (status, streamed, written, diagnostics) = std::thread::scope(|scope| {
        let writer = stdin.map(|mut stdin| {
            let bytes = input.unwrap_or_default();
            // The handle is dropped when the thread ends, closing the pipe.
            scope.spawn(move || stdin.write_all(bytes))
        });
        let reader = scope.spawn(move || {
            let mut buffer = Vec::new();
            stderr.read_to_end(&mut buffer).map(|_| buffer)
        });
        let streamed = pump(&mut stdout, &mut on_stdout, cwd);
        if streamed.is_err() {
            let _ = child.kill();
        }
        drop(stdout);
        let status = child.wait();
        let written = writer.map(|handle| handle.join());
        (status, streamed, written, reader.join())
    });
    let status = status.map_err(|source| Error::Io {
        path: cwd.to_path_buf(),
        source,
    })?;
    streamed?;
    let stderr = match diagnostics {
        Ok(Ok(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
        Ok(Err(source)) => {
            return Err(Error::Io {
                path: cwd.to_path_buf(),
                source,
            });
        }
        Err(_) => return Err(Error::message("child error reader panicked")),
    };
    // Callers that do not check read the exit code as an answer, such as
    // `git check-ignore` reporting that nothing is ignored. A child that a
    // signal ended has no exit code to read.
    let Some(code) = status.code() else {
        return Err(Error::Terminated {
            command: program.to_owned(),
            status: status.to_string(),
            detail: diagnostic(&stderr, "no diagnostic output"),
        });
    };
    match written {
        Some(Err(_)) => return Err(Error::message("child input writer panicked")),
        // The child stopped reading before its input ran out, so its exit
        // code answers for part of the input at most, and no caller may read
        // it, checked or not. A child that failed says why it stopped, which
        // is more actionable than the resulting broken pipe.
        Some(Ok(Err(source))) => {
            if code == 0 {
                return Err(Error::Io {
                    path: cwd.to_path_buf(),
                    source,
                });
            }
            return Err(failure(
                program,
                code,
                &diagnostic(&stderr, "exited before reading all of its input"),
            ));
        }
        Some(Ok(Ok(()))) | None => {}
    }
    if check && code != 0 {
        return Err(failure(program, code, stderr.trim()));
    }
    Ok(StreamOutput { code, stderr })
}

/// How long the diagnostics of a stopped child are still waited for, and the
/// least time the output of a finished child gets to end.
const OUTPUT_GRACE: Duration = Duration::from_millis(200);
/// The longest the output of a finished child is waited for. What the child
/// wrote is read as it is written, so output that has not ended by then is
/// held open by another process.
const OUTPUT_END: Duration = Duration::from_secs(5);
/// How long a child that was asked to end may take before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// What ends a command that talks to a remote before it has finished, for
/// [`run_within`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bound {
    /// It is stopped when it has not finished within this time.
    Total(Duration),
    /// It is stopped when it has written nothing, to either of its outputs,
    /// for this long. A command that reports its progress as it works runs
    /// for as long as it keeps reporting.
    Quiet(Duration),
}

impl Bound {
    /// The time left before the bound is reached by a child that has done
    /// what `activity` says.
    fn left(self, activity: &Activity) -> Duration {
        match self {
            Self::Total(limit) => limit.saturating_sub(activity.started.elapsed()),
            Self::Quiet(limit) => limit.saturating_sub(activity.quiet()),
        }
    }
}

/// "after 60 s without finishing", "after 60 s without progress".
impl std::fmt::Display for Bound {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (limit, without) = match self {
            Self::Total(limit) => (limit, "finishing"),
            Self::Quiet(limit) => (limit, "progress"),
        };
        match limit.subsec_millis() {
            0 => write!(formatter, "after {} s without {without}", limit.as_secs()),
            _ => write!(
                formatter,
                "after {:.1} s without {without}",
                limit.as_secs_f64()
            ),
        }
    }
}

/// When a child last wrote to either of its outputs.
struct Activity {
    started: Instant,
    /// Nanoseconds from `started` to the end of the last read that brought
    /// bytes; 0 while nothing has come.
    last: AtomicU64,
}

impl Activity {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            started: Instant::now(),
            last: AtomicU64::new(0),
        })
    }

    fn wrote(&self) {
        let now = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.last.fetch_max(now, Ordering::Relaxed);
    }

    /// How long the child has written nothing.
    fn quiet(&self) -> Duration {
        let last = Duration::from_nanos(self.last.load(Ordering::Relaxed));
        self.started.elapsed().saturating_sub(last)
    }
}

/// One output of a child, read to its end on a thread of its own. What has
/// arrived can be looked at before the end. The thread outlives the caller
/// when another process still holds the pipe's other end.
struct Collected {
    bytes: Arc<Mutex<Vec<u8>>>,
    ended: mpsc::Receiver<std::io::Result<()>>,
}

fn collect(mut pipe: impl Read + Send + 'static, activity: Arc<Activity>) -> Collected {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let (send, ended) = mpsc::channel();
    let kept = Arc::clone(&bytes);
    std::thread::spawn(move || {
        let mut chunk = vec![0_u8; 16 * 1024];
        let read = loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break Ok(()),
                Ok(count) => {
                    held(&kept).extend_from_slice(&chunk[..count]);
                    activity.wrote();
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => break Err(error),
            }
        };
        let _ = send.send(read);
    });
    Collected { bytes, ended }
}

fn held(bytes: &Mutex<Vec<u8>>) -> MutexGuard<'_, Vec<u8>> {
    // Bytes are only ever appended whole, so a panic leaves nothing half
    // written.
    bytes.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Collected {
    /// The whole output once it has ended, waiting until `deadline` at
    /// most; `None` when it has not ended by then, or its reader is gone
    /// without saying.
    fn ended_by(&self, deadline: Instant) -> Option<std::io::Result<Vec<u8>>> {
        match self
            .ended
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(Ok(())) => Some(Ok(std::mem::take(&mut *held(&self.bytes)))),
            Ok(Err(source)) => Some(Err(source)),
            Err(_) => None,
        }
    }

    /// What has arrived so far.
    fn so_far(&self) -> Vec<u8> {
        held(&self.bytes).clone()
    }
}

/// Ends a child that is still running, and reaps it. On Unix it is first
/// asked to end (`SIGTERM`), which lets Git remove the lock files it holds,
/// and killed only when it is still there after [`STOP_GRACE`]. Only the
/// child itself is signalled, never its process group: that is the group of
/// this process when it runs in a terminal.
pub(crate) fn stop(child: &mut Child) {
    #[cfg(unix)]
    {
        // The child is not reaped yet, so its id still names it.
        let asked = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if asked.is_ok_and(|status| status.success()) {
            let asked = Instant::now();
            while asked.elapsed() < STOP_GRACE {
                match child.try_wait() {
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    Ok(Some(_)) => return,
                    Err(_) => break,
                }
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Runs a command that talks to a remote and must exit with success before
/// `bound` is reached. `name` is what the failure calls it.
///
/// A child still running when the bound is reached is stopped and reaped
/// (see [`stop`]), and the call fails with [`Error::Stopped`] whatever the
/// child had written or did while it ended; the failure shows what it had
/// said on standard error. Standard input is inherited, so a command that
/// asks on the terminal can be answered before the bound is reached.
///
/// Both outputs are read on detached threads, so neither pipe can fill up,
/// and a process the child started that survives it and keeps a pipe open
/// (Git's `ssh`) cannot hold this call: once the child is gone, both outputs
/// together get what is left of the bound, at most [`OUTPUT_END`], to end.
/// Output that has not ended, or that could not be read to its end, is never
/// returned: the call fails with [`Error::Unfinished`] or the read error.
/// What a failure quotes from standard error is [`settled`].
pub fn run_within<I, S>(
    program: &str,
    args: I,
    cwd: &Path,
    bound: Bound,
    name: &str,
) -> Result<ByteOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_owned())
        .collect();
    if program == "git" {
        require_git(cwd)?;
    }
    let mut child = command(program)
        .args(&args)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| match source.kind() {
            std::io::ErrorKind::NotFound => Error::MissingCommand(program.to_owned()),
            _ => Error::Io {
                path: cwd.to_path_buf(),
                source,
            },
        })?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        stop(&mut child);
        return Err(Error::message("child output was not available"));
    };
    let activity = Activity::new();
    let stdout = collect(stdout, Arc::clone(&activity));
    let stderr = collect(stderr, Arc::clone(&activity));
    let mut pause = Duration::from_millis(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let left = bound.left(&activity);
                if !left.is_zero() {
                    std::thread::sleep(pause.min(left));
                    pause = (pause * 2).min(Duration::from_millis(20));
                    continue;
                }
                stop(&mut child);
                let said = match stderr.ended_by(Instant::now() + OUTPUT_GRACE) {
                    Some(Ok(bytes)) => bytes,
                    _ => stderr.so_far(),
                };
                return Err(Error::Stopped {
                    command: name.to_owned(),
                    bound,
                    detail: diagnostic(&settled(&said), "no diagnostic output"),
                });
            }
            Err(source) => {
                stop(&mut child);
                return Err(Error::Io {
                    path: cwd.to_path_buf(),
                    source,
                });
            }
        }
    };
    let wait = bound.left(&activity).clamp(OUTPUT_GRACE, OUTPUT_END);
    let exited = Exited {
        program,
        name,
        cwd,
        status,
    };
    exited.answer(Instant::now() + wait, &stdout, &stderr)
}

/// A child that exited by itself before its bound was reached.
struct Exited<'a> {
    program: &'a str,
    name: &'a str,
    cwd: &'a Path,
    status: ExitStatus,
}

impl Exited<'_> {
    /// What the child answered, once both of its outputs ended and were read
    /// completely. They share the one `deadline`.
    fn answer(
        &self,
        deadline: Instant,
        stdout: &Collected,
        stderr: &Collected,
    ) -> Result<ByteOutput> {
        let unread = |source| Error::Io {
            path: self.cwd.to_path_buf(),
            source,
        };
        let (stdout, said) = match (stdout.ended_by(deadline), stderr.ended_by(deadline)) {
            (Some(stdout), Some(said)) => (stdout, said),
            // Output that does not end is held open by a process the child
            // left behind, and is no complete answer.
            (_, said) => {
                let said = match said {
                    Some(Ok(bytes)) => bytes,
                    _ => stderr.so_far(),
                };
                return Err(Error::Unfinished {
                    command: self.name.to_owned(),
                    status: self.status.to_string(),
                    detail: diagnostic(&settled(&said), "no diagnostic output"),
                });
            }
        };
        let stdout = stdout.map_err(unread)?;
        let stderr = settled(&said.map_err(unread)?);
        let Some(code) = self.status.code() else {
            return Err(Error::Terminated {
                command: self.name.to_owned(),
                status: self.status.to_string(),
                detail: diagnostic(&stderr, "no diagnostic output"),
            });
        };
        if code != 0 {
            let printed = String::from_utf8_lossy(&stdout);
            let detail = match stderr.trim() {
                "" => printed.trim(),
                said => said,
            };
            return Err(failure(self.program, code, detail));
        }
        Ok(ByteOutput {
            code,
            stdout,
            stderr,
        })
    }
}

/// What a terminal shows of `bytes` once they are written: a line that a
/// progress meter rewrote after carriage returns keeps only its last state,
/// and the blanks that cleared the rest of a line are dropped. `git fetch
/// --progress` writes its meters and those of the remote that way, so that a
/// failure reads as the lines Git left and its sentence.
fn settled(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut shown = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, end) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        match body
            .rsplit('\r')
            .map(str::trim_end)
            .find(|state| !state.is_empty())
        {
            Some(state) => shown.push_str(state),
            // Nothing but cleared states: no line is left.
            None if body.contains('\r') => continue,
            None => {}
        }
        shown.push_str(end);
    }
    shown
}

fn diagnostic(stderr: &str, fallback: &str) -> String {
    match stderr.trim() {
        "" => fallback.to_owned(),
        detail => detail.to_owned(),
    }
}

fn pump<F>(stdout: &mut impl Read, on_stdout: &mut F, cwd: &Path) -> Result<()>
where
    F: FnMut(&[u8]) -> Result<()>,
{
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = match stdout.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(source) => {
                return Err(Error::Io {
                    path: cwd.to_path_buf(),
                    source,
                });
            }
        };
        on_stdout(&buffer[..read])?;
    }
}

fn failure(program: &str, code: i32, detail: &str) -> Error {
    Error::Command {
        // Arguments may contain repository paths or remote configuration.
        // The child process already supplies the actionable diagnostic.
        command: program.to_owned(),
        code,
        detail: detail.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn within_deadline<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(work());
        });
        receiver
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("child process exchange deadlocked")
    }

    fn environment(command: &Command) -> BTreeMap<String, Option<String>> {
        command
            .get_envs()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect()
    }

    #[test]
    fn git_locale_pin_keeps_the_character_type_and_drops_the_message_language() {
        let mut pinned = Command::new("git");
        pin_git_locale(&mut pinned, Some("de_DE.UTF-8".into()));
        assert_eq!(
            environment(&pinned),
            BTreeMap::from([
                ("LANGUAGE".to_owned(), None),
                ("LC_ALL".to_owned(), None),
                ("LC_CTYPE".to_owned(), Some("de_DE.UTF-8".to_owned())),
                ("LC_MESSAGES".to_owned(), Some("C".to_owned())),
            ])
        );
        for lc_all in [None, Some(OsString::new())] {
            let mut pinned = Command::new("git");
            pin_git_locale(&mut pinned, lc_all);
            assert_eq!(
                environment(&pinned),
                BTreeMap::from([
                    ("LANGUAGE".to_owned(), None),
                    ("LC_ALL".to_owned(), None),
                    ("LC_MESSAGES".to_owned(), Some("C".to_owned())),
                ])
            );
        }
    }

    #[test]
    fn the_character_type_of_git_is_the_first_locale_variable_that_is_set() {
        let among = |set: &[(&str, &str)]| {
            character_type(|name| {
                let found = set.iter().find(|(known, _)| *known == name);
                found.map(|(_, value)| OsString::from(value))
            })
        };
        assert_eq!(among(&[]), None);
        assert_eq!(among(&[("LANG", "")]), None);
        assert_eq!(among(&[("LANG", "a")]), Some("a".into()));
        assert_eq!(among(&[("LANG", "a"), ("LC_CTYPE", "b")]), Some("b".into()));
        assert_eq!(
            among(&[("LANG", "a"), ("LC_CTYPE", "b"), ("LC_ALL", "c")]),
            Some("c".into())
        );
        assert_eq!(
            among(&[("LANG", "a"), ("LC_CTYPE", ""), ("LC_ALL", "")]),
            Some("a".into())
        );
        // What the child is given names the same locale.
        let mut pinned = Command::new("git");
        pin_git_locale(&mut pinned, Some("c".into()));
        assert_eq!(
            environment(&pinned).get("LC_CTYPE"),
            Some(&Some("c".to_owned()))
        );
    }

    #[test]
    fn only_git_commands_are_pinned() {
        let git = environment(&command("git"));
        assert_eq!(git.get("LC_MESSAGES"), Some(&Some("C".to_owned())));
        assert_eq!(git.get("LC_ALL"), Some(&None));
        assert_eq!(git.get("LANGUAGE"), Some(&None));
        for mode in GIT_PATHSPEC_MODES {
            assert_eq!(git.get(mode), Some(&None), "{mode}");
        }
        for program in ["sh", "gh", "kill"] {
            assert!(environment(&command(program)).is_empty(), "{program}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn git_children_run_with_the_pinned_locale() {
        let directory = tempfile::tempdir().unwrap();
        let arguments = ["-c", "alias.wm-env=!env", "wm-env"];
        let streamed = run("git", arguments, directory.path()).unwrap().stdout;
        let limited = run_within(
            "git",
            arguments,
            directory.path(),
            Bound::Total(Duration::from_secs(60)),
            "git wm-env",
        )
        .unwrap();
        let limited = String::from_utf8(limited.stdout).unwrap();
        for output in [streamed, limited] {
            let lines = output.lines().collect::<Vec<_>>();
            assert!(lines.contains(&"LC_MESSAGES=C"), "{output}");
            assert!(
                !lines
                    .iter()
                    .any(|line| line.starts_with("LC_ALL=") || line.starts_with("LANGUAGE=")),
                "{output}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_caller_environment_reaches_git_after_the_pin() {
        let directory = tempfile::tempdir().unwrap();
        let env = BTreeMap::from([("GIT_INDEX_FILE".to_owned(), "wm-index".to_owned())]);
        let output = run_with(
            "git",
            ["-c", "alias.wm-env=!env", "wm-env"],
            directory.path(),
            &env,
            None,
            true,
        )
        .unwrap();
        let lines = output.stdout.lines().collect::<Vec<_>>();
        assert!(
            lines.contains(&"GIT_INDEX_FILE=wm-index"),
            "{}",
            output.stdout
        );
        assert!(lines.contains(&"LC_MESSAGES=C"), "{}", output.stdout);
    }

    #[test]
    fn git_version_output_is_parsed_up_to_the_patch_number() {
        for (output, expected) in [
            ("git version 2.54.0 (Apple Git-157)\n", Some((2, 54, 0))),
            ("git version 2.43.0.windows.1\n", Some((2, 43, 0))),
            ("git version 2.50.GIT\n", Some((2, 50, 0))),
            ("git version 2.36.0-rc1\n", Some((2, 36, 0))),
            ("git version 2.36\n", Some((2, 36, 0))),
            ("git version 2.48.0.rc1\n", Some((2, 48, 0))),
            ("git version 2.35.9\n", Some((2, 35, 9))),
            ("git version 2\n", None),
            ("git version two.36.0\n", None),
            ("git version 2x.36.0\n", None),
            ("git version .36.0\n", None),
            ("git version 2..1\n", None),
            ("2.36.0\n", None),
            ("usage: git [-v | --version]\n", None),
            ("", None),
        ] {
            assert_eq!(parse_git_version(output), expected, "{output:?}");
        }
    }

    #[test]
    fn the_git_version_is_read_once_and_meets_the_minimum() {
        let directory = tempfile::tempdir().unwrap();
        let first = git_version(directory.path()).unwrap();
        assert!(first >= MINIMUM_GIT, "{first:?}");
        // The answer is kept, so a directory that could not start a child is
        // never used.
        let second = git_version(&directory.path().join("missing")).unwrap();
        assert_eq!(first, second);
        require_git(directory.path()).unwrap();
    }

    #[test]
    fn a_git_older_than_the_minimum_is_refused() {
        require_minimum_git(MINIMUM_GIT, None).unwrap();
        require_minimum_git((2, 54, 0), None).unwrap();
        require_minimum_git((3, 0, 0), None).unwrap();
        let error = require_minimum_git((2, 35, 9), Some(Path::new("/usr/bin/git"))).unwrap_err();
        assert_eq!(
            error.to_string(),
            "workspace-mgr requires Git 2.36.0 or newer; found Git 2.35.9 at /usr/bin/git. Upgrade Git and retry."
        );
        let error = require_minimum_git((1, 99, 0), None).unwrap_err();
        assert_eq!(
            error.to_string(),
            "workspace-mgr requires Git 2.36.0 or newer; found Git 1.99.0. Upgrade Git and retry."
        );
    }

    #[cfg(unix)]
    #[test]
    fn writes_and_closes_child_stdin_before_waiting() {
        let output = run_with(
            "sh",
            ["-c", "read line; printf '%s' \"$line\""],
            Path::new("."),
            &BTreeMap::new(),
            Some("input line\n"),
            true,
        )
        .unwrap();
        assert_eq!(output.stdout, "input line");
    }

    #[cfg(unix)]
    #[test]
    fn streams_input_larger_than_the_pipe_buffer_while_the_child_answers() {
        // A child that answers as it reads fills its output pipe long before
        // this much input is consumed. Writing the input and reading the reply
        // must therefore overlap, or the two processes wait on each other.
        let input = "workspace-mgr\n".repeat(300_000);
        let expected = input.len();
        let output = within_deadline(move || {
            run_with(
                "cat",
                ["-"],
                Path::new("."),
                &BTreeMap::new(),
                Some(&input),
                true,
            )
            .unwrap()
        });
        assert_eq!(output.stdout.len(), expected);
    }

    #[cfg(unix)]
    #[test]
    fn large_input_echoed_by_the_child_does_not_deadlock() {
        let input = (0..3 * 1024 * 1024)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        let expected = input.clone();
        let output = within_deadline(move || {
            run_bytes(
                "cat",
                std::iter::empty::<&str>(),
                Path::new("."),
                &BTreeMap::new(),
                Some(&input),
                true,
            )
            .unwrap()
        });
        assert_eq!(output.stdout.len(), expected.len());
        assert!(output.stdout == expected, "binary output was altered");
    }

    #[test]
    fn large_git_batch_exchange_does_not_deadlock() {
        let repository = tempfile::tempdir().unwrap();
        let root = repository.path().to_path_buf();
        run("git", ["init", "-q"], &root).unwrap();
        std::fs::write(root.join("blob.txt"), "content\n").unwrap();
        let oid = run("git", ["hash-object", "-w", "blob.txt"], &root)
            .unwrap()
            .stdout
            .trim()
            .to_owned();
        let count = 40_000;
        let input = format!("{oid}\n").repeat(count);
        let output = within_deadline(move || {
            run_with(
                "git",
                [
                    "cat-file",
                    "--batch-check=%(objectname) %(objecttype) %(objectsize)",
                ],
                &root,
                &BTreeMap::new(),
                Some(&input),
                true,
            )
            .unwrap()
        });
        assert!(output.stdout.len() > 1024 * 1024);
        assert_eq!(output.stdout.lines().count(), count);
        assert!(
            output
                .stdout
                .lines()
                .all(|line| line == format!("{oid} blob 8"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn child_failure_is_reported_instead_of_a_broken_pipe() {
        let input = vec![b'x'; 2 * 1024 * 1024];
        let unchecked = input.clone();
        let error = within_deadline(move || {
            run_bytes(
                "sh",
                ["-c", "echo refused >&2; exit 3"],
                Path::new("."),
                &BTreeMap::new(),
                Some(&input),
                true,
            )
            .unwrap_err()
        });
        match error {
            Error::Command { code, detail, .. } => {
                assert_eq!(code, 3);
                assert_eq!(detail, "refused");
            }
            other => panic!("unexpected error: {other}"),
        }
        // An unchecked caller reads the exit code as an answer, which a child
        // that stopped reading its input never gave.
        let error = within_deadline(move || {
            run_bytes(
                "sh",
                ["-c", "exit 4"],
                Path::new("."),
                &BTreeMap::new(),
                Some(&unchecked),
                false,
            )
            .unwrap_err()
        });
        match error {
            Error::Command { code, detail, .. } => {
                assert_eq!(code, 4);
                assert_eq!(detail, "exited before reading all of its input");
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_stopped_reading_is_never_an_unchecked_answer() {
        // `git check-ignore --stdin` exits 1 when nothing is ignored, so an
        // exit code of 1 after partial input would read as a silent pass.
        let input = "path\n".repeat(400_000);
        let output = within_deadline(move || {
            run_with(
                "sh",
                ["-c", "echo refused >&2; exit 1"],
                Path::new("."),
                &BTreeMap::new(),
                Some(&input),
                false,
            )
        });
        match output {
            Err(Error::Command { code, detail, .. }) => {
                assert_eq!(code, 1);
                assert_eq!(detail, "refused");
            }
            other => panic!("unexpected result: {other:?}"),
        }
        // A child that read everything still answers with its exit code.
        let input = "path\n".repeat(400_000);
        let output = within_deadline(move || {
            run_with(
                "sh",
                ["-c", "cat >/dev/null; exit 1"],
                Path::new("."),
                &BTreeMap::new(),
                Some(&input),
                false,
            )
            .unwrap()
        });
        assert_eq!(output.code, 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_child_ended_by_a_signal_has_no_exit_code() {
        for (input, check) in [
            (None, false),
            (None, true),
            (Some("path\n".repeat(400_000)), false),
            (Some("path\n".repeat(400_000)), true),
        ] {
            let error = within_deadline(move || {
                run_with(
                    "sh",
                    ["-c", "echo stopping >&2; kill -KILL $$"],
                    Path::new("."),
                    &BTreeMap::new(),
                    input.as_deref(),
                    check,
                )
                .unwrap_err()
            });
            match error {
                Error::Terminated {
                    command,
                    status,
                    detail,
                } => {
                    assert_eq!(command, "sh");
                    assert!(status.contains('9'), "{status}");
                    assert_eq!(detail, "stopping");
                }
                other => panic!("unexpected error with check={check}: {other}"),
            }
        }
        let silent = within_deadline(|| {
            run_unchecked("sh", ["-c", "kill -TERM $$"], Path::new(".")).unwrap_err()
        });
        assert!(
            silent.to_string().ends_with("): no diagnostic output"),
            "{silent}"
        );
    }

    /// Whether a process with this id exists, running or not yet reaped.
    #[cfg(unix)]
    fn exists(pid: &str) -> bool {
        run_unchecked("kill", ["-0", pid], Path::new("."))
            .unwrap()
            .success()
    }

    #[cfg(unix)]
    fn recorded(path: &Path) -> String {
        std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
            .trim()
            .to_owned()
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_outlives_its_limit_is_killed_and_reaped() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        // It ignores the request to end, so only a kill ends it.
        let started = Instant::now();
        let error = within_deadline({
            let root = root.clone();
            move || {
                run_within(
                    "sh",
                    [
                        "-c",
                        "trap '' TERM; echo $$ > pid; echo waiting >&2; exec sleep 40",
                    ],
                    &root,
                    Bound::Total(Duration::from_secs(1)),
                    "sh sleeping",
                )
                .unwrap_err()
            }
        });
        let elapsed = started.elapsed();
        match &error {
            Error::Stopped {
                command,
                bound,
                detail,
            } => {
                assert_eq!(command, "sh sleeping");
                assert_eq!(*bound, Bound::Total(Duration::from_secs(1)));
                assert_eq!(detail, "waiting");
            }
            other => panic!("unexpected error: {other}"),
        }
        // It was first asked to end and given the time to.
        assert!(
            elapsed >= Duration::from_secs(1) + STOP_GRACE,
            "{elapsed:?}"
        );
        assert!(elapsed < Duration::from_secs(20), "{elapsed:?}");
        // A killed child that was not reaped still exists.
        let pid = recorded(&root.join("pid"));
        assert!(!exists(&pid), "process {pid} is still there");
    }

    #[cfg(unix)]
    #[test]
    fn a_child_at_its_limit_is_asked_to_end_before_it_is_killed_and_answers_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        // What Git does when it is asked to end: it cleans up and exits. The
        // exit code and the output of a stopped child are no answer.
        let script = "trap 'echo asked > cleaned; echo done; exit 0' TERM; echo $$ > pid; \
                      n=0; while [ $n -lt 800 ]; do sleep 0.05; n=$((n+1)); done";
        let started = Instant::now();
        let outcome = within_deadline({
            let root = root.clone();
            move || {
                let bound = Bound::Total(Duration::from_secs(2));
                run_within("sh", ["-c", script], &root, bound, "sh")
            }
        });
        let elapsed = started.elapsed();
        assert!(
            matches!(
                outcome,
                Err(Error::Stopped {
                    bound: Bound::Total(limit),
                    ..
                }) if limit == Duration::from_secs(2)
            ),
            "{outcome:?}"
        );
        assert_eq!(recorded(&root.join("cleaned")), "asked");
        // It ended by itself, well before it would have been killed.
        assert!(elapsed < Duration::from_secs(2) + STOP_GRACE, "{elapsed:?}");
        assert!(!exists(&recorded(&root.join("pid"))));
    }

    #[cfg(unix)]
    #[test]
    fn output_held_open_after_the_child_exited_fails_within_one_deadline() {
        // The process left behind holds both outputs; the child itself was
        // done at once, with success and with a complete-looking answer.
        let started = Instant::now();
        let outcome = within_deadline(|| {
            run_within(
                "sh",
                ["-c", "sleep 20 & echo answer; echo said >&2; exit 0"],
                Path::new("."),
                Bound::Total(Duration::from_secs(3)),
                "sh leaving",
            )
        });
        let elapsed = started.elapsed();
        match outcome {
            Err(Error::Unfinished {
                command, status, ..
            }) => {
                assert_eq!(command, "sh leaving");
                assert!(status.contains('0'), "{status}");
            }
            other => panic!("unexpected result: {other:?}"),
        }
        // Not twice the limit, once for each output.
        assert!(elapsed >= Duration::from_secs(2), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        let text = Error::Unfinished {
            command: "git fetch".into(),
            status: "exit status: 128".into(),
            detail: "denied".into(),
        }
        .to_string();
        assert_eq!(
            text,
            "git fetch exited (exit status: 128) but its output did not end, a process it started still holds it open: denied"
        );
        assert!(!text.contains("was stopped after"));
    }

    #[cfg(unix)]
    #[test]
    fn output_of_a_finished_child_is_not_waited_for_longer_than_its_cap() {
        // A fetch may take many minutes; a process it leaves behind may not
        // hold it for longer than a few seconds once it is done.
        for bound in [
            Bound::Total(Duration::from_secs(600)),
            Bound::Quiet(Duration::from_secs(600)),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().to_path_buf();
            let started = Instant::now();
            let outcome = within_deadline({
                let root = root.clone();
                move || {
                    run_within(
                        "sh",
                        ["-c", "sleep 20 & echo $! > left; exit 3"],
                        &root,
                        bound,
                        "sh",
                    )
                }
            });
            let elapsed = started.elapsed();
            let left = recorded(&root.join("left"));
            let _ = run_unchecked("kill", [left.as_str()], Path::new("."));
            assert!(
                matches!(outcome, Err(Error::Unfinished { .. })),
                "{outcome:?}"
            );
            assert!(elapsed < OUTPUT_END + Duration::from_secs(5));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_keeps_writing_runs_past_a_quiet_bound() {
        // A line every 0.2 s for 2.4 s, where a pause of 1 s would stop it.
        let script =
            "n=0; while [ $n -lt 12 ]; do echo step $n >&2; sleep 0.2; n=$((n+1)); done; echo done";
        let started = Instant::now();
        let outcome = within_deadline(move || {
            run_within(
                "sh",
                ["-c", script],
                Path::new("."),
                Bound::Quiet(Duration::from_secs(1)),
                "sh writing",
            )
        });
        let elapsed = started.elapsed();
        let output = outcome.unwrap();
        assert_eq!(output.stdout, b"done\n");
        assert!(output.stderr.starts_with("step 0\n"), "{}", output.stderr);
        assert!(elapsed >= Duration::from_millis(2400), "{elapsed:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_goes_quiet_is_stopped_once_it_has_said_nothing_for_its_bound() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        // It talks for a second, then falls silent; a sleep it left behind
        // keeps its error output open, so only what came before is shown.
        let script = "echo $$ > pid; n=0; while [ $n -lt 5 ]; do printf 'meter %s\\r' $n >&2; sleep 0.2; n=$((n+1)); done; \
                      printf 'meter done\\n' >&2; sleep 30 & echo $! > left; exec sleep 30";
        let started = Instant::now();
        let error = within_deadline({
            let root = root.clone();
            move || {
                run_within(
                    "sh",
                    ["-c", script],
                    &root,
                    Bound::Quiet(Duration::from_millis(1500)),
                    "sh talking",
                )
                .unwrap_err()
            }
        });
        let elapsed = started.elapsed();
        let left = recorded(&root.join("left"));
        let _ = run_unchecked("kill", [left.as_str()], Path::new("."));
        match &error {
            Error::Stopped {
                command,
                bound,
                detail,
            } => {
                assert_eq!(command, "sh talking");
                assert_eq!(*bound, Bound::Quiet(Duration::from_millis(1500)));
                assert_eq!(detail, "meter done");
            }
            other => panic!("unexpected error: {other}"),
        }
        // A second of talk and the bound, measured from the last line.
        assert!(elapsed >= Duration::from_millis(2500), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(20), "{elapsed:?}");
        assert!(!exists(&recorded(&root.join("pid"))));
        assert_eq!(
            error.to_string(),
            "sh talking was stopped after 1.5 s without progress: meter done\nThe Git remote did not answer in time; retry when it can be reached."
        );
    }

    #[test]
    fn a_bound_says_how_long_and_without_what() {
        let second = Duration::from_secs(1);
        assert_eq!(
            Bound::Total(60 * second).to_string(),
            "after 60 s without finishing"
        );
        assert_eq!(
            Bound::Quiet(60 * second).to_string(),
            "after 60 s without progress"
        );
        assert_eq!(
            Bound::Quiet(Duration::from_millis(400)).to_string(),
            "after 0.4 s without progress"
        );
    }

    #[test]
    fn what_a_meter_rewrote_settles_on_its_last_state() {
        // As `git fetch --progress` writes to a pipe: the remote's meters
        // with the blanks that clear a line, then Git's own, then a failure.
        let written = concat!(
            "remote: Enumerating objects: 153, done.        \n",
            "remote: Counting objects:   0% (1/153)        \r",
            "remote: Counting objects: 100% (153/153), done.        \n",
            "Receiving objects:   1% (2/153)\r",
            "remote: Total 153 (delta 0), reused 153 (delta 0)        \n",
            "Receiving objects:  40% (62/153), 1.00 MiB | 512.00 KiB/s\r",
            "\n",
            "fatal: early EOF\n",
            "fatal: index-pack failed\n",
            "\r\r   \r\n",
            "error: last line without an end",
        );
        assert_eq!(
            settled(written.as_bytes()),
            concat!(
                "remote: Enumerating objects: 153, done.\n",
                "remote: Counting objects: 100% (153/153), done.\n",
                "remote: Total 153 (delta 0), reused 153 (delta 0)\n",
                "Receiving objects:  40% (62/153), 1.00 MiB | 512.00 KiB/s\n",
                "fatal: early EOF\n",
                "fatal: index-pack failed\n",
                "error: last line without an end",
            )
        );
        // Git's own sentences are left as they are, blank lines included.
        let locked = "fatal: Unable to create '/r/.git/packed-refs.lock': File exists.\n\nAnother git process seems to be running in this repository\n";
        assert_eq!(settled(locked.as_bytes()), locked);
        assert_eq!(settled(b""), "");
        assert_eq!(settled(b"meter 50%\r"), "meter 50%");
    }

    /// Gives `bytes`, then fails as a pipe that could not be read.
    struct Broken(&'static [u8]);

    impl Read for Broken {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.0.is_empty() {
                return Err(std::io::Error::other("fixture pipe failed"));
            }
            let count = self.0.len().min(buffer.len());
            buffer[..count].copy_from_slice(&self.0[..count]);
            self.0 = &self.0[count..];
            Ok(count)
        }
    }

    #[cfg(unix)]
    #[test]
    fn output_that_could_not_be_read_to_its_end_is_never_an_answer() {
        use std::os::unix::process::ExitStatusExt;

        // What arrived before the failure ends on a line and reads as a
        // complete, shorter ref listing.
        let drain = |pipe: Box<dyn Read + Send>| collect(pipe, Activity::new());
        let soon = || Instant::now() + Duration::from_secs(30);
        let broken = drain(Box::new(Broken(b"1111\trefs/heads/main\n")));
        let read = broken.ended_by(soon()).unwrap();
        assert_eq!(read.unwrap_err().to_string(), "fixture pipe failed");
        assert_eq!(broken.so_far(), b"1111\trefs/heads/main\n");
        let exited = Exited {
            program: "git",
            name: "git ls-remote",
            cwd: Path::new("."),
            status: ExitStatus::from_raw(0),
        };
        let whole = || drain(Box::new(&b"1111\trefs/heads/main\n"[..]));
        let empty = || drain(Box::new(&b""[..]));
        let answer = exited.answer(soon(), &whole(), &empty()).unwrap();
        assert_eq!(answer.stdout, b"1111\trefs/heads/main\n");
        for (stdout, stderr) in [
            (drain(Box::new(Broken(b"1111\trefs/heads/main\n"))), empty()),
            (whole(), drain(Box::new(Broken(b"warning\n")))),
            (drain(Box::new(Broken(b""))), drain(Box::new(Broken(b"")))),
        ] {
            match exited.answer(soon(), &stdout, &stderr) {
                Err(Error::Io { source, .. }) => {
                    assert_eq!(source.to_string(), "fixture pipe failed");
                }
                other => panic!("unexpected result: {other:?}"),
            }
        }
        // A reader that is gone without a result is no answer either.
        let (gone, lost) = mpsc::channel();
        drop(gone);
        let lost = Collected {
            bytes: Arc::new(Mutex::new(b"1111\trefs/heads/main\n".to_vec())),
            ended: lost,
        };
        assert!(matches!(
            exited.answer(soon(), &lost, &empty()),
            Err(Error::Unfinished { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn stream_consumer_errors_stop_the_child() {
        let input = vec![b'y'; 4 * 1024 * 1024];
        let error = within_deadline(move || {
            let mut seen = 0_usize;
            stream(
                "cat",
                std::iter::empty::<&str>(),
                Path::new("."),
                &BTreeMap::new(),
                Some(&input),
                true,
                |chunk| {
                    seen += chunk.len();
                    Err(Error::message(format!("stop after {seen} bytes")))
                },
            )
            .unwrap_err()
        });
        assert!(error.to_string().starts_with("stop after"));
    }
}
