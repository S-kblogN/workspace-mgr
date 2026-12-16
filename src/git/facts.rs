//! The configuration of a repository as the Git library reads it: the
//! files of the system, of the user and of the repository, what they
//! include, and what the environment adds. Everything here is derived from
//! that one reading; `git` is never asked.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

struct Entry {
    /// Whether the entry stands in a file of the repository itself.
    local: bool,
    /// Whether the entry stands in the configuration file of the
    /// repository itself and not in a file that one includes.
    own: bool,
    /// Section and variable in lower case, the subsection as it is.
    key: Vec<u8>,
    /// `None` for a key that stands without `=`.
    value: Option<Vec<u8>>,
}

pub(super) struct Facts {
    entries: Vec<Entry>,
}

/// `strtoimax` or `strtoumax` of `text` in base 0, as `git` reads a
/// number: the value and the bytes after its digits, `Err(true)` for a
/// value out of the range of 64 bits (`ERANGE`), `Err(false)` for no
/// digits at all.
fn number_of(text: &[u8], signed: bool) -> std::result::Result<(i128, &[u8]), bool> {
    let mut at = 0;
    while at < text.len() && matches!(text[at], b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        at += 1;
    }
    let negative = text.get(at) == Some(&b'-');
    if matches!(text.get(at), Some(b'-' | b'+')) {
        at += 1;
    }
    let hex_digit = |byte: Option<&u8>| byte.is_some_and(u8::is_ascii_hexdigit);
    let (base, start) = match (text.get(at), text.get(at + 1)) {
        (Some(b'0'), Some(b'x' | b'X')) if hex_digit(text.get(at + 2)) => (16, at + 2),
        (Some(b'0'), _) => (8, at),
        _ => (10, at),
    };
    let mut value: i128 = 0;
    let mut end = start;
    while let Some(digit) = text
        .get(end)
        .and_then(|byte| (*byte as char).to_digit(base))
    {
        value = (value * i128::from(base) + i128::from(digit)).min(i128::from(u64::MAX) + 1);
        end += 1;
    }
    if end == start {
        return Err(false);
    }
    let value = if negative { -value } else { value };
    let fits = match signed {
        true => i64::try_from(value).is_ok(),
        // `strtoumax` takes a minus as the negation of what it read.
        false => value.unsigned_abs() <= u128::from(u64::MAX),
    };
    if !fits {
        return Err(true);
    }
    Ok((value, &text[end..]))
}

/// `get_unit_factor`: 1, or the factor of the unit `k`, `m` or `g`.
fn unit_factor(rest: &[u8]) -> Option<i128> {
    match rest.to_ascii_lowercase().as_slice() {
        b"" => Some(1),
        b"k" => Some(1 << 10),
        b"m" => Some(1 << 20),
        b"g" => Some(1 << 30),
        _ => None,
    }
}

/// What `git` makes of the value of an integer setting (`git_config_int`):
/// a number of the range of an `int`, in any base `strtoimax` reads (`0x`
/// hexadecimal, a leading `0` octal), with a unit `k`, `m` or `g`.
pub(super) fn integer_of(key: &str, value: Option<&[u8]>) -> std::result::Result<i64, String> {
    let bytes = value.unwrap_or_default();
    let text = String::from_utf8_lossy(bytes);
    let bad =
        |reason: &str| format!("fatal: bad numeric config value '{text}' for '{key}': {reason}");
    let (number, rest) = match number_of(bytes, true) {
        Ok(read) => read,
        Err(true) => return Err(bad("out of range")),
        Err(false) => return Err(bad("invalid unit")),
    };
    let factor = unit_factor(rest).ok_or_else(|| bad("invalid unit"))?;
    // `git_parse_signed`, with the bounds of an `int`.
    let max = i128::from(i32::MAX);
    if (number < 0 && (-max - 1) / factor > number) || (number > 0 && max / factor < number) {
        return Err(bad("out of range"));
    }
    Ok((number * factor) as i64)
}

/// What `git` makes of the value of an unsigned setting
/// (`git_config_ulong`): as [`integer_of`], without a minus anywhere, up
/// to the largest `unsigned long`.
pub(super) fn unsigned_of(key: &str, value: Option<&[u8]>) -> std::result::Result<u64, String> {
    let bytes = value.unwrap_or_default();
    let text = String::from_utf8_lossy(bytes);
    let bad =
        |reason: &str| format!("fatal: bad numeric config value '{text}' for '{key}': {reason}");
    if bytes.contains(&b'-') {
        return Err(bad("invalid unit"));
    }
    let (number, rest) = match number_of(bytes, false) {
        Ok(read) => read,
        Err(true) => return Err(bad("out of range")),
        Err(false) => return Err(bad("invalid unit")),
    };
    let factor = unit_factor(rest).ok_or_else(|| bad("invalid unit"))?;
    u64::try_from(number * factor).map_err(|_| bad("out of range"))
}

/// What `git` makes of a boolean value; `None` for one it refuses.
pub(super) fn boolean_of(value: Option<&[u8]>) -> Option<bool> {
    let Some(value) = value else {
        return Some(true);
    };
    let is = |word: &str| value.eq_ignore_ascii_case(word.as_bytes());
    if is("true") || is("yes") || is("on") {
        return Some(true);
    }
    if is("false") || is("no") || is("off") || value.is_empty() {
        return Some(false);
    }
    // A number, with an optional unit, is true unless it is zero.
    let text = std::str::from_utf8(value).ok()?;
    let digits = text.trim_end_matches(['k', 'K', 'm', 'M', 'g', 'G']);
    if text.len() - digits.len() > 1 {
        return None;
    }
    digits.parse::<i64>().ok().map(|number| number != 0)
}

/// `url` with the longest prefix a rule names replaced by the base of the
/// rule, once; `None` when no rule matches. Of two rules with prefixes of
/// one length the first wins.
/// An empty prefix matches every URL, as in `git`.
fn alias(url: &str, rules: &[(String, String)]) -> Option<String> {
    let mut best: Option<&(String, String)> = None;
    for rule in rules {
        if url.starts_with(rule.0.as_str()) && best.is_none_or(|best| best.0.len() < rule.0.len()) {
            best = Some(rule);
        }
    }
    best.map(|(prefix, base)| format!("{base}{}", &url[prefix.len()..]))
}

/// The key as the entries spell it: section and variable in lower case,
/// the subsection as it is. `None` for a key `git config` refuses.
fn canonical(key: &str) -> Option<Vec<u8>> {
    let (first, last) = (key.find('.')?, key.rfind('.')?);
    let (section, variable) = (&key[..first], &key[last + 1..]);
    let word = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    if !word(section) || !word(variable) || !variable.as_bytes()[0].is_ascii_alphabetic() {
        return None;
    }
    let mut canonical = section.to_ascii_lowercase().into_bytes();
    canonical.extend_from_slice(&key.as_bytes()[first..=last]);
    canonical.extend_from_slice(variable.to_ascii_lowercase().as_bytes());
    Some(canonical)
}

/// A refusal of a setup that `git` reads otherwise than this program could.
fn refusal(setup: impl std::fmt::Display) -> String {
    format!(
        "{}{setup}; workspace-mgr reads Git repositories in-process and does not handle this",
        super::library::UNSUPPORTED
    )
}

/// The bytes of a configured value as a path, as `git` hands them to the
/// system.
#[cfg(unix)]
fn value_path(bytes: &[u8]) -> std::result::Result<PathBuf, String> {
    use std::os::unix::ffi::OsStrExt;
    Ok(Path::new(OsStr::from_bytes(bytes)).to_path_buf())
}

#[cfg(not(unix))]
fn value_path(bytes: &[u8]) -> std::result::Result<PathBuf, String> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok(PathBuf::from(text)),
        Err(_) => Err(refusal("a configured path that is not UTF-8")),
    }
}

/// A configured path with a leading `~` replaced by the home of the user,
/// as `git` reads a path value: where `HOME` is not set `git` stops, and an
/// empty one is joined as it is. A path in the home of another user
/// (`~name`) or below the installation of `git` (`%(prefix)/`), which `git`
/// finds from the system, is refused, and so is `:(optional)`, which only
/// some releases of `git` read.
fn expanded(value: &[u8], home: Option<&OsStr>) -> std::result::Result<PathBuf, String> {
    let shown = String::from_utf8_lossy(value);
    if value.starts_with(b"%(prefix)/") || value.starts_with(b":(optional)") {
        return Err(refusal(format!("the configured path {shown:?}")));
    }
    let Some(rest) = value.strip_prefix(b"~") else {
        return value_path(value);
    };
    if !rest.is_empty() && !rest.starts_with(b"/") {
        return Err(refusal(format!(
            "the configured path {shown:?} in the home of another user"
        )));
    }
    let Some(home) = home else {
        return Err(format!("failed to expand user dir in: '{shown}'"));
    };
    let mut expanded = home.to_owned();
    expanded.push(value_path(rest)?);
    Ok(PathBuf::from(expanded))
}

/// `joined` without one leading `./` and the slashes after it, as `git`
/// cleans a name it builds.
#[cfg(unix)]
fn cleaned(joined: std::ffi::OsString) -> std::ffi::OsString {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    match joined.as_bytes().strip_prefix(b"./") {
        Some(rest) => {
            let start = rest.iter().position(|byte| *byte != b'/');
            std::ffi::OsString::from_vec(rest[start.unwrap_or(rest.len())..].to_vec())
        }
        None => joined,
    }
}

#[cfg(not(unix))]
fn cleaned(joined: std::ffi::OsString) -> std::ffi::OsString {
    match joined.to_str().and_then(|text| text.strip_prefix("./")) {
        Some(rest) => rest.trim_start_matches('/').into(),
        None => joined,
    }
}

impl Facts {
    /// Every value of the configuration the library loaded for `repo`, in
    /// the order in which the files are read.
    pub(super) fn of(repo: &gix::Repository) -> Self {
        use gix::config::Source;

        let snapshot = repo.config_snapshot();
        let mut entries = Vec::new();
        for section in snapshot.plumbing().sections() {
            let header = section.header();
            let mut prefix = header.name().to_ascii_lowercase();
            prefix.push(b'.');
            if let Some(subsection) = header.subsection_name() {
                prefix.extend_from_slice(subsection);
                prefix.push(b'.');
            }
            let meta = section.meta();
            let local = matches!(meta.source, Source::Local | Source::Worktree);
            let own = meta.source == Source::Local && meta.level == 0;
            let mut seen: Vec<String> = Vec::new();
            for name in section.value_names() {
                let lower = name.to_ascii_lowercase();
                if seen.contains(&lower) {
                    continue;
                }
                let mut key = prefix.clone();
                key.extend_from_slice(lower.as_bytes());
                let mut values: Vec<Option<Vec<u8>>> = section
                    .values(&name)
                    .into_iter()
                    .map(|value| Some(value.to_vec()))
                    .collect();
                // A name without `=` has no value, which is not an empty
                // one: `git` reads it as true.
                if section.value_implicit(&name) == Some(None) {
                    values.pop();
                    values.push(None);
                }
                for value in values {
                    entries.push(Entry {
                        local,
                        own,
                        key: key.clone(),
                        value,
                    });
                }
                seen.push(lower);
            }
        }
        Self { entries }
    }

    /// Every value of `key` in the order they were read. The key is spelt
    /// as the entries spell it.
    fn all<'a>(&'a self, key: &str) -> impl Iterator<Item = Option<&'a [u8]>> + 'a {
        let key = key.as_bytes().to_vec();
        self.entries
            .iter()
            .filter(move |entry| entry.key == key)
            .map(|entry| entry.value.as_deref())
    }

    /// The value in force for `key`; the inner `None` is a key without a
    /// value.
    fn last(&self, key: &str) -> Option<Option<&[u8]>> {
        self.all(key).last()
    }

    /// The value in force for `key`, which is spelt as a user spells it.
    /// The outer `None` is a key that is no key at all.
    fn found(&self, key: &str) -> Option<Option<Option<&[u8]>>> {
        let key = canonical(key)?;
        let matching = self.entries.iter().filter(|entry| entry.key == key);
        Some(matching.map(|entry| entry.value.as_deref()).next_back())
    }

    /// The value of `key`, which is spelt as a user spells it, as it is
    /// stored: `None` for a key that is not set or a name that is no key,
    /// `Some(None)` for a key without a value.
    pub(super) fn bytes(&self, key: &str) -> Option<Option<&[u8]>> {
        self.found(key).flatten()
    }

    /// Every value of `key`, which is spelt as a user spells it, in the
    /// order they were read; the inner `None` is a key without a value.
    pub(super) fn every(&self, key: &str) -> Vec<Option<&[u8]>> {
        match canonical(key) {
            Some(key) => self
                .entries
                .iter()
                .filter(|entry| entry.key == key)
                .map(|entry| entry.value.as_deref())
                .collect(),
            None => Vec::new(),
        }
    }

    /// Whether any variable of the subsection `subsection` of `section` is
    /// set.
    pub(super) fn has_subsection(&self, section: &str, subsection: &[u8]) -> bool {
        let mut prefix = section.to_ascii_lowercase().into_bytes();
        prefix.push(b'.');
        prefix.extend_from_slice(subsection);
        prefix.push(b'.');
        self.entries.iter().any(|entry| {
            entry
                .key
                .strip_prefix(prefix.as_slice())
                .is_some_and(|name| !name.is_empty() && !name.contains(&b'.'))
        })
    }

    /// The value of `key` as text; `Err` for a name that is no key.
    pub(super) fn text(&self, key: &str) -> std::result::Result<Option<String>, String> {
        let found = self.found(key).ok_or_else(|| invalid_key(key))?;
        Ok(found.map(|value| String::from_utf8_lossy(value.unwrap_or_default()).into_owned()))
    }

    /// The value of `key` as a boolean; `Err` for a value that is none.
    pub(super) fn boolean(&self, key: &str) -> std::result::Result<Option<bool>, String> {
        let Some(value) = self.found(key).ok_or_else(|| invalid_key(key))? else {
            return Ok(None);
        };
        match boolean_of(value) {
            Some(read) => Ok(Some(read)),
            None => Err(format!(
                "fatal: bad boolean config value '{}' for '{key}'",
                String::from_utf8_lossy(value.unwrap_or_default())
            )),
        }
    }

    /// The value of `key` as a number as `git_config_int` reads it, with a
    /// unit of `k`, `m` or `g`; `Err` for a value that is none.
    pub(super) fn integer(&self, key: &str) -> std::result::Result<Option<i64>, String> {
        let Some(value) = self.found(key).ok_or_else(|| invalid_key(key))? else {
            return Ok(None);
        };
        integer_of(key, value).map(Some)
    }

    /// The values of the keys `keys`, spelt as the entries spell them, in
    /// the order they were read, each with the place of its key in `keys`:
    /// for settings of which `git` takes one before another as it reads
    /// them.
    pub(super) fn interleaved(&self, keys: &[&str]) -> Vec<(usize, Option<&[u8]>)> {
        self.entries
            .iter()
            .filter_map(|entry| {
                let at = keys.iter().position(|key| key.as_bytes() == entry.key)?;
                Some((at, entry.value.as_deref()))
            })
            .collect()
    }

    /// The value of `key` in the configuration file of the repository
    /// itself, the files it includes and every other file left out, as a
    /// path as it stands: where and how the setup of `git` reads
    /// `core.worktree` of a Git directory, with no `~` expanded.
    pub(super) fn own_path(&self, key: &str) -> std::result::Result<Option<PathBuf>, String> {
        let canonical = canonical(key).ok_or_else(|| invalid_key(key))?;
        let own = self.entries.iter().filter(|entry| entry.own);
        let matching = own.filter(|entry| entry.key == canonical);
        match matching.map(|entry| entry.value.as_deref()).next_back() {
            None => Ok(None),
            Some(None) => Err(format!("fatal: missing value for '{key}'")),
            Some(Some(value)) => value_path(value).map(Some),
        }
    }
}

fn invalid_key(key: &str) -> String {
    format!("error: invalid key: {key}")
}

/// What an update of a ref depends on.
impl Facts {
    /// The local zone at this moment as `git` writes it, `+hhmm` or
    /// `-hhmm`; UTC where the zone of the machine cannot be told.
    pub(super) fn zone() -> String {
        Self::zone_of(jiff::Timestamp::now())
    }

    /// The local zone at `seconds` after the epoch, as [`Self::zone`].
    pub(super) fn zone_at(seconds: i64) -> String {
        Self::zone_of(
            jiff::Timestamp::from_second(seconds).unwrap_or_else(|_| jiff::Timestamp::now()),
        )
    }

    fn zone_of(moment: jiff::Timestamp) -> String {
        let seconds = jiff::tz::TimeZone::try_system()
            .map(|zone| zone.to_offset(moment).seconds())
            .unwrap_or(0);
        let (sign, minutes) = (if seconds < 0 { '-' } else { '+' }, seconds.abs() / 60);
        format!("{sign}{:02}{:02}", minutes / 60, minutes % 60)
    }

    /// The hook of this name that `git` would run for the checkout at
    /// `root`: an executable file in the hooks directory, or a hook the
    /// configuration defines for the event.
    pub(super) fn hook(&self, name: &str, root: &Path, common_dir: &Path) -> Option<String> {
        let configured = self.entries.iter().any(|entry| {
            entry.key.starts_with(b"hook.")
                && entry.key.ends_with(b".event")
                && entry.value.as_deref() == Some(name.as_bytes())
        });
        if configured {
            return Some(format!("a `hook.<name>.event = {name}` setting"));
        }
        let directory = match self.last("core.hookspath").flatten() {
            Some(value) => {
                let home = std::env::var_os("HOME");
                match expanded(value, home.as_deref()) {
                    Ok(path) => root.join(path),
                    // Where the directory cannot be told, a hook may be in it.
                    Err(error) => {
                        return Some(format!("a core.hooksPath that is not read: {error}"));
                    }
                }
            }
            None => common_dir.join("hooks"),
        };
        let file = directory.join(name);
        let found = std::fs::metadata(&file).ok()?;
        #[cfg(unix)]
        let runs = {
            use std::os::unix::fs::PermissionsExt;
            found.is_file() && found.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let runs = found.is_file();
        runs.then(|| file.display().to_string())
    }

    /// How long to wait for a lock, from a setting in milliseconds: a
    /// negative one waits without end, zero does not wait.
    /// A value `git` cannot read stops it, as it stops `git`.
    pub(super) fn lock_timeout(
        &self,
        key: &str,
        default: u64,
    ) -> std::result::Result<gix::lock::acquire::Fail, String> {
        use gix::lock::acquire::Fail;
        let configured = match self.last(key) {
            None => None,
            Some(value) => Some(integer_of(key, value)?),
        };
        let after = |milliseconds| {
            Fail::AfterDurationWithBackoff(std::time::Duration::from_millis(milliseconds))
        };
        Ok(match configured {
            None => after(default),
            Some(0) => Fail::Immediately,
            // Long enough to be without end for a command that a person
            // waits for.
            Some(milliseconds) if milliseconds < 0 => after(24 * 60 * 60 * 1000),
            Some(milliseconds) => after(milliseconds.unsigned_abs()),
        })
    }

    /// The variables set in `section`, which has no subsection, in lower
    /// case.
    pub(super) fn variables(&self, section: &str) -> Vec<String> {
        let prefix = format!("{section}.");
        let mut names = Vec::new();
        for entry in &self.entries {
            if let Some(name) = entry.key.strip_prefix(prefix.as_bytes())
                && !name.contains(&b'.')
            {
                names.push(String::from_utf8_lossy(name).into_owned());
            }
        }
        names
    }

    /// Every entry of a subsection of `section`, as `<subsection>.<variable>`
    /// with its value, in the order they were read; the inner `None` is a
    /// key without a value.
    pub(super) fn subsection_entries(&self, section: &str) -> Vec<(&[u8], Option<&[u8]>)> {
        let mut prefix = section.to_ascii_lowercase().into_bytes();
        prefix.push(b'.');
        self.entries
            .iter()
            .filter_map(|entry| {
                let rest = entry.key.strip_prefix(prefix.as_slice())?;
                rest.contains(&b'.')
                    .then_some((rest, entry.value.as_deref()))
            })
            .collect()
    }

    /// Whether any `submodule.<name>.ignore` is set.
    pub(super) fn has_submodule_ignore(&self) -> bool {
        self.entries.iter().any(|entry| {
            entry
                .key
                .strip_prefix(b"submodule.")
                .is_some_and(|rest| rest.ends_with(b".ignore") && rest.len() > b".ignore".len())
        })
    }

    /// The names of the remotes as `git remote` lists them: every
    /// `remote.<name>.<variable>` makes one, whatever the variable, but for
    /// a name that begins with `/`; in byte order, each once.
    pub(super) fn remote_names(&self) -> Vec<Vec<u8>> {
        let mut names = std::collections::BTreeSet::new();
        for entry in &self.entries {
            let Some(rest) = entry.key.strip_prefix(b"remote.") else {
                continue;
            };
            let Some(dot) = rest.iter().rposition(|byte| *byte == b'.') else {
                continue;
            };
            let name = &rest[..dot];
            if name.first() != Some(&b'/') {
                names.insert(name.to_vec());
            }
        }
        names.into_iter().collect()
    }

    /// Whether a remote of the configuration is a promisor, so that the
    /// repository may lack objects on purpose.
    pub(super) fn has_promisor(&self) -> bool {
        self.entries.iter().any(|entry| {
            entry.key == b"extensions.partialclone"
                || (entry.key.starts_with(b"remote.")
                    && (entry.key.ends_with(b".promisor")
                        || entry.key.ends_with(b".partialclonefilter")))
        })
    }
}

/// What `git` reads beside the ignore files themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct IgnoreSettings {
    /// `core.ignoreCase`.
    pub fold: bool,
    /// The exclude file of the user; read below the root when it is
    /// relative.
    pub global: Option<std::ffi::OsString>,
}

impl Facts {
    /// The settings of an ignore query, with `HOME` and `XDG_CONFIG_HOME`
    /// as the caller found them, read as `git` reads them: `git` stops at a
    /// value of `core.ignoreCase` that is no boolean, at
    /// `core.excludesFile` without a value and at one it cannot expand.
    pub(super) fn ignore_settings(
        &self,
        home: Option<&OsStr>,
        xdg: Option<&OsStr>,
    ) -> Result<IgnoreSettings> {
        let fold = match self.last("core.ignorecase") {
            None => false,
            Some(value) => boolean_of(value).ok_or_else(|| {
                Error::message(format!(
                    "bad boolean config value '{}' for 'core.ignorecase'",
                    String::from_utf8_lossy(value.unwrap_or_default())
                ))
            })?,
        };
        let global = match self.last("core.excludesfile") {
            Some(None) => {
                return Err(Error::message(
                    "missing value for 'core.excludesfile' in the Git configuration",
                ));
            }
            // An empty value names no file.
            Some(Some([])) => None,
            // `git` finds no file by an empty name.
            Some(Some(value)) => Some(expanded(value, home).map_err(Error::message)?)
                .filter(|path| !path.as_os_str().is_empty())
                .map(PathBuf::into_os_string),
            None => {
                let joined = match (xdg.filter(|value| !value.is_empty()), home) {
                    (Some(base), _) => Some((base, "/git/ignore")),
                    (None, Some(base)) => Some((base, "/.config/git/ignore")),
                    (None, None) => None,
                };
                joined.map(|(base, rest)| {
                    let mut joined = base.to_owned();
                    joined.push(rest);
                    cleaned(joined)
                })
            }
        };
        Ok(IgnoreSettings { fold, global })
    }

    /// The attributes file of the user, as `git` finds it: the one
    /// `core.attributesFile` names, else `git/attributes` in the XDG
    /// directory of configuration.
    pub(super) fn attributes_file(
        &self,
        home: Option<&OsStr>,
        xdg: Option<&OsStr>,
    ) -> Result<Option<PathBuf>> {
        Ok(match self.last("core.attributesfile") {
            Some(None) => {
                return Err(Error::message(
                    "missing value for 'core.attributesfile' in the Git configuration",
                ));
            }
            Some(Some(value)) => Some(expanded(value, home).map_err(Error::message)?)
                .filter(|path| !path.as_os_str().is_empty()),
            None => {
                let joined = match (xdg.filter(|value| !value.is_empty()), home) {
                    (Some(base), _) => Some((base, "/git/attributes")),
                    (None, Some(base)) => Some((base, "/.config/git/attributes")),
                    (None, None) => None,
                };
                joined.map(|(base, rest)| {
                    let mut joined = base.to_owned();
                    joined.push(rest);
                    PathBuf::from(cleaned(joined))
                })
            }
        })
    }
}

/// The first release of `git` in which an empty URL of a remote clears the
/// list of its URLs.
const CLEARED_URLS: (u32, u32, u32) = (2, 46, 0);

/// The URLs of a remote.
impl Facts {
    /// Refuses as `git`'s `remote.c` does a key without a value among those
    /// that make the URLs of the remotes: `git` stops at such a key, for
    /// every remote.
    fn refuse_missing_values(&self) -> Result<()> {
        for entry in self.entries.iter().filter(|entry| entry.value.is_none()) {
            let key = entry.key.as_slice();
            let first = key.iter().position(|byte| *byte == b'.');
            let last = key.iter().rposition(|byte| *byte == b'.');
            // A key without a subsection names no remote and no rule.
            let Some((first, last)) = first.zip(last).filter(|(first, last)| first < last) else {
                continue;
            };
            let (section, name, variable) =
                (&key[..first], &key[first + 1..last], &key[last + 1..]);
            let read = match section {
                b"url" => matches!(variable, b"insteadof" | b"pushinsteadof"),
                b"remote" => !name.starts_with(b"/") && matches!(variable, b"url" | b"pushurl"),
                _ => false,
            };
            if read {
                return Err(Error::message(format!(
                    "missing value for '{}' in the Git configuration",
                    String::from_utf8_lossy(&entry.key)
                )));
            }
        }
        Ok(())
    }

    /// What `git remote get-url --all [--push] <remote>` prints, a line
    /// each, by the rules of `git`'s `remote.c`: the URLs of the remote
    /// with the `url.<base>.insteadOf` rewrites applied, for a push the
    /// push URLs or the `pushInsteadOf` rewrites. The URLs are never
    /// parsed.
    pub(super) fn remote_urls(
        &self,
        remote: &str,
        push: bool,
        common_dir: &Path,
    ) -> Result<Vec<String>> {
        let no_such_remote = || Error::message(format!("No such remote '{remote}'"));
        self.refuse_missing_values()?;
        // `git` reads no remote whose name begins with a slash from the
        // configuration.
        if remote.starts_with('/') {
            return Err(no_such_remote());
        }
        // An empty value clears the list of URLs since Git 2.46; before,
        // it was a URL of its own.
        let emptied = |variable: &str| {
            let key = format!("remote.{remote}.{variable}");
            self.all(&key).any(|value| value == Some(&[][..]))
        };
        if emptied("url") || emptied("pushurl") {
            let version = crate::process::git_version(common_dir)?;
            if version < CLEARED_URLS {
                return super::library::unsupported(format!(
                    "an empty URL of the remote {remote:?} clears the list since Git 2.46, \
                     and this Git is {}",
                    crate::process::git_version_text(version)
                ));
            }
        }
        // For each kind of rule the bases in the order in which a rule of
        // that kind first names them, as `git` keeps and walks them.
        let mut rules: [Vec<(String, String)>; 2] = [Vec::new(), Vec::new()];
        for (kind, suffix) in [b".insteadof".as_slice(), b".pushinsteadof"]
            .into_iter()
            .enumerate()
        {
            let based = |entry: &Entry| -> Option<Vec<u8>> {
                let rest = entry.key.strip_prefix(b"url.")?;
                rest.strip_suffix(suffix).map(<[u8]>::to_vec)
            };
            let mut bases: Vec<Vec<u8>> = Vec::new();
            for base in self.entries.iter().filter_map(based) {
                if !bases.contains(&base) {
                    bases.push(base);
                }
            }
            for base in bases {
                for entry in &self.entries {
                    if based(entry).as_ref() != Some(&base) {
                        continue;
                    }
                    let prefix =
                        String::from_utf8_lossy(entry.value.as_deref().unwrap_or_default());
                    let base = String::from_utf8_lossy(&base);
                    rules[kind].push((prefix.into_owned(), base.into_owned()));
                }
            }
        }
        let [fetch_rules, push_rules] = rules;

        // An empty value clears the list read so far.
        let own = |variable: &str| -> Vec<String> {
            let mut urls = Vec::new();
            for value in self.all(&format!("remote.{remote}.{variable}")) {
                match value {
                    None | Some([]) => urls.clear(),
                    Some(url) => urls.push(String::from_utf8_lossy(url).into_owned()),
                }
            }
            urls
        };
        let (mut urls, push_urls) = (own("url"), own("pushurl"));
        // A remote that only a file of the user or of the system names is
        // none to `git remote`.
        let section = format!("remote.{remote}.");
        let of_remote = |entry: &&Entry| {
            let variable = entry.key.strip_prefix(section.as_bytes());
            variable.is_some_and(|variable| !variable.contains(&b'.'))
        };
        let own_remote = self
            .entries
            .iter()
            .filter(of_remote)
            .any(|entry| entry.local);
        if urls.is_empty() || !own_remote {
            // `git` still reads a remote from these files; the library
            // does not.
            for legacy in ["remotes", "branches"] {
                let file = common_dir.join(legacy).join(remote);
                if !remote.is_empty() && file.is_file() {
                    return super::library::unsupported(format!(
                        "the remote {remote:?} is defined by the legacy file {}",
                        file.display()
                    ));
                }
            }
            if !own_remote {
                return Err(no_such_remote());
            }
            // A remote without a URL is fetched from its name.
            urls = vec![remote.to_owned()];
        }
        let fetched = |url: &String| alias(url, &fetch_rules).unwrap_or_else(|| url.clone());
        let pushed: Vec<String> = match push_urls.is_empty() {
            true => urls
                .iter()
                .filter_map(|url| alias(url, &push_rules))
                .collect(),
            false => push_urls.iter().map(fetched).collect(),
        };
        match push && !pushed.is_empty() {
            true => Ok(pushed),
            false => Ok(urls.iter().map(fetched).collect()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As `git_parse_signed` and `git_parse_unsigned` read numbers, with
    /// `strtoimax` and `strtoumax` in base 0.
    #[test]
    fn numbers_are_read_as_git_reads_them() {
        let int = |value: &str| integer_of("a.b", Some(value.as_bytes()));
        for (value, expected) in [
            ("12", 12),
            (" 12", 12),
            ("+5", 5),
            ("-7", -7),
            ("0x10", 16),
            ("0X1f", 31),
            ("010", 8),
            ("0", 0),
            ("1k", 1024),
            ("1K", 1024),
            ("3m", 3 << 20),
            ("1g", 1 << 30),
            ("2147483647", 2_147_483_647),
            ("-2147483647", -2_147_483_647),
            ("-2147483648", -2_147_483_648),
            ("-2m", -(2 << 20)),
            ("0x7fffffff", 2_147_483_647),
        ] {
            assert_eq!(int(value), Ok(expected), "{value}");
        }
        for (value, reason) in [
            ("", "invalid unit"),
            ("x", "invalid unit"),
            ("12 ", "invalid unit"),
            ("08", "invalid unit"),
            ("0x", "invalid unit"),
            ("1kb", "invalid unit"),
            ("2147483648", "out of range"),
            ("-2147483649", "out of range"),
            ("2g", "out of range"),
            ("99999999999999999999", "out of range"),
        ] {
            let error = int(value).unwrap_err();
            assert!(error.ends_with(reason), "{value}: {error}");
        }
        assert!(integer_of("a.b", None).is_err());
        let ulong = |value: &str| unsigned_of("a.b", Some(value.as_bytes()));
        assert_eq!(ulong("512m"), Ok(512 << 20));
        assert_eq!(ulong("0x10"), Ok(16));
        assert_eq!(ulong("18446744073709551615"), Ok(u64::MAX));
        assert_eq!(ulong("16g"), Ok(16 << 30));
        for value in ["-1", "1-", "18446744073709551616", "17179869184g", "", "1q"] {
            assert!(ulong(value).is_err(), "{value}");
        }
    }

    #[test]
    fn booleans_are_read_as_git_reads_them() {
        for (value, expected) in [
            (None, Some(true)),
            (Some("true"), Some(true)),
            (Some("YES"), Some(true)),
            (Some("on"), Some(true)),
            (Some("1"), Some(true)),
            (Some("2k"), Some(true)),
            (Some("false"), Some(false)),
            (Some("No"), Some(false)),
            (Some("off"), Some(false)),
            (Some("0"), Some(false)),
            (Some(""), Some(false)),
            (Some("maybe"), None),
            (Some("1kk"), None),
        ] {
            assert_eq!(boolean_of(value.map(str::as_bytes)), expected, "{value:?}");
        }
    }

    #[test]
    fn a_key_is_spelt_in_lower_case_around_its_subsection() {
        assert_eq!(
            canonical("Core.IgnoreCase"),
            Some(b"core.ignorecase".to_vec())
        );
        assert_eq!(
            canonical("Remote.Origin.URL"),
            Some(b"remote.Origin.url".to_vec())
        );
        assert_eq!(
            canonical("url.https://a.b/.insteadOf"),
            Some(b"url.https://a.b/.insteadof".to_vec())
        );
        for key in ["nodot", ".x", "a.", "a.1b", "a b.c"] {
            assert_eq!(canonical(key), None, "{key}");
        }
    }

    #[test]
    fn the_longest_prefix_rewrites_a_url_and_the_first_of_equals_wins() {
        let rules = [
            ("https://a/".to_owned(), "one:".to_owned()),
            ("https://a/b/".to_owned(), "two:".to_owned()),
            ("https://a/b/".to_owned(), "three:".to_owned()),
        ];
        assert_eq!(alias("https://a/b/c", &rules), Some("two:c".to_owned()));
        assert_eq!(alias("https://a/x", &rules), Some("one:x".to_owned()));
        assert_eq!(alias("ssh://a/x", &rules), None);
        // An empty prefix matches every URL, and a longer one wins.
        let rules = [
            (String::new(), "base:".to_owned()),
            ("https://a/".to_owned(), "one:".to_owned()),
            (String::new(), "later:".to_owned()),
        ];
        assert_eq!(alias("https://a/x", &rules), Some("one:x".to_owned()));
        assert_eq!(
            alias("ssh://a/x", &rules),
            Some("base:ssh://a/x".to_owned())
        );
    }

    #[test]
    fn a_leading_tilde_is_the_home_of_the_user() {
        let home = Some(OsStr::new("/home/u"));
        let path = |value: &[u8], home| expanded(value, home);
        assert_eq!(path(b"~/x", home), Ok(PathBuf::from("/home/u/x")));
        assert_eq!(path(b"~", home), Ok(PathBuf::from("/home/u")));
        assert_eq!(path(b"rel/x", home), Ok(PathBuf::from("rel/x")));
        assert_eq!(path(b"x~/y", home), Ok(PathBuf::from("x~/y")));
        // An empty home is joined as it is; none stops `git`.
        assert_eq!(path(b"~/x", Some(OsStr::new(""))), Ok(PathBuf::from("/x")));
        let failed = path(b"~/x", None).unwrap_err();
        assert_eq!(failed, "failed to expand user dir in: '~/x'");
        for refused in [
            &b"~other/x"[..],
            b"~other",
            b"%(prefix)/x",
            b":(optional)/x",
        ] {
            let error = path(refused, home).unwrap_err();
            assert!(
                error.starts_with(super::super::library::UNSUPPORTED),
                "{error}"
            );
        }
        // The bytes of a value are kept.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let odd = path(b"/x/\xff", home).unwrap();
            assert_eq!(odd.as_os_str().as_bytes(), b"/x/\xff");
        }
    }

    #[test]
    fn a_leading_dot_is_cleaned_from_a_name_that_is_built() {
        let clean = |name: &str| cleaned(name.into());
        assert_eq!(clean("./.config/git/ignore"), ".config/git/ignore");
        assert_eq!(clean(".//x/git/ignore"), "x/git/ignore");
        assert_eq!(clean("././x"), "./x");
        assert_eq!(clean("/h/.config/git/ignore"), "/h/.config/git/ignore");
    }
}
