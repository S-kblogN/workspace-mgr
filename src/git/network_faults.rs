//! Remotes that fail, for tests: listeners on 127.0.0.1 that live in the
//! test process, and scripts that stand in for `ssh`, a credential helper or
//! `git upload-pack`. Nothing here leaves the machine, looks a name up or
//! starts a server program; one listener runs `git http-backend` for each
//! request, as a web server runs it, and it ends with the request. The file
//! names nothing of this crate, so that a test of the compiled binary can
//! include it as well.

use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long a listener waits for a client that connected to say something.
const CLIENT: Duration = Duration::from_secs(5);

/// A listener on an ephemeral port of 127.0.0.1 with one fixed way to treat
/// whoever connects. Dropping it ends its thread and closes every
/// connection it still holds.
pub struct Listener {
    pub port: u16,
    stop: Arc<AtomicBool>,
    served: Arc<AtomicUsize>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    /// `serve` gets each connection in turn and says whether the client
    /// counts as served.
    fn start(mut serve: impl FnMut(TcpStream) -> bool + Send + 'static) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let served = Arc::new(AtomicUsize::new(0));
        let (stopped, count) = (Arc::clone(&stop), Arc::clone(&served));
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(CLIENT));
                if serve(stream) {
                    count.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        Self {
            port,
            stop,
            served,
            thread: Some(thread),
        }
    }

    /// Accepts and closes at once.
    pub fn closing() -> Self {
        Self::start(|_| true)
    }

    /// Accepts, reads nothing and says nothing; the connections stay open
    /// until the listener is dropped.
    pub fn silent() -> Self {
        let mut held = Vec::new();
        Self::start(move |stream| {
            held.push(stream);
            true
        })
    }

    /// Reads once and answers with text that is no pkt-line.
    pub fn garbage() -> Self {
        Self::start(|mut stream| {
            let mut request = [0; 4096];
            let asked = stream.read(&mut request).is_ok_and(|read| read > 0);
            for _ in 0..3 {
                let _ = stream.write_all(b"this is not a pkt-line\n");
            }
            asked
        })
    }

    /// Answers every HTTP request with the one response given, and closes.
    pub fn http(status_line: &str, headers: &[(&str, &str)], body: &[u8]) -> Self {
        let mut response = format!("HTTP/1.1 {status_line}\r\n");
        for (name, value) in headers {
            response.push_str(&format!("{name}: {value}\r\n"));
        }
        response.push_str(&format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        ));
        let mut response = response.into_bytes();
        response.extend_from_slice(body);
        Self::start(move |mut stream| {
            let mut request = Vec::new();
            let mut chunk = [0; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(read) if read > 0 => request.extend_from_slice(&chunk[..read]),
                    _ => return false,
                }
            }
            let _ = stream.write_all(&response);
            true
        })
    }

    /// Serves the bare repository at `root` as `/x.git` the way a plain
    /// file server does (Git's dumb protocol), so that fetches and listings
    /// work. `empty` is asked with the number, from 1, of each request for
    /// the listing of refs: where it says true the answer is `200` with no
    /// body, as from something in between that answers for the server.
    /// The second value counts the listings asked for.
    pub fn serving(
        root: &Path,
        empty: impl Fn(usize) -> bool + Send + 'static,
    ) -> (Self, Arc<AtomicUsize>) {
        let root = root.to_path_buf();
        let listings = Arc::new(AtomicUsize::new(0));
        let asked = Arc::clone(&listings);
        let answer = |status: &str, body: &[u8]| {
            let mut response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            response.extend_from_slice(body);
            response
        };
        let listener = Self::start(move |mut stream| {
            let mut request = Vec::new();
            let mut chunk = [0; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(read) if read > 0 => request.extend_from_slice(&chunk[..read]),
                    _ => return false,
                }
            }
            let request = String::from_utf8_lossy(&request);
            let target = request.split(' ').nth(1).unwrap_or_default();
            let path = target.split('?').next().unwrap_or_default();
            let file = path.strip_prefix("/x.git/").filter(|file| {
                !file
                    .split('/')
                    .any(|part| part.is_empty() || part.starts_with('.'))
            });
            let response = match file {
                Some("info/refs") => {
                    let number = asked.fetch_add(1, Ordering::SeqCst) + 1;
                    if empty(number) {
                        answer("200 OK", b"")
                    } else {
                        // The listing a file server would hold, as of now.
                        let _ = std::process::Command::new("git")
                            .arg("--git-dir")
                            .arg(&root)
                            .arg("update-server-info")
                            .output();
                        match fs::read(root.join("info/refs")) {
                            Ok(body) => answer("200 OK", &body),
                            Err(_) => answer("404 Not Found", b""),
                        }
                    }
                }
                Some(file) => match fs::read(root.join(file)) {
                    Ok(body) => answer("200 OK", &body),
                    Err(_) => answer("404 Not Found", b""),
                },
                None => answer("404 Not Found", b""),
            };
            let _ = stream.write_all(&response);
            true
        });
        (listener, listings)
    }

    /// Serves the bare repository `repository` as `/x.git` over Git's smart
    /// HTTP protocol, through `git http-backend`, and hands each answer on
    /// `piece` bytes at a time, one piece every `pause`.
    pub fn smart(repository: &Path, piece: usize, pause: Duration) -> Self {
        let root = repository.parent().unwrap().to_path_buf();
        let name = repository.file_name().unwrap().to_owned();
        Self::start(move |mut stream| {
            let mut request = Vec::new();
            let mut chunk = [0; 4096];
            let head = loop {
                if let Some(end) = request.windows(4).position(|four| four == b"\r\n\r\n") {
                    break end;
                }
                match stream.read(&mut chunk) {
                    Ok(read) if read > 0 => request.extend_from_slice(&chunk[..read]),
                    _ => return false,
                }
            };
            let text = String::from_utf8_lossy(&request[..head]).into_owned();
            let mut lines = text.split("\r\n");
            let mut start = lines.next().unwrap_or_default().split(' ');
            let method = start.next().unwrap_or_default().to_owned();
            let target = start.next().unwrap_or_default().to_owned();
            let headers = lines
                .filter_map(|line| line.split_once(':'))
                .map(|(key, value)| (key.trim().to_ascii_lowercase(), value.trim().to_owned()))
                .collect::<Vec<_>>();
            let header = |key: &str| {
                headers
                    .iter()
                    .find(|(name, _)| name == key)
                    .map(|(_, value)| value.clone())
            };
            let length = header("content-length")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            let mut body = request[head + 4..].to_vec();
            while body.len() < length {
                match stream.read(&mut chunk) {
                    Ok(read) if read > 0 => body.extend_from_slice(&chunk[..read]),
                    _ => return false,
                }
            }
            let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
            let Some(file) = path.strip_prefix("/x.git/") else {
                return false;
            };
            let mut backend = std::process::Command::new("git");
            backend
                .arg("http-backend")
                .env("GIT_PROJECT_ROOT", &root)
                .env("GIT_HTTP_EXPORT_ALL", "1")
                .env("PATH_INFO", format!("/{}/{file}", name.to_string_lossy()))
                .env("REQUEST_METHOD", &method)
                .env("QUERY_STRING", query)
                .env("CONTENT_LENGTH", body.len().to_string())
                .env("REMOTE_ADDR", "127.0.0.1")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null());
            for (key, variable) in [
                ("content-type", "CONTENT_TYPE"),
                ("content-encoding", "HTTP_CONTENT_ENCODING"),
                ("git-protocol", "GIT_PROTOCOL"),
            ] {
                if let Some(value) = header(key) {
                    backend.env(variable, value);
                }
            }
            let Ok(mut child) = backend.spawn() else {
                return false;
            };
            if let Some(mut input) = child.stdin.take() {
                let _ = input.write_all(&body);
            }
            let mut answer = Vec::new();
            if let Some(mut output) = child.stdout.take() {
                let _ = output.read_to_end(&mut answer);
            }
            let _ = child.wait();
            // The backend speaks CGI: header lines, a blank line, the body.
            let Some(split) = answer.windows(4).position(|four| four == b"\r\n\r\n") else {
                return false;
            };
            let cgi = String::from_utf8_lossy(&answer[..split]).into_owned();
            let mut status = "200 OK".to_owned();
            let mut response = String::new();
            for line in cgi.split("\r\n") {
                match line.split_once(':') {
                    Some((key, value)) if key.eq_ignore_ascii_case("status") => {
                        status = value.trim().to_owned();
                    }
                    _ => {
                        response.push_str(line);
                        response.push_str("\r\n");
                    }
                }
            }
            let head = format!("HTTP/1.0 {status}\r\n{response}Connection: close\r\n\r\n");
            if stream.write_all(head.as_bytes()).is_err() {
                return false;
            }
            for part in answer[split + 4..].chunks(piece) {
                if stream.write_all(part).is_err() {
                    return false;
                }
                std::thread::sleep(pause);
            }
            true
        })
    }

    /// How many clients were served: connections for the plain listeners,
    /// requests for [`Self::http`].
    pub fn served(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the thread, which waits in `accept`.
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A port of 127.0.0.1 that nobody listens on.
pub struct Refused {
    pub port: u16,
}

/// A port nobody listens on, taken below the ephemeral ranges of Linux
/// (from 32768) and macOS (from 49152). The listeners of the tests bind
/// port 0 and are never given it, and a connection to it is never given it
/// as its own source port, which on Linux would connect the connection to
/// itself and turn the refusal into an answer.
pub fn refused_port() -> Refused {
    const LOW: u16 = 20_000;
    const COUNT: u16 = 12_000;
    let start = (std::process::id() % u32::from(COUNT)) as u16;
    for offset in 0..COUNT {
        let port = LOW + (start + offset) % COUNT;
        if TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
            return Refused { port };
        }
    }
    panic!("no free port of 127.0.0.1 below the ephemeral range");
}

/// `text` as one word of a shell command line.
pub fn quoted(text: &Path) -> String {
    format!("'{}'", text.to_str().unwrap().replace('\'', "'\\''"))
}

/// Writes the executable `/bin/sh` script `dir/name`.
pub fn stand_in(dir: &Path, name: &str, script_body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{script_body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// What the `ssh` of a remote that refuses or cannot be reached prints, and
/// the status it exits with.
pub const SSH_FAILURES: [(&str, &str, u8); 4] = [
    (
        "ssh-denied",
        "git@127.0.0.1: Permission denied (publickey).",
        255,
    ),
    ("ssh-host-key", "Host key verification failed.", 255),
    (
        "ssh-refused",
        "ssh: connect to host 127.0.0.1 port 22: Connection refused",
        255,
    ),
    (
        "ssh-no-repository",
        "fatal: '/x.git' does not appear to be a git repository",
        128,
    ),
];

/// A stand-in for `ssh` that prints `line` and exits with `status`.
pub fn failing_ssh(dir: &Path, name: &str, line: &str, status: u8) -> PathBuf {
    let line = line.replace('\'', "'\\''");
    stand_in(dir, name, &format!("echo '{line}' >&2\nexit {status}"))
}

/// A stand-in that never answers. Each run of it adds its process id to
/// `pids`, for [`end`].
pub fn hanging(dir: &Path, name: &str, pids: &Path) -> PathBuf {
    let body = format!("echo $$ >> {}\nexec sleep 60", quoted(pids));
    stand_in(dir, name, &body)
}

/// A credential helper that adds each action it is asked for to `log` and
/// answers `get` with a password the server does not take.
pub fn wrong_password_helper(dir: &Path, log: &Path) -> PathBuf {
    let body = format!(
        "echo \"$1\" >> {}\nif [ \"$1\" = get ]; then echo username=u; echo password=wrong; fi",
        quoted(log)
    );
    stand_in(dir, "credential-helper", &body)
}

/// A stand-in for `git upload-pack` that passes the first `bytes` of the
/// answer and then keeps the connection open without sending the rest. The
/// bytes are passed one at a time: a forwarder that waits for a full buffer
/// (`head -c`) would hold back the short answers of the protocol and stall
/// the exchange before the pack. The
/// process that keeps it open writes its id to `pid`, for [`end`].
pub fn cut_upload_pack(dir: &Path, bytes: usize, pid: &Path) -> PathBuf {
    let body = format!(
        "git upload-pack \"$@\" | {{ dd bs=1 count={bytes} 2>/dev/null; exec sh -c 'echo $$ > \"$0\"; exec sleep 60' {}; }}",
        quoted(pid)
    );
    stand_in(dir, "cut-upload-pack", &body)
}

/// A stand-in for `git upload-pack` that passes its answer on in pieces of
/// at most `piece` bytes and pauses `pause` seconds after each, so that a
/// transfer takes long while bytes keep arriving. Each piece is one read,
/// which hands on whatever has arrived, so the short answers of the protocol
/// are not held back.
pub fn slow_upload_pack(dir: &Path, piece: usize, pause: &str) -> PathBuf {
    let body = format!(
        "git upload-pack \"$@\" | {{\n  while :; do\n    said=$(dd bs={piece} count=1 2>&1 >&3)\n    case \"$said\" in 0+0*) exit 0 ;; esac\n    sleep {pause}\n  done\n}} 3>&1"
    );
    stand_in(dir, "slow-upload-pack", &body)
}

/// Waits until a stand-in has written `pids`; false when it has not within
/// `limit`.
pub fn recorded(pids: &Path, limit: Duration) -> bool {
    let started = Instant::now();
    loop {
        if fs::read_to_string(pids).is_ok_and(|text| text.ends_with('\n')) {
            return true;
        }
        if started.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Ends the stand-ins that wrote their process ids to `pids`, those and
/// nothing else, and forgets them. Says how many there were.
pub fn end(pids: &Path) -> usize {
    let recorded = fs::read_to_string(pids).unwrap_or_default();
    for pid in recorded.lines() {
        assert!(
            !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()),
            "{pid}"
        );
        let _ = std::process::Command::new("kill").arg(pid).output();
    }
    let _ = fs::remove_file(pids);
    recorded.lines().count()
}

/// The environment of a process whose Git must not find a proxy, an agent,
/// a program to ask for a password, a terminal to ask on or the system's
/// configuration (which may name a credential helper). `unset` is the value
/// that stands for "start without this variable".
pub fn environment(unset: &'static str) -> Vec<(&'static str, &'static str)> {
    let mut environment = vec![
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("NO_PROXY", "127.0.0.1"),
        ("no_proxy", "127.0.0.1"),
    ];
    environment.extend(
        [
            "http_proxy",
            "https_proxy",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "all_proxy",
            "ALL_PROXY",
            "SSH_ASKPASS",
            "SSH_AUTH_SOCK",
        ]
        .map(|variable| (variable, unset)),
    );
    environment
}
