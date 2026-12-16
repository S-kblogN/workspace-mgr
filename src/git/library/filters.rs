//! Git's conversions of a file's content between the work tree and the
//! repository, as `convert.c` makes them: the `filter` drivers of the
//! configuration, run once per file or as one long-running process that
//! speaks Git's protocol, the line ends of `text`, `eol`, `crlf`,
//! `core.autocrlf` and `core.eol`, and the `$Id$` of `ident`. Each step is
//! taken in Git's order and with Git's rules, down to which failures are
//! passed over and which stop the command. `working-tree-encoding` is
//! refused: converting between encodings would need the converter of the
//! system that `git` was built with.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use super::super::facts::{boolean_of, unsigned_of};
use super::attributes::{Attributes, Value};
use super::{Lib, Repo, failed, in_tree, unsupported};
use crate::error::{Error, Result};

/// `filter.<name>.*`.
#[derive(Debug, Default)]
struct Driver {
    name: Vec<u8>,
    clean: Option<Vec<u8>>,
    smudge: Option<Vec<u8>>,
    process: Option<Vec<u8>>,
    required: bool,
}

/// `enum convert_crlf_action`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CrlfAction {
    Undefined,
    Binary,
    Text,
    TextInput,
    TextCrlf,
    Auto,
    AutoInput,
    AutoCrlf,
}

impl CrlfAction {
    fn is_auto(self) -> bool {
        matches!(
            self,
            CrlfAction::Auto | CrlfAction::AutoInput | CrlfAction::AutoCrlf
        )
    }
}

/// `core.autocrlf`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoCrlf {
    False,
    True,
    Input,
}

/// What a filter reads: bytes in memory, or a file of the work tree,
/// read to its end as `git` reads one it hands to a filter as a file
/// descriptor (`copy_fd`, `write_packetized_from_fd_no_flush`).
#[derive(Clone, Copy)]
enum Source<'s> {
    Bytes(&'s [u8]),
    File(&'s std::fs::File),
}

/// Why a file of the work tree was not indexed, as `index_fd` and the
/// command that called it tell it.
#[derive(Debug)]
pub(super) enum Unindexed {
    /// It could not be opened.
    Open(std::io::Error),
    /// It could not be read.
    Read(std::io::Error),
    /// It held fewer bytes than its size said.
    Short,
}

/// Bytes of a file to read for indexing it, and no more; fewer is an
/// error, so that no object is written of them.
pub(super) struct Exact<R> {
    inner: R,
    left: u64,
    /// Whether it ended before its size.
    pub(super) short: bool,
}

impl<R: Read> Exact<R> {
    pub(super) fn new(inner: R, size: u64) -> Self {
        Exact {
            inner,
            left: size,
            short: false,
        }
    }
}

impl<R: Read> Read for Exact<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        let wanted = buffer
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let read = self.inner.read(&mut buffer[..wanted])?;
        if read == 0 {
            self.short = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "short read while indexing",
            ));
        }
        self.left -= read as u64;
        Ok(read)
    }
}

/// `read_in_full` of `size` bytes, as `index_core` reads a file whole.
fn read_exactly(file: &std::fs::File, size: u64) -> std::result::Result<Vec<u8>, Unindexed> {
    let mut exact = Exact::new(file, size);
    // Not more than this ahead of what is there.
    let mut content = Vec::with_capacity(usize::try_from(size.min(1 << 26)).unwrap_or(0));
    match exact.read_to_end(&mut content) {
        Ok(_) => Ok(content),
        Err(_) if exact.short => Err(Unindexed::Short),
        Err(error) => Err(Unindexed::Read(error)),
    }
}

/// The ID of the blob of the `size` bytes of `file`, hashed as they are
/// read (`index_blob_bulk_checkin` without a write).
fn hashed_as_read(
    file: &std::fs::File,
    size: u64,
    kind: gix::hash::Kind,
) -> Result<std::result::Result<gix::ObjectId, Unindexed>> {
    let mut hasher = gix::hash::hasher(kind);
    hasher.update(&gix::objs::encode::loose_header(
        gix::objs::Kind::Blob,
        size,
    ));
    let mut exact = Exact::new(file, size);
    let mut buffer = vec![0; 1 << 16];
    loop {
        match exact.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buffer[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) if exact.short => return Ok(Err(Unindexed::Short)),
            Err(error) => return Ok(Err(Unindexed::Read(error))),
        }
    }
    let id = hasher
        .try_finalize()
        .map_err(|error| Error::message(format!("cannot hash a file of the work tree: {error}")))?;
    Ok(Ok(id))
}

/// How one path is converted.
#[derive(Debug, Clone)]
struct Conversion {
    crlf: CrlfAction,
    ident: bool,
    driver: Option<Rc<Driver>>,
}

impl Conversion {
    /// `classify_conv_attrs`: whether `git` streams the blob through its
    /// stream filters rather than convert it in memory, as it does where a
    /// driver has a command or the line ends are left to a guess.
    fn streamable(&self) -> bool {
        let filtered = self.driver.as_ref().is_some_and(|driver| {
            driver.process.is_some() || driver.smudge.is_some() || driver.clean.is_some()
        });
        !filtered && !matches!(self.crlf, CrlfAction::Auto | CrlfAction::AutoCrlf)
    }
}

/// `struct text_stat`.
#[derive(Debug, Default, Clone, Copy)]
struct Stats {
    nul: usize,
    lonecr: usize,
    lonelf: usize,
    crlf: usize,
    printable: usize,
    nonprintable: usize,
}

/// `gather_stats`.
fn gather_stats(buf: &[u8]) -> Stats {
    let mut stats = Stats::default();
    let mut at = 0;
    while at < buf.len() {
        let byte = buf[at];
        if byte == b'\r' {
            if buf.get(at + 1) == Some(&b'\n') {
                stats.crlf += 1;
                at += 1;
            } else {
                stats.lonecr += 1;
            }
        } else if byte == b'\n' {
            stats.lonelf += 1;
        } else if byte == 127 {
            stats.nonprintable += 1;
        } else if byte < 32 {
            match byte {
                // BS, HT, ESC and FF
                8 | 9 | 27 | 12 => stats.printable += 1,
                0 => {
                    stats.nul += 1;
                    stats.nonprintable += 1;
                }
                _ => stats.nonprintable += 1,
            }
        } else {
            stats.printable += 1;
        }
        at += 1;
    }
    // A file that ends in EOF does not count that EOF as unprintable.
    if buf.last() == Some(&0x1a) {
        stats.nonprintable = stats.nonprintable.wrapping_sub(1);
    }
    stats
}

/// `convert_is_binary`.
fn is_binary(stats: &Stats) -> bool {
    stats.lonecr > 0 || stats.nul > 0 || (stats.printable >> 7) < stats.nonprintable
}

/// `count_ident`: how many `$Id$` and `$Id: ... $` `buf` holds.
fn count_ident(buf: &[u8]) -> usize {
    let mut count = 0;
    let mut at = 0;
    while at < buf.len() {
        let byte = buf[at];
        at += 1;
        if byte != b'$' {
            continue;
        }
        if buf.len() - at < 3 {
            break;
        }
        if &buf[at..at + 2] != b"Id" {
            continue;
        }
        let after = buf[at + 2];
        at += 3;
        if after == b'$' {
            count += 1;
        }
        if after != b':' {
            continue;
        }
        while at < buf.len() {
            let byte = buf[at];
            at += 1;
            if byte == b'$' {
                count += 1;
                break;
            }
            if byte == b'\n' {
                break;
            }
        }
    }
    count
}

/// `ident_to_git`: every `$Id: ... $` back to `$Id$`.
fn ident_to_git(src: Vec<u8>, ident: bool) -> Vec<u8> {
    if !ident || count_ident(&src) == 0 {
        return src;
    }
    let mut out = Vec::with_capacity(src.len());
    let mut rest = &src[..];
    while let Some(dollar) = rest.iter().position(|byte| *byte == b'$') {
        out.extend_from_slice(&rest[..=dollar]);
        rest = &rest[dollar + 1..];
        if rest.len() > 3 && &rest[..3] == b"Id:" {
            let Some(close) = rest[3..].iter().position(|byte| *byte == b'$') else {
                break;
            };
            let close = close + 3;
            if rest[3..close].contains(&b'\n') {
                continue;
            }
            out.extend_from_slice(b"Id$");
            rest = &rest[close + 1..];
        }
    }
    out.extend_from_slice(rest);
    out
}

/// The stream filter `ident_filter`, through which `git` writes a blob it
/// streams: `$Id$` and `$Id:...$` to `$Id: <id> $`, keeping a `$Id: ...$`
/// of another system and one that a line end cuts. The byte that ends a
/// near match is not looked at again, so `$$Id$` stays as it is.
fn ident_streamed(src: &[u8], id: &str) -> Vec<u8> {
    const HEAD: &[u8; 4] = b"$Id\0";
    let expansion = format!(": {id} $");
    let mut out = Vec::with_capacity(src.len());
    let mut left = Vec::new();
    // The bytes of `HEAD` matched; `None` while a `$Id:` runs to its end.
    let mut matched = Some(0);
    for &byte in src {
        let Some(count) = matched else {
            left.push(byte);
            if byte != b'\n' && byte != b'$' {
                continue;
            }
            if byte == b'$' && !is_foreign_ident(&left) {
                left.truncate(3);
                left.extend_from_slice(expansion.as_bytes());
            }
            out.append(&mut left);
            matched = Some(0);
            continue;
        };
        if count < HEAD.len() && HEAD[count] == byte {
            matched = Some(count + 1);
            continue;
        }
        left.extend_from_slice(&HEAD[..count]);
        matched = Some(0);
        match (count, byte) {
            (3, b':') => {
                left.push(byte);
                matched = None;
            }
            (3, b'$') => {
                left.extend_from_slice(expansion.as_bytes());
                out.append(&mut left);
            }
            // What follows `$Id` is kept and the match starts again, with
            // what was kept still to be written.
            (3, _) => left.push(byte),
            _ => {
                left.push(byte);
                out.append(&mut left);
            }
        }
    }
    if let Some(count) = matched {
        left.extend_from_slice(&HEAD[..count]);
    }
    out.append(&mut left);
    out
}

/// `is_foreign_ident`: whether `$Id: ...$`, read up to its first NUL,
/// has a white space that is not the last before a `$`.
fn is_foreign_ident(text: &[u8]) -> bool {
    let text = text.split(|byte| *byte == 0).next().unwrap_or_default();
    let Some(rest) = text.strip_prefix(b"$Id: ") else {
        return false;
    };
    rest.iter().enumerate().any(|(at, byte)| {
        matches!(byte, b' ' | b'\t' | b'\n' | b'\r') && rest.get(at + 1) != Some(&b'$')
    })
}

/// `ident_to_worktree`: every `$Id$` and `$Id: ... $` of Git's own kind
/// to `$Id: <the id of the blob> $`.
fn ident_to_worktree(src: Vec<u8>, ident: bool, id: &str) -> Vec<u8> {
    if !ident || count_ident(&src) == 0 {
        return src;
    }
    let mut out = Vec::with_capacity(src.len() + id.len() + 4);
    let mut rest = &src[..];
    while let Some(dollar) = rest.iter().position(|byte| *byte == b'$') {
        out.extend_from_slice(&rest[..=dollar]);
        rest = &rest[dollar + 1..];
        if rest.len() < 3 || &rest[..2] != b"Id" {
            continue;
        }
        if rest[2] == b'$' {
            rest = &rest[3..];
        } else if rest[2] == b':' {
            let Some(close) = rest[3..].iter().position(|byte| *byte == b'$') else {
                break;
            };
            let close = close + 3;
            if rest[3..close].contains(&b'\n') {
                continue;
            }
            // A space past the one after the colon, before the last byte:
            // the id of another system, kept.
            let spaced = rest
                .get(4..close)
                .and_then(|after| after.iter().position(|byte| *byte == b' '))
                .map(|at| at + 4);
            if spaced.is_some_and(|space| space < close - 1) {
                continue;
            }
            rest = &rest[close + 1..];
        } else {
            continue;
        }
        out.extend_from_slice(b"Id: ");
        out.extend_from_slice(id.as_bytes());
        out.extend_from_slice(b" $");
    }
    out.extend_from_slice(rest);
    out
}

/// What a filter driver is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Capability {
    Clean = 1,
    Smudge = 2,
}

/// The largest payload of one packet of Git's protocol.
const LARGE_PACKET_DATA_MAX: usize = 65520 - 4;

fn packet(out: &mut impl Write, payload: &[u8]) -> std::io::Result<()> {
    write!(out, "{:04x}", payload.len() + 4)?;
    out.write_all(payload)
}

fn packet_text(out: &mut impl Write, text: &[u8]) -> std::io::Result<()> {
    let mut line = text.to_vec();
    line.push(b'\n');
    packet(out, &line)
}

fn flush_packet(out: &mut impl Write) -> std::io::Result<()> {
    out.write_all(b"0000")
}

/// The largest payload of a line `git` reads into its packet buffer.
const LINE_MAX: usize = 65520 - 1;

/// One packet read as `packet_read` reads it.
enum Packet {
    Data(Vec<u8>),
    /// A flush packet, or a packet that `git` reads as one: a delimiter,
    /// the end of a response, or one without payload.
    Flush,
    /// The end of the output before a whole packet.
    End,
}

/// `packet_read` without `PACKET_READ_GENTLE_ON_READ_ERROR`: a length
/// `git` cannot read stops the command; `largest` is the payload its
/// buffer holds.
fn read_packet(input: &mut impl Read, largest: usize) -> Result<Packet> {
    let mut header = [0; 4];
    if !read_whole(input, &mut header)? {
        return Ok(Packet::End);
    }
    let mut length = 0;
    for byte in header {
        let Some(digit) = (byte as char).to_digit(16) else {
            return failed(format!(
                "protocol error: bad line length character: {}",
                String::from_utf8_lossy(&header)
            ));
        };
        length = length * 16 + digit as usize;
    }
    match length {
        0..=2 | 4 => return Ok(Packet::Flush),
        3 => return failed("protocol error: bad line length 3"),
        _ => {}
    }
    if length - 4 > largest {
        return failed(format!("protocol error: bad line length {}", length - 4));
    }
    let mut payload = vec![0; length - 4];
    if !read_whole(input, &mut payload)? {
        return Ok(Packet::End);
    }
    Ok(Packet::Data(payload))
}

/// Fills `buffer`; `false` where the output ended first. An error of the
/// read stops the command, as `git` dies of one.
fn read_whole(input: &mut impl Read, buffer: &mut [u8]) -> Result<bool> {
    let mut filled = 0;
    while filled < buffer.len() {
        match input.read(&mut buffer[filled..]) {
            Ok(0) => return Ok(false),
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return failed(format!("read error: {error}")),
        }
    }
    Ok(true)
}

/// A line of the protocol without its line feed.
fn chomped(mut line: Vec<u8>) -> Vec<u8> {
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    line
}

/// `subprocess_read_status`: the lines up to a flush packet, the last
/// `status=` among them kept in `status`; `false` where the output ended.
fn read_status(input: &mut impl Read, status: &mut Vec<u8>) -> Result<bool> {
    loop {
        match read_packet(input, LINE_MAX)? {
            Packet::Data(line) => {
                if let Some(value) = chomped(line).strip_prefix(b"status=") {
                    *status = value.to_vec();
                }
            }
            Packet::Flush => return Ok(true),
            Packet::End => return Ok(false),
        }
    }
}

/// What the filters write to their standard error. `git` passed it on to
/// the error this program reported; it is kept for the error a filter's
/// failure gives.
#[derive(Clone, Default)]
struct Errors(Arc<Mutex<Vec<u8>>>);

impl Errors {
    /// Keeps what `stderr` gives, read in a thread of its own so that a
    /// filter that writes much there does not wait on this program.
    fn drain(&self, stderr: Option<ChildStderr>) -> Option<JoinHandle<()>> {
        let mut stderr = stderr?;
        let kept = self.0.clone();
        Some(std::thread::spawn(move || {
            let mut buffer = [0; 8192];
            loop {
                match stderr.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
                        if kept.len() < 1 << 16 {
                            kept.extend_from_slice(&buffer[..read]);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }))
    }

    /// The failure `text`, followed by what the filters wrote.
    fn with(&self, text: String) -> String {
        let kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let written = String::from_utf8_lossy(&kept);
        match written.trim_end() {
            "" => text,
            written => format!("{text}\n{written}"),
        }
    }
}

/// A long-running filter process.
struct Running {
    child: Child,
    input: Option<ChildStdin>,
    output: Option<BufReader<ChildStdout>>,
    errors: Option<JoinHandle<()>>,
    /// What it can do, less what it gave up with `status=abort`.
    capabilities: u8,
}

impl Running {
    /// `subprocess_exit_handler`, as `git` ends: both pipes closed, which
    /// asks the process to end, and the process waited for.
    fn finish(mut self) {
        drop(self.input.take());
        drop(self.output.take());
        let _ = self.child.wait();
        if let Some(errors) = self.errors.take() {
            let _ = errors.join();
        }
    }

    /// `subprocess_stop`: the process asked to end with `SIGTERM`, as
    /// `git` asks it, and waited for; one still there after a grace is
    /// killed, where `git` would wait on.
    fn stop(mut self) {
        crate::process::stop(&mut self.child);
        self.finish();
    }
}

/// The characters for which `git` hands a command to the shell.
const SHELL_SPECIAL: &[u8] = b"|&;<>()$`\\\"' \t\n*?[#~=%";

/// `sq_quote_buf`.
fn single_quoted(text: &[u8]) -> Vec<u8> {
    let mut quoted = vec![b'\''];
    for byte in text {
        match byte {
            b'\'' | b'!' => {
                quoted.extend_from_slice(b"'\\");
                quoted.push(*byte);
                quoted.push(b'\'');
            }
            _ => quoted.push(*byte),
        }
    }
    quoted.push(b'\'');
    quoted
}

/// The command of a single-file filter as `strbuf_expand` makes it: `%f`
/// replaced by the quoted path, `%%` by `%`, any other `%` kept.
fn expanded(command: &[u8], path: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(command.len());
    let mut at = 0;
    while at < command.len() {
        let byte = command[at];
        at += 1;
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        match command.get(at) {
            Some(b'%') => {
                out.push(b'%');
                at += 1;
            }
            Some(b'f') => {
                out.extend(single_quoted(path));
                at += 1;
            }
            _ => out.push(b'%'),
        }
    }
    out
}

#[cfg(unix)]
fn os_text(bytes: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(bytes.to_vec())
}

#[cfg(not(unix))]
fn os_text(bytes: &[u8]) -> OsString {
    OsString::from(String::from_utf8_lossy(bytes).into_owned())
}

/// `strtol_i` in base 10.
fn parsed_number(text: &[u8]) -> Option<i64> {
    let start = text
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r'))?;
    let text = std::str::from_utf8(&text[start..]).ok()?;
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<i32>().ok().map(i64::from)
}

/// One line of the handshake, read as `packet_read_line` reads it: the
/// end of the output stops the command.
fn handshake_line(output: &mut impl Read) -> Result<Option<Vec<u8>>> {
    match read_packet(output, LINE_MAX)? {
        Packet::Data(line) => Ok(Some(chomped(line))),
        Packet::Flush => Ok(None),
        Packet::End => failed("the remote end hung up unexpectedly"),
    }
}

/// `subprocess_handshake` of `git-filter`, version 2: the capabilities
/// the process offers; `None` where the handshake failed, which leaves
/// the files unfiltered, and an error where `git` dies.
fn handshake(input: &mut ChildStdin, output: &mut impl Read, command: &[u8]) -> Result<Option<u8>> {
    let mut message = Vec::new();
    let written = packet_text(&mut message, b"git-filter-client")
        .and_then(|()| packet_text(&mut message, b"version=2"))
        .and_then(|()| flush_packet(&mut message))
        .and_then(|()| input.write_all(&message))
        .and_then(|()| input.flush());
    if written.is_err() {
        return Ok(None);
    }
    if handshake_line(output)?.as_deref() != Some(b"git-filter-server") {
        return Ok(None);
    }
    let version = handshake_line(output)?;
    let Some(chosen) = version
        .as_deref()
        .and_then(|line| line.strip_prefix(b"version="))
        .and_then(parsed_number)
    else {
        return Ok(None);
    };
    // The flush is read before the version is weighed.
    if handshake_line(output)?.is_some() || chosen != 2 {
        return Ok(None);
    }
    let mut message = Vec::new();
    let mut written = Ok(());
    for capability in ["clean", "smudge", "delay"] {
        written = written.and_then(|()| {
            packet_text(&mut message, format!("capability={capability}").as_bytes())
        });
    }
    let written = written
        .and_then(|()| flush_packet(&mut message))
        .and_then(|()| input.write_all(&message))
        .and_then(|()| input.flush());
    if written.is_err() {
        return Ok(None);
    }
    let mut capabilities = 0;
    while let Some(line) = handshake_line(output)? {
        let Some(name) = line.strip_prefix(b"capability=") else {
            continue;
        };
        capabilities |= match name {
            b"clean" => Capability::Clean as u8,
            b"smudge" => Capability::Smudge as u8,
            b"delay" => DELAY,
            _ => {
                return failed(format!(
                    "subprocess '{}' requested unsupported capability '{}'",
                    String::from_utf8_lossy(command),
                    String::from_utf8_lossy(name)
                ));
            }
        };
    }
    Ok(Some(capabilities))
}

/// The capability to answer later, which `git` offers and this program
/// does not use: it never lets a filter delay a file, as `git` lets one
/// only while it checks out many.
const DELAY: u8 = 4;

/// One file through a long-running filter, as `apply_multi_file_filter`
/// sends it: `None` where the filter did not give the file back, with
/// `status` as it said; an error where `git` dies.
fn exchange(
    running: &mut Running,
    path: &[u8],
    src: Source<'_>,
    wanted: Capability,
    blob: Option<&str>,
    status: &mut Vec<u8>,
) -> Result<Option<Vec<u8>>> {
    let kind: &[u8] = match wanted {
        Capability::Clean => b"clean",
        Capability::Smudge => b"smudge",
    };
    // `git` says "path name too long for external filter".
    if path.len() > LARGE_PACKET_DATA_MAX - "pathname=\n".len() {
        return Ok(None);
    }
    let input = running.input.as_mut().expect("open while running");
    let mut out = std::io::BufWriter::new(input);
    let mut written = packet_text(&mut out, &[b"command=".as_slice(), kind].concat())
        .and_then(|()| packet_text(&mut out, &[b"pathname=".as_slice(), path].concat()));
    if let Some(blob) = blob {
        written = written
            .and_then(|()| packet_text(&mut out, &[b"blob=".as_slice(), blob.as_bytes()].concat()));
    }
    written = written.and_then(|()| flush_packet(&mut out));
    match src {
        Source::Bytes(bytes) => {
            for chunk in bytes.chunks(LARGE_PACKET_DATA_MAX) {
                written = written.and_then(|()| packet(&mut out, chunk));
            }
        }
        Source::File(mut file) => {
            let mut chunk = vec![0; LARGE_PACKET_DATA_MAX];
            while written.is_ok() {
                match file.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => written = packet(&mut out, &chunk[..read]),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) => written = Err(error),
                }
            }
        }
    }
    let written = written
        .and_then(|()| flush_packet(&mut out))
        .and_then(|()| out.flush());
    drop(out);
    if written.is_err() {
        return Ok(None);
    }
    let output = running.output.as_mut().expect("open while running");
    if !read_status(output, status)? || status.as_slice() != b"success" {
        return Ok(None);
    }
    let mut content = Vec::new();
    loop {
        match read_packet(output, LARGE_PACKET_DATA_MAX)? {
            Packet::Data(data) => content.extend_from_slice(&data),
            Packet::Flush => break,
            Packet::End => return Ok(None),
        }
    }
    if !read_status(output, status)? {
        return Ok(None);
    }
    Ok((status.as_slice() == b"success").then_some(content))
}

/// Converts the content of the paths of one work tree, as one `git`
/// command does: the drivers, settings and attributes are read once, and
/// a long-running filter is started once and ended with the converter.
pub(in crate::git) struct Converter<'r> {
    repo: &'r Repo,
    attributes: Attributes<'r>,
    drivers: HashMap<Vec<u8>, Rc<Driver>>,
    autocrlf: AutoCrlf,
    eol_crlf: bool,
    /// `core.safecrlf=true`: a conversion of `git add` that would not
    /// come back the same stops the command.
    safecrlf_dies: bool,
    /// Variables the filters get beside those of the program.
    environment: Vec<(OsString, OsString)>,
    processes: HashMap<Vec<u8>, Running>,
    errors: Errors,
    /// `core.bigFileThreshold`: a larger file that nothing converts is not
    /// read whole.
    big_file_threshold: u64,
}

impl Drop for Converter<'_> {
    fn drop(&mut self) {
        for (_, running) in self.processes.drain() {
            running.finish();
        }
    }
}

/// A boolean of the configuration that `git` dies of.
fn bad_boolean<T>(value: Option<&[u8]>, key: &str) -> Result<T> {
    failed(format!(
        "bad boolean config value '{}' for '{key}'",
        String::from_utf8_lossy(value.unwrap_or_default())
    ))
}

impl Repo {
    /// A converter of the content of this checkout's paths, with the
    /// attributes and line ends of the index file at `index`, or of none
    /// as `git hash-object` has none; `exported` is the index file the
    /// filters are told of, as `git` run with `GIT_INDEX_FILE` tells them.
    pub(in crate::git) fn converter(
        &self,
        index: Option<&Path>,
        exported: Option<&Path>,
    ) -> Result<Converter<'_>> {
        let index = match index {
            Some(index) => self.read_index(index)?,
            None => None,
        };
        self.converter_along(index, exported)
    }

    /// [`Self::converter`] along with the index file `index` as it was
    /// read, none for no index.
    pub(super) fn converter_along(
        &self,
        index: Option<std::sync::Arc<gix::index::File>>,
        exported: Option<&Path>,
    ) -> Result<Converter<'_>> {
        self.own_work_tree()?;
        let facts = self.facts();
        // `git` reads every value in turn and dies of a bad one.
        let mut autocrlf = AutoCrlf::False;
        for value in facts.every("core.autocrlf") {
            autocrlf = match value {
                Some(value) if value.eq_ignore_ascii_case(b"input") => AutoCrlf::Input,
                value => match boolean_of(value) {
                    Some(true) => AutoCrlf::True,
                    Some(false) => AutoCrlf::False,
                    None => return bad_boolean(value, "core.autocrlf"),
                },
            };
        }
        let mut safecrlf_dies = false;
        for value in facts.every("core.safecrlf") {
            safecrlf_dies = match value {
                Some(value) if value.eq_ignore_ascii_case(b"warn") => false,
                value => match boolean_of(value) {
                    Some(dies) => dies,
                    None => return bad_boolean(value, "core.safecrlf"),
                },
            };
        }
        // `native`, and any other value, is LF but on Windows.
        let eol_crlf = match facts.bytes("core.eol") {
            Some(Some(value)) if value.eq_ignore_ascii_case(b"lf") => false,
            Some(Some(value)) if value.eq_ignore_ascii_case(b"crlf") => true,
            _ => cfg!(windows),
        };
        let attributes = self.attributes_along(index)?;
        let drivers = self.filter_drivers()?;
        let mut environment = vec![(OsString::from("GIT_PREFIX"), OsString::new())];
        // `git` names the Git directory to the programs it starts where it
        // found it through a `.git` file, or where `core.worktree` names
        // the work tree; one of the environment they inherit.
        if std::env::var_os("GIT_DIR").is_none() {
            let git_dir = self.inner.git_dir();
            if !self.root.join(".git").is_dir() {
                let real = git_dir
                    .canonicalize()
                    .unwrap_or_else(|_| git_dir.to_path_buf());
                environment.push((OsString::from("GIT_DIR"), real.into_os_string()));
            } else if facts.bytes("core.worktree").is_some() {
                environment.push((OsString::from("GIT_DIR"), OsString::from(".git")));
            }
        }
        if let Some(exported) = exported {
            environment.push((
                OsString::from("GIT_INDEX_FILE"),
                exported.as_os_str().to_os_string(),
            ));
        }
        let big_file_threshold = match facts.bytes("core.bigFileThreshold") {
            Some(value) => unsigned_of("core.bigfilethreshold", value).map_err(Error::message)?,
            None => 512 << 20,
        };
        Ok(Converter {
            repo: self,
            attributes,
            drivers,
            autocrlf,
            eol_crlf,
            safecrlf_dies,
            environment,
            processes: HashMap::new(),
            errors: Errors::default(),
            big_file_threshold,
        })
    }

    /// The drivers of `filter.<name>.*`, as `read_convert_config` reads
    /// them: any variable makes a driver, the last value of each counts,
    /// and a command without a value stops the command.
    fn filter_drivers(&self) -> Result<HashMap<Vec<u8>, Rc<Driver>>> {
        let mut drivers: HashMap<Vec<u8>, Driver> = HashMap::new();
        for (key, value) in self.facts().subsection_entries("filter") {
            let dot = key
                .iter()
                .rposition(|byte| *byte == b'.')
                .expect("a subsection and a variable");
            let (name, variable) = (&key[..dot], &key[dot + 1..]);
            let driver = drivers.entry(name.to_vec()).or_insert_with(|| Driver {
                name: name.to_vec(),
                ..Driver::default()
            });
            let shown = || format!("filter.{}", String::from_utf8_lossy(key));
            let command = || match value {
                Some(value) => Ok(Some(value.to_vec())),
                None => failed(format!("missing value for '{}'", shown())),
            };
            match variable {
                b"smudge" => driver.smudge = command()?,
                b"clean" => driver.clean = command()?,
                b"process" => driver.process = command()?,
                b"required" => match boolean_of(value) {
                    Some(required) => driver.required = required,
                    None => return bad_boolean(value, &shown()),
                },
                _ => {}
            }
        }
        Ok(drivers
            .into_iter()
            .map(|(name, driver)| (name, Rc::new(driver)))
            .collect())
    }

    /// The ids `git hash-object --filters -- <paths>` gives the files of
    /// the work tree at `paths`, in their order: of their content as the
    /// repository would store it, converted with the attributes of the
    /// work tree alone, as that command reads no index. A symbolic link is
    /// followed.
    pub(in crate::git) fn worktree_hashes(&self, paths: &[&[u8]]) -> Result<Vec<String>> {
        let mut converter = self.converter(None, None)?;
        let mut ids = Vec::with_capacity(paths.len());
        for path in paths {
            let shown = String::from_utf8_lossy(path);
            let id = match converter.indexed(path, None, false, false)? {
                Ok(id) => id,
                Err(Unindexed::Open(error)) => {
                    return failed(format!("could not open '{shown}' for reading: {error}"));
                }
                Err(Unindexed::Read(error)) => {
                    return failed(format!(
                        "read error while indexing {shown}: {error}\nUnable to hash {shown}"
                    ));
                }
                Err(Unindexed::Short) => {
                    return failed(format!(
                        "short read while indexing {shown}\nUnable to hash {shown}"
                    ));
                }
            };
            ids.push(id.to_hex().to_string());
        }
        Ok(ids)
    }

    /// What `git check-attr filter -- <path>` says of `path`, a path read
    /// from the root: the value, or `set`, `unset` or `unspecified`, with
    /// the attributes of the index file `git` reads.
    pub(in crate::git) fn filter_attribute(&self, path: &str) -> Result<String> {
        let outside = || {
            failed(format!(
                "'{path}' is outside repository at '{}'",
                self.root.display()
            ))
        };
        let given = Path::new(path);
        let relative = match given.is_absolute() {
            true => match given.strip_prefix(&self.root) {
                Ok(inside) => inside.to_string_lossy().into_owned(),
                Err(_) => return outside(),
            },
            false => path.to_owned(),
        };
        let Some(normalized) = super::pathspec::normalized(relative.as_bytes()) else {
            return outside();
        };
        let mut attributes = self.attributes(&self.index_path())?;
        Ok(match attributes.of(&normalized, &[b"filter"])?.remove(0) {
            Value::Set => "set".to_owned(),
            Value::Unset => "unset".to_owned(),
            Value::Unspecified => "unspecified".to_owned(),
            Value::Text(text) => String::from_utf8_lossy(&text).into_owned(),
        })
    }
}

/// `same_utf_encoding` against Git's default, UTF-8.
fn is_utf8_name(name: &[u8]) -> bool {
    let Some(rest) = name
        .get(..3)
        .filter(|start| start.eq_ignore_ascii_case(b"utf"))
        .map(|_| &name[3..])
    else {
        return false;
    };
    let rest = rest.strip_prefix(b"-").unwrap_or(rest);
    rest == b"8"
}

impl Converter<'_> {
    /// `convert_attrs`.
    fn conversion(&mut self, path: &[u8]) -> Result<Conversion> {
        let names: [&[u8]; 6] = [
            b"crlf",
            b"ident",
            b"filter",
            b"eol",
            b"text",
            b"working-tree-encoding",
        ];
        let values = self.attributes.of(path, &names)?;
        let check_crlf = |value: &Value| match value {
            Value::Set => CrlfAction::Text,
            Value::Unset => CrlfAction::Binary,
            Value::Text(text) if text == b"input" => CrlfAction::TextInput,
            Value::Text(text) if text == b"auto" => CrlfAction::Auto,
            _ => CrlfAction::Undefined,
        };
        let mut crlf = check_crlf(&values[4]);
        if crlf == CrlfAction::Undefined {
            crlf = check_crlf(&values[0]);
        }
        let ident = values[1] == Value::Set;
        let driver = match &values[2] {
            Value::Text(name) => self.drivers.get(name).cloned(),
            _ => None,
        };
        if crlf != CrlfAction::Binary {
            let eol = match &values[3] {
                Value::Text(text) if text == b"lf" => Some(false),
                Value::Text(text) if text == b"crlf" => Some(true),
                _ => None,
            };
            crlf = match (crlf, eol) {
                (CrlfAction::Auto, Some(false)) => CrlfAction::AutoInput,
                (CrlfAction::Auto, Some(true)) => CrlfAction::AutoCrlf,
                (_, Some(false)) => CrlfAction::TextInput,
                (_, Some(true)) => CrlfAction::TextCrlf,
                (crlf, None) => crlf,
            };
        }
        match &values[5] {
            Value::Unspecified => {}
            Value::Text(name) if name.is_empty() || is_utf8_name(name) => {}
            Value::Set | Value::Unset => {
                return failed("true/false are no valid working-tree-encodings");
            }
            Value::Text(name) => {
                return unsupported(format!(
                    "the attribute working-tree-encoding={} of {}, a conversion between \
                     encodings that `git` makes with the converter of the system",
                    String::from_utf8_lossy(name),
                    String::from_utf8_lossy(path)
                ));
            }
        }
        if crlf == CrlfAction::Text {
            crlf = match self.text_eol_is_crlf() {
                true => CrlfAction::TextCrlf,
                false => CrlfAction::TextInput,
            };
        }
        if crlf == CrlfAction::Undefined {
            crlf = match self.autocrlf {
                AutoCrlf::False => CrlfAction::Binary,
                AutoCrlf::True => CrlfAction::AutoCrlf,
                AutoCrlf::Input => CrlfAction::AutoInput,
            };
        }
        Ok(Conversion {
            crlf,
            ident,
            driver,
        })
    }

    /// `text_eol_is_crlf`.
    fn text_eol_is_crlf(&self) -> bool {
        match self.autocrlf {
            AutoCrlf::True => true,
            AutoCrlf::Input => false,
            AutoCrlf::False => self.eol_crlf,
        }
    }

    /// `output_eol`: whether the work tree gets CRLF.
    fn output_crlf(&self, crlf: CrlfAction) -> bool {
        match crlf {
            CrlfAction::Binary | CrlfAction::TextInput | CrlfAction::AutoInput => false,
            CrlfAction::TextCrlf | CrlfAction::Undefined | CrlfAction::AutoCrlf => true,
            CrlfAction::Text | CrlfAction::Auto => self.text_eol_is_crlf(),
        }
    }

    /// `will_convert_lf_to_crlf`.
    fn will_convert_lf_to_crlf(&self, stats: &Stats, crlf: CrlfAction) -> bool {
        if !self.output_crlf(crlf) || stats.lonelf == 0 {
            return false;
        }
        if crlf.is_auto() && (stats.lonecr > 0 || stats.crlf > 0 || is_binary(stats)) {
            return false;
        }
        true
    }

    /// `has_crlf_in_index`: whether the index's blob of `path`, at stage
    /// 0 or else 2, is text with CRLF line ends.
    fn has_crlf_in_index(&self, path: &[u8]) -> Result<bool> {
        use gix::index::entry::Stage;
        let Some(index) = self.attributes.index() else {
            return Ok(false);
        };
        let name = gix::bstr::BStr::new(path);
        let found = index
            .entry_by_path_and_stage(name, Stage::Unconflicted)
            .or_else(|| index.entry_by_path_and_stage(name, Stage::Ours));
        let Some(entry) = found else {
            return Ok(false);
        };
        let Some(header) = self.repo.header(entry.id)? else {
            return Ok(false);
        };
        if header.kind() != gix::object::Kind::Blob {
            return Ok(false);
        }
        let data = self.repo.read(entry.id)?.1;
        if !data.contains(&b'\r') {
            return Ok(false);
        }
        let stats = gather_stats(&data);
        Ok(!is_binary(&stats) && stats.crlf > 0)
    }

    /// `crlf_to_git`; `dies` where `core.safecrlf=true` stops a conversion
    /// that would not come back the same.
    fn crlf_to_git(
        &self,
        path: &[u8],
        src: Vec<u8>,
        crlf: CrlfAction,
        dies: bool,
    ) -> Result<Vec<u8>> {
        if crlf == CrlfAction::Binary || src.is_empty() {
            return Ok(src);
        }
        let stats = gather_stats(&src);
        let mut convert = stats.crlf > 0;
        if crlf.is_auto() {
            if is_binary(&stats) {
                return Ok(src);
            }
            // Asked of the index only where it could matter.
            if convert && self.has_crlf_in_index(path)? {
                convert = false;
            }
        }
        if dies {
            let mut after = stats;
            if convert {
                after.lonelf += after.crlf;
                after.crlf = 0;
            }
            if self.will_convert_lf_to_crlf(&after, crlf) {
                after.crlf += after.lonelf;
                after.lonelf = 0;
            }
            let shown = String::from_utf8_lossy(path);
            if stats.crlf > 0 && after.crlf == 0 {
                return failed(format!("CRLF would be replaced by LF in {shown}"));
            }
            if stats.lonelf > 0 && after.lonelf == 0 {
                return failed(format!("LF would be replaced by CRLF in {shown}"));
            }
        }
        if !convert {
            return Ok(src);
        }
        let mut out = Vec::with_capacity(src.len());
        if crlf.is_auto() {
            out.extend(src.iter().copied().filter(|byte| *byte != b'\r'));
        } else {
            for (at, byte) in src.iter().enumerate() {
                if !(*byte == b'\r' && src.get(at + 1) == Some(&b'\n')) {
                    out.push(*byte);
                }
            }
        }
        Ok(out)
    }

    /// `crlf_to_worktree`.
    fn crlf_to_worktree(&self, src: Vec<u8>, crlf: CrlfAction) -> Vec<u8> {
        if src.is_empty() || !self.output_crlf(crlf) {
            return src;
        }
        let stats = gather_stats(&src);
        if !self.will_convert_lf_to_crlf(&stats, crlf) {
            return src;
        }
        let mut out = Vec::with_capacity(src.len() + stats.lonelf);
        for (at, byte) in src.iter().enumerate() {
            if *byte == b'\n' && (at == 0 || src[at - 1] != b'\r') {
                out.push(b'\r');
            }
            out.push(*byte);
        }
        out
    }

    /// Reads the attribute files of directories as `git add` does, which
    /// changes the index it reads them from where the work tree has none:
    /// see [`Attributes::stack`].
    pub(super) fn stack_attributes(&mut self) {
        self.attributes.stack();
    }

    /// The command took the attribute file `name` out of the index.
    pub(super) fn forget_attributes_file(&mut self, name: &[u8]) {
        self.attributes.forget(name);
    }

    /// The content of the work tree's file `path` as the repository
    /// stores it: `convert_to_git`, with the check of `core.safecrlf`
    /// where `checked`, as `git add` makes it and `git hash-object`
    /// does not.
    pub(in crate::git) fn cleaned(
        &mut self,
        path: &[u8],
        content: Vec<u8>,
        checked: bool,
    ) -> Result<Vec<u8>> {
        let conversion = self.conversion(path)?;
        self.cleaned_as(path, content, checked, &conversion)
    }

    fn cleaned_as(
        &mut self,
        path: &[u8],
        content: Vec<u8>,
        checked: bool,
        conversion: &Conversion,
    ) -> Result<Vec<u8>> {
        let mut data = content;
        if let Some(driver) = &conversion.driver {
            match self.apply_filter(path, Source::Bytes(&data), driver, Capability::Clean, None)? {
                Some(filtered) => data = filtered,
                None if driver.required => {
                    return failed(self.errors.with(format!(
                        "{}: clean filter '{}' failed",
                        String::from_utf8_lossy(path),
                        String::from_utf8_lossy(&driver.name)
                    )));
                }
                None => {}
            }
        }
        let dies = checked && self.safecrlf_dies;
        let converted = self.crlf_to_git(path, data, conversion.crlf, dies)?;
        Ok(ident_to_git(converted, conversion.ident))
    }

    /// `index_fd` of the regular file of the work tree at `path`: the ID
    /// of its content as the repository stores it, written as an object
    /// where `write`, with the check of `core.safecrlf` where `checked`.
    /// `size` is the size the file was found with, or `None` for the size
    /// of the file opened. Its content goes to a required clean filter as
    /// it is read; a file larger than `core.bigFileThreshold` that nothing
    /// converts is hashed, and written, as it is read; any other is read
    /// whole, `size` bytes of it, as `git` reads them.
    pub(super) fn indexed(
        &mut self,
        path: &[u8],
        size: Option<u64>,
        checked: bool,
        write: bool,
    ) -> Result<std::result::Result<gix::ObjectId, Unindexed>> {
        let file = in_tree(&self.repo.root, path)?;
        let opened = match std::fs::File::open(&file) {
            Ok(opened) => opened,
            Err(error) => return Ok(Err(Unindexed::Open(error))),
        };
        let size = match size {
            Some(size) => size,
            None => match opened.metadata() {
                Ok(metadata) => metadata.len(),
                Err(error) => return Ok(Err(Unindexed::Read(error))),
            },
        };
        let conversion = self.conversion(path)?;
        // `would_convert_to_git_filter_fd`, `convert_to_git_filter_fd`.
        if let Some(driver) = conversion.driver.clone().filter(|driver| driver.required) {
            let filtered = self.apply_filter(
                path,
                Source::File(&opened),
                &driver,
                Capability::Clean,
                None,
            )?;
            let Some(filtered) = filtered else {
                return failed(self.errors.with(format!(
                    "{}: clean filter '{}' failed",
                    String::from_utf8_lossy(path),
                    String::from_utf8_lossy(&driver.name)
                )));
            };
            let dies = checked && self.safecrlf_dies;
            let converted = self.crlf_to_git(path, filtered, conversion.crlf, dies)?;
            let stored = ident_to_git(converted, conversion.ident);
            return self.stored(&stored, write).map(Ok);
        }
        let converts = conversion.driver.is_some()
            || conversion.crlf != CrlfAction::Binary
            || conversion.ident;
        if size <= self.big_file_threshold || converts {
            let content = match read_exactly(&opened, size) {
                Ok(content) => content,
                Err(unindexed) => return Ok(Err(unindexed)),
            };
            let stored = self.cleaned_as(path, content, checked, &conversion)?;
            return self.stored(&stored, write).map(Ok);
        }
        let hash = self.repo.inner.object_hash();
        let id = match hashed_as_read(&opened, size, hash)? {
            Ok(id) => id,
            Err(unindexed) => return Ok(Err(unindexed)),
        };
        drop(opened);
        match write {
            true => self.repo.write_streamed(&file, size, id),
            false => Ok(Ok(id)),
        }
    }

    /// The ID of the blob `stored`, written where `write`.
    fn stored(&self, stored: &[u8], write: bool) -> Result<gix::ObjectId> {
        let hash = self.repo.inner.object_hash();
        match write {
            true => {
                let id = self.repo.write_object("blob", stored)?;
                Ok(self.repo.id(&id).expect("an ID the library wrote"))
            }
            false => gix::objs::compute_hash(hash, gix::objs::Kind::Blob, stored).lib(),
        }
    }

    /// Whether the blob of `size` bytes for the work tree's file `path`
    /// is larger than `core.bigFileThreshold` and goes there as it is
    /// stored: `git` streams it through its null filter
    /// (`get_stream_filter_ca`), with no `$Id$` to expand and no line ends
    /// to convert.
    pub(in crate::git) fn written_as_read(&mut self, path: &[u8], size: u64) -> Result<bool> {
        if size <= self.big_file_threshold {
            return Ok(false);
        }
        let conversion = self.conversion(path)?;
        let converts = conversion.ident || self.output_crlf(conversion.crlf);
        Ok(conversion.streamable() && !converts)
    }

    /// The content `blob` of the entry `id` for the work tree's file
    /// `path`, as `git checkout-index` writes it. What needs no driver and
    /// no guess at its line ends `git` streams as it reads the blob
    /// (`classify_conv_attrs`): `$Id$` names the entry, and a required
    /// driver without commands is not run. The rest it converts in memory
    /// (`convert_to_working_tree`), where `$Id$` names the content read.
    pub(in crate::git) fn smudged(
        &mut self,
        path: &[u8],
        blob: Vec<u8>,
        id: &gix::oid,
    ) -> Result<Vec<u8>> {
        let conversion = self.conversion(path)?;
        if conversion.streamable() {
            let data = match conversion.ident {
                true => ident_streamed(&blob, &id.to_hex().to_string()),
                false => blob,
            };
            return Ok(self.crlf_to_worktree(data, conversion.crlf));
        }
        let hash = self.repo.inner.object_hash();
        let read = gix::objs::compute_hash(hash, gix::objs::Kind::Blob, &blob).lib()?;
        let mut data = ident_to_worktree(blob, conversion.ident, &read.to_hex().to_string());
        data = self.crlf_to_worktree(data, conversion.crlf);
        let hex = id.to_hex().to_string();
        if let Some(driver) = &conversion.driver {
            match self.apply_filter(
                path,
                Source::Bytes(&data),
                driver,
                Capability::Smudge,
                Some(&hex),
            )? {
                Some(filtered) => data = filtered,
                None if driver.required => {
                    return failed(self.errors.with(format!(
                        "{}: smudge filter {} failed",
                        String::from_utf8_lossy(path),
                        String::from_utf8_lossy(&driver.name)
                    )));
                }
                None => {}
            }
        }
        Ok(data)
    }

    /// `apply_filter`: the output of the driver, or `None` where it has no
    /// command for `wanted` or failed.
    fn apply_filter(
        &mut self,
        path: &[u8],
        src: Source<'_>,
        driver: &Driver,
        wanted: Capability,
        blob: Option<&str>,
    ) -> Result<Option<Vec<u8>>> {
        let single = match wanted {
            Capability::Clean if driver.process.is_none() => driver.clean.as_deref(),
            Capability::Smudge if driver.process.is_none() => driver.smudge.as_deref(),
            _ => None,
        };
        if let Some(command) = single.filter(|command| !command.is_empty()) {
            return Ok(self.single_file(path, src, command));
        }
        match driver.process.as_deref() {
            Some(process) if !process.is_empty() => {
                self.multi_file(path, src, process, wanted, blob)
            }
            _ => Ok(None),
        }
    }

    /// A child process for `command` as `git` starts one: with the shell
    /// where the command has a character the shell reads, else the program
    /// itself; at the root, with what `git` adds to the environment.
    fn command(&self, command: &[u8]) -> Command {
        let text = os_text(command);
        let mut child = match command.iter().any(|byte| SHELL_SPECIAL.contains(byte)) {
            true => {
                let mut child = Command::new(if cfg!(unix) { "/bin/sh" } else { "sh" });
                child.arg("-c").arg(&text).arg(&text);
                child
            }
            // A relative path is found from the root, where it runs.
            false if command.contains(&b'/') && Path::new(&text).is_relative() => {
                Command::new(self.repo.root.join(&text))
            }
            false => Command::new(&text),
        };
        crate::process::with_git_environment(&mut child);
        child
            .current_dir(&self.repo.root)
            .envs(self.environment.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        child
    }

    /// `apply_single_file_filter`: the output of a filter that exited
    /// with success; a filter that stops reading its input early is no
    /// failure.
    fn single_file(&mut self, path: &[u8], src: Source<'_>, command: &[u8]) -> Option<Vec<u8>> {
        let mut child = self.command(&expanded(command, path)).spawn().ok()?;
        let errors = self.errors.drain(child.stderr.take());
        let mut stdin = child.stdin.take().expect("piped");
        let mut stdout = child.stdout.take().expect("piped");
        let (fed, output) = std::thread::scope(|scope| {
            let feeder = scope.spawn(move || {
                let fed = match src {
                    Source::Bytes(bytes) => stdin.write_all(bytes),
                    Source::File(mut file) => std::io::copy(&mut file, &mut stdin).map(|_| ()),
                };
                match fed {
                    Ok(()) => true,
                    Err(error) => error.kind() == std::io::ErrorKind::BrokenPipe,
                }
            });
            let mut output = Vec::new();
            let read = stdout.read_to_end(&mut output).map(|_| output);
            (feeder.join().unwrap_or(false), read)
        });
        let status = child.wait();
        if let Some(errors) = errors {
            let _ = errors.join();
        }
        let output = output.ok()?;
        (fed && status.is_ok_and(|status| status.success())).then_some(output)
    }

    /// `apply_multi_file_filter`.
    fn multi_file(
        &mut self,
        path: &[u8],
        src: Source<'_>,
        command: &[u8],
        wanted: Capability,
        blob: Option<&str>,
    ) -> Result<Option<Vec<u8>>> {
        if !self.processes.contains_key(command) {
            let Some(running) = self.start_process(command)? else {
                return Ok(None);
            };
            self.processes.insert(command.to_vec(), running);
        }
        let running = self.processes.get_mut(command).expect("started above");
        if running.capabilities & wanted as u8 == 0 {
            return Ok(None);
        }
        let mut status = Vec::new();
        let exchanged = exchange(running, path, src, wanted, blob, &mut status);
        match exchanged {
            Ok(Some(content)) => return Ok(Some(content)),
            // `handle_filter_error`: a failure of the one file.
            Ok(None) if status.as_slice() == b"error" => return Ok(None),
            Ok(None) if status.as_slice() == b"abort" => {
                running.capabilities &= !(wanted as u8);
                return Ok(None);
            }
            Ok(None) | Err(_) => {}
        }
        if let Some(running) = self.processes.remove(command) {
            running.stop();
        }
        exchanged.map(|_| None)
    }

    /// `subprocess_start` with the handshake of `git-filter`: `None` where
    /// the process could not be started or refused the handshake.
    fn start_process(&mut self, command: &[u8]) -> Result<Option<Running>> {
        let Ok(mut child) = self.command(command).spawn() else {
            return Ok(None);
        };
        let errors = self.errors.drain(child.stderr.take());
        let mut input = child.stdin.take().expect("piped");
        let mut output = BufReader::new(child.stdout.take().expect("piped"));
        let agreed = handshake(&mut input, &mut output, command);
        let mut running = Running {
            child,
            input: Some(input),
            output: Some(output),
            errors,
            capabilities: 0,
        };
        match agreed {
            Ok(Some(capabilities)) => {
                running.capabilities = capabilities;
                Ok(Some(running))
            }
            Ok(None) => {
                running.stop();
                Ok(None)
            }
            Err(error) => {
                running.stop();
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file holds fewer bytes than its size said where it shrank since it
    /// was found: `git` reports a short read rather than index what is
    /// there, and the program writes no object of it.
    #[test]
    fn a_file_shorter_than_its_size_is_a_short_read() {
        use crate::git::GitRepo;
        use crate::git::library::Purpose;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        GitRepo::init_with_ref_files(root);
        let path = root.join("file.txt");
        std::fs::write(&path, b"content\n").unwrap();
        let open = || std::fs::File::open(&path).unwrap();
        assert!(matches!(read_exactly(&open(), 20), Err(Unindexed::Short)));
        assert_eq!(read_exactly(&open(), 4).unwrap(), b"cont");
        let sha1 = gix::hash::Kind::Sha1;
        let short = hashed_as_read(&open(), 20, sha1).unwrap();
        assert!(matches!(short, Err(Unindexed::Short)));
        let id = hashed_as_read(&open(), 8, sha1).unwrap().unwrap();
        let blob = gix::objs::Kind::Blob;
        assert_eq!(
            id,
            gix::objs::compute_hash(sha1, blob, b"content\n").unwrap()
        );

        let repo = Repo::open(root, Purpose::Unreplaced).unwrap();
        let objects = root.join(".git/objects");
        let count = || walkdir_count(&objects);
        let before = count();
        let other = gix::objs::compute_hash(sha1, blob, b"other").unwrap();
        let written = repo.write_streamed(&path, 20, other).unwrap();
        assert!(matches!(written, Err(Unindexed::Short)));
        assert_eq!(count(), before);
        let written = repo.write_streamed(&path, 8, id).unwrap().unwrap();
        assert_eq!(written, id);
        assert_eq!(count(), before + 1);
    }

    /// The files below `directory`, in any depth.
    fn walkdir_count(directory: &Path) -> usize {
        std::fs::read_dir(directory)
            .unwrap()
            .flatten()
            .map(|entry| match entry.file_type().unwrap().is_dir() {
                true => walkdir_count(&entry.path()),
                false => 1,
            })
            .sum()
    }

    #[test]
    fn idents_are_collapsed_and_expanded_as_git_does() {
        assert_eq!(count_ident(b"$Id$ and $Id: abc $\n$Id: x\n$"), 2);
        assert_eq!(ident_to_git(b"a $Id: 123 $ b".to_vec(), true), b"a $Id$ b");
        assert_eq!(
            ident_to_git(b"a $Id: 1\n2 $ b".to_vec(), true),
            b"a $Id: 1\n2 $ b"
        );
        let id = "1234";
        assert_eq!(
            ident_to_worktree(b"$Id$".to_vec(), true, id),
            b"$Id: 1234 $"
        );
        assert_eq!(
            ident_to_worktree(b"$Id: old $".to_vec(), true, id),
            b"$Id: 1234 $"
        );
        // An id of another system, with spaces inside, stays.
        assert_eq!(
            ident_to_worktree(b"$Id: a b c $".to_vec(), true, id),
            b"$Id: a b c $"
        );
    }

    #[test]
    fn commands_are_expanded_and_quoted_as_git_does() {
        assert_eq!(expanded(b"cat %f %% %x", b"it's"), b"cat 'it'\\''s' % %x");
        assert_eq!(single_quoted(b"a!b"), b"'a'\\!'b'");
    }
}
