//! What `git` itself says its configuration is. The library reads the
//! repository's own file only; every value that may come from the system,
//! the installation or the user is taken from one listing by `git`, so that
//! which files count and which of them wins is `git`'s decision. An answer
//! derived here is the one `git` would act on, or a doubt.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::library::{Answer, Doubt};
use crate::process::run_bytes;

const UNLISTED: &str = "git does not list its configuration";
const INCLUDES: &str = "configuration includes";
const NOT_A_KEY: &str = "not a configuration key git takes as it is";
const NOT_TEXT: &str = "a configuration value is not UTF-8";
const NOT_BOOLEAN: &str = "a boolean git reads in its own way";
const NOT_A_PLAIN_PATH: &str = "a path git would expand or refuse";
const IDENTITY: &str = "a committer identity git would make up, rewrite or refuse";
const DATED: &str = "the committer date is set";
const ZONE: &str = "a time zone the library does not vouch for";
const HOOKS: &str = "a hooks path git resolves in its own way";
const CONFIGURED_HOOK: &str = "a hook the configuration defines";
const REF_LOG: &str = "reflogs are not written by the default rule";
const SYNCED: &str = "files are synced by configuration";
const LOCK_TIMEOUTS: &str = "lock timeouts are configured";
const STORE: &str = "the object or ref store is configured";
const REMOTE_NAME: &str = "a remote name git may read in its own way";
const LEGACY_REMOTE: &str = "a remote file from before the configuration";
const REMOTE_SETTINGS: &str = "remote settings git may refuse or warn about";
const URL_VALUE: &str = "a URL or a rewrite rule that is not plain text";
const NO_URL: &str = "the remote has no URL in the configuration";
const AMBIGUOUS_RULE: &str = "one URL prefix is rewritten to two bases";
const NOT_OWN_REMOTE: &str = "the remote is not set in the repository's own configuration";
const READ_BY_COMMAND: &str = "configuration the command reads";
const EXCLUDES_FILE: &str = "core.excludesFile is not a plain path";
const HOME_NOT_TEXT: &str = "the home of the user is not text";
const EMPTY_HOME: &str = "the home of the user is empty";

fn doubt<T>(reason: &'static str) -> Answer<T> {
    Err(Doubt(reason))
}

struct Entry {
    local: bool,
    /// The file the entry stands in, below the root when `git` printed it
    /// relative.
    origin: PathBuf,
    key: Vec<u8>,
    /// `None` for a key that stands without `=`.
    value: Option<Vec<u8>>,
}

pub(super) struct Facts {
    entries: Vec<Entry>,
}

fn cut(rest: &mut &[u8]) -> Option<Vec<u8>> {
    let end = rest.iter().position(|byte| *byte == 0)?;
    let field = rest[..end].to_vec();
    *rest = &rest[end + 1..];
    Some(field)
}

fn boolean_of(value: Option<&[u8]>) -> Option<bool> {
    let Some(value) = value else {
        return Some(true);
    };
    let is = |word: &str| value.eq_ignore_ascii_case(word.as_bytes());
    if is("true") || is("yes") || is("on") || is("1") {
        Some(true)
    } else if is("false") || is("no") || is("off") || is("0") || value.is_empty() {
        Some(false)
    } else {
        // `git` reads other numbers, with unit suffixes, and fails on the
        // rest.
        None
    }
}

/// A URL or the prefix of a rewrite rule that `git` prints as it stands. An
/// empty one clears a list of URLs or matches every URL.
fn url_text(value: Option<&[u8]>) -> Answer<&str> {
    match value.map(std::str::from_utf8) {
        Some(Ok(text)) if !text.is_empty() && !text.bytes().any(|byte| byte.is_ascii_control()) => {
            Ok(text)
        }
        _ => doubt(URL_VALUE),
    }
}

/// Whether `git` takes `value` as a refspec, for the common shape
/// `[+]refs/<a>:refs/<b>` with at most one whole `*` component on each
/// side. `git` dies on one it cannot parse, whichever remote has it.
fn tame_refspec(value: &[u8]) -> bool {
    let value = value.strip_prefix(b"+").unwrap_or(value);
    let Some((source, target)) = std::str::from_utf8(value)
        .ok()
        .and_then(|text| text.split_once(':'))
    else {
        return false;
    };
    let pattern = |side: &str| -> Option<bool> {
        let mut stars = 0;
        for part in side.strip_prefix("refs/")?.split('/') {
            let word = |byte: u8| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte);
            if part == "*" {
                stars += 1;
            } else if part.is_empty()
                || !part.bytes().all(word)
                || part.starts_with('.')
                || part.ends_with('.')
                || part.contains("..")
                || part.ends_with(".lock")
            {
                return None;
            }
        }
        (stars <= 1).then_some(stars == 1)
    };
    matches!((pattern(source), pattern(target)), (Some(one), Some(other)) if one == other)
}

/// `url` with the longest prefix a rule names replaced by the base of the
/// rule, once; `None` when no rule matches.
fn alias(url: &str, rules: &[(&str, &str)]) -> Option<String> {
    let mut best: Option<&(&str, &str)> = None;
    for rule in rules {
        if url.starts_with(rule.0) && best.is_none_or(|best| best.0.len() < rule.0.len()) {
            best = Some(rule);
        }
    }
    best.map(|(prefix, base)| format!("{base}{}", &url[prefix.len()..]))
}

/// Whether the zone is the one of the machine or is named by `TZ` as a zone
/// of the installed files. The C library `git` asks and the library read a
/// rule written out in `TZ` differently on some systems (macOS refuses a
/// negative transition time), and only one of them honours `TZDIR` there.
pub(super) fn zone_is_named(zone: Option<&std::ffi::OsStr>, directory_set: bool) -> bool {
    if directory_set {
        return false;
    }
    let Some(zone) = zone else {
        return true;
    };
    let Some(zone) = zone.to_str() else {
        return false;
    };
    let name = zone.strip_prefix(':').unwrap_or(zone);
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"/_-+".contains(&byte);
    !name.is_empty() && name.bytes().all(plain)
}

/// The key as the listing prints it: section and variable in lower case,
/// the subsection as it is. A key `git config` would refuse, or would take
/// for an option, is not one.
fn canonical(key: &str) -> Answer<Vec<u8>> {
    let (Some(first), Some(last)) = (key.find('.'), key.rfind('.')) else {
        return doubt(NOT_A_KEY);
    };
    let (section, variable) = (&key[..first], &key[last + 1..]);
    let word = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    if !word(section)
        || section.starts_with('-')
        || !word(variable)
        || !variable.as_bytes()[0].is_ascii_alphabetic()
        || !key.bytes().all(|byte| (0x20..0x7f).contains(&byte))
    {
        return doubt(NOT_A_KEY);
    }
    let mut canonical = section.to_ascii_lowercase().into_bytes();
    canonical.extend_from_slice(&key.as_bytes()[first..=last]);
    canonical.extend_from_slice(variable.to_ascii_lowercase().as_bytes());
    Ok(canonical)
}

impl Facts {
    /// Asks `git` in the checkout at `root`.
    pub(super) fn ask(root: &Path) -> Answer<Self> {
        let Some(at) = root.to_str() else {
            return doubt(UNLISTED);
        };
        let list = [
            "-C",
            at,
            "config",
            "--null",
            "--list",
            "--show-origin",
            "--show-scope",
        ];
        match run_bytes("git", list, root, &BTreeMap::new(), None, false) {
            Ok(output) if output.code == 0 => Self::parse(&output.stdout, root),
            _ => doubt(UNLISTED),
        }
    }

    /// Reads `<scope> NUL <origin> NUL <key> LF <value> NUL` for each entry,
    /// where a key without a value is followed by the NUL at once and a
    /// value may hold line feeds.
    pub(super) fn parse(listing: &[u8], root: &Path) -> Answer<Self> {
        let mut entries = Vec::new();
        let mut rest = listing;
        while !rest.is_empty() {
            let (Some(scope), Some(origin), Some(item)) =
                (cut(&mut rest), cut(&mut rest), cut(&mut rest))
            else {
                return doubt(UNLISTED);
            };
            let local = match scope.as_slice() {
                b"local" => true,
                b"system" | b"global" | b"unknown" => false,
                // A second file of the repository, or the command line.
                _ => return doubt(UNLISTED),
            };
            let Some(file) = origin.strip_prefix(b"file:") else {
                return doubt(UNLISTED);
            };
            let Ok(file) = std::str::from_utf8(file) else {
                return doubt(UNLISTED);
            };
            if file.is_empty() {
                return doubt(UNLISTED);
            }
            let (key, value) = match item.iter().position(|byte| *byte == b'\n') {
                Some(end) => (item[..end].to_vec(), Some(item[end + 1..].to_vec())),
                None => (item, None),
            };
            if !key.contains(&b'.') {
                return doubt(UNLISTED);
            }
            // Which file such a key brings in can depend on the branch, on
            // the remotes and on files that may appear, and none of that
            // is watched.
            if key == b"include.path" || key.starts_with(b"includeif.") {
                return doubt(INCLUDES);
            }
            entries.push(Entry {
                local,
                origin: root.join(file),
                key,
                value,
            });
        }
        Ok(Self { entries })
    }

    /// The files the listing took an entry from.
    pub(super) fn origins(&self) -> Vec<PathBuf> {
        let mut origins: Vec<PathBuf> = Vec::new();
        for entry in &self.entries {
            if !origins.contains(&entry.origin) {
                origins.push(entry.origin.clone());
            }
        }
        origins
    }

    /// The values of `key`, which is spelt as a user spells it. `git`
    /// converts each of them, so one it would refuse spoils the last.
    fn values(&self, key: &str) -> Answer<Vec<Option<&[u8]>>> {
        let key = canonical(key)?;
        let matching = self.entries.iter().filter(|entry| entry.key == key);
        Ok(matching.map(|entry| entry.value.as_deref()).collect())
    }

    /// What `git config --get <key>` prints before the line feed.
    pub(super) fn text(&self, key: &str) -> Answer<Option<String>> {
        match self.values(key)?.last() {
            None => Ok(None),
            Some(value) => match String::from_utf8(value.unwrap_or_default().to_vec()) {
                Ok(text) => Ok(Some(text)),
                Err(_) => doubt(NOT_TEXT),
            },
        }
    }

    /// What `git config --bool <key>` makes of the key.
    pub(super) fn boolean(&self, key: &str) -> Answer<Option<bool>> {
        let mut last = None;
        for value in self.values(key)? {
            match boolean_of(value) {
                Some(read) => last = Some(read),
                None => return doubt(NOT_BOOLEAN),
            }
        }
        Ok(last)
    }

    /// What `git config --path --get <key>` prints before the line feed,
    /// for a path it prints as it stands in the file.
    pub(super) fn path(&self, key: &str) -> Answer<Option<String>> {
        let mut last = None;
        for value in self.values(key)? {
            match value.map(std::str::from_utf8) {
                // `git` expands `~`, `~user` and `%(prefix)/`, and treats a
                // leading `:` in its own way.
                Some(Ok(path))
                    if !path.is_empty()
                        && !path.starts_with(['~', ':'])
                        && !path.starts_with("%(") =>
                {
                    last = Some(path.to_owned());
                }
                _ => return doubt(NOT_A_PLAIN_PATH),
            }
        }
        Ok(last)
    }
}

/// What the writes of the library depend on.
impl Facts {
    /// Every value of `key` in the order `git` read them. The key is spelt
    /// as the listing spells it.
    pub(super) fn all<'a>(&'a self, key: &str) -> impl Iterator<Item = Option<&'a [u8]>> + 'a {
        let key = key.as_bytes().to_vec();
        self.entries
            .iter()
            .filter(move |entry| entry.key == key)
            .map(|entry| entry.value.as_deref())
    }

    /// The value `git` uses for `key`; the inner `None` is a key without a
    /// value.
    pub(super) fn last(&self, key: &str) -> Option<Option<&[u8]>> {
        self.all(key).last()
    }

    fn unset(&self, keys: &[&str], reason: &'static str) -> Answer<()> {
        match keys.iter().any(|key| self.last(key).is_some()) {
            true => doubt(reason),
            false => Ok(()),
        }
    }

    /// Whether `key` is set anywhere but in the repository's own file,
    /// `common_config`.
    pub(super) fn set_outside(&self, key: &str, common_config: &Path) -> bool {
        let own = common_config.canonicalize().ok();
        self.entries
            .iter()
            .filter(|entry| entry.key == key.as_bytes())
            .any(|entry| !entry.local || own.is_none() || entry.origin.canonicalize().ok() != own)
    }

    /// Name and email of the committer as `git` writes them into a reflog
    /// line. `git` makes up what is not configured from the account and the
    /// host, and cleans what it finds; both are left to it.
    pub(super) fn committer(&self) -> Answer<(String, String)> {
        if std::env::var_os("GIT_COMMITTER_DATE").is_some() {
            return doubt(DATED);
        }
        let keys = [
            "committer.name",
            "user.name",
            "committer.email",
            "user.email",
        ];
        if keys
            .iter()
            .any(|key| self.all(key).any(|value| value.is_none()))
        {
            return doubt(IDENTITY);
        }
        let part = |variable: &str, keys: [&str; 2]| -> Answer<String> {
            let found = match std::env::var_os(variable) {
                Some(value) => value.into_encoded_bytes(),
                None => match keys.iter().find_map(|key| self.last(key)) {
                    Some(Some(value)) => value.to_vec(),
                    _ => return doubt(IDENTITY),
                },
            };
            // Older versions of `git` strip a dot as well.
            let crud = |byte: &u8| *byte <= b' ' || b".,:;<>\"\\'".contains(byte);
            let (Some(first), Some(last)) = (found.first(), found.last()) else {
                return doubt(IDENTITY);
            };
            if crud(first) || crud(last) || found.iter().any(|byte| b"<>\n\0".contains(byte)) {
                return doubt(IDENTITY);
            }
            let text = String::from_utf8(found).or(doubt(IDENTITY))?;
            // The library trims every white space of Unicode when it writes
            // the line, `git` only what is counted above.
            if text.trim() != text {
                return doubt(IDENTITY);
            }
            Ok(text)
        };
        let name = part("GIT_COMMITTER_NAME", ["committer.name", "user.name"])?;
        let email = part("GIT_COMMITTER_EMAIL", ["committer.email", "user.email"])?;
        Ok((name, email))
    }

    /// The local zone at this moment as `git` prints it, `+hhmm` or
    /// `-hhmm`. A zone that cannot be determined is a doubt and never UTC.
    pub(super) fn zone(&self) -> Answer<String> {
        if !zone_is_named(
            std::env::var_os("TZ").as_deref(),
            std::env::var_os("TZDIR").is_some(),
        ) {
            return doubt(ZONE);
        }
        let Ok(zone) = jiff::tz::TimeZone::try_system() else {
            return doubt(ZONE);
        };
        let seconds = zone.to_offset(jiff::Timestamp::now()).seconds();
        if seconds % 60 != 0 {
            return doubt(ZONE);
        }
        let (sign, minutes) = (if seconds < 0 { '-' } else { '+' }, seconds.abs() / 60);
        Ok(format!("{sign}{:02}{:02}", minutes / 60, minutes % 60))
    }

    /// The directory `git` looks for hooks in. A relative path counts from
    /// wherever `git` runs, and `~` from the home it finds.
    pub(super) fn hooks(&self, common_dir: &Path) -> Answer<PathBuf> {
        match self.last("core.hookspath") {
            None => Ok(common_dir.join("hooks")),
            Some(Some(value)) => match std::str::from_utf8(value).map(Path::new) {
                Ok(path) if path.is_absolute() => Ok(path.to_path_buf()),
                _ => doubt(HOOKS),
            },
            Some(None) => doubt(HOOKS),
        }
    }

    /// Whether no hook is defined by `hook.<name>.*` keys, which `git` runs
    /// beside the files of the hooks directory since 2.54. Any such key is
    /// a doubt, whatever event it names.
    pub(super) fn no_configured_hooks(&self) -> Answer<()> {
        match self
            .entries
            .iter()
            .any(|entry| entry.key.starts_with(b"hook."))
        {
            true => doubt(CONFIGURED_HOOK),
            false => Ok(()),
        }
    }

    /// Whether reflogs follow the rule of a repository with a work tree
    /// that sets nothing, or sets it to true in so many words.
    pub(super) fn plain_ref_log(&self) -> Answer<()> {
        let plain = |value: Option<&[u8]>| value.is_some() && boolean_of(value) == Some(true);
        match self.all("core.logallrefupdates").all(plain) {
            true => Ok(()),
            false => doubt(REF_LOG),
        }
    }

    /// Whether no setting asks `git` to sync what it writes.
    pub(super) fn unsynced(&self) -> Answer<()> {
        let keys = ["core.fsync", "core.fsyncobjectfiles", "core.fsyncmethod"];
        self.unset(&keys, SYNCED)
    }

    /// Whether `git` waits for a ref lock as long as it does by default.
    pub(super) fn default_locks(&self) -> Answer<()> {
        let keys = ["core.filesreflocktimeout", "core.packedrefstimeout"];
        self.unset(&keys, LOCK_TIMEOUTS)
    }

    /// Whether the settings that shape stored files are the ones the
    /// library reads in the repository's own file, `common_config`.
    pub(super) fn own_store_settings(&self, common_config: &Path) -> Answer<()> {
        if self.set_outside("core.sharedrepository", common_config) {
            return doubt(STORE);
        }
        self.unset(&["core.bigfilethreshold", "core.prefersymlinkrefs"], STORE)
    }
}

/// What `git` reads beside the ignore files themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct IgnoreSettings {
    /// `core.ignoreCase`.
    pub fold: bool,
    /// The exclude file of the user as `git` prints it; read below the
    /// root when it is relative.
    pub global: Option<String>,
}

impl Facts {
    /// The settings of an ignore query, with `HOME` and `XDG_CONFIG_HOME`
    /// as the caller found them. `git` joins them to the rest as text.
    pub(super) fn ignore_settings(
        &self,
        home: Option<&OsStr>,
        xdg: Option<&OsStr>,
    ) -> Answer<IgnoreSettings> {
        let fold = self.boolean("core.ignorecase")?.unwrap_or(false);
        let mut configured = None;
        for value in self.all("core.excludesfile") {
            match value.map(std::str::from_utf8) {
                // An empty value disables the file, `:(optional)` depends
                // on the version, and `git` dies on a key without a value
                // and on a user it does not know.
                Some(Ok(path))
                    if !path.is_empty()
                        && !path.starts_with(':')
                        && !path.starts_with("%(")
                        && (!path.starts_with('~') || path.starts_with("~/")) =>
                {
                    configured = Some(path);
                }
                _ => return doubt(EXCLUDES_FILE),
            }
        }
        let xdg = xdg.filter(|value| !value.is_empty());
        let global = match configured {
            Some(path) => match path.strip_prefix('~') {
                Some(rest) => match home.and_then(OsStr::to_str) {
                    Some(home) if !home.is_empty() => Some(format!("{home}{rest}")),
                    _ => return doubt(EXCLUDES_FILE),
                },
                None => Some(path.to_owned()),
            },
            None => match (xdg, home) {
                (Some(base), _) => Some((base, "/git/ignore")),
                // `git` joins an empty home to the name like any other
                // and reads a file at the top of the file system.
                (None, Some(base)) if base.is_empty() => return doubt(EMPTY_HOME),
                (None, Some(base)) => Some((base, "/.config/git/ignore")),
                (None, None) => None,
            }
            // `git` drops one leading `./` and the slashes after it from
            // the name it builds, and none from a name that is configured.
            .map(|(base, rest)| match base.to_str() {
                Some(base) => {
                    let joined = format!("{base}{rest}");
                    Ok(match joined.strip_prefix("./") {
                        Some(cleaned) => cleaned.trim_start_matches('/').to_owned(),
                        None => joined,
                    })
                }
                None => doubt(HOME_NOT_TEXT),
            })
            .transpose()?,
        };
        Ok(IgnoreSettings { fold, global })
    }
}

/// A `git` command whose answer the library gives from objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reads {
    RevList,
    DiffTree,
    Diff,
    Log,
}

/// What the comparisons and the walks of the library depend on.
impl Facts {
    /// Whether no setting changes what `command` prints or makes it fail
    /// where `git` otherwise starts. The rule goes by section, so that a
    /// key nobody measured is left to `git`.
    pub(super) fn quiet_for(&self, command: Reads) -> Answer<()> {
        let switch = |value: &[u8]| {
            [
                "never", "always", "auto", "true", "false", "yes", "no", "on", "off", "0", "1",
            ]
            .iter()
            .any(|word| value.eq_ignore_ascii_case(word.as_bytes()))
        };
        for entry in &self.entries {
            let key = entry.key.as_slice();
            let end = key.iter().position(|byte| *byte == b'.').unwrap_or(0);
            let section = &key[..end];
            let last = key.iter().rposition(|byte| *byte == b'.').unwrap_or(0);
            let variable = &key[last + 1..];
            let loud = match section {
                // `git` dies on a hooks path without a value in any file.
                b"core" => {
                    key == b"core.maxtreedepth"
                        || (key == b"core.hookspath" && entry.value.is_none())
                }
                b"remote" => matches!(variable, b"promisor" | b"partialclonefilter"),
                b"diff" | b"color" if command != Reads::RevList => match key {
                    b"color.ui" | b"color.diff" => !entry.value.as_deref().is_some_and(switch),
                    b"diff.tool" | b"diff.guitool" => entry.value.is_none(),
                    _ => true,
                },
                b"log" | b"format" | b"grep" | b"mailmap" => command == Reads::Log,
                // `git diff-tree` reads the index, and these with it.
                b"index" => command == Reads::DiffTree,
                _ => false,
            };
            if loud {
                return doubt(READ_BY_COMMAND);
            }
        }
        Ok(())
    }
}

/// The URLs of a remote.
impl Facts {
    /// What `git remote get-url --all [--push] <remote>` prints, a line
    /// each, as `git`'s `remote.c` makes it from the values. The URLs are
    /// never parsed: `git` prints them byte for byte.
    pub(super) fn remote_urls(
        &self,
        remote: &str,
        push: bool,
        common_dir: &Path,
    ) -> Answer<Vec<String>> {
        let named = |byte: u8| byte.is_ascii_alphanumeric() || b"._/-".contains(&byte);
        if remote.is_empty() || remote.starts_with(['-', '/']) || !remote.bytes().all(named) {
            return doubt(REMOTE_NAME);
        }
        // `git` still reads a remote from these files.
        for legacy in ["remotes", "branches"] {
            match std::fs::symlink_metadata(common_dir.join(legacy).join(remote)) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return doubt(LEGACY_REMOTE),
            }
        }
        self.plain_remote_settings()?;

        let mut rules: [Vec<(&str, &str)>; 2] = [Vec::new(), Vec::new()];
        for entry in &self.entries {
            let Some(rest) = entry.key.strip_prefix(b"url.") else {
                continue;
            };
            let (kind, base) = match rest.strip_suffix(b".insteadof") {
                Some(base) => (0, base),
                None => match rest.strip_suffix(b".pushinsteadof") {
                    Some(base) => (1, base),
                    None => continue,
                },
            };
            let prefix = url_text(entry.value.as_deref())?;
            let base = url_text(Some(base))?;
            // `git` walks the rules base by base and the listing is in the
            // order of the files, so which of two bases wins is not known.
            if rules[kind]
                .iter()
                .any(|(known, other)| *known == prefix && *other != base)
            {
                return doubt(AMBIGUOUS_RULE);
            }
            rules[kind].push((prefix, base));
        }
        let [fetch_rules, push_rules] = rules;

        let own = |variable: &str| -> Answer<Vec<&str>> {
            self.all(&format!("remote.{remote}.{variable}"))
                .map(url_text)
                .collect()
        };
        let (urls, push_urls) = (own("url")?, own("pushurl")?);
        // `git` then says that there is no such remote, or prints its name.
        if urls.is_empty() {
            return doubt(NO_URL);
        }
        // A remote that only a file of the user or of the system names is
        // none to `git remote`.
        let section = format!("remote.{remote}.");
        let of_remote = |entry: &&Entry| {
            let variable = entry.key.strip_prefix(section.as_bytes());
            variable.is_some_and(|variable| !variable.contains(&b'.'))
        };
        if !self
            .entries
            .iter()
            .filter(of_remote)
            .any(|entry| entry.local)
        {
            return doubt(NOT_OWN_REMOTE);
        }
        let fetched = |url: &&str| alias(url, &fetch_rules).unwrap_or_else(|| (*url).to_owned());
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

    /// Whether `git` reads the remotes without a word: it dies on a key of
    /// any remote or branch that lacks a value, on a boolean or a refspec
    /// it cannot read, and warns about more.
    fn plain_remote_settings(&self) -> Answer<()> {
        for entry in &self.entries {
            let key = entry.key.as_slice();
            if !key.starts_with(b"remote.") && !key.starts_with(b"branch.") {
                continue;
            }
            let Some(value) = entry.value.as_deref() else {
                return doubt(REMOTE_SETTINGS);
            };
            let Some(rest) = key.strip_prefix(b"remote.") else {
                continue;
            };
            let Some(dot) = rest.iter().rposition(|byte| *byte == b'.') else {
                continue;
            };
            let plain = match &rest[dot + 1..] {
                _ if rest.starts_with(b"/") => false,
                b"fetch" | b"push" => tame_refspec(value),
                b"mirror" | b"skipdefaultupdate" | b"skipfetchall" | b"prune" | b"prunetags" => {
                    boolean_of(Some(value)).is_some()
                }
                b"followremotehead" => {
                    [&b"create"[..], b"never", b"warn", b"always"].contains(&value)
                        || value.starts_with(b"warn-if-not-")
                }
                _ => true,
            };
            if !plain {
                return doubt(REMOTE_SETTINGS);
            }
        }
        Ok(())
    }
}
